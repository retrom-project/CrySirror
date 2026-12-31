// SPDX-License-Identifier: MPL-2.0
// Unit tests for QLIE Web IME input routing, composition guards, editor keys,
// dialog keys (Enter/Escape/Tab), and focus retention against canvas clicks.

import assert from "node:assert/strict";
import test from "node:test";
import { BUTTON_BITS, attachInput, bitToPair } from "./input.mjs";

function createFakeDom() {
  const docListeners = new Map();
  const doc = {
    activeElement: null,
    defaultView: null,
    hidden: false,
    createElement(tag) {
      return makeElement(tag, doc);
    },
    addEventListener(type, fn) {
      if (!docListeners.has(type)) docListeners.set(type, new Set());
      docListeners.get(type).add(fn);
    },
    removeEventListener(type, fn) {
      docListeners.get(type)?.delete(fn);
    },
    dispatch(type, event = {}) {
      for (const fn of [...(docListeners.get(type) ?? [])]) {
        fn({ type, target: doc, ...event });
      }
    },
  };

  function makeElement(tag, ownerDocument) {
    const listeners = new Map();
    const el = {
      tagName: tag.toUpperCase(),
      ownerDocument,
      parentElement: null,
      children: [],
      style: {},
      attributes: new Map(),
      value: "",
      tabIndex: 0,
      offsetLeft: 0,
      offsetTop: 0,
      clientWidth: 640,
      clientHeight: 360,
      focusCalls: 0,
      blurCalls: 0,
      setAttribute(k, v) {
        this.attributes.set(k, v);
      },
      appendChild(child) {
        child.parentElement = this;
        this.children.push(child);
        return child;
      },
      remove() {
        if (this.parentElement) {
          this.parentElement.children = this.parentElement.children.filter((c) => c !== this);
          this.parentElement = null;
        }
      },
      addEventListener(type, fn) {
        if (!listeners.has(type)) listeners.set(type, new Set());
        listeners.get(type).add(fn);
      },
      removeEventListener(type, fn) {
        listeners.get(type)?.delete(fn);
      },
      dispatch(type, event = {}) {
        const evt = {
          type,
          target: this,
          defaultPrevented: false,
          preventDefault() {
            this.defaultPrevented = true;
          },
          ...event,
        };
        for (const fn of [...(listeners.get(type) ?? [])]) {
          fn(evt);
        }
        return evt;
      },
      focus() {
        this.focusCalls += 1;
        if (ownerDocument.activeElement !== this) {
          ownerDocument.activeElement = this;
          this.dispatch("focus");
        }
      },
      blur() {
        this.blurCalls += 1;
        if (ownerDocument.activeElement === this) {
          ownerDocument.activeElement = null;
          this.dispatch("blur");
        }
      },
      getBoundingClientRect() {
        return { left: 100, top: 50, width: 640, height: 360 };
      },
      setPointerCapture() {},
      hasPointerCapture() {
        return false;
      },
      releasePointerCapture() {},
    };
    return el;
  }

  const win = makeElement("window", doc);
  doc.defaultView = win;
  const host = makeElement("div", doc);
  host.getBoundingClientRect = () => ({ left: 100, top: 50, width: 640, height: 360 });
  const canvas = makeElement("canvas", doc);
  host.appendChild(canvas);
  return { doc, win, host, canvas };
}

