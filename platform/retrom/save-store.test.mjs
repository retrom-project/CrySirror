import test from "node:test";
import assert from "node:assert/strict";
import {
  SaveStore,
  SAVE_FORMAT,
  extractImosaveThumbnail,
  isImosavePayload,
  normalizeSavePath,
} from "./save-store.mjs";

function makeImosave(extra = 16) {
  const bytes = new Uint8Array(22 + extra);
  bytes.set([0x4e, 0x4d, 0x32, 0xfd], 0);
  const sig = "IMOSAVE110";
  for (let i = 0; i < sig.length; i += 1) {
    bytes[12 + i] = sig.charCodeAt(i);
  }
  bytes[22] = 0x42;
  return bytes;
}

function makeEnvelope({ strings = ["slot", "", "", "", "", "", "", ""], thumbnail = new Uint8Array(), body = new Uint8Array([1, 2, 3, 4]) } = {}) {
  const parts = [];
  const header = new Uint8Array(138);
  const sig = "IMOSAVE110";
  for (let i = 0; i < sig.length; i += 1) header[i] = sig.charCodeAt(i);
  parts.push(header);
  for (let i = 0; i < 8; i += 1) {
    const text = strings[i] ?? "";
    const block = new Uint8Array(2 + text.length * 2);
    const view = new DataView(block.buffer);
    view.setInt16(0, text.length, true);
    for (let j = 0; j < text.length; j += 1) {
      view.setUint16(2 + j * 2, text.charCodeAt(j), true);
    }
    parts.push(block);
  }
  const thumbHeader = new Uint8Array(4);
  new DataView(thumbHeader.buffer).setInt32(0, thumbnail.byteLength, true);
  parts.push(thumbHeader, thumbnail);
  const bodyHeader = new Uint8Array(4);
  new DataView(bodyHeader.buffer).setInt32(0, body.byteLength, true);
  parts.push(bodyHeader, body);

  const bodySize = parts.reduce((sum, p) => sum + p.byteLength, 0);
  const out = new Uint8Array(12 + bodySize);
  out.set([0x4e, 0x4d, 0x32, 0xfd], 0);
  const outView = new DataView(out.buffer);
  outView.setUint32(4, 0, true);
  outView.setInt32(8, bodySize, true);
  let offset = 12;
  for (const part of parts) {
    out.set(part, offset);
    offset += part.byteLength;
  }
  return out;
}

const SAMPLE_JPEG = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0xff, 0xd9]);
const SAMPLE_PNG = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00]);

test("isImosavePayload strictly validates IMOSAVE110 header magic", () => {
  assert.equal(isImosavePayload(makeImosave()), true);
  assert.equal(isImosavePayload(new Uint8Array(21)), false);
  const wrongSig = makeImosave();
  wrongSig[12] = 0x58;
  assert.equal(isImosavePayload(wrongSig), false);
  const sysData = new TextEncoder().encode("CrySirrorQLIEsd\0v1");
  assert.equal(isImosavePayload(sysData), false);
});

test("SystemData.dat 2000ms flushes defer sync until exit with screenshotUnchanged", () => {
  const store = new SaveStore("game-digest");
  // Initial SystemData.dat write before any IMOSAVE110 slot does not create progress.
  store.write("SystemData.dat", new Uint8Array([1, 2, 3, 4]));
  assert.equal(store.status().progress, false);
  assert.equal(store.status().changed, false);

  // Saving an IMOSAVE110 slot enables progress and triggers sync.
  store.write("SaveData/SaveData001.sav", makeImosave());
  const s1 = store.status();
  assert.equal(s1.progress, true);
  assert.equal(s1.changed, true);

  const exp1 = store.export();
  assert.equal(exp1.snapshot.format, SAVE_FORMAT);
  assert.equal(exp1.screenshotUnchanged, false);
  // All paths normalized lowercase & strictly ascending.
  assert.deepEqual(
    exp1.snapshot.files.map((f) => f.path),
    ["savedata/savedata001.sav", "systemdata.dat"],
  );
  store.acknowledge(exp1.revision);
  assert.equal(store.status().changed, false);

  // Subsequent 2000ms SystemData.dat flush does NOT mark changed during gameplay.
  store.write("SystemData.dat", new Uint8Array([1, 2, 3, 99]));
  assert.equal(store.status().changed, false);

  // Exit flush bumps revision while keeping slotRevision unchanged -> screenshotUnchanged: true!
  assert.equal(store.flushPendingGlobal(), true);
  assert.equal(store.status().changed, true);
  const exp2 = store.export();
  assert.equal(exp2.screenshotUnchanged, true);

  // Round-trip restore validates lowercase sorted snapshot.
  const restored = new SaveStore("game-digest", exp2.snapshot);
  assert.equal(restored.status().progress, true);
  assert.equal(restored.status().changed, false);
  assert.deepEqual(restored.listFiles(), ["savedata/savedata001.sav", "systemdata.dat"]);
});

test("normalizeSavePath rejects invalid and uppercase strict paths", () => {
  assert.equal(normalizeSavePath("SaveData\\Slot01.sav"), "savedata/slot01.sav");
  assert.throws(() => normalizeSavePath("SaveData/Slot01.sav", { strictLowercase: true }));
  assert.throws(() => normalizeSavePath("../escape.sav"));
  assert.throws(() => normalizeSavePath("/abs.sav"));
  assert.throws(() => normalizeSavePath("c:drive.sav"));
});

