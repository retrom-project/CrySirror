import test from "node:test";
import assert from "node:assert/strict";
import { SaveStore, SAVE_FORMAT, isImosavePayload, normalizeSavePath } from "./save-store.mjs";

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