test("attachInput routes ASCII/CJK IME commits, editor keys, and Enter/Escape/Tab cleanly", () => {
  const { doc, win, host, canvas } = createFakeDom();
  const states = [];
  const commits = [];
  const preedits = [];
  const editorKeys = [];

  const handle = attachInput(canvas, {
    getLogicalSize: () => ({ width: 1280, height: 720 }),
    isDialogOpen: () => false,
    onState: (s) => states.push(s),
    onTextCommit: (t) => commits.push(t),
    onTextPreedit: (t) => preedits.push(t),
    onEditorKey: (klo, khi, mlo, mhi) => editorKeys.push([klo, khi, mlo, mhi]),
  });

  const imeInput = host.children.find((el) => el.tagName === "INPUT");
  assert.ok(imeInput, "expected hidden IME input mounted under canvas.parentElement");

  // Activate IME with a canvas-space rect [340, 350, 600, 44] on 1280x720 scaled to 640x360.
  handle.setImeActive(true, [340, 350, 600, 44]);
  assert.equal(doc.activeElement, imeInput);
  assert.equal(imeInput.style.left, "170px");
  assert.equal(imeInput.style.top, "175px");
  assert.equal(imeInput.style.width, "300px");
  assert.equal(imeInput.style.height, "22px");

  // 1. Printable key ('KeyH') & Ctrl+V must NOT preventDefault and must NOT send button bitmasks.
  const hEvt = win.dispatch("keydown", { target: imeInput, code: "KeyH" });
  assert.equal(hEvt.defaultPrevented, false);
  const pasteEvt = win.dispatch("keydown", { target: imeInput, code: "KeyV", ctrlKey: true });
  assert.equal(pasteEvt.defaultPrevented, false);
  assert.equal(states.length, 0);
  assert.equal(editorKeys.length, 0);

  // Native input insertion commits ASCII text and clears imeInput.value.
  imeInput.value = "Hello";
  imeInput.dispatch("input");
  assert.deepEqual(commits, ["Hello"]);
  assert.equal(imeInput.value, "");

  // 2. Backspace / Delete / Arrows / Home / End / Ctrl+A go exclusively to onEditorKey with preventDefault.
  for (const [code, mods, expectedBit] of [
    ["Backspace", {}, BUTTON_BITS.BACKSPACE],
    ["Delete", {}, BUTTON_BITS.DELETE],
    ["ArrowLeft", {}, BUTTON_BITS.LEFT],
    ["ArrowRight", {}, BUTTON_BITS.RIGHT],
    ["ArrowUp", {}, BUTTON_BITS.UP],
    ["ArrowDown", {}, BUTTON_BITS.DOWN],
    ["Home", {}, BUTTON_BITS.HOME],
    ["End", {}, BUTTON_BITS.END],
    ["KeyA", { ctrlKey: true }, BUTTON_BITS.KEY_A],
    ["KeyA", { metaKey: true }, BUTTON_BITS.KEY_A],
  ]) {
    const beforeLen = editorKeys.length;
    const evt = win.dispatch("keydown", { target: imeInput, code, ...mods });
    assert.equal(evt.defaultPrevented, true, `${code} must call preventDefault`);
    assert.equal(editorKeys.length, beforeLen + 1, `${code} must invoke onEditorKey`);
    const [klo, khi] = bitToPair(expectedBit);
    assert.equal(editorKeys.at(-1)[0], klo);
    assert.equal(editorKeys.at(-1)[1], khi);
  }
  assert.equal(states.length, 0, "editor keys must not leak into InputFrame button states");

  // 3. CJK IME composition guards Enter/Backspace (composing, isComposing, keyCode 229).
  imeInput.dispatch("compositionstart");
  imeInput.dispatch("compositionupdate", { data: "ceshi" });
  assert.deepEqual(preedits, ["ceshi"]);
  const compEnter = win.dispatch("keydown", { target: imeInput, code: "Enter", isComposing: true });
  assert.equal(compEnter.defaultPrevented, false);
  const comp229 = win.dispatch("keydown", { target: imeInput, code: "Backspace", keyCode: 229 });
  assert.equal(comp229.defaultPrevented, false);
  assert.equal(states.length, 0);
  // Intermediate `input` during composition must not double-commit.
  imeInput.value = "ceshi";
  imeInput.dispatch("input");
  assert.deepEqual(commits, ["Hello"]);
  // Composition end commits CJK text and clears preedit + value.
  imeInput.value = "测试";
  imeInput.dispatch("compositionend", { data: "测试" });
  assert.deepEqual(preedits, ["ceshi", ""]);
  assert.deepEqual(commits, ["Hello", "测试"]);
  assert.equal(imeInput.value, "");
  // Trailing `input` event after compositionend sees empty value and does not double-commit.
  imeInput.dispatch("input");
  assert.deepEqual(commits, ["Hello", "测试"]);

  // 4. Enter / Escape / Tab route through InputFrame (`onState` setBitDown) with preventDefault, NOT onEditorKey.
  const editorCountBefore = editorKeys.length;
  for (const [code, expectedBit] of [
    ["Enter", BUTTON_BITS.ENTER],
    ["Escape", BUTTON_BITS.ESCAPE],
    ["Tab", BUTTON_BITS.TAB],
  ]) {
    const [lo, hi] = bitToPair(expectedBit);
    const evt = win.dispatch("keydown", { target: imeInput, code });
    assert.equal(evt.defaultPrevented, true, `${code} must call preventDefault`);
    assert.equal(states.at(-1).pressedLo, lo);
    assert.equal(states.at(-1).pressedHi, hi);
    assert.equal(states.at(-1).downLo, lo);
    assert.equal(states.at(-1).downHi, hi);
    win.dispatch("keyup", { target: imeInput, code });
    assert.equal(states.at(-1).downLo, 0);
    assert.equal(states.at(-1).downHi, 0);
  }
  assert.equal(editorKeys.length, editorCountBefore);

  // 5. Focus retention: canvas.focus() and canvas pointerdown keep focus on imeInput while imeActive.
  canvas.focus();
  assert.equal(doc.activeElement, imeInput, "canvas focus must redirect to imeInput while imeActive");
  doc.activeElement = canvas;
  canvas.dispatch("pointerdown", { button: 0, clientX: 250, clientY: 180, pointerId: 1 });
  assert.equal(doc.activeElement, imeInput, "pointerdown must restore focus to imeInput while imeActive");
  // Pointerdown still emits MOUSE_LEFT so clicking inside the field or OK button works.
  assert.equal(states.at(-1).pressedLo, bitToPair(BUTTON_BITS.MOUSE_LEFT)[0]);

  // 6. Deactivating IME blurs imeInput, clears it, and returns focus to canvas.
  handle.setImeActive(false);
  assert.equal(doc.activeElement, canvas);
  assert.equal(imeInput.style.width, "1px");

  handle.dispose();
  assert.equal(host.children.includes(imeInput), false);
});