test("extractImosaveThumbnail parses embedded JPEG/PNG and rejects empty or malformed envelopes", () => {
  const withJpeg = makeEnvelope({
    strings: ["第1章", "碧い海など見当たらない。", "", "", "", "", "", ""],
    thumbnail: SAMPLE_JPEG,
    body: new Uint8Array([0xde, 0xad, 0xbe, 0xef]),
  });
  const parsedJpeg = extractImosaveThumbnail(withJpeg);
  assert.ok(parsedJpeg);
  assert.equal(parsedJpeg.type, "image/jpeg");
  assert.deepEqual(parsedJpeg.bytes, SAMPLE_JPEG);

  const withPng = makeEnvelope({ thumbnail: SAMPLE_PNG });
  const parsedPng = extractImosaveThumbnail(withPng);
  assert.ok(parsedPng);
  assert.equal(parsedPng.type, "image/png");
  assert.deepEqual(parsedPng.bytes, SAMPLE_PNG);

  // Empty thumbnail (e.g. dat\s with flags & 8) returns null -> fallback to live canvas.
  assert.equal(extractImosaveThumbnail(makeEnvelope({ thumbnail: new Uint8Array() })), null);
  // Non-image garbage thumbnail bytes are rejected.
  assert.equal(extractImosaveThumbnail(makeEnvelope({ thumbnail: new Uint8Array([1, 2, 3, 4]) })), null);
  // Truncated envelope or trailing bytes are rejected.
  assert.equal(extractImosaveThumbnail(withJpeg.subarray(0, withJpeg.length - 1)), null);
  const withTrailing = new Uint8Array(withJpeg.length + 1);
  withTrailing.set(withJpeg);
  assert.equal(extractImosaveThumbnail(withTrailing), null);
});

test("SaveStore attaches embedded IMOSAVE110 thumbnail on slot save, falls back when absent, and preserves screenshotUnchanged on global/delete", () => {
  const store = new SaveStore("game-digest");
  const slot1 = makeEnvelope({ strings: ["Slot 1"], thumbnail: SAMPLE_JPEG, body: new Uint8Array([1, 2]) });
  store.write("SaveData/SaveData001.svd", slot1);

  // Export before acknowledge attaches the embedded gameplay thumbnail (even across retries).
  const exp1 = store.export();
  assert.equal(exp1.screenshotUnchanged, false);
  assert.ok(exp1.thumbnail);
  assert.equal(exp1.thumbnail.kind, "encoded");
  assert.equal(exp1.thumbnail.type, "image/jpeg");
  assert.deepEqual(exp1.thumbnail.bytes, SAMPLE_JPEG);

  // Full-resolution pre-menu RGBA capture upgrades the unacknowledged slot's screenshot.
  const rgba = new Uint8Array(2 * 2 * 4).fill(255);
  assert.equal(store.attachSlotCapture({ width: 2, height: 2, rgba }), true);
  const retry1 = store.export();
  assert.equal(retry1.thumbnail?.kind, "rgba");
  assert.equal(retry1.thumbnail?.width, 2);
  assert.equal(retry1.thumbnail?.height, 2);
  assert.deepEqual(retry1.thumbnail?.rgba, rgba);

  store.acknowledge(exp1.revision);
  // Stale full-res capture cannot overwrite an already-acknowledged slot.
  assert.equal(store.attachSlotCapture({ width: 2, height: 2, rgba }), false);

  // Deferred SystemData.dat exit flush preserves screenshotUnchanged: true and omits thumbnail.
  store.write("SystemData.dat", new Uint8Array([9, 8, 7]));
  assert.equal(store.flushPendingGlobal(), true);
  const expGlobal = store.export();
  assert.equal(expGlobal.screenshotUnchanged, true);
  assert.equal(expGlobal.thumbnail, undefined);
  store.acknowledge(expGlobal.revision);

  // Slot save WITH thumbnail followed by auxiliary no-thumbnail IMOSAVE110 keeps the fresh thumbnail.
  const thumb2 = new Uint8Array([0xff, 0xd8, 0xff, 0xdb, 0x01, 0x02, 0xff, 0xd9]);
  store.write("SaveData/SaveData002.svd", makeEnvelope({ strings: ["Slot 2"], thumbnail: thumb2, body: new Uint8Array([3, 4]) }));
  store.write("SaveData/exceptionbackup.svd", makeEnvelope({ strings: ["Aux"], thumbnail: new Uint8Array(), body: new Uint8Array([5]) }));
  const exp2 = store.export();
  assert.equal(exp2.screenshotUnchanged, false);
  assert.deepEqual(exp2.thumbnail?.bytes, thumb2);
  store.acknowledge(exp2.revision);

  // A subsequent slot write WITHOUT embedded thumbnail omits thumbnail -> live canvas fallback.
  store.write("SaveData/QuickSave.svd", makeEnvelope({ strings: ["QSave"], thumbnail: new Uint8Array(), body: new Uint8Array([6, 7]) }));
  const expNoThumb = store.export();
  assert.equal(expNoThumb.screenshotUnchanged, false);
  assert.equal(expNoThumb.thumbnail, undefined);
  store.acknowledge(expNoThumb.revision);

  // Deleting an existing slot while another slot remains preserves screenshotUnchanged: true (no Save Menu overwrite).
  assert.equal(store.remove("SaveData/SaveData002.svd"), true);
  const expDelete = store.export();
  assert.equal(expDelete.screenshotUnchanged, true);
  assert.equal(expDelete.thumbnail, undefined);
});
