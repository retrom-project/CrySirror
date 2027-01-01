// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE save policy (`IMOSAVE110` slot classifier & embedded thumbnail parser).

import { SaveStoreBase, decodedMaximum, maximum } from "./save-store-base.mjs";

export const SAVE_FORMAT = "qlie-save-files";

const IMOSAVE_MAGIC = [0x4e, 0x4d, 0x32, 0xfd];
const IMOSAVE_SIG = "IMOSAVE110";
const IMOSAVE_HEADER_BYTES = 22;
const IMOSAVE_FULL_HEADER_BYTES = 138;
const IMOSAVE_MAX_THUMBNAIL_BYTES = 16 * 1024 * 1024;

export function isImosavePayload(bytes) {
  if (!(bytes instanceof Uint8Array) || bytes.byteLength < IMOSAVE_HEADER_BYTES) {
    return false;
  }
  for (let i = 0; i < IMOSAVE_MAGIC.length; i += 1) {
    if (bytes[i] !== IMOSAVE_MAGIC[i]) return false;
  }
  for (let i = 0; i < IMOSAVE_SIG.length; i += 1) {
    if (bytes[12 + i] !== IMOSAVE_SIG.charCodeAt(i)) return false;
  }
  return true;
}

function sniffThumbnailMime(image) {
  if (
    image.byteLength >= 3 &&
    image[0] === 0xff &&
    image[1] === 0xd8 &&
    image[2] === 0xff
  ) {
    return "image/jpeg";
  }
  if (
    image.byteLength >= 8 &&
    image[0] === 0x89 &&
    image[1] === 0x50 &&
    image[2] === 0x4e &&
    image[3] === 0x47 &&
    image[4] === 0x0d &&
    image[5] === 0x0a &&
    image[6] === 0x1a &&
    image[7] === 0x0a
  ) {
    return "image/png";
  }
  if (image.byteLength >= 2 && image[0] === 0x42 && image[1] === 0x4d) {
    return "image/bmp";
  }
  return null;
}

/**
 * Parse the embedded gameplay thumbnail from an IMOSAVE110 binary envelope
 * (matching `crates/crysirror-qlie/src/adapter/save_metadata.rs`: 12-byte
 * envelope header, 138-byte IMOSAVE110 header, 8 UTF-16LE length-prefixed
 * metadata strings, i32-prefixed thumbnail bytes, i32-prefixed VM body).
 * Returns `{ bytes: Uint8Array, type: string }` or `null` if absent/invalid.
 */
export function extractImosaveThumbnail(bytes) {
  if (!isImosavePayload(bytes) || bytes.byteLength < 12 + IMOSAVE_FULL_HEADER_BYTES) {
    return null;
  }
  // Native header[0..16] is NUL-terminated "IMOSAVE110".
  if (bytes[12 + IMOSAVE_SIG.length] !== 0) {
    return null;
  }
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const bodySize = view.getInt32(8, true);
  if (
    bodySize < IMOSAVE_FULL_HEADER_BYTES ||
    bodySize > decodedMaximum ||
    12 + bodySize !== bytes.byteLength
  ) {
    return null;
  }
  const end = 12 + bodySize;
  let pos = 12 + IMOSAVE_FULL_HEADER_BYTES;
  for (let i = 0; i < 8; i += 1) {
    if (pos + 2 > end) return null;
    const count = view.getInt16(pos, true);
    if (count < 0) return null;
    pos += 2 + count * 2;
    if (pos > end) return null;
  }
  if (pos + 4 > end) return null;
  const imageSize = view.getInt32(pos, true);
  pos += 4;
  if (
    imageSize <= 0 ||
    imageSize > IMOSAVE_MAX_THUMBNAIL_BYTES ||
    pos + imageSize + 4 > end
  ) {
    return null;
  }
  const image = bytes.subarray(pos, pos + imageSize);
  pos += imageSize;
  const dataSize = view.getInt32(pos, true);
  pos += 4;
  if (dataSize < 0 || pos + dataSize !== end) {
    return null;
  }
  const type = sniffThumbnailMime(image);
  if (!type) return null;
  return { bytes: image.slice(), type };
}

export const qlieSavePolicy = Object.freeze({
  format: SAVE_FORMAT,
  errorPrefix: "QLIE",
  allowUnpairedSaveCapture: false,
  isSlot: (_path, bytes) => isImosavePayload(bytes),
  extractThumbnail: (_path, bytes) => extractImosaveThumbnail(bytes),
});

export class QlieSaveStore extends SaveStoreBase {
  constructor(scope, snapshot = null) {
    super(qlieSavePolicy, scope, snapshot);
  }
}

export { maximum, decodedMaximum };
