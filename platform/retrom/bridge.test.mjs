import test from "node:test";
import assert from "node:assert/strict";
import vm from "node:vm";
import {
  abi,
  applyCanvasVideoMode,
  create,
  isRuntimeMetadataPath,
  normalizeOverlayRoots,
  normalizeTextHook,
  openDirectSyncGroups,
  syncPriority,
} from "./bridge.mjs";
import { BUTTON_BITS, InputLatch, bitToPair, mapKeyCodeToBit } from "./input.mjs";
import { readDirectChunked } from "./direct-read.mjs";

test("qlie-host-v1 ABI registration and global freeze", () => {
  assert.equal(abi, "qlie-host-v1");
  assert.equal(globalThis.retromQlie.abi, "qlie-host-v1");
  assert.equal(Object.isFrozen(globalThis.retromQlie), true);
});

test("syncPriority orders packs/exes/fkey first, active overlays second, excludes UnInstallData.pack", async () => {
  const overlays = normalizeOverlayRoots([".retrom/patches/cn"]);
  assert.equal(syncPriority("GameData/data0.pack", overlays), 0);
  assert.equal(syncPriority("DLL/key.fkey", overlays), 0);
  assert.equal(syncPriority("game.exe", overlays), 0);
  assert.equal(syncPriority(".retrom/patches/cn/scenario/01.s", overlays), 1);
  assert.equal(syncPriority("startup.s", overlays), 2);
  assert.equal(syncPriority("Movie/op.ogv", overlays), 3);
  assert.equal(syncPriority("GameData/UnInstallData.pack", overlays), 5);
  assert.equal(isRuntimeMetadataPath(".retrom/metadata.json"), true);

  const opened = [];
  const files = [
    { path: ".retrom/internal.json", sizeBytes: 10 },
    { path: ".retrom/patches/cn/script.s", sizeBytes: 50 },
    { path: "GameData/data0.pack", sizeBytes: 1000 },
    { path: "GameData/UnInstallData.pack", sizeBytes: 500 },
  ];
  await openDirectSyncGroups(
    {
      syncClientURL: "https://example.test/sync.mjs",
      openSyncGroup: async (paths) => {
        opened.push(paths);
        return { files: [] };
      },
    },
    files,
    overlays,
  );
  assert.equal(opened.length, 1);
  assert.deepEqual(opened[0], [
    "GameData/data0.pack",
    ".retrom/patches/cn/script.s",
    "GameData/UnInstallData.pack",
  ]);
});

test("openDirectSyncGroups pairs openAsyncGroup while respecting the 8-channel cap and graceful fallback", async () => {
  // 1) Normal <= 4 chunks: 1:1 sync + async groups.
  const syncCalls = [];
  const asyncCalls = [];
  const smallFiles = [
    { path: "cg.npa", sizeBytes: 1000 },
    { path: "sound.npa", sizeBytes: 500 },
  ];
  const paired = await openDirectSyncGroups(
    {
      syncClientURL: "https://example.test/sync.mjs",
      openSyncGroup: async (paths) => {
        syncCalls.push(paths);
        return { files: paths.map((p) => ({ path: p })), port: { id: "sync0" } };
      },
      openAsyncGroup: async (paths) => {
        asyncCalls.push(paths);
        return { files: paths.map((p) => ({ path: p })), port: { id: "async0" } };
      },
    },
    smallFiles,
    [],
  );
  assert.equal(paired.syncGroups.length, 1);
  assert.equal(paired.asyncGroups.length, 1);
  assert.deepEqual(asyncCalls, syncCalls);

  // 2) Huge unpacked tree (> 512 files = 8 chunks): sync + async stays strictly <= 8 channels.
  const manyFiles = Array.from({ length: 900 }, (_, i) => ({
    path: `loose/file_${String(i).padStart(4, "0")}.png`,
    sizeBytes: 100,
  }));
  const bigSync = [];
  const bigAsync = [];
  const capped = await openDirectSyncGroups(
    {
      syncClientURL: "https://example.test/sync.mjs",
      openSyncGroup: async (paths) => {
        bigSync.push(paths);
        return { files: [] };
      },
      openAsyncGroup: async (paths) => {
        bigAsync.push(paths);
        return { files: [] };
      },
    },
    manyFiles,
    [],
  );
  assert.ok(capped.syncGroups.length + capped.asyncGroups.length <= 8);
  assert.ok(capped.asyncGroups.length >= 2);
  assert.equal(capped.syncGroups.length, 6);
  assert.equal(capped.asyncGroups.length, 2);

  // 3) Failing openAsyncGroup (e.g., EAGER files) falls back cleanly to sync-only.
  const fallback = await openDirectSyncGroups(
    {
      syncClientURL: "https://example.test/sync.mjs",
      openSyncGroup: async () => ({ files: [] }),
      openAsyncGroup: async () => {
        throw new Error("EAGER unsupported");
      },
    },
    smallFiles,
    [],
  );
  assert.equal(fallback.syncGroups.length, 1);
  assert.equal(fallback.asyncGroups.length, 0);
});

