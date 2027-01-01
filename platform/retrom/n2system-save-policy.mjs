// SPDX-License-Identifier: MPL-2.0
// Retrom N2System save policy.
// Strictly classifies real progress save slots as `n2system-v1/slots/0001..9998.json`
// containing valid UTF-8 JSON `{ "format": "n2system-slot", "schema": 1, "slot": N }`
// matching the filename slot number (`1..=9998`, NEVER `0000` or transient auto-suspend `9999`).
// Treats `n2system-v1/common.json`, `common/val.npf`, `n2system-v1/slots/9999.json`,
// `thum.npf`, and `WriteFile(...)` paths as deferred global writes (`triggerSync: false`)
// to prevent sync storms.

import { SaveStoreBase, decodedMaximum, maximum } from "./save-store-base.mjs";

export const SAVE_FORMAT = "n2system-save-files";
export const N2SYSTEM_SLOT_PATH_RE =
  /^n2system-v1\/slots\/(000[1-9]|00[1-9][0-9]|0[1-9][0-9]{2}|[1-8][0-9]{3}|9[0-8][0-9]{2}|99[0-8][0-9]|999[0-8])\.json$/u;

const MIN_SLOT_BYTES = 24;
const utf8Decoder = new TextDecoder("utf-8", { fatal: true });

export function parseN2SystemSlotNumber(path) {
  if (typeof path !== "string") return null;
  const match = N2SYSTEM_SLOT_PATH_RE.exec(path);
  if (!match) return null;
  const slot = Number.parseInt(match[1], 10);
  return Number.isSafeInteger(slot) && slot >= 1 && slot <= 9998 ? slot : null;
}

export function isN2SystemSlotPath(path) {
  return parseN2SystemSlotNumber(path) !== null;
}

export function isN2SystemSlotPayload(path, bytes) {
  const expectedSlot = parseN2SystemSlotNumber(path);
  if (expectedSlot === null) return false;
  if (
    !(bytes instanceof Uint8Array) ||
    bytes.byteLength < MIN_SLOT_BYTES ||
    bytes.byteLength > decodedMaximum
  ) {
    return false;
  }
  // Quick O(1) JSON object leading-byte check before decoding.
  let first = 0;
  while (
    first < bytes.byteLength &&
    (bytes[first] === 0x20 ||
      bytes[first] === 0x09 ||
      bytes[first] === 0x0a ||
      bytes[first] === 0x0d)
  ) {
    first += 1;
  }
  if (first >= bytes.byteLength || bytes[first] !== 0x7b) {
    return false;
  }
  let parsed;
  try {
    parsed = JSON.parse(utf8Decoder.decode(bytes));
  } catch {
    return false;
  }
  return Boolean(
    parsed &&
      typeof parsed === "object" &&
      !Array.isArray(parsed) &&
      parsed.format === "n2system-slot" &&
      parsed.schema === 1 &&
      Number.isSafeInteger(parsed.slot) &&
      parsed.slot === expectedSlot,
  );
}

export const n2systemSavePolicy = Object.freeze({
  format: SAVE_FORMAT,
  errorPrefix: "N2SYSTEM",
  allowUnpairedSaveCapture: true,
  isSlot: (path, bytes) => isN2SystemSlotPayload(path, bytes),
  extractThumbnail: () => null,
});

export class N2SystemSaveStore extends SaveStoreBase {
  constructor(scope, snapshot = null) {
    super(n2systemSavePolicy, scope, snapshot);
  }
}

export { maximum, decodedMaximum };
