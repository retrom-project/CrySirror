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
    if (isSlot || wasSlot) {
      this.hasProgress = this.computeHasProgress();
      this.revision += 1;
      this.slotRevision += 1;
      this.globalDirty = false;
    } else {
      this.globalDirty = true;
      if (this.hasProgress && triggerSync) {
        this.revision += 1;
        this.globalDirty = false;
      }
    }
    return { changed: true, isSlot };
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
      this.slotRevision += 1;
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
    this.exportedSlotRevisions.set(revision, this.slotRevision);
    if (this.exportedSlotRevisions.size > 32) {
      this.exportedSlotRevisions.delete(this.exportedSlotRevisions.keys().next().value);
    }
    return { snapshot, revision, screenshotUnchanged };
  }
}
