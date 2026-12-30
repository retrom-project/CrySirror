// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE host bridge (`qlie-host-v1`).
// Registers `window.retromQlie = Object.freeze({ abi: "qlie-host-v1", create })`.

import { openAudio } from "./audio.mjs";
import { createDialogHost } from "./dialogs.mjs";
import { attachInput } from "./input.mjs";

export const abi = "qlie-host-v1";

const SYNC_GROUP_MAX_FILES = 128;
const SYNC_MAX_GROUPS = 8;
const FONT_CHUNK_BYTES = 1024 * 1024;
const MAX_TEXT_HOOK_BYTES = 64 * 1024 * 1024;

export function normalizeTextHook(raw) {
  if (raw == null) return null;
  if (
    raw instanceof ArrayBuffer ||
    Object.prototype.toString.call(raw) === "[object ArrayBuffer]"
  ) {
    if (raw.byteLength === 0 || raw.byteLength > MAX_TEXT_HOOK_BYTES) {
      throw new Error(
        `QLIE_TEXT_HOOK_INVALID: RTXTTHK1 payload size ${raw.byteLength} is out of bounds`,
      );
    }
    return new Uint8Array(raw).slice().buffer;
  }
  if (ArrayBuffer.isView(raw)) {
    if (raw.byteLength === 0 || raw.byteLength > MAX_TEXT_HOOK_BYTES) {
      throw new Error(
        `QLIE_TEXT_HOOK_INVALID: RTXTTHK1 payload size ${raw.byteLength} is out of bounds`,
      );
    }
    return new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength).slice().buffer;
  }
  throw new Error("QLIE_TEXT_HOOK_INVALID: textHook must be an ArrayBuffer or ArrayBufferView");
}

function normalizeSafeRelativePath(value, code) {
  if (typeof value !== "string") throw new Error(code);
  const normalized = value.trim().replaceAll("\\", "/");
  if (
    !normalized ||
    normalized.startsWith("/") ||
    normalized.endsWith("/") ||
    normalized.includes("\0") ||
    normalized.includes(":")
  ) {
    throw new Error(code);
  }
  for (const part of normalized.split("/")) {
    if (!part || part === "." || part === "..") throw new Error(code);
  }
  return normalized;
}

export function isRuntimeMetadataPath(path) {
  return path
    .replaceAll("\\", "/")
    .split("/")
    .some((part) => part.toLowerCase() === ".retrom");
}

export function normalizeOverlayRoots(rawRoots) {
  if (rawRoots == null) return [];
  if (!Array.isArray(rawRoots)) throw new Error("QLIE_OVERLAY_ROOT_INVALID");
  return rawRoots.map((root) => normalizeSafeRelativePath(root, "QLIE_OVERLAY_ROOT_INVALID"));
}

export function isUnderAnyOverlayRoot(path, overlayRoots) {
  if (!overlayRoots.length) return false;
  const normalized = path.replaceAll("\\", "/").toLowerCase();
  return overlayRoots.some((root) => normalized.startsWith(`${root.toLowerCase()}/`));
}

function isToolExe(baseName) {
  return [
    "support",
    "setup",
    "config",
    "uninst",
    "launcher",
    "update",
    "crash",
    "エンジン設定",
  ].some((token) => baseName.includes(token));
}

export function syncPriority(path, overlayRoots = []) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  const base = lower.slice(lower.lastIndexOf("/") + 1);
  if (base === "uninstalldata.pack") return 5;
  if (base.endsWith(".pack") || base.endsWith(".evb") || base.endsWith(".fkey")) return 0;
  if (base.endsWith(".exe") && !isToolExe(base)) return 0;
  if (isUnderAnyOverlayRoot(lower, overlayRoots)) return 1;
  if (
    base.endsWith(".s") ||
    base.endsWith(".txt") ||
    base.endsWith(".dat") ||
    base.endsWith(".json")
  ) {
    return 2;
  }
  if (
    base.endsWith(".ogv") ||
    base.endsWith(".m") ||
    base.endsWith(".ogg") ||
    base.endsWith(".wav") ||
    base.endsWith(".png") ||
    base.endsWith(".bmp") ||
    base.endsWith(".jpg") ||
    base.endsWith(".jpeg") ||
    base.endsWith(".ttf") ||
    base.endsWith(".otf") ||
    base.endsWith(".ttc")
  ) {
    return 3;
  }
  return 4;
}

