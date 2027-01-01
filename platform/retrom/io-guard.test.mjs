// SPDX-License-Identifier: MPL-2.0
import assert from "node:assert/strict";
import test from "node:test";
import {
  IO_BUSY_INDEX,
  IO_EPOCH_INDEX,
  STALL_EPOCH_THRESHOLD_MS,
  createInputGate,
  createWorkerIoGuard,
} from "./io-guard.mjs";
import { BUTTON_BITS, InputLatch, attachInput, bitToPair } from "./input.mjs";
import { tryReadDirectChunked } from "./direct-read.mjs";

test("createWorkerIoGuard freezes virtualNow, toggles SAB IO_BUSY, and bumps IO_EPOCH on slow stalls", () => {
  const state = new Int32Array(new SharedArrayBuffer(16));
  let now = 1000;
  const guard = createWorkerIoGuard(state, () => now);

  assert.equal(guard.virtualNow(), 1000);
  guard.enterStep();
  const value = guard.withBlockingRead(() => {
    assert.equal(Atomics.load(state, IO_BUSY_INDEX), 1);
    now += 650;
    assert.equal(guard.virtualNow(), 1000);
    return 42;
  });
  assert.equal(value, 42);
  // Stays busy until step finishes so inputs arriving before frame presentation remain isolated.
  assert.equal(Atomics.load(state, IO_BUSY_INDEX), 1);
  guard.leaveStep();
  assert.equal(Atomics.load(state, IO_BUSY_INDEX), 0);
  assert.equal(Atomics.load(state, IO_EPOCH_INDEX), 1);
  assert.equal(guard.isStaleEpoch(0), true);
  assert.equal(guard.isStaleEpoch(1), false);
  now += 16;
  assert.equal(guard.virtualNow(), 1016);
  assert.equal(guard.totalStallMs(), 650);

  // Fast read under STALL_EPOCH_THRESHOLD_MS clears IO_BUSY without bumping epoch.
  guard.enterStep();
  guard.withBlockingRead(() => {
    now += STALL_EPOCH_THRESHOLD_MS - 20;
  });
  guard.leaveStep();
  assert.equal(Atomics.load(state, IO_EPOCH_INDEX), 1);
});

