// SPDX-License-Identifier: MPL-2.0
// Retrom N2System host bridge (`n2system-host-v1`).
// Registers `window.retromN2System = Object.freeze({ abi: "n2system-host-v1", create })`.

import {
  applyCanvasVideoMode,
  createRetromCrySirrorBridge,
  isRuntimeMetadataPath,
  isToolExe,
  isUnderAnyOverlayRoot,
} from "./bridge-core.mjs";

export const abi = "n2system-host-v1";

export function syncPriority(path, overlayRoots = []) {
  const lower = path.replaceAll("\\", "/").toLowerCase();
  const base = lower.slice(lower.lastIndexOf("/") + 1);
  // Tier 0: Nitroplus archives + non-tool executables/DLLs (for PE key extraction & mounting).
  if (base.endsWith(".npa") || base.endsWith(".npk") || base.endsWith(".pak")) return 0;
  if ((base.endsWith(".exe") || base.endsWith(".dll")) && !isToolExe(base)) return 0;
  // Tier 1: Active overlay files (excluding inactive .retrom/).
  if (isUnderAnyOverlayRoot(lower, overlayRoots)) return 1;
  // Tier 2: Loose scripts & configuration files.
  if (
    base.endsWith(".nss") ||
    base.endsWith(".nsb") ||
    base.endsWith(".map") ||
    base.endsWith(".ini") ||
    base.endsWith(".txt") ||
    base.endsWith(".json")
  ) {
    return 2;
  }
  // Tier 3: Loose media & fonts.
  if (
    base.endsWith(".ngs") ||
    base.endsWith(".ogv") ||
    base.endsWith(".mpg") ||
    base.endsWith(".mpeg") ||
    base.endsWith(".wmv") ||
    base.endsWith(".ogg") ||
    base.endsWith(".wav") ||
    base.endsWith(".mp3") ||
    base.endsWith(".flac") ||
    base.endsWith(".png") ||
    base.endsWith(".jpg") ||
    base.endsWith(".jpeg") ||
    base.endsWith(".bmp") ||
    base.endsWith(".tga") ||
    base.endsWith(".dds") ||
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
  coreId: "n2system",
  errorPrefix: "N2SYSTEM",
  workerName: "Retrom N2System",
  syncPriority,
});

export const { create, normalizeOverlayRoots, normalizeTextHook, openDirectSyncGroups } = bridge;
export { applyCanvasVideoMode, isRuntimeMetadataPath, isUnderAnyOverlayRoot };

if (typeof globalThis !== "undefined") {
  globalThis.retromN2System = Object.freeze({ abi, create });
}
