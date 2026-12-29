import test from "node:test";
import assert from "node:assert/strict";
import {
  abi,
  applyCanvasVideoMode,
  isRuntimeMetadataPath,
  normalizeOverlayRoots,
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