test("attachInput prevents sticky CTRL/SHIFT/ALT across IME composition, missed keyup, and visibilitychange", () => {
  const { doc, win, canvas } = createFakeDom();
  const states = [];
  const handle = attachInput(canvas, {
    getLogicalSize: () => ({ width: 1280, height: 720 }),
    isDialogOpen: () => false,
    onState: (s) => states.push(s),
  });

  const [ctrlLo] = bitToPair(BUTTON_BITS.CTRL);
  const [shiftLo] = bitToPair(BUTTON_BITS.SHIFT);
  const [, altHi] = bitToPair(BUTTON_BITS.ALT);

  // 1. Control keyup must never be dropped even if CJK IME flags isComposing / keyCode 229.
  win.dispatch("keydown", { code: "ControlLeft", ctrlKey: true });
  assert.equal(states.at(-1).downLo & ctrlLo, ctrlLo);
  win.dispatch("keyup", { code: "ControlLeft", ctrlKey: false, isComposing: true, keyCode: 229 });
  assert.equal(states.at(-1).downLo & ctrlLo, 0, "CTRL keyup must clear during IME composition");

  // 2. Missed keyup (e.g. OS shortcut or browser focus quirk) is reconciled immediately on pointermove.
  win.dispatch("keydown", { code: "ControlRight", ctrlKey: true });
  win.dispatch("keydown", { code: "ShiftLeft", ctrlKey: true, shiftKey: true });
  win.dispatch("keydown", { code: "AltLeft", ctrlKey: true, shiftKey: true, altKey: true });
  assert.equal(states.at(-1).downLo & (ctrlLo | shiftLo), ctrlLo | shiftLo);
  assert.equal(states.at(-1).downHi & altHi, altHi);
  canvas.dispatch("pointermove", { clientX: 200, clientY: 150, ctrlKey: false, shiftKey: false, altKey: false });
  assert.equal(states.at(-1).downLo, 0, "pointermove ctrlKey/shiftKey=false must clear stale bits");
  assert.equal(states.at(-1).downHi, 0, "pointermove altKey=false must clear stale ALT bit");

  // 3. Stale CTRL is also reconciled on pointerdown and cleared when document becomes hidden.
  win.dispatch("keydown", { code: "ControlLeft", ctrlKey: true });
  assert.equal(states.at(-1).downLo & ctrlLo, ctrlLo);
  canvas.dispatch("pointerdown", { button: 0, clientX: 220, clientY: 160, pointerId: 1, ctrlKey: false });
  assert.equal(states.at(-1).downLo & ctrlLo, 0, "pointerdown ctrlKey=false must clear stale CTRL");
  assert.equal(states.at(-1).downLo & bitToPair(BUTTON_BITS.MOUSE_LEFT)[0], bitToPair(BUTTON_BITS.MOUSE_LEFT)[0]);
  canvas.dispatch("pointerup", { button: 0, clientX: 220, clientY: 160, pointerId: 1, ctrlKey: false });

  win.dispatch("keydown", { code: "ControlLeft", ctrlKey: true });
  assert.equal(states.at(-1).downLo & ctrlLo, ctrlLo);
  doc.hidden = true;
  doc.dispatch("visibilitychange");
  assert.equal(states.at(-1).downLo, 0, "visibilitychange(hidden) must release held keys");

  handle.dispose();
});

