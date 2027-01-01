// SPDX-License-Identifier: MPL-2.0
// Bounded synchronous read transport shared across Retrom CrySirror Workers (SYNC_WORKER + SAB fallback).

export const MAX_DIRECT_READ_BYTES = 8 * 1024 * 1024;

export function tryReadDirectChunked(
  direct,
  offset,
  out,
  maxChunkBytes = MAX_DIRECT_READ_BYTES,
) {
  if (typeof direct?.reader?.tryReadInto !== "function") return null;
  if (out.length === 0) return 0;
  if (out.length <= maxChunkBytes) {
    const n = direct.reader.tryReadInto(direct.fileId, offset, out);
    return n === out.length ? n : null;
  }
  let copied = 0;
  while (copied < out.length) {
    const length = Math.min(out.length - copied, maxChunkBytes);
    const n = direct.reader.tryReadInto(
      direct.fileId,
      offset + copied,
      out.subarray(copied, copied + length),
    );
    if (n !== length) return null;
    copied += n;
  }
  return copied;
}

export function readDirectChunked(
  direct,
  offset,
  out,
  maxChunkBytes = MAX_DIRECT_READ_BYTES,
  errorPrefix = "QLIE",
) {
  let copied = 0;
  while (copied < out.length) {
    const length = Math.min(out.length - copied, maxChunkBytes);
    const n = direct.reader.readInto(
      direct.fileId,
      offset + copied,
      out.subarray(copied, copied + length),
    );
    if (n !== length) {
      throw new Error(`${errorPrefix}_DIRECT_READ_FAILED: expected ${length}, got ${n}`);
    }
    copied += n;
  }
  return copied;
}

export function readViaSharedBuffer(
  state,
  data,
  post,
  fileId,
  offset,
  out,
  errorPrefix = "QLIE",
) {
  let copied = 0;
  while (copied < out.length) {
    if (Atomics.load(state, 0) === -2) {
      throw new Error(`${errorPrefix}_READ_ABORTED`);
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
      throw new Error(`${errorPrefix}_READ_FAILED`);
    }
    out.set(data.subarray(0, length), copied);
    copied += length;
  }
  return copied;
}
