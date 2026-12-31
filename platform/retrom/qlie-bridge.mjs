// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE host bridge (`qlie-host-v1`).
// Registers `window.retromQlie = Object.freeze({ abi: "qlie-host-v1", create })`.

import {
  applyCanvasVideoMode,
  createRetromCrySirrorBridge,
  isRuntimeMetadataPath,
  isToolExe,
  isUnderAnyOverlayRoot,
} from "./bridge-core.mjs";

export const abi = "qlie-host-v1";

export function syncPriority(path, overlayRoots = []) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  const base = lower.slice(lower.lastIndexOf("/") + 1);
  if (base === "uninstalldata.pack") return 5;
  if (base.endsWith(".pack") || base.endsWith(".evb") || base.endsWith(".fkey")) return 0;
  if (base.endsWith(".exe") && !isToolExe(base)) return 0;
  if (isUnderAnyOverlayRoot(lower, overlayRoots)) return 1;
  if (
    base.endsWith(".s") ||
    base.endsWith(".txt") ||
    base.endsWith(".dat") ||
    base.endsWith(".json")
  ) {
    return 2;
  }
  if (
    base.endsWith(".ogv") ||
    base.endsWith(".m") ||
    base.endsWith(".ogg") ||
    base.endsWith(".wav") ||
    base.endsWith(".png") ||
    base.endsWith(".bmp") ||
    base.endsWith(".jpg") ||
    base.endsWith(".jpeg") ||
    base.endsWith(".ttf") ||
    base.endsWith(".otf") ||
    base.endsWith(".ttc")
  ) {
    return 3;
  }
  return 4;
}

const bridge = createRetromCrySirrorBridge({
  abi,
  coreId: "qlie",
  errorPrefix: "QLIE",
  workerName: "Retrom QLIE",
  syncPriority,
  buildStartPayload: (options) => ({
    gbkWrappers: options.gbkWrappers,
    relaxedRuby: options.relaxedRuby,
  }),
});

export const { create, normalizeOverlayRoots, normalizeTextHook, openDirectSyncGroups } = bridge;
export { applyCanvasVideoMode, isRuntimeMetadataPath, isUnderAnyOverlayRoot };

if (typeof globalThis !== "undefined") {
  globalThis.retromQlie = Object.freeze({ abi, create });
}
