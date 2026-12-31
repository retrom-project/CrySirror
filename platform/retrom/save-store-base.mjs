// SPDX-License-Identifier: MPL-2.0
// Shared Retrom CrySirror file-backed SaveStore parameterized by a per-engine
// SavePolicy `{ format, errorPrefix, isSlot(path, bytes), extractThumbnail?(path, bytes) }`.
// Enforces lowercase sorted paths for retrom-runtime file-save-codec, defers
// global/config writes (`triggerSync: false`) until session exit, and marks
// `screenshotUnchanged: true` when only non-slot files changed.

export const maximum = 128 * 1024 * 1024;
export const decodedMaximum = 64 * 1024 * 1024;

export function normalizeSavePath(
  raw,
  { strictLowercase = false, errorPrefix = "RETROM" } = {},
) {
  const code = `${errorPrefix}_SAVE_PATH_INVALID`;
  if (typeof raw !== "string") throw new Error(code);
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
    throw new Error(code);
  }
  return normalized;
}

export function toBase64(bytes) {
  let out = "";
  for (let offset = 0; offset < bytes.length; offset += 8192) {
    out += String.fromCharCode(...bytes.subarray(offset, offset + 8192));
  }
  return btoa(out);
}

export function fromBase64(encoded, errorPrefix = "RETROM") {
  const code = `${errorPrefix}_CHECKPOINT_INVALID`;
  if (typeof encoded !== "string") throw new Error(code);
  let binary;
  try {
    binary = atob(encoded);
  } catch {
    throw new Error(code);
  }
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) {
    bytes[i] = binary.charCodeAt(i);
  }
  if (toBase64(bytes) !== encoded) {
    throw new Error(code);
  }
  return bytes;
}

export class SaveStoreBase {
  constructor(policy, scope, snapshot = null) {
    this.policy = policy;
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
    const invalidCode = `${this.policy.errorPrefix}_CHECKPOINT_INVALID`;
    if (
      snapshot.format !== this.policy.format ||
      snapshot.version !== 1 ||
      snapshot.scope !== scope ||
      !Array.isArray(snapshot.files) ||
      JSON.stringify(snapshot).length > maximum
    ) {
      throw new Error(invalidCode);
    }
    let prevPath = null;
    for (const entry of snapshot.files) {
      const path = normalizeSavePath(entry?.path, {
        strictLowercase: true,
        errorPrefix: this.policy.errorPrefix,
      });
      if (prevPath !== null && path <= prevPath) {
        throw new Error(invalidCode);
      }
      prevPath = path;
      if (this.files.has(path)) {
        throw new Error(invalidCode);
      }
      const bytes = fromBase64(entry.data, this.policy.errorPrefix);
      this.files.set(path, bytes);
    }
    this.check();
    this.hasProgress = this.computeHasProgress();
  }

  check() {
    let totalBytes = 0;
    for (const data of this.files.values()) totalBytes += data.byteLength;
    if (this.files.size > 10000 || totalBytes > decodedMaximum) {
      throw new Error(`${this.policy.errorPrefix}_SAVE_LIMIT`);
    }
  }

  computeHasProgress() {
    for (const [path, bytes] of this.files.entries()) {
      if (this.policy.isSlot(path, bytes)) return true;
    }
    return false;
  }

  listFiles() {
    return [...this.files.keys()].sort();
  }

  write(rawPath, bytes, options = undefined) {
    const allowProgress = options?.allowProgress ?? true;
    const path = normalizeSavePath(rawPath, { errorPrefix: this.policy.errorPrefix });
    const copy = bytes instanceof Uint8Array ? bytes.slice() : new Uint8Array(bytes);
    const previous = this.files.get(path);
    if (
      previous &&
      previous.byteLength === copy.byteLength &&
      previous.every((byte, idx) => byte === copy[idx])
    ) {
      return { changed: false, isSlot: this.policy.isSlot(path, copy) };
    }
    this.files.set(path, copy);
    try {
      this.check();
    } catch (error) {
      if (previous) this.files.set(path, previous);
      else this.files.delete(path);
      throw error;
    }

    const isSlot = this.policy.isSlot(path, copy);
    const wasSlot = previous ? this.policy.isSlot(path, previous) : false;
    // Non-slot global/config files default to triggerSync = false so periodic
    // read-mark/config flushes never spam cloud uploads.
    const triggerSync = options?.triggerSync ?? (isSlot || wasSlot);

    if (!allowProgress) {
      return { changed: true, isSlot };
    }
    if (isSlot) {
      this.hasProgress = this.computeHasProgress();
      this.revision += 1;
      this.slotRevision += 1;
      this.globalDirty = false;
      const thumbnail = this.policy.extractThumbnail
        ? this.policy.extractThumbnail(path, copy)
        : null;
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
   * Upgrade the current unacknowledged slot's screenshot with a full-resolution
   * pre-menu RGBA gameplay capture rendered before the save UI appeared.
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
    const path = normalizeSavePath(rawPath, { errorPrefix: this.policy.errorPrefix });
    const previous = this.files.get(path);
    if (!previous) return false;
    this.files.delete(path);
    const wasSlot = this.policy.isSlot(path, previous);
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
   * Flush deferred global writes on session exit so retrom-runtime persists
   * global progress with `screenshotUnchanged: true`.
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
      throw new Error(`${this.policy.errorPrefix}_NO_SAVE`);
    }
    const snapshot = {
      format: this.policy.format,
      version: 1,
      scope: this.scope,
      files: [...this.files]
        .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
        .map(([path, bytes]) => ({ path, data: toBase64(bytes) })),
    };
    if (JSON.stringify(snapshot).length > maximum) {
      throw new Error(`${this.policy.errorPrefix}_SAVE_LIMIT`);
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
