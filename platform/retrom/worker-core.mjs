// SPDX-License-Identifier: MPL-2.0
// Shared Retrom CrySirror Web Worker driver (`worker-core.mjs`).
// Drives an engine's wasm32 `WebEngine` cooperatively on OffscreenCanvas,
// binds neutral wasm32 externs (`retromReadAt`, `retromSaveWrite`,
// `retromSaveRemove`, `retromOpenFileDialog`), streams 48 kHz PCM to
// AudioWorklet, and manages SaveStore checkpoints via per-engine SavePolicy.

import { SaveStoreBase } from "./save-store-base.mjs";
import {
  MAX_DIRECT_READ_BYTES,
  readDirectChunked,
  readViaSharedBuffer,
  tryReadDirectChunked,
} from "./direct-read.mjs";
import { InputLatch } from "./input.mjs";
import { createWorkerIoGuard } from "./io-guard.mjs";
import { PrefetchGate } from "./prefetch-gate.mjs";

const FRAME_MS = 1000 / 60;
const MAX_SCREENSHOT_BYTES = 16 * 1024 * 1024;
const RPC_TYPES = new Set(["pause", "resume", "export", "screenshot", "diagnostics"]);

export function installRetromCrySirrorWorker({
  initWasm,
  EngineClass,
  errorPrefix,
  savePolicy,
  buildConfigJson,
}) {
  const hasWorkerRaf =
    typeof globalThis.requestAnimationFrame === "function" &&
    typeof globalThis.cancelAnimationFrame === "function";

  let engine = null;
  let canvas = null;
  let store = null;
  let state = null;
  let data = null;
  let ioGuard = null;
  let audioPort = null;
  let stopped = false;
  let paused = false;
  let frames = 0;
  let hasUserInput = false;
  let tickTimer = 0;
  let tickRaf = 0;
  let lastTickMs = 0;
  let deltaAccumMs = 0;
  let lastImeActive = false;
  let lastImeRectKey = "";
  let pendingFullResCapture = false;
  let syncReaders = [];
  let asyncReaders = [];
  const syncByFile = new Map();
  const prefetchGate = new PrefetchGate();

  const inputLatch = new InputLatch();
  const pendingScreenshots = [];

  const post = (value, transfer) =>
    transfer ? globalThis.postMessage(value, transfer) : globalThis.postMessage(value);

  function closeSyncReaders() {
    prefetchGate.close();
    for (const reader of asyncReaders) {
      try {
        reader.close();
      } catch {}
    }
    asyncReaders = [];
    for (const reader of syncReaders) {
      try {
        reader.close();
      } catch {}
    }
    syncReaders = [];
    syncByFile.clear();
  }

  globalThis.retromReadAt = (fileId, offset, out) => {
    const direct = syncByFile.get(fileId);
    if (direct) {
      const hot = tryReadDirectChunked(direct, offset, out, MAX_DIRECT_READ_BYTES);
      if (hot !== null) {
        if (hot > 0) prefetchGate.markRead(fileId, offset, hot);
        return hot;
      }
      const readDirect = () => {
        const n = readDirectChunked(direct, offset, out, MAX_DIRECT_READ_BYTES, errorPrefix);
        if (n > 0) prefetchGate.markRead(fileId, offset, n);
        return n;
      };
      return ioGuard ? ioGuard.withBlockingRead(readDirect) : readDirect();
    }
    const readFallback = () => readViaSharedBuffer(state, data, post, fileId, offset, out, errorPrefix);
    return ioGuard ? ioGuard.withBlockingRead(readFallback) : readFallback();
  };

  globalThis.retromIsRangeCached = (fileId, offset, len) =>
    prefetchGate.isRangeCached(fileId, offset, len);

  globalThis.retromPrefetchRange = (fileId, offset, len) =>
    prefetchGate.prefetchRange(fileId, offset, len);

  globalThis.retromSaveWrite = (path, bytes) => {
    if (!store) return;
    const result = store.write(path, bytes, { allowProgress: hasUserInput });
    if (
      hasUserInput &&
      result.changed &&
      result.isSlot &&
      (result.hasThumbnail || savePolicy.allowUnpairedSaveCapture)
    ) {
      pendingFullResCapture = true;
    }
    post({ type: "status", ...store.status(), frames });
  };

  globalThis.retromSaveRemove = (path) => {
    if (!store) return;
    store.remove(path);
    post({ type: "status", ...store.status(), frames });
  };

  globalThis.retromOpenFileDialog = (id, requestJson) => {
    let request;
    try {
      request = JSON.parse(requestJson);
    } catch {
      request = { id, kind: "open", title: "File", default_name: "", filters: [] };
    }
    post({
      type: "file-dialog",
      id,
      request,
      saveFiles: store ? store.listFiles() : [],
    });
  };

  async function attachSyncReaders(message) {
    const hasSync = Array.isArray(message.syncGroups) && message.syncGroups.length > 0;
    const hasAsync = Array.isArray(message.asyncGroups) && message.asyncGroups.length > 0;
    if (!message.syncClientURL || (!hasSync && !hasAsync)) {
      return;
    }
    const mod = await import(/* @vite-ignore */ message.syncClientURL);
    const { createSyncGroupContentReader, createAsyncGroupContentReader } = mod;
    const indexByPath = new Map(message.files.map((file, index) => [file.path, index]));
    if (hasSync && typeof createSyncGroupContentReader === "function") {
      for (const group of message.syncGroups) {
        const reader = createSyncGroupContentReader({
          files: group.files.map(({ fileId, objectKey, sizeBytes }) => ({
            fileId,
            objectKey,
            sizeBytes,
          })),
          port: group.port,
          buffer: group.buffer,
          sessionId: group.sessionId,
          channelId: group.channelId,
          epoch: group.epoch,
          l1BudgetBytes: group.l1BudgetBytes,
        });
        syncReaders.push(reader);
        for (const entry of group.files) {
          const idx = indexByPath.get(entry.path);
          if (idx !== undefined) {
            const syncEntry = { reader, fileId: entry.fileId };
            syncByFile.set(idx, syncEntry);
            prefetchGate.registerFile(idx, entry.sizeBytes, syncEntry, null);
          }
        }
      }
    }
    if (hasAsync && typeof createAsyncGroupContentReader === "function") {
      for (const group of message.asyncGroups) {
        const reader = createAsyncGroupContentReader({
          files: group.files.map(({ fileId, objectKey, sizeBytes }) => ({
            fileId,
            objectKey,
            sizeBytes,
          })),
          port: group.port,
          sessionId: group.sessionId,
          channelId: group.channelId,
          epoch: group.epoch,
          maxConcurrency: 6,
        });
        asyncReaders.push(reader);
        for (const entry of group.files) {
          const idx = indexByPath.get(entry.path);
          if (idx !== undefined) {
            const asyncEntry = { reader, fileId: entry.fileId };
            prefetchGate.registerFile(idx, entry.sizeBytes, syncByFile.get(idx) ?? null, asyncEntry);
          }
        }
      }
    }
  }

  function flushAudio() {
    if (!engine || !audioPort) return;
    const pcm = engine.takeAudio();
    if (pcm && pcm.length > 0) {
      audioPort.postMessage(pcm, [pcm.buffer]);
    }
  }

  async function encodeThumbnailPng(thumbnail) {
    if (!thumbnail) return undefined;
    if (thumbnail.kind === "rgba") {
      if (
        typeof globalThis.OffscreenCanvas !== "function" ||
        typeof globalThis.ImageData !== "function" ||
        !(thumbnail.width > 0) ||
        !(thumbnail.height > 0) ||
        !(thumbnail.rgba instanceof Uint8Array) ||
        thumbnail.rgba.byteLength !== thumbnail.width * thumbnail.height * 4
      ) {
        return undefined;
      }
      try {
        const surface = new OffscreenCanvas(thumbnail.width, thumbnail.height);
        const ctx = surface.getContext("2d", { alpha: false });
        if (!ctx) return undefined;
        ctx.putImageData(
          new ImageData(new Uint8ClampedArray(thumbnail.rgba), thumbnail.width, thumbnail.height),
          0,
          0,
        );
        const png = await surface.convertToBlob({ type: "image/png" });
        return png && png.size > 0 && png.size <= MAX_SCREENSHOT_BYTES ? png : undefined;
      } catch {
        return undefined;
      }
    }
    if (!thumbnail.bytes?.byteLength || thumbnail.bytes.byteLength > MAX_SCREENSHOT_BYTES) {
      return undefined;
    }
    const source = new Blob([thumbnail.bytes], { type: thumbnail.type });
    if (thumbnail.type === "image/png") {
      return source;
    }
    if (
      typeof globalThis.createImageBitmap === "function" &&
      typeof globalThis.OffscreenCanvas === "function"
    ) {
      let bitmap;
      try {
        bitmap = await globalThis.createImageBitmap(source);
        if (bitmap.width <= 0 || bitmap.height <= 0) {
          return undefined;
        }
        const surface = new OffscreenCanvas(bitmap.width, bitmap.height);
        const ctx = surface.getContext("2d", { alpha: false });
        if (!ctx) return source;
        ctx.drawImage(bitmap, 0, 0);
        const png = await surface.convertToBlob({ type: "image/png" });
        if (png && png.size > 0 && png.size <= MAX_SCREENSHOT_BYTES) {
          return png;
        }
        return undefined;
      } catch {
        return undefined;
      } finally {
        bitmap?.close();
      }
    }
    return source;
  }

  function consumeFullResSaveCapture() {
    if (!pendingFullResCapture || !engine || !store) return;
    pendingFullResCapture = false;
    try {
      const raw = engine.takeSaveCapture();
      if (!raw || raw.byteLength <= 8) return;
      const view = new DataView(raw.buffer, raw.byteOffset, raw.byteLength);
      const width = view.getUint32(0, true);
      const height = view.getUint32(4, true);
      const rgba = raw.subarray(8);
      if (width > 0 && height > 0 && rgba.byteLength === width * height * 4) {
        store.attachSlotCapture({ width, height, rgba });
      }
    } catch {
      // Fallback to embedded thumbnail or live canvas screenshot.
    }
  }

  function flushPendingScreenshots() {
    if (!pendingScreenshots.length || !canvas) return;
    const batch = pendingScreenshots.splice(0, pendingScreenshots.length);
    canvas
      .convertToBlob({ type: "image/png" })
      .then((blob) => {
        for (const id of batch) {
          post({ type: "result", id, value: blob });
        }
      })
      .catch((error) => {
        const message = formatError(error);
        for (const id of batch) {
          post({ type: "error", id, error: message });
        }
      });
  }

  function cancelScheduledTick() {
    if (tickRaf) {
      globalThis.cancelAnimationFrame(tickRaf);
      tickRaf = 0;
    }
    if (tickTimer) {
      clearTimeout(tickTimer);
      tickTimer = 0;
    }
  }

  function scheduleTick(elapsedMs = 0) {
    if (stopped || paused) return;
    cancelScheduledTick();
    if (hasWorkerRaf) {
      tickRaf = globalThis.requestAnimationFrame(() => {
        tickRaf = 0;
        tick();
      });
    } else {
      const delay = Math.max(1, Math.round(FRAME_MS - elapsedMs));
      tickTimer = setTimeout(() => {
        tickTimer = 0;
        tick();
      }, delay);
    }
  }

  function formatError(error) {
    if (error instanceof Error && error.message) return error.message;
    if (error && typeof error === "object" && typeof error.message === "string" && error.message) {
      return error.message;
    }
    return String(error);
  }

  function fail(error) {
    if (stopped) return;
    stopped = true;
    cancelScheduledTick();
    ioGuard?.reset();
    closeSyncReaders();
    const message = formatError(error);
    while (pendingScreenshots.length) {
      const id = pendingScreenshots.shift();
      post({ type: "error", id, error: message });
    }
    post({ type: "failure", error: message });
  }

  function tick() {
    if (stopped || paused || !engine) return;
    const rawStart = performance.now();
    const now = ioGuard ? ioGuard.virtualNow() : rawStart;
    let delta;
    if (lastTickMs > 0) {
      const wallDelta = Math.max(0, Math.min(200, now - lastTickMs));
      lastTickMs = now;
      deltaAccumMs = Math.min(200, deltaAccumMs + wallDelta);
      delta = Math.min(100, Math.floor(deltaAccumMs));
      deltaAccumMs -= delta;
    } else {
      lastTickMs = now;
      deltaAccumMs = 0;
      delta = 16;
    }
    if (delta <= 0) {
      scheduleTick(0);
      return;
    }

    const frameInput = inputLatch.consumeTick();

    try {
      ioGuard?.enterStep();
      let presented = false;
      try {
        presented = engine.frame(
          delta,
          frameInput.downLo,
          frameInput.downHi,
          frameInput.pressedLo,
          frameInput.pressedHi,
          frameInput.x,
          frameInput.y,
          frameInput.pointerMoved,
          canvas.width,
          canvas.height,
        );
        consumeFullResSaveCapture();
        flushAudio();
        if (presented) {
          frames = Math.max(frames + 1, engine.presentedFrames());
          flushPendingScreenshots();
        }
      } finally {
        ioGuard?.leaveStep();
      }
      const imeActive = engine.hasFocusedTextField();
      const imeRect =
        imeActive && typeof engine.focusedTextFieldRect === "function"
          ? engine.focusedTextFieldRect()
          : null;
      const rectArr = imeRect && imeRect.length === 4 ? Array.from(imeRect) : null;
      const imeRectKey = rectArr ? rectArr.join(",") : "";
      if (imeActive !== lastImeActive || (imeActive && imeRectKey !== lastImeRectKey)) {
        lastImeActive = imeActive;
        lastImeRectKey = imeActive ? imeRectKey : "";
        post({ type: "ime", active: imeActive, rect: rectArr });
      }
      if (engine.isExiting()) {
        stopped = true;
        cancelScheduledTick();
        ioGuard?.reset();
        store.flushPendingGlobal();
        post({ type: "status", ...store.status(), frames });
        closeSyncReaders();
        post({ type: "exit" });
        return;
      }
      if (presented) {
        post({ type: "status", ...store.status(), frames });
      }
    } catch (error) {
      fail(error);
      return;
    }
    scheduleTick(performance.now() - rawStart);
  }

  function safeDiagnostics() {
    if (!engine) return null;
    try {
      return JSON.parse(engine.diagnosticSnapshot());
    } catch {
      return null;
    }
  }

  async function start(message) {
    state = new Int32Array(message.shared, 0, 4);
    data = new Uint8Array(message.shared, 16);
    ioGuard = createWorkerIoGuard(state);
    audioPort = message.audioPort || null;
    canvas = message.canvas;

    await Promise.all([
      initWasm({ module_or_path: message.wasmURL }),
      attachSyncReaders(message),
    ]);

    store = new SaveStoreBase(savePolicy, message.identity, message.restore);
    const initialSaves = [...store.files.entries()];
    const configJson = buildConfigJson(message);

    engine = await EngineClass.create(
      canvas,
      configJson,
      message.files.map((file) => [file.path, file.sizeBytes]),
      initialSaves,
      new Uint8Array(message.font),
      message.overlayFont ? new Uint8Array(message.overlayFont) : null,
      message.textHook ? new Uint8Array(message.textHook) : null,
    );

    const dims = engine.canvasSize();
    const width = dims[0] || 1280;
    const height = dims[1] || 720;
    if (canvas.width !== width || canvas.height !== height) {
      canvas.width = width;
      canvas.height = height;
    }
    post({ type: "size", width, height });

    lastTickMs = ioGuard ? ioGuard.virtualNow() : performance.now();
    deltaAccumMs = 0;
    ioGuard?.enterStep();
    let presented = false;
    try {
      presented = engine.frame(16, 0, 0, 0, 0, 0, 0, false, canvas.width, canvas.height);
      flushAudio();
      if (presented) {
        frames = Math.max(frames + 1, engine.presentedFrames());
      }
    } finally {
      ioGuard?.leaveStep();
    }
    post({
      type: "started",
      ...store.status(),
      frames,
      width,
      height,
      diagnostics: safeDiagnostics(),
    });
    scheduleTick();
  }

  globalThis.onmessage = async (event) => {
    const message = event.data;
    const isRpc = typeof message?.id === "number" && RPC_TYPES.has(message?.type);
    try {
      if (message.type === "start") {
        await start(message);
        return;
      }
      let value;
      switch (message.type) {
        case "input":
          if (!stopped && engine) {
            if (ioGuard?.isStaleEpoch(message.ioEpoch)) {
              inputLatch.applyStaleRelease(message);
            } else {
              if (message.pressedLo || message.pressedHi) hasUserInput = true;
              inputLatch.apply(message);
            }
          }
          break;
        case "commit-text":
          if (!stopped && engine && !ioGuard?.isStaleEpoch(message.ioEpoch)) {
            hasUserInput = true;
            engine.commitText(String(message.text || ""));
          }
          break;
        case "preedit-text":
          if (!stopped && engine && !ioGuard?.isStaleEpoch(message.ioEpoch)) {
            engine.preeditText(String(message.text || ""));
          }
          break;
        case "editor-key":
          if (!stopped && engine && !ioGuard?.isStaleEpoch(message.ioEpoch)) {
            hasUserInput = true;
            engine.editorKey(
              message.keyLo >>> 0,
              message.keyHi >>> 0,
              message.modsLo >>> 0,
              message.modsHi >>> 0,
            );
          }
          break;
        case "resolve-file-dialog":
          if (!stopped && engine) {
            engine.resolveFileDialog(
              message.dialogId >>> 0,
              message.path == null ? null : String(message.path),
            );
          }
          break;
        case "video-mode":
          if (!stopped && engine) {
            engine.setVideoMode(String(message.mode || "original"));
          }
          break;
        case "pause":
          paused = true;
          cancelScheduledTick();
          if (engine) engine.releaseAllInputs();
          inputLatch.reset();
          break;
        case "resume":
          if (!stopped && paused) {
            paused = false;
            lastTickMs = ioGuard ? ioGuard.virtualNow() : performance.now();
            deltaAccumMs = 0;
            scheduleTick();
          }
          break;
        case "export": {
          consumeFullResSaveCapture();
          const exported = store.export();
          let screenshot;
          if (!exported.screenshotUnchanged && exported.thumbnail) {
            screenshot = await encodeThumbnailPng(exported.thumbnail);
          }
          const { thumbnail: _thumbnail, ...rest } = exported;
          value = screenshot ? { ...rest, screenshot } : rest;
          post({ type: "status", ...store.status(), frames });
          break;
        }
        case "acknowledge":
          store.acknowledge(message.revision);
          post({ type: "status", ...store.status(), frames });
          break;
        case "screenshot":
          if (!canvas) throw new Error(`${errorPrefix}_SCREENSHOT_UNAVAILABLE`);
          if (paused) {
            value = await canvas.convertToBlob({ type: "image/png" });
          } else {
            pendingScreenshots.push(message.id);
            return;
          }
          break;
        case "diagnostics":
          value = safeDiagnostics();
          break;
        case "close":
          stopped = true;
          cancelScheduledTick();
          ioGuard?.reset();
          closeSyncReaders();
          if (engine) {
            try {
              engine.requestClose();
            } catch {}
            engine.free();
            engine = null;
          }
          break;
        default:
          break;
      }
      if (isRpc) {
        post({ type: "result", id: message.id, value });
      }
    } catch (error) {
      if (isRpc) {
        post({ type: "error", id: message.id, error: formatError(error) });
      } else {
        fail(error);
      }
    }
  };
}
