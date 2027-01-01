// SPDX-License-Identifier: MPL-2.0
// Full 64-bit input bitmask mapper + pointer + in-canvas CJK IME input for QLIE.
// Bit assignments match `crysirror_core::service::buttons` exactly (0..31 in lo, 32..63 in hi).

export const BUTTON_BITS = Object.freeze({
  ENTER: 0,
  SPACE: 1,
  LEFT: 2,
  RIGHT: 3,
  UP: 4,
  DOWN: 5,
  TAB: 6,
  KEY_W: 7,
  KEY_A: 8,
  KEY_S: 9,
  KEY_D: 10,
  SHIFT: 11,
  CTRL: 12,
  KEY_E: 13,
  KEY_Q: 14,
  KEY_F: 15,
  MOUSE_LEFT: 16,
  MOUSE_RIGHT: 17,
  KEY_R: 18,
  ESCAPE: 19,
  BACKSPACE: 20,
  HOME: 21,
  END: 22,
  PAGE_UP: 23,
  PAGE_DOWN: 24,
  KEY_0: 25,
  KEY_1: 26,
  KEY_2: 27,
  KEY_3: 28,
  KEY_4: 29,
  KEY_5: 30,
  KEY_6: 31,
  KEY_7: 32,
  KEY_8: 33,
  KEY_9: 34,
  F1: 35,
  F2: 36,
  F3: 37,
  F4: 38,
  F5: 39,
  F6: 40,
  F7: 41,
  F8: 42,
  F9: 43,
  F10: 44,
  F11: 45,
  F12: 46,
  WHEEL_UP: 47,
  WHEEL_DOWN: 48,
  KEY_C: 49,
  KEY_L: 50,
  MOUSE_MIDDLE: 51,
  KEY_Z: 52,
  INSERT: 53,
  ALT: 54,
  DELETE: 55,
  KEY_H: 56,
  KEY_I: 57,
  KEY_J: 58,
  KEY_M: 59,
  KEY_V: 60,
  KEY_T: 61,
  KEY_B: 62,
  KEY_N: 63,
});

const CODE_TO_BIT = new Map([
  ["Enter", BUTTON_BITS.ENTER],
  ["NumpadEnter", BUTTON_BITS.ENTER],
  ["Space", BUTTON_BITS.SPACE],
  ["ArrowLeft", BUTTON_BITS.LEFT],
  ["ArrowRight", BUTTON_BITS.RIGHT],
  ["ArrowUp", BUTTON_BITS.UP],
  ["ArrowDown", BUTTON_BITS.DOWN],
  ["Tab", BUTTON_BITS.TAB],
  ["KeyW", BUTTON_BITS.KEY_W],
  ["KeyA", BUTTON_BITS.KEY_A],
  ["KeyS", BUTTON_BITS.KEY_S],
  ["KeyD", BUTTON_BITS.KEY_D],
  ["ShiftLeft", BUTTON_BITS.SHIFT],
  ["ShiftRight", BUTTON_BITS.SHIFT],
  ["ControlLeft", BUTTON_BITS.CTRL],
  ["ControlRight", BUTTON_BITS.CTRL],
  ["KeyE", BUTTON_BITS.KEY_E],
  ["KeyQ", BUTTON_BITS.KEY_Q],
  ["KeyF", BUTTON_BITS.KEY_F],
  ["KeyR", BUTTON_BITS.KEY_R],
  ["Escape", BUTTON_BITS.ESCAPE],
  ["Backspace", BUTTON_BITS.BACKSPACE],
  ["Home", BUTTON_BITS.HOME],
  ["End", BUTTON_BITS.END],
  ["PageUp", BUTTON_BITS.PAGE_UP],
  ["PageDown", BUTTON_BITS.PAGE_DOWN],
  ["Digit0", BUTTON_BITS.KEY_0],
  ["Digit1", BUTTON_BITS.KEY_1],
  ["Digit2", BUTTON_BITS.KEY_2],
  ["Digit3", BUTTON_BITS.KEY_3],
  ["Digit4", BUTTON_BITS.KEY_4],
  ["Digit5", BUTTON_BITS.KEY_5],
  ["Digit6", BUTTON_BITS.KEY_6],
  ["Digit7", BUTTON_BITS.KEY_7],
  ["Digit8", BUTTON_BITS.KEY_8],
  ["Digit9", BUTTON_BITS.KEY_9],
  ["F1", BUTTON_BITS.F1],
  ["F2", BUTTON_BITS.F2],
  ["F3", BUTTON_BITS.F3],
  ["F4", BUTTON_BITS.F4],
  ["F5", BUTTON_BITS.F5],
  ["F6", BUTTON_BITS.F6],
  ["F7", BUTTON_BITS.F7],
  ["F8", BUTTON_BITS.F8],
  ["F9", BUTTON_BITS.F9],
  ["F10", BUTTON_BITS.F10],
  ["F11", BUTTON_BITS.F11],
  ["F12", BUTTON_BITS.F12],
  ["KeyC", BUTTON_BITS.KEY_C],
  ["KeyL", BUTTON_BITS.KEY_L],
  ["KeyZ", BUTTON_BITS.KEY_Z],
  ["Insert", BUTTON_BITS.INSERT],
  ["AltLeft", BUTTON_BITS.ALT],
  ["AltRight", BUTTON_BITS.ALT],
  ["Delete", BUTTON_BITS.DELETE],
  ["KeyH", BUTTON_BITS.KEY_H],
  ["KeyI", BUTTON_BITS.KEY_I],
  ["KeyJ", BUTTON_BITS.KEY_J],
  ["KeyM", BUTTON_BITS.KEY_M],
  ["KeyV", BUTTON_BITS.KEY_V],
  ["KeyT", BUTTON_BITS.KEY_T],
  ["KeyB", BUTTON_BITS.KEY_B],
  ["KeyN", BUTTON_BITS.KEY_N],
]);

