// SPDX-License-Identifier: MPL-2.0
// Unit tests for N2System bridge (`n2system-host-v1`), save policy
// (`n2system-save-files`), syncPriority, textHook validation, and direct-read prefixes.

import test from "node:test";
import assert from "node:assert/strict";
import {
  abi,
  create,
  normalizeOverlayRoots,
  normalizeTextHook,
  openDirectSyncGroups,
  syncPriority,
} from "./n2system-bridge.mjs";
import {
  N2SystemSaveStore,
  SAVE_FORMAT,
  isN2SystemSlotPath,
  isN2SystemSlotPayload,
  parseN2SystemSlotNumber,
} from "./n2system-save-policy.mjs";
import { readDirectChunked } from "./direct-read.mjs";

const encoder = new TextEncoder();

function makeSlotBytes(slot, extra = {}) {
  return encoder.encode(
    JSON.stringify({
      format: "n2system-slot",
      schema: 1,
      slot,
      script: "nss/01_prologue.nss",
      ...extra,
    }),
  );
}

test("n2system-host-v1 ABI registration and global freeze", () => {
  assert.equal(abi, "n2system-host-v1");
  assert.equal(globalThis.retromN2System.abi, "n2system-host-v1");
  assert.equal(Object.isFrozen(globalThis.retromN2System), true);
});

test("n2system syncPriority orders archives/PEs first, active overlays second, scripts third, media fourth, and isolates .retrom/", async () => {
  const overlays = normalizeOverlayRoots([".retrom/patches/cn"]);
  assert.equal(syncPriority("nss.npa", overlays), 0);
  assert.equal(syncPriority("cg.npk", overlays), 0);
  assert.equal(syncPriority("data.pak", overlays), 0);
  assert.equal(syncPriority("game.exe", overlays), 0);
  assert.equal(syncPriority("npk_key.dll", overlays), 0);
  assert.equal(syncPriority("setup.exe", overlays), 4);
  assert.equal(syncPriority(".retrom/patches/cn/nss/boot.nss", overlays), 1);
  assert.equal(syncPriority("nss/boot.nss", overlays), 2);
  assert.equal(syncPriority("nss/boot.nsb", overlays), 2);
  assert.equal(syncPriority("nss/boot.map", overlays), 2);
  assert.equal(syncPriority("system/system.ini", overlays), 2);
  assert.equal(syncPriority("dx/op.wmv", overlays), 3);
  assert.equal(syncPriority("dx/op.ngs", overlays), 3);
  assert.equal(syncPriority("cg/bg01.tga", overlays), 3);
  assert.equal(syncPriority("cg/tex01.dds", overlays), 3);

  const opened = [];
  const files = [
    { path: ".retrom/manifest.json", sizeBytes: 20 },
    { path: ".retrom/patches/other/nss/boot.nss", sizeBytes: 40 },
    { path: ".retrom/patches/cn/nss/boot.nss", sizeBytes: 50 },
    { path: "nss.npa", sizeBytes: 5000 },
    { path: "game.exe", sizeBytes: 2000 },
    { path: "system/system.ini", sizeBytes: 100 },
    { path: "dx/op.wmv", sizeBytes: 9000 },
  ];
  await openDirectSyncGroups(
    {
      syncClientURL: "https://example.test/sync.mjs",
      openSyncGroup: async (paths) => {
        opened.push(paths);
        return { files: [] };
      },
    },
    files,
    overlays,
  );
  assert.equal(opened.length, 1);
  assert.deepEqual(opened[0], [
    "nss.npa",
    "game.exe",
    ".retrom/patches/cn/nss/boot.nss",
    "system/system.ini",
    "dx/op.wmv",
  ]);
});