test("64-bit input mask preserves high bits (WHEEL_UP, WHEEL_DOWN, MOUSE_MIDDLE, F1..F12, ALT, DELETE)", () => {
  assert.deepEqual(bitToPair(BUTTON_BITS.MOUSE_LEFT), [1 << 16, 0]);
  assert.deepEqual(bitToPair(BUTTON_BITS.WHEEL_UP), [0, (1 << (47 - 32)) >>> 0]);
  assert.deepEqual(bitToPair(BUTTON_BITS.WHEEL_DOWN), [0, (1 << (48 - 32)) >>> 0]);
  assert.deepEqual(bitToPair(BUTTON_BITS.MOUSE_MIDDLE), [0, (1 << (51 - 32)) >>> 0]);
  assert.deepEqual(bitToPair(BUTTON_BITS.ALT), [0, (1 << (54 - 32)) >>> 0]);
  assert.deepEqual(bitToPair(BUTTON_BITS.DELETE), [0, (1 << (55 - 32)) >>> 0]);
  assert.equal(mapKeyCodeToBit("F12"), BUTTON_BITS.F12);
  assert.equal(mapKeyCodeToBit("Delete"), BUTTON_BITS.DELETE);
  assert.equal(mapKeyCodeToBit("AltLeft"), BUTTON_BITS.ALT);
});

test("readDirectChunked splits large reads cleanly", () => {
  const source = new Uint8Array(25);
  for (let i = 0; i < source.length; i += 1) source[i] = i + 1;
  const calls = [];
  const direct = {
    fileId: 7,
    reader: {
      readInto(fileId, offset, buf) {
        calls.push([fileId, offset, buf.length]);
        buf.set(source.subarray(offset, offset + buf.length));
        return buf.length;
      },
    },
  };
  const out = new Uint8Array(25);
  const n = readDirectChunked(direct, 0, out, 10);
  assert.equal(n, 25);
  assert.deepEqual(out, source);
  assert.deepEqual(calls, [
    [7, 0, 10],
    [7, 10, 10],
    [7, 20, 5],
  ]);
});

test("Visual Novel videoMode never sets CSS pixelated rendering", () => {
  const fakeCanvas = { style: { imageRendering: "pixelated" } };
  applyCanvasVideoMode(fakeCanvas, "original");
  assert.equal(fakeCanvas.style.imageRendering, "auto");
  applyCanvasVideoMode(fakeCanvas, "smooth");
  assert.equal(fakeCanvas.style.imageRendering, "auto");
});

test("InputLatch preserves sub-tick click press+release and click coordinates across stutter frames", () => {
  const [leftLo] = bitToPair(BUTTON_BITS.MOUSE_LEFT);
  const latch = new InputLatch();

  // Fast click + immediate cursor move away before the worker tick executes.
  latch.apply({ downLo: leftLo, downHi: 0, pressedLo: leftLo, pressedHi: 0, x: 320, y: 240, pointerMoved: false });
  latch.apply({ downLo: 0, downHi: 0, pressedLo: 0, pressedHi: 0, x: 320, y: 240, pointerMoved: false });
  latch.apply({ downLo: 0, downHi: 0, pressedLo: 0, pressedHi: 0, x: 900, y: 600, pointerMoved: true });

  // Tick 1 delivers latched down+pressed at click coordinates.
  const t1 = latch.consumeTick();
  assert.equal(t1.downLo, leftLo);
  assert.equal(t1.pressedLo, leftLo);
  assert.equal(t1.x, 320);
  assert.equal(t1.y, 240);

  // Tick 2 delivers release at click coordinates so UI sees release inside target widget.
  const t2 = latch.consumeTick();
  assert.equal(t2.downLo, 0);
  assert.equal(t2.pressedLo, 0);
  assert.equal(t2.x, 320);
  assert.equal(t2.y, 240);

  // Tick 3 resumes live cursor coordinates.
  const t3 = latch.consumeTick();
  assert.equal(t3.downLo, 0);
  assert.equal(t3.x, 900);
  assert.equal(t3.y, 600);
});

