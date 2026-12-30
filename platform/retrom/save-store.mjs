// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE save store.
// Classifies real progress save slots strictly by IMOSAVE110 binary header
// (magic [0x4e, 0x4d, 0x32, 0xfd] at 0..4 and "IMOSAVE110" at 12..22),
// enforces lowercase sorted paths for retrom-runtime file-save-codec,
// defers periodic SystemData.dat flushes (triggerSync: false) until exit,
// and sets screenshotUnchanged: true when only global files changed.

export const maximum = 128 * 1024 * 1024;
export const decodedMaximum = 64 * 1024 * 1024;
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

export function normalizeSavePath(raw, { strictLowercase = false } = {}) {
  if (typeof raw !== "string") throw new Error("QLIE_SAVE_PATH_INVALID");
  const normalized = strictLowercase ? raw : raw.trim().replaceAll("\\", "/").toLowerCase();
  if (
    !normalized ||
    normalized.length > 4096 ||
    normalized !== normalized.toLowerCase() ||
    normalized.startsWith("/") ||
    normalized.endsWith("/") ||
    /[\\:\x00-\x1f]/.test(normalized) ||
    normalized.split("/").some((part) => !part || part === "." || part === "..")
  ) {
    throw new Error("QLIE_SAVE_PATH_INVALID");
  }
  return normalized;
}

function toBase64(bytes) {
  let out = "";
  for (let offset = 0; offset < bytes.length; offset += 8192) {
    out += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  }
  return btoa(out);
}

