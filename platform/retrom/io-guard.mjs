// SPDX-License-Identifier: MPL-2.0
// Worker on-demand I/O stall input isolation and virtual clock for Retrom CrySirror cores.

export const IO_BUSY_INDEX = 2;
export const IO_EPOCH_INDEX = 3;
export const STALL_EPOCH_THRESHOLD_MS = 100;

export function createWorkerIoGuard(state, getRawNow = () => performance.now()) {
  let readDepth = 0;
  let stepDepth = 0;
  let stallStartRaw = 0;
  let totalStallMs = 0;
  let stepStallMs = 0;
  let lastVirtualNow = 0;
  let epoch = 0;

  function rawNow() {
    const value = getRawNow();
    return Number.isFinite(value) ? value : lastVirtualNow + totalStallMs;
  }

  function virtualNow() {
    const now = rawNow();
    const active = readDepth > 0 ? Math.max(0, now - stallStartRaw) : 0;
    const candidate = Math.max(0, now - (totalStallMs + active));
    if (candidate > lastVirtualNow) lastVirtualNow = candidate;
    return lastVirtualNow;
  }

  function bumpEpoch() {
    epoch = (epoch + 1) | 0;
    if (state) Atomics.store(state, IO_EPOCH_INDEX, epoch);
  }

  function enterStep() {
    if (stepDepth === 0) stepStallMs = 0;
    stepDepth += 1;
  }

  function leaveStep() {
    if (stepDepth === 0) return;
    stepDepth -= 1;
    if (stepDepth === 0 && readDepth === 0) {
      if (stepStallMs >= STALL_EPOCH_THRESHOLD_MS) bumpEpoch();
      stepStallMs = 0;
      if (state) Atomics.store(state, IO_BUSY_INDEX, 0);
    }
  }

  function withBlockingRead(fn) {
    const start = rawNow();
    if (readDepth === 0) {
      stallStartRaw = start;
      if (state) Atomics.store(state, IO_BUSY_INDEX, 1);
    }
    readDepth += 1;
    try {
      return fn();
    } finally {
      const end = rawNow();
      readDepth -= 1;
      if (readDepth === 0) {
        const delta = Math.max(0, end - stallStartRaw);
        totalStallMs += delta;
        if (stepDepth > 0) {
          stepStallMs += delta;
        } else {
          if (delta >= STALL_EPOCH_THRESHOLD_MS) bumpEpoch();
          if (state) Atomics.store(state, IO_BUSY_INDEX, 0);
        }
      }
    }
  }

  function isStaleEpoch(messageEpoch) {
    return typeof messageEpoch === "number" && messageEpoch !== epoch;
  }

  function reset() {
    readDepth = 0;
    stepDepth = 0;
    stepStallMs = 0;
    if (state) Atomics.store(state, IO_BUSY_INDEX, 0);
  }

  return {
    virtualNow,
    enterStep,
    leaveStep,
    withBlockingRead,
    isStaleEpoch,
    reset,
    totalStallMs: () => totalStallMs,
    currentEpoch: () => epoch,
  };
}

export function createInputGate(state) {
  const suppressedBits = new Set();
  const isBusy = () => (state ? Atomics.load(state, IO_BUSY_INDEX) !== 0 : false);
  const epoch = () => (state ? Atomics.load(state, IO_EPOCH_INDEX) : 0);

  return {
    isBusy,
    epoch,
    allowPointerMove: () => !isBusy(),
    allowWheel: () => !isBusy(),
    allowText: () => !isBusy(),
    allowBitDown(bit, alreadyDown = false) {
      if (isBusy()) {
        if (!alreadyDown) suppressedBits.add(bit);
        return false;
      }
      suppressedBits.delete(bit);
      return true;
    },
    allowBitUp(bit, wasDown = false) {
      if (suppressedBits.delete(bit)) return false;
      if (isBusy()) return wasDown;
      return true;
    },
    reset() {
      suppressedBits.clear();
    },
  };
}