test("InputLatch keeps live coordinates during held drag and latches sub-tick key/wheel pulses", () => {
  const [leftLo] = bitToPair(BUTTON_BITS.MOUSE_LEFT);
  const [enterLo] = bitToPair(BUTTON_BITS.ENTER);
  const [, wheelHi] = bitToPair(BUTTON_BITS.WHEEL_UP);
  const latch = new InputLatch();

  // Held mouse drag: tick 1 down at start, tick 2 moves live.
  latch.apply({ downLo: leftLo, downHi: 0, pressedLo: leftLo, pressedHi: 0, x: 100, y: 50, pointerMoved: false });
  const d1 = latch.consumeTick();
  assert.equal(d1.downLo, leftLo);
  assert.equal(d1.x, 100);

  latch.apply({ downLo: leftLo, downHi: 0, pressedLo: 0, pressedHi: 0, x: 180, y: 50, pointerMoved: true });
  const d2 = latch.consumeTick();
  assert.equal(d2.downLo, leftLo);
  assert.equal(d2.pressedLo, 0);
  assert.equal(d2.x, 180);

  // Release + sub-tick Enter + wheel pulse.
  latch.apply({ downLo: 0, downHi: 0, pressedLo: 0, pressedHi: 0, x: 180, y: 50, pointerMoved: false });
  latch.apply({ downLo: enterLo, downHi: 0, pressedLo: enterLo, pressedHi: 0, x: 180, y: 50, pointerMoved: false });
  latch.apply({ downLo: 0, downHi: 0, pressedLo: 0, pressedHi: wheelHi, x: 180, y: 50, pointerMoved: false });
  const d3 = latch.consumeTick();
  assert.equal(d3.downLo, enterLo);
  assert.equal(d3.pressedLo, enterLo);
  assert.equal(d3.downHi, wheelHi);
  assert.equal(d3.pressedHi, wheelHi);

  const d4 = latch.consumeTick();
  assert.equal(d4.downLo, 0);
  assert.equal(d4.downHi, 0);
});

test("normalizeTextHook clones ArrayBuffer/ArrayBufferView including cross-realm and rejects invalid inputs", () => {
  assert.equal(normalizeTextHook(null), null);
  assert.equal(normalizeTextHook(undefined), null);

  // Subarray slice preserves exact offset/length without mutating or aliasing caller buffer.
  const backing = new Uint8Array([0, 1, 82, 84, 88, 84, 84, 72, 75, 49, 99]);
  const sub = backing.subarray(2, 10);
  const clonedSub = normalizeTextHook(sub);
  assert.ok(clonedSub instanceof ArrayBuffer);
  assert.notEqual(clonedSub, backing.buffer);
  assert.deepEqual([...new Uint8Array(clonedSub)], [...sub]);
  assert.equal(sub.byteLength, 8);

  // Raw ArrayBuffer is cloned so transfer never neuters caller storage.
  const rawBuf = new Uint8Array([82, 84, 88, 84]).buffer;
  const clonedBuf = normalizeTextHook(rawBuf);
  assert.ok(clonedBuf instanceof ArrayBuffer);
  assert.notEqual(clonedBuf, rawBuf);
  assert.deepEqual([...new Uint8Array(clonedBuf)], [82, 84, 88, 84]);
  assert.equal(rawBuf.byteLength, 4);

  // Cross-realm Uint8Array and ArrayBuffer (e.g. from iframe/vm sandbox).
  const crossView = vm.runInNewContext("new Uint8Array([82, 84, 88, 84, 84, 72, 75, 49])");
  const clonedCrossView = normalizeTextHook(crossView);
  assert.deepEqual([...new Uint8Array(clonedCrossView)], [82, 84, 88, 84, 84, 72, 75, 49]);

  const crossBuf = vm.runInNewContext("new Uint8Array([1, 2, 3, 4]).buffer");
  const clonedCrossBuf = normalizeTextHook(crossBuf);
  assert.deepEqual([...new Uint8Array(clonedCrossBuf)], [1, 2, 3, 4]);

  // Empty, oversized, and non-buffer types fail fast with QLIE_TEXT_HOOK_INVALID.
  assert.throws(() => normalizeTextHook(new Uint8Array(0)), /QLIE_TEXT_HOOK_INVALID/);
  assert.throws(() => normalizeTextHook(new ArrayBuffer(0)), /QLIE_TEXT_HOOK_INVALID/);
  assert.throws(
    () => normalizeTextHook(new Uint8Array(64 * 1024 * 1024 + 1)),
    /QLIE_TEXT_HOOK_INVALID/,
  );
  assert.throws(() => normalizeTextHook("RTXTTHK1"), /QLIE_TEXT_HOOK_INVALID/);
  assert.throws(() => normalizeTextHook({}), /QLIE_TEXT_HOOK_INVALID/);
  assert.throws(() => normalizeTextHook(42), /QLIE_TEXT_HOOK_INVALID/);
});