export function bitToPair(bit) {
  if (bit < 32) return [(1 << bit) >>> 0, 0];
  return [0, (1 << (bit - 32)) >>> 0];
}

export function mapKeyCodeToBit(code) {
  return CODE_TO_BIT.get(code) ?? null;
}

const MOUSE_LO_MASK = ((1 << BUTTON_BITS.MOUSE_LEFT) | (1 << BUTTON_BITS.MOUSE_RIGHT)) >>> 0;
const MOUSE_HI_MASK = (1 << (BUTTON_BITS.MOUSE_MIDDLE - 32)) >>> 0;

/**
 * Worker-side input latch that prevents sub-tick press+release gestures (fast
 * clicks, rapid keypresses, or clicks arriving during stutter frames) from
 * being coalesced away before `engine.frame()` observes the down edge.
 */
export class InputLatch {
  constructor() {
    this.downLo = 0;
    this.downHi = 0;
    this.pressedLo = 0;
    this.pressedHi = 0;
    this.x = 0;
    this.y = 0;
    this.pointerMoved = false;
    this.latchedPressPos = null;
    this.pendingReleasePos = null;
  }

  apply(message) {
    const pLo = message.pressedLo >>> 0;
    const pHi = message.pressedHi >>> 0;
    const dLo = message.downLo >>> 0;
    const dHi = message.downHi >>> 0;
    const x = message.x | 0;
    const y = message.y | 0;
    const mousePressed = (pLo & MOUSE_LO_MASK) !== 0 || (pHi & MOUSE_HI_MASK) !== 0;
    if (mousePressed && this.latchedPressPos === null) {
      this.latchedPressPos = [x, y];
    }
    this.downLo = dLo;
    this.downHi = dHi;
    this.pressedLo = (this.pressedLo | pLo) >>> 0;
    this.pressedHi = (this.pressedHi | pHi) >>> 0;
    this.x = x;
    this.y = y;
    if (message.pointerMoved) this.pointerMoved = true;
  }