export async function openDirectSyncGroups(options, files, overlayRoots) {
  if (
    !options.syncClientURL ||
    typeof options.openSyncGroup !== "function" ||
    !Array.isArray(files) ||
    !files.length
  ) {
    return { syncClientURL: undefined, syncGroups: [] };
  }
  const seen = new Set();
  const candidates = files
    .filter((file) => {
      if (!file || !(file.sizeBytes > 0) || seen.has(file.path)) return false;
      if (isRuntimeMetadataPath(file.path) && !isUnderAnyOverlayRoot(file.path, overlayRoots)) {
        return false;
      }
      seen.add(file.path);
      return true;
    })
    .sort((a, b) => {
      const pa = syncPriority(a.path, overlayRoots);
      const pb = syncPriority(b.path, overlayRoots);
      if (pa !== pb) return pa - pb;
      return (b.sizeBytes || 0) - (a.sizeBytes || 0);
    });
  const syncGroups = [];
  let syncClientURL = options.syncClientURL;
  for (
    let offset = 0;
    offset < candidates.length && syncGroups.length < SYNC_MAX_GROUPS;
    offset += SYNC_GROUP_MAX_FILES
  ) {
    const chunk = candidates.slice(offset, offset + SYNC_GROUP_MAX_FILES).map((file) => file.path);
    const group = await options.openSyncGroup(chunk);
    if (group?.syncClientURL) syncClientURL = group.syncClientURL;
    syncGroups.push(group);
  }
  return { syncClientURL, syncGroups };
}

async function readExactFileBytes(file, readFile, readFailedCode) {
  const out = new Uint8Array(file.sizeBytes);
  for (let offset = 0; offset < file.sizeBytes; ) {
    const length = Math.min(FONT_CHUNK_BYTES, file.sizeBytes - offset);
    const chunk = await readFile(file.path, offset, length);
    if (!chunk || chunk.length !== length) throw new Error(readFailedCode);
    out.set(chunk, offset);
    offset += length;
  }
  return out.buffer;
}

async function readOverlayFont(files, readFile, overlayFontPath) {
  if (overlayFontPath == null || overlayFontPath === "") return null;
  const normalized = normalizeSafeRelativePath(overlayFontPath, "QLIE_OVERLAY_FONT_INVALID");
  const lower = normalized.toLowerCase();
  const file = files.find(
    (entry) => entry && entry.path.replaceAll("\\", "/").toLowerCase() === lower,
  );
  if (!file || !(file.sizeBytes > 0)) throw new Error("QLIE_OVERLAY_FONT_NOT_FOUND");
  return readExactFileBytes(file, readFile, "QLIE_OVERLAY_FONT_READ_FAILED");
}

export function applyCanvasVideoMode(canvas, _mode) {
  if (!canvas?.style) return;
  // Visual novels never use CSS `pixelated` scaling (`original` and `smooth` both use `auto`).
  canvas.style.imageRendering = "auto";
}