test("n2system slot classifier validates exact slot path 0001..9998 and excludes transient slot 9999", () => {
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/0001.json"), 1);
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/9998.json"), 9998);
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/9999.json"), null);
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/0000.json"), null);
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/10000.json"), null);
  assert.equal(parseN2SystemSlotNumber("n2system-v1/slots/001.json"), null);
  assert.equal(isN2SystemSlotPath("n2system-v1/common.json"), false);
  assert.equal(isN2SystemSlotPath("common/val.npf"), false);
  assert.equal(isN2SystemSlotPath("n2system-v1/0001/thum.npf"), false);

  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/0001.json", makeSlotBytes(1)), true);
  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/9998.json", makeSlotBytes(9998)), true);
  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/9999.json", makeSlotBytes(9999)), false);

  // Slot number mismatch, wrong schema/format, slot 0000, non-JSON, or truncated payload rejected.
  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/0001.json", makeSlotBytes(2)), false);
  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/0000.json", makeSlotBytes(0)), false);
  assert.equal(
    isN2SystemSlotPayload(
      "n2system-v1/slots/0001.json",
      encoder.encode(JSON.stringify({ format: "n2system-slot", schema: 2, slot: 1 })),
    ),
    false,
  );
  assert.equal(
    isN2SystemSlotPayload(
      "n2system-v1/slots/0001.json",
      encoder.encode(JSON.stringify({ format: "other", schema: 1, slot: 1 })),
    ),
    false,
  );
  assert.equal(isN2SystemSlotPayload("n2system-v1/slots/0001.json", encoder.encode("{}")), false);
  assert.equal(
    isN2SystemSlotPayload("n2system-v1/slots/0001.json", new Uint8Array([0, 1, 2, 3, 4, 5, 6, 7])),
    false,
  );
});

test("N2SystemSaveStore prevents sync storms from common.json / val.npf / WriteFile and flushes cleanly on exit", () => {
  const store = new N2SystemSaveStore("n2-game-digest");

  // Save(0), transient auto-suspend Save(9999), thum.npf, and WriteFile before any
  // real progress slot (0001..9998) must NOT create progress or trigger sync.
  store.write("n2system-v1/common.json", encoder.encode('{"flags":{"read":1}}'));
  store.write("common/val.npf", new Uint8Array([0x01, 0x02, 0x03]));
  store.write("n2system-v1/slots/9999.json", makeSlotBytes(9999));
  store.write("n2system-v1/0001/thum.npf", new Uint8Array([0x89, 0x50, 0x4e, 0x47]));
  store.write("Config/User.cfg", encoder.encode("vol=80"));
  assert.equal(store.status().progress, false);
  assert.equal(store.status().changed, false);
  assert.throws(() => store.export(), /N2SYSTEM_NO_SAVE/);

  // Real progress slot write (Save(1)) enables progress and triggers sync once.
  store.write("N2System-V1/Slots/0001.JSON", makeSlotBytes(1));
  const s1 = store.status();
  assert.equal(s1.progress, true);
  assert.equal(s1.changed, true);

  const exp1 = store.export();
  assert.equal(exp1.snapshot.format, SAVE_FORMAT);
  assert.equal(exp1.screenshotUnchanged, false);
  assert.deepEqual(
    exp1.snapshot.files.map((f) => f.path),
    [
      "common/val.npf",
      "config/user.cfg",
      "n2system-v1/0001/thum.npf",
      "n2system-v1/common.json",
      "n2system-v1/slots/0001.json",
      "n2system-v1/slots/9999.json",
    ],
  );
  store.acknowledge(exp1.revision);
  assert.equal(store.status().changed, false);

  // Repeated Save(0) / Save(9999) / dialogue read-mark / config writes must NOT trigger mid-session sync.
  store.write("n2system-v1/common.json", encoder.encode('{"flags":{"read":2}}'));
  store.write("n2system-v1/slots/9999.json", makeSlotBytes(9999, { chapter: "ch02" }));
  store.write("common/val.npf", new Uint8Array([0x01, 0x02, 0x04]));
  store.write("config/user.cfg", encoder.encode("vol=75"));
  assert.equal(store.status().changed, false);

  // Session exit flush triggers one sync with screenshotUnchanged: true!
  assert.equal(store.flushPendingGlobal(), true);
  assert.equal(store.status().changed, true);
  const exp2 = store.export();
  assert.equal(exp2.screenshotUnchanged, true);
  assert.equal(exp2.thumbnail, undefined);

  // Round-trip restore validates snapshot and preserves progress.
  const restored = new N2SystemSaveStore("n2-game-digest", exp2.snapshot);
  assert.equal(restored.status().progress, true);
  assert.equal(restored.status().changed, false);

  // Deleting the only slot clears progress cleanly.
  assert.equal(restored.remove("n2system-v1/slots/0001.json"), true);
  assert.equal(restored.status().progress, false);
  assert.throws(() => restored.export(), /N2SYSTEM_NO_SAVE/);
});