test("bridge create transfers cloned textHook to Worker without neutering caller Uint8Array", async () => {
  const savedIsolated = Object.getOwnPropertyDescriptor(globalThis, "crossOriginIsolated");
  const savedWorker = globalThis.Worker;
  const savedFetch = globalThis.fetch;
  const savedDocument = globalThis.document;
  const posted = [];
  class FakeWorker {
    constructor() {
      this.onmessage = null;
      this.onerror = null;
    }
    postMessage(msg, transfer) {
      posted.push({ msg, transfer });
      if (msg.type === "start") {
        queueMicrotask(() => {
          this.onmessage?.({
            data: { type: "started", frames: 1, progress: false, revision: "0", changed: false },
          });
        });
      }
    }
    terminate() {}
  }
  Object.defineProperty(globalThis, "crossOriginIsolated", { value: true, configurable: true });
  globalThis.Worker = FakeWorker;
  globalThis.fetch = async () => ({ ok: true, arrayBuffer: async () => new Uint8Array([1, 2]).buffer });
  globalThis.document = undefined;

  const fakeCanvas = {
    width: 640,
    height: 480,
    style: {},
    parentElement: null,
    ownerDocument: {
      defaultView: {
        addEventListener: () => {},
        removeEventListener: () => {},
      },
      activeElement: null,
    },
    transferControlToOffscreen: () => ({ id: "offscreen" }),
    addEventListener: () => {},
    removeEventListener: () => {},
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 640, height: 480 }),
  };

  try {
    const callerHook = new Uint8Array([82, 84, 88, 84, 84, 72, 75, 49]);
    const handle = await create({
      canvas: fakeCanvas,
      files: [{ path: "GameData/data0.pack", sizeBytes: 128 }],
      readFile: async () => new Uint8Array(0),
      workerURL: "https://example.test/qlie-worker.mjs",
      wasmURL: "https://example.test/qlie_bg.wasm",
      fontURL: "https://example.test/font.ttf",
      identity: "test-text-hook",
      textHook: callerHook,
    });
    const startPost = posted.find((entry) => entry.msg.type === "start");
    assert.ok(startPost, "expected start message");
    assert.ok(startPost.msg.textHook instanceof ArrayBuffer);
    assert.notEqual(startPost.msg.textHook, callerHook.buffer);
    assert.ok(startPost.transfer.includes(startPost.msg.textHook));
    assert.deepEqual([...new Uint8Array(startPost.msg.textHook)], [...callerHook]);
    assert.equal(callerHook.byteLength, 8, "caller buffer must not be neutered");
    await handle.close();

    await assert.rejects(
      () =>
        create({
          canvas: fakeCanvas,
          files: [],
          readFile: async () => new Uint8Array(0),
          workerURL: "https://example.test/qlie-worker.mjs",
          wasmURL: "https://example.test/qlie_bg.wasm",
          fontURL: "https://example.test/font.ttf",
          identity: "bad-text-hook",
          textHook: new Uint8Array(0),
        }),
      /QLIE_TEXT_HOOK_INVALID/,
    );
  } finally {
    if (savedIsolated) {
      Object.defineProperty(globalThis, "crossOriginIsolated", savedIsolated);
    } else {
      delete globalThis.crossOriginIsolated;
    }
    globalThis.Worker = savedWorker;
    globalThis.fetch = savedFetch;
    globalThis.document = savedDocument;
  }
});