export async function create(options) {
  const { canvas, files, readFile, onFailure, onExit, onSize } = options;
  if (!globalThis.crossOriginIsolated || typeof SharedArrayBuffer !== "function") {
    throw new Error("QLIE_ISOLATION_REQUIRED");
  }
  const overlayRoots = normalizeOverlayRoots(options.overlayRoots);
  const textHook = normalizeTextHook(options.textHook);
  const shared = new SharedArrayBuffer(16 + 1024 * 1024);
  const state = new Int32Array(shared, 0, 4);
  const data = new Uint8Array(shared, 16);

  let worker;
  let audio;
  let inputHandle;
  let dialogHost;
  let stopped = false;
  let nextId = 0;
  let frames = 0;
  let closing;
  let lastDiagnostics = null;
  let status = { progress: false, revision: "0", changed: false };
  let size = { width: canvas.width || 1280, height: canvas.height || 720 };
  let videoMode = options.videoMode === "smooth" ? "smooth" : "original";
  let untransferredPorts = [];
  const pending = new Map();

  const command = (type, values = {}) =>
    new Promise((resolve, reject) => {
      if (stopped) {
        reject(new Error("QLIE_STOPPED"));
        return;
      }
      const id = ++nextId;
      pending.set(id, { resolve, reject });
      worker.postMessage({ type, id, ...values });
    });

  const notify = (type, values = {}) => {
    if (!stopped && worker) {
      worker.postMessage({ type, ...values });
    }
  };

  const close = () =>
    (closing ??= (async () => {
      stopped = true;
      inputHandle?.dispose();
      dialogHost?.dispose();
      for (const port of untransferredPorts) {
        try {
          port.close();
        } catch {}
      }
      untransferredPorts = [];
      Atomics.store(state, 0, -2);
      Atomics.notify(state, 0);
      try {
        worker?.postMessage({ type: "close" });
      } catch {}
      worker?.terminate();
      for (const { reject } of pending.values()) reject(new Error("QLIE_STOPPED"));
      pending.clear();
      await audio?.close();
    })());

  const failure = (error) => {
    if (!stopped) {
      onFailure?.(error);
      void close().catch(() => {});
    }
  };

  try {
    applyCanvasVideoMode(canvas, videoMode);
    worker = new Worker(options.workerURL, { type: "module", name: "Retrom QLIE" });
    worker.onerror = (event) => failure(new Error(event.message || "QLIE_WORKER_ERROR"));

    dialogHost = createDialogHost(canvas, (dialogId, path) => {
      notify("resolve-file-dialog", { dialogId, path });
    });

    const ready = new Promise((resolve, reject) => {
      pending.set(0, { resolve, reject });
      worker.onmessage = async (event) => {
        const message = event.data;
        if (stopped) return;
        if (message.type === "size") {
          size = { width: message.width, height: message.height };
          canvas.style.aspectRatio = `${message.width} / ${message.height}`;
          onSize?.(message.width, message.height);
        } else if (message.type === "read") {
          try {
            const file = files[message.file];
            if (
              !file ||
              !Number.isSafeInteger(message.offset) ||
              message.offset < 0 ||
              !Number.isSafeInteger(message.length) ||
              message.length < 1 ||
              message.length > data.length ||
              message.offset + message.length > file.sizeBytes
            ) {
              throw new Error("QLIE_READ_INVALID");
            }
            const bytes = await readFile(file.path, message.offset, message.length);
            if (stopped || Atomics.load(state, 0) !== 1) return;
            if (bytes.length !== message.length) throw new Error("QLIE_READ_LENGTH_MISMATCH");
            data.set(bytes);
            Atomics.store(state, 1, bytes.length);
            Atomics.store(state, 0, 2);
            Atomics.notify(state, 0);
          } catch (error) {
            Atomics.store(state, 0, -1);
            Atomics.notify(state, 0);
            failure(error);
          }
        } else if (message.type === "ime") {
          inputHandle?.setImeActive(Boolean(message.active), message.rect ?? null);
        } else if (message.type === "file-dialog") {
          inputHandle?.setImeActive(false);
          dialogHost.open(message.id, message.request, message.saveFiles);
        } else if (message.type === "started" || message.type === "status") {
          frames = message.frames ?? frames;
          status = {
            progress: Boolean(message.progress),
            revision: String(message.revision ?? "0"),
            changed: Boolean(message.changed),
          };
          if (message.type === "started") {
            if (message.diagnostics) lastDiagnostics = message.diagnostics;
            const entry = pending.get(0);
            pending.delete(0);
            entry?.resolve();
          }
        } else if (message.type === "result") {
          const entry = pending.get(message.id);
          pending.delete(message.id);
          if (message.value && typeof message.value === "object" && message.value.core === "qlie") {
            lastDiagnostics = message.value;
          }
          entry?.resolve(message.value);
        } else if (message.type === "error") {
          const entry = pending.get(message.id);
          pending.delete(message.id);
          entry?.reject(new Error(message.error || "QLIE_WORKER_RPC_ERROR"));
        } else if (message.type === "exit") {
          onExit?.();
        } else if (message.type === "failure") {
          const err = new Error(message.error || "QLIE_RUNTIME_FAILED");
          if (pending.has(0)) {
            const entry = pending.get(0);
            pending.delete(0);
            entry?.reject(err);
          } else {
            failure(err);
          }
        }
      };
    });

    const [fontResponse, overlayFont, directSync, audioHandle] = await Promise.all([
      fetch(options.fontURL),
      readOverlayFont(files, readFile, options.overlayFontPath),
      openDirectSyncGroups(options, files, overlayRoots),
      options.audioWorkletURL ? openAudio(options.audioWorkletURL).catch(() => null) : null,
    ]);
    if (!fontResponse.ok) {
      throw new Error(`QLIE_FONT_FETCH_FAILED:${fontResponse.status}`);
    }
    const fontBuffer = await fontResponse.arrayBuffer();
    audio = audioHandle;

    const offscreen = canvas.transferControlToOffscreen();
    const transfer = [offscreen, fontBuffer];
    if (overlayFont) transfer.push(overlayFont);
    if (textHook) transfer.push(textHook);
    if (audio?.port) {
      transfer.push(audio.port);
      untransferredPorts.push(audio.port);
    }
    for (const group of directSync.syncGroups) {
      if (group?.port) {
        transfer.push(group.port);
        untransferredPorts.push(group.port);
      }
    }

    worker.postMessage(
      {
        type: "start",
        canvas: offscreen,
        wasmURL: options.wasmURL,
        shared,
        identity: options.identity,
        restore: options.restore ?? null,
        files: files.map((file) => ({ path: file.path, sizeBytes: file.sizeBytes })),
        syncClientURL: directSync.syncClientURL,
        syncGroups: directSync.syncGroups,
        font: fontBuffer,
        overlayFont,
        textHook,
        overlayRoots,
        textEncoding: options.textEncoding ?? "auto",
        gbkWrappers: options.gbkWrappers,
        relaxedRuby: options.relaxedRuby,
        preferWebgl2: Boolean(options.preferWebgl2),
        videoMode,
        audioPort: audio?.port ?? null,
      },
      transfer,
    );
    untransferredPorts = [];

    await ready;

    inputHandle = attachInput(canvas, {
      getLogicalSize: () => size,
      isDialogOpen: () => dialogHost.isOpen(),
      onState: (input) => notify("input", input),
      onTextCommit: (text) => notify("commit-text", { text }),
      onTextPreedit: (text) => notify("preedit-text", { text }),
      onEditorKey: (keyLo, keyHi, modsLo, modsHi) =>
        notify("editor-key", { keyLo, keyHi, modsLo, modsHi }),
      onUserGesture: () => {
        void audio?.resume();
      },
    });

    return {
      frames: () => frames,
      status: () => ({ ...status }),
      acknowledge: (revision) => {
        notify("acknowledge", { revision: String(revision) });
      },
      export: () => command("export"),
      pause: async () => {
        await command("pause");
        audio?.clear();
        await audio?.pause();
      },
      resume: async () => {
        await audio?.resume();
        await command("resume");
      },
      volume: (value) => {
        audio?.volume(value);
      },
      size: () => ({ ...size }),
      screenshot: () => command("screenshot"),
      diagnostics: () => lastDiagnostics,
      getDiagnosticSnapshot: () => lastDiagnostics,
      refreshDiagnostics: () => command("diagnostics"),
      setVideoMode: (mode) => {
        videoMode = mode === "smooth" ? "smooth" : "original";
        applyCanvasVideoMode(canvas, videoMode);
        notify("video-mode", { mode: videoMode });
      },
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}

if (typeof globalThis !== "undefined") {
  globalThis.retromQlie = Object.freeze({ abi, create });
}
