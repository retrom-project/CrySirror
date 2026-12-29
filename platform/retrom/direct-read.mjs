// SPDX-License-Identifier: MPL-2.0
// Bounded synchronous read transport for QLIE Worker (SYNC_WORKER + SAB fallback).

export const MAX_DIRECT_READ_BYTES = 8 * 1024 * 1024;

export function readDirectChunked(direct, offset, out, maxChunkBytes = MAX_DIRECT_READ_BYTES) {
  let copied = 0;
  while (copied < out.length) {
    const length = Math.min(out.length - copied, maxChunkBytes);
    const n = direct.reader.readInto(
      direct.fileId,
      offset + copied,
      out.subarray(copied, copied + length),
    );
    if (n !== length) {
      throw new Error(`QLIE_DIRECT_READ_FAILED: expected ${length}, got ${n}`);
    }
    copied += n;
  }
  return copied;
}

export function readViaSharedBuffer(state, data, post, fileId, offset, out) {
  let copied = 0;
  while (copied < out.length) {
    if (Atomics.load(state, 0) === -2) {
      throw new Error("QLIE_READ_ABORTED");
    }
    const length = Math.min(out.length - copied, data.length);
    Atomics.store(state, 0, 1);
    post({ type: "read", file: fileId, offset: offset + copied, length });
    while (Atomics.load(state, 0) === 1) {
      Atomics.wait(state, 0, 1);
    }
    const status = Atomics.load(state, 0);
    const count = Atomics.load(state, 1);
    if (status !== 2 || count !== length) {
      throw new Error("QLIE_READ_FAILED");
    }
    out.set(data.subarray(0, length), copied);
    copied += length;
  }
  return copied;
}
