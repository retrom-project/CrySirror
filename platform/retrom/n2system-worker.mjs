// SPDX-License-Identifier: MPL-2.0
// Retrom N2System Web Worker entrypoint.

import init, { N2SystemWebEngine } from "../../build/retrom/pkg-n2system/crysirror_n2system_web.js";
import { n2systemSavePolicy } from "./n2system-save-policy.mjs";
import { installRetromCrySirrorWorker } from "./worker-core.mjs";

installRetromCrySirrorWorker({
  initWasm: init,
  EngineClass: N2SystemWebEngine,
  errorPrefix: "N2SYSTEM",
  savePolicy: n2systemSavePolicy,
  buildConfigJson: (message) =>
    JSON.stringify({
      textEncoding: message.textEncoding ?? "auto",
      overlayRoots: Array.isArray(message.overlayRoots) ? message.overlayRoots : [],
      preferWebgl2: Boolean(message.preferWebgl2),
      videoMode: message.videoMode ?? "original",
    }),
});