  consumeTick() {
    const pressedLo = this.pressedLo;
    const pressedHi = this.pressedHi;
    const pointerMoved = this.pointerMoved;
    this.pressedLo = 0;
    this.pressedHi = 0;
    this.pointerMoved = false;

    const effectiveDownLo = (this.downLo | pressedLo) >>> 0;
    const effectiveDownHi = (this.downHi | pressedHi) >>> 0;
    const releasedEarlyLo = (pressedLo & ~this.downLo) >>> 0;
    const releasedEarlyHi = (pressedHi & ~this.downHi) >>> 0;

    let x = this.x;
    let y = this.y;
    if (this.latchedPressPos !== null) {
      [x, y] = this.latchedPressPos;
      this.latchedPressPos = null;
      const mouseReleasedEarly =
        (releasedEarlyLo & MOUSE_LO_MASK) !== 0 || (releasedEarlyHi & MOUSE_HI_MASK) !== 0;
      if (mouseReleasedEarly) {
        this.pendingReleasePos = [x, y];
      }
    } else if (this.pendingReleasePos !== null) {
      [x, y] = this.pendingReleasePos;
      this.pendingReleasePos = null;
    }

    return {
      downLo: effectiveDownLo,
      downHi: effectiveDownHi,
      pressedLo,
      pressedHi,
      x,
      y,
      pointerMoved,
    };
  }

  applyStaleRelease(message) {
    const dLo = message.downLo >>> 0;
    const dHi = message.downHi >>> 0;
    this.downLo = (this.downLo & dLo) >>> 0;
    this.downHi = (this.downHi & dHi) >>> 0;
  }

  reset() {
    this.downLo = 0;
    this.downHi = 0;
    this.pressedLo = 0;
    this.pressedHi = 0;
    this.pointerMoved = false;
    this.latchedPressPos = null;
    this.pendingReleasePos = null;
  }
}