test("attachInput coalesces pointermove bursts per rAF, deduplicates coords, and flushes synchronously on click", () => {
  const { win, canvas } = createFakeDom();
  const rafQueue = new Map();
  let nextRafId = 1;
  let rectCalls = 0;
  canvas.getBoundingClientRect = () => {
    rectCalls += 1;
    return { left: 100, top: 50, width: 640, height: 360 };
  };
  win.requestAnimationFrame = (cb) => {
    const id = nextRafId++;
    rafQueue.set(id, cb);
    return id;
  };
  win.cancelAnimationFrame = (id) => {
    rafQueue.delete(id);
  };
  const flushRaf = () => {
    const entries = [...rafQueue.entries()];
    rafQueue.clear();
    for (const [, cb] of entries) cb();
  };

  const states = [];
  const handle = attachInput(canvas, {
    getLogicalSize: () => ({ width: 1280, height: 720 }),
    isDialogOpen: () => false,
    onState: (s) => states.push(s),
  });

  // 10 high-frequency pointermove events in one frame -> 1 rAF, 1 getBoundingClientRect, 1 onState.
  for (let i = 1; i <= 10; i++) {
    canvas.dispatch("pointermove", { clientX: 100 + i * 10, clientY: 50 + i * 5 });
  }
  assert.equal(states.length, 0, "moves must wait for rAF flush");
  assert.equal(rectCalls, 0, "layout query must be deferred until rAF flush");
  assert.equal(rafQueue.size, 1, "only one rAF callback should be scheduled");
  flushRaf();
  assert.equal(states.length, 1);
  assert.equal(rectCalls, 1);
  assert.equal(states[0].x, 200);
  assert.equal(states[0].y, 100);
  assert.equal(states[0].pointerMoved, true);

  // Duplicate logical coordinates must not emit redundant state messages.
  canvas.dispatch("pointermove", { clientX: 200, clientY: 100 });
  flushRaf();
  assert.equal(states.length, 1, "identical logical (x, y) must be deduplicated");

  // Pending move followed immediately by pointerdown cancels rAF and delivers fresh click coords + pointerMoved.
  canvas.dispatch("pointermove", { clientX: 300, clientY: 150 });
  assert.equal(rafQueue.size, 1);
  canvas.dispatch("pointerdown", { button: 0, clientX: 320, clientY: 160, pointerId: 1 });
  assert.equal(rafQueue.size, 0, "pointerdown must cancel pending move rAF");
  assert.equal(states.length, 2);
  assert.equal(states[1].x, 440);
  assert.equal(states[1].y, 220);
  assert.equal(states[1].pointerMoved, true);
  assert.equal(states[1].pressedLo, bitToPair(BUTTON_BITS.MOUSE_LEFT)[0]);

  // Dispose cancels any pending rAF so no callback fires after teardown.
  canvas.dispatch("pointermove", { clientX: 350, clientY: 180 });
  assert.equal(rafQueue.size, 1);
  handle.dispose();
  assert.equal(rafQueue.size, 0);
});