test("attachInput with inputGate drops stale clicks/keys during IO_BUSY while allowing pre-stall releases", () => {
  const state = new Int32Array(new SharedArrayBuffer(16));
  const gate = createInputGate(state);
  const listeners = new Map();
  const winListeners = new Map();
  const canvas = {
    ownerDocument: null,
    parentElement: null,
    addEventListener(type, fn) { listeners.set(type, fn); },
    removeEventListener(type) { listeners.delete(type); },
    getBoundingClientRect() { return { left: 0, top: 0, width: 1280, height: 720 }; },
    setPointerCapture() {},
    hasPointerCapture() { return false; },
    releasePointerCapture() {},
    focus() {},
  };
  const win = {
    addEventListener(type, fn) { winListeners.set(type, fn); },
    removeEventListener(type) { winListeners.delete(type); },
  };
  canvas.ownerDocument = { defaultView: win, hidden: false, addEventListener() {}, removeEventListener() {} };

  const states = [];
  const handle = attachInput(canvas, {
    getLogicalSize: () => ({ width: 1280, height: 720 }),
    isDialogOpen: () => false,
    inputGate: gate,
    onState: (s) => states.push(s),
  });
  const noop = () => {};

  // Hold Control before I/O stall.
  winListeners.get("keydown")({ code: "ControlLeft", ctrlKey: true, preventDefault: noop });
  assert.equal(states.length, 1);
  const [ctrlLo] = bitToPair(BUTTON_BITS.CTRL);
  assert.equal(states[0].downLo & ctrlLo, ctrlLo);

  // Enter I/O stall.
  Atomics.store(state, IO_BUSY_INDEX, 1);
  states.length = 0;

  // Stale mouse click, wheel, pointermove, and Enter keydown must all be suppressed.
  listeners.get("pointermove")({ clientX: 100, clientY: 100, ctrlKey: true, preventDefault: noop });
  listeners.get("pointerdown")({ button: 0, clientX: 100, clientY: 100, ctrlKey: true, preventDefault: noop });
  listeners.get("pointerup")({ button: 0, clientX: 100, clientY: 100, ctrlKey: true, preventDefault: noop });
  listeners.get("wheel")({ deltaY: 120, clientX: 100, clientY: 100, ctrlKey: true, preventDefault: noop });
  winListeners.get("keydown")({ code: "Enter", ctrlKey: true, preventDefault: noop });
  winListeners.get("keydown")({ code: "Space", ctrlKey: true, preventDefault: noop });
  assert.equal(states.length, 0);

  // Release pre-stall Control during stall: allowed through so Ctrl never sticks.
  winListeners.get("keyup")({ code: "ControlLeft", ctrlKey: false, preventDefault: noop });
  assert.equal(states.length, 1);
  assert.equal(states[0].downLo, 0);
  assert.equal(states[0].pressedLo, 0);

  // Exit I/O stall; orphan keyup for Space suppressed during stall stays dropped.
  Atomics.store(state, IO_BUSY_INDEX, 0);
  states.length = 0;
  winListeners.get("keyup")({ code: "Space", ctrlKey: false, preventDefault: noop });
  assert.equal(states.length, 0);

  // Fresh click works cleanly after stall.
  listeners.get("pointerdown")({ button: 0, clientX: 300, clientY: 200, ctrlKey: false, preventDefault: noop });
  listeners.get("pointerup")({ button: 0, clientX: 300, clientY: 200, ctrlKey: false, preventDefault: noop });
  assert.equal(states.length, 2);
  const [leftLo] = bitToPair(BUTTON_BITS.MOUSE_LEFT);
  assert.equal(states[0].pressedLo & leftLo, leftLo);
  assert.equal(states[1].downLo & leftLo, 0);

  handle.dispose();
});

test("InputLatch applyStaleRelease strips stale presses and only clears previously held bits", () => {
  const latch = new InputLatch();
  const [ctrlLo] = bitToPair(BUTTON_BITS.CTRL);
  const [enterLo] = bitToPair(BUTTON_BITS.ENTER);
  latch.apply({ downLo: ctrlLo, downHi: 0, pressedLo: ctrlLo, pressedHi: 0, x: 10, y: 10, pointerMoved: false });
  latch.consumeTick();

  // Stale message trying to press Enter while keeping Ctrl down -> Enter is dropped!
  latch.applyStaleRelease({ downLo: ctrlLo | enterLo, downHi: 0, pressedLo: enterLo, pressedHi: 0 });
  const frame1 = latch.consumeTick();
  assert.equal(frame1.pressedLo, 0);
  assert.equal(frame1.downLo, ctrlLo);

  // Stale release clearing Ctrl -> Ctrl is released cleanly!
  latch.applyStaleRelease({ downLo: 0, downHi: 0, pressedLo: 0, pressedHi: 0 });
  const frame2 = latch.consumeTick();
  assert.equal(frame2.pressedLo, 0);
  assert.equal(frame2.downLo, 0);
});

test("tryReadDirectChunked returns fast L1 cache hit or null on miss", () => {
  const direct = {
    fileId: 3,
    reader: {
      tryReadInto(_id, offset, buf) {
        if (offset > 0) return -1;
        buf.fill(7);
        return buf.length;
      },
    },
  };
  const hit = new Uint8Array(8);
  assert.equal(tryReadDirectChunked(direct, 0, hit, 16), 8);
  assert.deepEqual([...hit], [7, 7, 7, 7, 7, 7, 7, 7]);
  assert.equal(tryReadDirectChunked(direct, 4, new Uint8Array(8), 16), null);
});