function fromBase64(encoded) {
  if (typeof encoded !== "string") throw new Error("QLIE_CHECKPOINT_INVALID");
  let binary;
  try {
    binary = atob(encoded);
  } catch {
    throw new Error("QLIE_CHECKPOINT_INVALID");
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  if (toBase64(bytes) !== encoded) {
    throw new Error("QLIE_CHECKPOINT_INVALID");
  }
  return bytes;
}

export class SaveStore {
  constructor(scope, snapshot = null) {
    this.scope = scope;
    this.files = new Map();
    this.revision = 0;
    this.acknowledged = 0;
    this.slotRevision = 0;
    this.acknowledgedSlotRevision = snapshot ? 0 : null;
    this.exportedSlotRevisions = new Map();
    this.latestSlotThumbnail = null;
    this.latestSlotThumbnailRevision = 0;
    this.hasProgress = false;
    this.globalDirty = false;

    if (!snapshot) return;
    if (
      snapshot.format !== SAVE_FORMAT ||
      snapshot.version !== 1 ||
      snapshot.scope !== scope ||
      !Array.isArray(snapshot.files) ||
      JSON.stringify(snapshot).length > maximum
    ) {
      throw new Error("QLIE_CHECKPOINT_INVALID");
    }
    let prevPath = null;
    for (const entry of snapshot.files) {
      const path = normalizeSavePath(entry?.path, { strictLowercase: true });
      if (prevPath !== null && path <= prevPath) {
        throw new Error("QLIE_CHECKPOINT_INVALID");
      }
      prevPath = path;
      if (this.files.has(path)) {
        throw new Error("QLIE_CHECKPOINT_INVALID");
      }
      const bytes = fromBase64(entry.data);
      this.files.set(path, bytes);
    }
    this.check();
    this.hasProgress = this.computeHasProgress();
  }

  check() {
    let totalBytes = 0;
    for (const data of this.files.values()) totalBytes += data.byteLength;
    if (this.files.size > 10000 || totalBytes > decodedMaximum) {
      throw new Error("QLIE_SAVE_LIMIT");
    }
  }

  computeHasProgress() {
    for (const bytes of this.files.values()) {
      if (isImosavePayload(bytes)) return true;
    }
    return false;
  }

  listFiles() {
    return [...this.files.keys()].sort();
  }

  write(rawPath, bytes, options = undefined) {
    const allowProgress = options?.allowProgress ?? true;
    const path = normalizeSavePath(rawPath);
    const copy = bytes instanceof Uint8Array ? bytes.slice() : new Uint8Array(bytes);
    const previous = this.files.get(path);
    if (
      previous &&
      previous.byteLength === copy.byteLength &&
      previous.every((byte, idx) => byte === copy[idx])
    ) {
      return { changed: false, isSlot: isImosavePayload(copy) };
    }
    this.files.set(path, copy);
    try {
      this.check();
    } catch (error) {
      if (previous) this.files.set(path, previous);
      else this.files.delete(path);
      throw error;
    }

    const isSlot = isImosavePayload(copy);
    const wasSlot = previous ? isImosavePayload(previous) : false;
    // Non-IMOSAVE110 files (e.g. 2000ms SystemData.dat flushes) default to
    // triggerSync = false so gameplay never spams cloud uploads.
    const triggerSync = options?.triggerSync ?? (isSlot || wasSlot);

    if (!allowProgress) {
      return { changed: true, isSlot };
    }
    if (isSlot) {
      this.hasProgress = this.computeHasProgress();
      this.revision += 1;
      this.slotRevision += 1;
      this.globalDirty = false;
      const thumbnail = extractImosaveThumbnail(copy);
      if (thumbnail) {
        this.latestSlotThumbnail = { kind: "encoded", ...thumbnail };
        this.latestSlotThumbnailRevision = this.slotRevision;
      }
      return { changed: true, isSlot: true, hasThumbnail: Boolean(thumbnail) };
    } else if (wasSlot) {
      this.hasProgress = this.computeHasProgress();
      this.revision += 1;
      this.globalDirty = false;
    } else {
      this.globalDirty = true;
      if (this.hasProgress && triggerSync) {
        this.revision += 1;
        this.globalDirty = false;
      }
    }
    return { changed: true, isSlot, hasThumbnail: false };
  }

  /**
   * Upgrade the current unacknowledged slot's screenshot with the full-resolution
   * pre-menu RGBA gameplay capture rendered by QLIE `begin_thumbnail` (before
   * downscaling to the tiny in-game `ThumWidth x ThumHeight` JPEG).
   */
  attachSlotCapture(capture) {
    if (
      !capture ||
      !Number.isInteger(capture.width) ||
      !Number.isInteger(capture.height) ||
      capture.width <= 0 ||
      capture.height <= 0 ||
      !(capture.rgba instanceof Uint8Array) ||
      capture.rgba.byteLength !== capture.width * capture.height * 4
    ) {
      return false;
    }
    const ackFloor = this.acknowledgedSlotRevision ?? 0;
    if (this.slotRevision <= ackFloor) {
      return false;
    }
    this.latestSlotThumbnail = {
      kind: "rgba",
      width: capture.width,
      height: capture.height,
      rgba: capture.rgba.slice(),
    };
    this.latestSlotThumbnailRevision = this.slotRevision;
    return true;
  }

  remove(rawPath, options = undefined) {
    const path = normalizeSavePath(rawPath);
    const previous = this.files.get(path);
    if (!previous) return false;
    this.files.delete(path);
    const wasSlot = isImosavePayload(previous);
    const triggerSync = options?.triggerSync ?? wasSlot;
    if (wasSlot) {
      this.hasProgress = this.computeHasProgress();
      this.revision += 1;
      this.globalDirty = false;
    } else {
      this.globalDirty = true;
      if (this.hasProgress && triggerSync) {
        this.revision += 1;
        this.globalDirty = false;
      }
    }
    return true;
  }

  /**
   * Flush deferred global writes (SystemData.dat / Config.txt) on session exit
   * so retrom-runtime persists global progress with `screenshotUnchanged: true`.
   */
  flushPendingGlobal() {
    if (this.hasProgress && this.globalDirty) {
      this.revision += 1;
      this.globalDirty = false;
      return true;
    }
    return false;
  }

  status() {
    const progress = this.hasProgress;
    return {
      progress,
      revision: String(this.revision),
      changed: progress && this.revision !== this.acknowledged,
    };
  }

  acknowledge(revision) {
    if (String(this.revision) === revision) {
      this.acknowledged = this.revision;
    }
    if (this.exportedSlotRevisions.has(revision)) {
      this.acknowledgedSlotRevision = this.exportedSlotRevisions.get(revision);
      this.exportedSlotRevisions.delete(revision);
    }
  }

  export() {
    if (this.hasProgress && this.globalDirty) {
      this.revision += 1;
      this.globalDirty = false;
    }
    if (!this.hasProgress) {
      throw new Error("QLIE_NO_SAVE");
    }
    const snapshot = {
      format: SAVE_FORMAT,
      version: 1,
      scope: this.scope,
      files: [...this.files]
        .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
        .map(([path, bytes]) => ({ path, data: toBase64(bytes) })),
    };
    if (JSON.stringify(snapshot).length > maximum) {
      throw new Error("QLIE_SAVE_LIMIT");
    }
    const revision = String(this.revision);
    const screenshotUnchanged =
      this.acknowledgedSlotRevision !== null &&
      this.slotRevision === this.acknowledgedSlotRevision;
    const ackFloor = this.acknowledgedSlotRevision ?? 0;
    let thumbnail = null;
    if (
      !screenshotUnchanged &&
      this.latestSlotThumbnail &&
      this.latestSlotThumbnailRevision > ackFloor
    ) {
      thumbnail =
        this.latestSlotThumbnail.kind === "rgba"
          ? {
              kind: "rgba",
              width: this.latestSlotThumbnail.width,
              height: this.latestSlotThumbnail.height,
              rgba: this.latestSlotThumbnail.rgba.slice(),
            }
          : {
              kind: "encoded",
              bytes: this.latestSlotThumbnail.bytes.slice(),
              type: this.latestSlotThumbnail.type,
            };
    }
    this.exportedSlotRevisions.set(revision, this.slotRevision);
    if (this.exportedSlotRevisions.size > 32) {
      this.exportedSlotRevisions.delete(this.exportedSlotRevisions.keys().next().value);
    }
    return thumbnail
      ? { snapshot, revision, screenshotUnchanged, thumbnail }
      : { snapshot, revision, screenshotUnchanged };
  }
}