test("N2System bridge error prefixes and textHook cloning without neutering caller buffer", async () => {
  assert.throws(() => normalizeTextHook(new Uint8Array(0)), /N2SYSTEM_TEXT_HOOK_INVALID/);
  assert.throws(() => normalizeOverlayRoots("../escape"), /N2SYSTEM_OVERLAY_ROOT_INVALID/);
  assert.throws(
    () =>
      readDirectChunked(
        { fileId: 1, reader: { readInto: () => 2 } },
        0,
        new Uint8Array(8),
        8,
        "N2SYSTEM",
      ),
    /N2SYSTEM_DIRECT_READ_FAILED/,
  );

  const savedIsolated = Object.getOwnPropertyDescriptor(globalThis, "crossOriginIsolated");
  const savedWorker = globalThis.Worker;
  const savedFetch = globalThis.fetch;
  const posted = [];
  class FakeWorker {
    constructor() {
      this.onmessage = null;
      this.onerror = null;
    }
    postMessage(msg, transfer) {
      posted.push({ msg, transfer });
      if (msg.type === "start") {
        queueMicrotask(() => {
          this.onmessage?.({
            data: { type: "started", frames: 1, progress: false, revision: "0", changed: false },
          });
        });
      }
    }
    terminate() {}
  }
  Object.defineProperty(globalThis, "crossOriginIsolated", { value: true, configurable: true });
  globalThis.Worker = FakeWorker;
  globalThis.fetch = async () => ({
    ok: true,
    arrayBuffer: async () => new Uint8Array([1, 2]).buffer,
  });

  const fakeCanvas = {
    width: 800,
    height: 600,
    style: {},
    parentElement: null,
    ownerDocument: {
      defaultView: {
        addEventListener: () => {},
        removeEventListener: () => {},
      },
      activeElement: null,
    },
    transferControlToOffscreen: () => ({ id: "offscreen" }),
    addEventListener: () => {},
    removeEventListener: () => {},
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 800, height: 600 }),
  };

  try {
    const callerHook = new Uint8Array([82, 84, 88, 84, 84, 72, 75, 49]);
    const handle = await create({
      canvas: fakeCanvas,
      files: [{ path: "nss.npa", sizeBytes: 128 }],
      readFile: async () => new Uint8Array(0),
      workerURL: "https://example.test/n2system-worker.mjs",
      wasmURL: "https://example.test/n2system_bg.wasm",
      fontURL: "https://example.test/font.ttf",
      identity: "n2-test",
      textHook: callerHook,
    });
    const startPost = posted.find((entry) => entry.msg.type === "start");
    assert.ok(startPost);
    assert.ok(startPost.msg.textHook instanceof ArrayBuffer);
    assert.notEqual(startPost.msg.textHook, callerHook.buffer);
    assert.ok(startPost.transfer.includes(startPost.msg.textHook));
    assert.equal(callerHook.byteLength, 8);
    await handle.close();
  } finally {
    if (savedIsolated) {
      Object.defineProperty(globalThis, "crossOriginIsolated", savedIsolated);
    } else {
      delete globalThis.crossOriginIsolated;
    }
    globalThis.Worker = savedWorker;
    globalThis.fetch = savedFetch;
  }
});
