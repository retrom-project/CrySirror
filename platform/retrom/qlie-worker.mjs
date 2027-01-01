// SPDX-License-Identifier: MPL-2.0
// Retrom QLIE Web Worker entrypoint.

import init, { QlieWebEngine } from "../../build/retrom/pkg-qlie/crysirror_qlie_web.js";
import { qlieSavePolicy } from "./qlie-save-policy.mjs";
import { installRetromCrySirrorWorker } from "./worker-core.mjs";

installRetromCrySirrorWorker({
  initWasm: init,
  EngineClass: QlieWebEngine,
  errorPrefix: "QLIE",
  savePolicy: qlieSavePolicy,
  buildConfigJson: (message) =>
    JSON.stringify({
      textEncoding: message.textEncoding ?? "auto",
      overlayRoots: Array.isArray(message.overlayRoots) ? message.overlayRoots : [],
      gbkWrappers: message.gbkWrappers,
      relaxedRuby: message.relaxedRuby,
      preferWebgl2: Boolean(message.preferWebgl2),
      videoMode: message.videoMode ?? "original",
    }),
});
