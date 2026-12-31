// SPDX-License-Identifier: MPL-2.0
// Backwards-compatible QLIE SaveStore facade re-exporting `qlie-save-policy.mjs`
// and `save-store-base.mjs` for existing unit tests and imports.

import { normalizeSavePath as baseNormalizeSavePath } from "./save-store-base.mjs";
export {
  QlieSaveStore as SaveStore,
  SAVE_FORMAT,
  decodedMaximum,
  extractImosaveThumbnail,
  isImosavePayload,
  maximum,
  qlieSavePolicy,
} from "./qlie-save-policy.mjs";

export function normalizeSavePath(raw, options = {}) {
  return baseNormalizeSavePath(raw, { errorPrefix: "QLIE", ...options });
}