export function attachInput(canvas, { getLogicalSize, isDialogOpen, inputGate = null, onState, onTextCommit, onTextPreedit, onEditorKey, onUserGesture }) {
  const doc = canvas.ownerDocument ?? null;
  const win = doc?.defaultView ?? globalThis;
  let downLo = 0;
  let downHi = 0;
  let pointerX = 0;
  let pointerY = 0;
  let lastSentX = null;
  let lastSentY = null;
  let pendingMove = null;
  let moveRafId = null;
  let imeActive = false;
  let composing = false;

  // Hidden in-canvas IME input scoped strictly to canvas.parentElement.
  let imeInput = null;
  if (canvas.parentElement && doc) {
    imeInput = doc.createElement("input");
    imeInput.type = "text";
    imeInput.autocomplete = "off";
    imeInput.autocapitalize = "off";
    imeInput.spellcheck = false;
    imeInput.setAttribute("aria-hidden", "true");
    imeInput.tabIndex = -1;
    Object.assign(imeInput.style, {
      position: "absolute",
      left: "0",
      top: "0",
      width: "1px",
      height: "1px",
      opacity: "0",
      pointerEvents: "none",
      border: "0",
      padding: "0",
    });
    canvas.parentElement.appendChild(imeInput);
  }

  const emit = (pressedLo = 0, pressedHi = 0, pointerMoved = false) => {
    lastSentX = pointerX;
    lastSentY = pointerY;
    onState({
      downLo: downLo >>> 0,
      downHi: downHi >>> 0,
      pressedLo: pressedLo >>> 0,
      pressedHi: pressedHi >>> 0,
      x: pointerX,
      y: pointerY,
      pointerMoved,
    });
  };

  const MODIFIER_BITS = new Set([
    BUTTON_BITS.CTRL,
    BUTTON_BITS.SHIFT,
    BUTTON_BITS.ALT,
  ]);

  const isBitDown = (bit) => {
    const [lo, hi] = bitToPair(bit);
    return (downLo & lo) !== 0 || (downHi & hi) !== 0;
  };

  const clearBitIfDown = (bit) => {
    const [lo, hi] = bitToPair(bit);
    if ((downLo & lo) !== 0 || (downHi & hi) !== 0) {
      downLo = (downLo & ~lo) >>> 0;
      downHi = (downHi & ~hi) >>> 0;
      return true;
    }
    return false;
  };

  const reconcileModifiers = (event, ignoreBit = null) => {
    if (!event) return false;
    let changed = false;
    if (ignoreBit !== BUTTON_BITS.CTRL && event.ctrlKey === false) {
      if (clearBitIfDown(BUTTON_BITS.CTRL)) changed = true;
    }
    if (ignoreBit !== BUTTON_BITS.SHIFT && event.shiftKey === false) {
      if (clearBitIfDown(BUTTON_BITS.SHIFT)) changed = true;
    }
    if (ignoreBit !== BUTTON_BITS.ALT && event.altKey === false) {
      if (clearBitIfDown(BUTTON_BITS.ALT)) changed = true;
    }
    return changed;
  };

  const setBitDown = (bit, isDown, pointerMoved = false) => {
    const [lo, hi] = bitToPair(bit);
    let pressedLo = 0;
    let pressedHi = 0;
    if (isDown) {
      if ((downLo & lo) === 0 && (downHi & hi) === 0) {
        pressedLo = lo;
        pressedHi = hi;
      }
      downLo = (downLo | lo) >>> 0;
      downHi = (downHi | hi) >>> 0;
    } else {
      downLo = (downLo & ~lo) >>> 0;
      downHi = (downHi & ~hi) >>> 0;
    }
    emit(pressedLo, pressedHi, pointerMoved);
  };

  const updatePointerCoords = (clientX, clientY) => {
    const rect = canvas.getBoundingClientRect();
    const logical = getLogicalSize();
    if (rect.width > 0 && rect.height > 0) {
      const nx = (clientX - rect.left) / rect.width;
      const ny = (clientY - rect.top) / rect.height;
      pointerX = Math.max(0, Math.min(logical.width - 1, Math.round(nx * logical.width)));
      pointerY = Math.max(0, Math.min(logical.height - 1, Math.round(ny * logical.height)));
    }
  };

  const updatePointer = (event) => {
    updatePointerCoords(event.clientX, event.clientY);
  };

  const cancelPendingMove = () => {
    if (moveRafId !== null && typeof win.cancelAnimationFrame === "function") {
      win.cancelAnimationFrame(moveRafId);
    }
    moveRafId = null;
    pendingMove = null;
  };

  const flushPendingMove = () => {
    moveRafId = null;
    const move = pendingMove;
    pendingMove = null;
    if (!move || isDialogOpen?.() || (inputGate && !inputGate.allowPointerMove())) return;
    updatePointerCoords(move.clientX, move.clientY);
    if (pointerX !== lastSentX || pointerY !== lastSentY) {
      emit(0, 0, true);
    }
  };

  const onPointerMove = (event) => {
    if (isDialogOpen?.()) return;
    const modCleared = reconcileModifiers(event);
    if (inputGate && !inputGate.allowPointerMove()) {
      cancelPendingMove();
      if (modCleared) emit(0, 0, false);
      return;
    }
    if (modCleared || typeof win.requestAnimationFrame !== "function") {
      cancelPendingMove();
      updatePointer(event);
      const moved = pointerX !== lastSentX || pointerY !== lastSentY;
      if (modCleared || moved) {
        emit(0, 0, moved);
      }
      return;
    }
    pendingMove = { clientX: event.clientX, clientY: event.clientY };
    if (moveRafId === null) {
      moveRafId = win.requestAnimationFrame(flushPendingMove);
    }
  };

  const mouseBit = (button) => {
    if (button === 0) return BUTTON_BITS.MOUSE_LEFT;
    if (button === 1) return BUTTON_BITS.MOUSE_MIDDLE;
    if (button === 2) return BUTTON_BITS.MOUSE_RIGHT;
    return null;
  };

  const positionImeInput = (rect) => {
    if (!imeInput) return;
    if (
      Array.isArray(rect) &&
      rect.length === 4 &&
      rect.every((n) => typeof n === "number" && Number.isFinite(n)) &&
      rect[2] > 0 &&
      rect[3] > 0
    ) {
      const logical = getLogicalSize();
      const canvasRect = canvas.getBoundingClientRect?.();
      const parentRect = canvas.parentElement?.getBoundingClientRect?.();
      const cssW = canvasRect?.width || canvas.clientWidth || logical.width;
      const cssH = canvasRect?.height || canvas.clientHeight || logical.height;
      const originX =
        canvasRect && parentRect ? canvasRect.left - parentRect.left : canvas.offsetLeft || 0;
      const originY =
        canvasRect && parentRect ? canvasRect.top - parentRect.top : canvas.offsetTop || 0;
      const scaleX = logical.width > 0 ? cssW / logical.width : 1;
      const scaleY = logical.height > 0 ? cssH / logical.height : 1;
      imeInput.style.left = `${Math.max(0, Math.round(originX + rect[0] * scaleX))}px`;
      imeInput.style.top = `${Math.max(0, Math.round(originY + rect[1] * scaleY))}px`;
      imeInput.style.width = `${Math.max(1, Math.round(rect[2] * scaleX))}px`;
      imeInput.style.height = `${Math.max(1, Math.round(rect[3] * scaleY))}px`;
    } else {
      imeInput.style.left = "0";
      imeInput.style.top = "0";
      imeInput.style.width = "1px";
      imeInput.style.height = "1px";
    }
  };

  const ensureImeFocus = () => {
    if (
      imeActive &&
      !isDialogOpen?.() &&
      imeInput &&
      doc?.activeElement !== imeInput
    ) {
      imeInput.focus({ preventScroll: true });
    }
  };

  const onCanvasFocus = () => {
    ensureImeFocus();
  };

  const onPointerDown = (event) => {
    if (isDialogOpen?.()) return;
    onUserGesture?.();
    const hadPendingMove = pendingMove !== null;
    cancelPendingMove();
    const modCleared = reconcileModifiers(event);
    const bit = mouseBit(event.button);
    if (bit !== null) {
      event.preventDefault();
      if (inputGate && !inputGate.allowBitDown(bit, isBitDown(bit))) {
        if (modCleared) emit(0, 0, false);
        return;
      }
      updatePointer(event);
      const moved = hadPendingMove && (pointerX !== lastSentX || pointerY !== lastSentY);
      try {
        canvas.setPointerCapture?.(event.pointerId);
      } catch {}
      setBitDown(bit, true, moved);
    } else {
      if (inputGate && !inputGate.allowPointerMove()) {
        if (modCleared) emit(0, 0, false);
        return;
      }
      updatePointer(event);
      const moved = hadPendingMove && (pointerX !== lastSentX || pointerY !== lastSentY);
      if (modCleared || moved) {
        emit(0, 0, moved);
      }
    }
    ensureImeFocus();
  };

  const onPointerUp = (event) => {
    const hadPendingMove = pendingMove !== null;
    cancelPendingMove();
    const modCleared = reconcileModifiers(event);
    const bit = mouseBit(event.button);
    if (bit !== null) {
      try {
        if (canvas.hasPointerCapture?.(event.pointerId)) {
          canvas.releasePointerCapture(event.pointerId);
        }
      } catch {}
      const wasDown = isBitDown(bit);
      if (inputGate && !inputGate.allowBitUp(bit, wasDown)) {
        if (modCleared) emit(0, 0, false);
        return;
      }
      const busy = Boolean(inputGate?.isBusy());
      if (!busy) updatePointer(event);
      const moved = !busy && hadPendingMove && (pointerX !== lastSentX || pointerY !== lastSentY);
      setBitDown(bit, false, moved);
    } else if (modCleared) {
      emit(0, 0, false);
    }
  };

  const onWheel = (event) => {
    if (isDialogOpen?.()) return;
    if (!Number.isFinite(event.deltaY) || event.deltaY === 0) return;
    event.preventDefault();
    onUserGesture?.();
    const hadPendingMove = pendingMove !== null;
    cancelPendingMove();
    const modCleared = reconcileModifiers(event);
    if (inputGate && !inputGate.allowWheel()) {
      if (modCleared) emit(0, 0, false);
      return;
    }
    updatePointer(event);
    const moved = hadPendingMove && (pointerX !== lastSentX || pointerY !== lastSentY);
    const bit = event.deltaY < 0 ? BUTTON_BITS.WHEEL_UP : BUTTON_BITS.WHEEL_DOWN;
    const [lo, hi] = bitToPair(bit);
    emit(lo, hi, moved);
  };

  const onContextMenu = (event) => {
    event.preventDefault();
  };

  const modifierMask = (event) => {
    let lo = 0;
    let hi = 0;
    if (event.shiftKey) lo |= bitToPair(BUTTON_BITS.SHIFT)[0];
    if (event.ctrlKey || event.metaKey) lo |= bitToPair(BUTTON_BITS.CTRL)[0];
    if (event.altKey) hi |= bitToPair(BUTTON_BITS.ALT)[1];
    return [lo >>> 0, hi >>> 0];
  };

  const EDITOR_ONLY_BITS = new Set([
    BUTTON_BITS.BACKSPACE,
    BUTTON_BITS.DELETE,
    BUTTON_BITS.LEFT,
    BUTTON_BITS.RIGHT,
    BUTTON_BITS.UP,
    BUTTON_BITS.DOWN,
    BUTTON_BITS.HOME,
    BUTTON_BITS.END,
  ]);
  const IME_DIALOG_BITS = new Set([
    BUTTON_BITS.ENTER,
    BUTTON_BITS.ESCAPE,
    BUTTON_BITS.TAB,
  ]);

  const onKeyDown = (event) => {
    if (isDialogOpen?.()) return;
    const bit = mapKeyCodeToBit(event.code);
    const modCleared = reconcileModifiers(event, bit);
    if (composing || event.isComposing || event.keyCode === 229) {
      if (modCleared) emit(0, 0, false);
      return;
    }
    onUserGesture?.();
    if (pendingMove !== null) {
      flushPendingMove();
    }
    if (imeActive && imeInput && event.target === imeInput) {
      if (inputGate && !inputGate.allowText()) {
        event.preventDefault();
        if (modCleared) emit(0, 0, false);
        return;
      }
      const isSelectAll = (event.ctrlKey || event.metaKey) && bit === BUTTON_BITS.KEY_A;
      if (bit !== null && (EDITOR_ONLY_BITS.has(bit) || isSelectAll)) {
        event.preventDefault();
        if (modCleared) emit(0, 0, false);
        const [klo, khi] = bitToPair(bit);
        const [mlo, mhi] = modifierMask(event);
        onEditorKey?.(klo, khi, mlo, mhi);
        return;
      }
      if (bit !== null && IME_DIALOG_BITS.has(bit)) {
        event.preventDefault();
        if (inputGate && !inputGate.allowBitDown(bit, isBitDown(bit))) {
          if (modCleared) emit(0, 0, false);
          return;
        }
        setBitDown(bit, true);
        return;
      }
      if (modCleared) emit(0, 0, false);
      // Leave printable keys, Space, and Ctrl+V paste untouched for native
      // `imeInput` insertion (`input` -> `onTextCommit`).
      return;
    }
    if (bit !== null) {
      if (event.code !== "F12" && !(event.ctrlKey && (event.code === "KeyR" || event.code === "KeyW"))) {
        event.preventDefault();
      }
      if (inputGate && !inputGate.allowBitDown(bit, isBitDown(bit))) {
        if (modCleared) emit(0, 0, false);
        return;
      }
      setBitDown(bit, true);
    } else if (modCleared) {
      emit(0, 0, false);
    }
  };

  const onKeyUp = (event) => {
    const bit = mapKeyCodeToBit(event.code);
    const isModifier = bit !== null && MODIFIER_BITS.has(bit);
    if (!isModifier && (composing || event.isComposing || event.keyCode === 229)) return;
    let changed = reconcileModifiers(event, bit);
    if (bit !== null) {
      const wasDown = isBitDown(bit);
      if (inputGate && !inputGate.allowBitUp(bit, wasDown)) {
        if (changed) emit(0, 0, false);
        return;
      }
      if (clearBitIfDown(bit)) {
        changed = true;
      }
    }
    if (changed) {
      if (pendingMove !== null && (!inputGate || inputGate.allowPointerMove())) {
        flushPendingMove();
      }
      emit(0, 0, false);
    }
  };

  const onBlur = () => {
    cancelPendingMove();
    inputGate?.reset();
    if (downLo !== 0 || downHi !== 0) {
      downLo = 0;
      downHi = 0;
      emit(0, 0, false);
    }
  };

  const onVisibilityChange = () => {
    if (doc?.hidden) {
      onBlur();
    }
  };

  const onCompStart = () => {
    composing = true;
  };
  const onCompUpdate = (event) => {
    if (inputGate && !inputGate.allowText()) return;
    onTextPreedit?.(event.data || "");
  };
  const onCompEnd = (event) => {
    composing = false;
    const committed = event.data || imeInput?.value || "";
    if (imeInput) imeInput.value = "";
    onTextPreedit?.("");
    if (committed && (!inputGate || inputGate.allowText())) onTextCommit?.(committed);
  };
  const onImeInput = () => {
    if (composing || !imeInput) return;
    const text = imeInput.value;
    imeInput.value = "";
    if (text && (!inputGate || inputGate.allowText())) onTextCommit?.(text);
  };

  canvas.addEventListener("pointermove", onPointerMove);
  canvas.addEventListener("pointerdown", onPointerDown);
  canvas.addEventListener("pointerup", onPointerUp);
  canvas.addEventListener("pointercancel", onPointerUp);
  canvas.addEventListener("wheel", onWheel, { passive: false });
  canvas.addEventListener("contextmenu", onContextMenu);
  canvas.addEventListener("focus", onCanvasFocus);
  win.addEventListener("keydown", onKeyDown);
  win.addEventListener("keyup", onKeyUp);
  win.addEventListener("blur", onBlur);
  doc?.addEventListener?.("visibilitychange", onVisibilityChange);
  if (imeInput) {
    imeInput.addEventListener("compositionstart", onCompStart);
    imeInput.addEventListener("compositionupdate", onCompUpdate);
    imeInput.addEventListener("compositionend", onCompEnd);
    imeInput.addEventListener("input", onImeInput);
  }

  return {
    setImeActive: (active, rect = null) => {
      const next = Boolean(active) && !isDialogOpen?.();
      if (next) {
        positionImeInput(rect);
      }
      if (next === imeActive) {
        if (imeActive) ensureImeFocus();
        return;
      }
      imeActive = next;
      if (!imeInput) return;
      if (imeActive) {
        imeInput.focus({ preventScroll: true });
      } else {
        composing = false;
        imeInput.value = "";
        positionImeInput(null);
        imeInput.blur();
        canvas.focus({ preventScroll: true });
      }
    },
    dispose: () => {
      cancelPendingMove();
      canvas.removeEventListener("pointermove", onPointerMove);
      canvas.removeEventListener("pointerdown", onPointerDown);
      canvas.removeEventListener("pointerup", onPointerUp);
      canvas.removeEventListener("pointercancel", onPointerUp);
      canvas.removeEventListener("wheel", onWheel);
      canvas.removeEventListener("contextmenu", onContextMenu);
      canvas.removeEventListener("focus", onCanvasFocus);
      win.removeEventListener("keydown", onKeyDown);
      win.removeEventListener("keyup", onKeyUp);
      win.removeEventListener("blur", onBlur);
      doc?.removeEventListener?.("visibilitychange", onVisibilityChange);
      if (imeInput) {
        imeInput.removeEventListener("compositionstart", onCompStart);
        imeInput.removeEventListener("compositionupdate", onCompUpdate);
        imeInput.removeEventListener("compositionend", onCompEnd);
        imeInput.removeEventListener("input", onImeInput);
        imeInput.remove();
        imeInput = null;
      }
    },
  };
}
