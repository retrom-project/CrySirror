// SPDX-License-Identifier: MPL-2.0
//! Browser-scoped desktop provider shared across Retrom CrySirror web cores.
//! Handles in-canvas FileDialog prompts asynchronously via host callbacks,
//! provides an in-memory clipboard, and never calls blocking browser dialogs.
use crysirror_core::{
    Error, Result,
    path::{Mount, VfsPath},
    service::{
        DesktopDialogKind, DesktopPath, DesktopProvider, DesktopRequest, DesktopRequestJob,
        DesktopRequestState, DesktopResponse,
    },
    state::ClientId,
};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = retromOpenFileDialog)]
    fn js_open_file_dialog(id: u32, request_json: &str);
}

#[derive(Serialize)]
struct DialogPayload {
    id: u32,
    kind: &'static str,
    title: String,
    default_name: String,
    initial: Option<String>,
    filters: Vec<DialogFilterPayload>,
}

#[derive(Serialize)]
struct DialogFilterPayload {
    label: String,
    extension: String,
}

struct ReadyJob(Option<DesktopResponse>);

impl DesktopRequestJob for ReadyJob {
    fn poll(&mut self) -> Result<DesktopRequestState> {
        Ok(DesktopRequestState::Ready(
            self.0
                .clone()
                .ok_or(Error::Invalid("desktop job response consumed"))?,
        ))
    }
}

struct PendingDialogJob {
    id: u32,
    replies: Arc<Mutex<BTreeMap<u32, Option<DesktopPath>>>>,
}

impl Drop for PendingDialogJob {
    fn drop(&mut self) {
        if let Ok(mut map) = self.replies.lock() {
            map.remove(&self.id);
        }
    }
}

impl DesktopRequestJob for PendingDialogJob {
    fn poll(&mut self) -> Result<DesktopRequestState> {
        let mut map = self
            .replies
            .lock()
            .map_err(|_| Error::Io("desktop dialog lock".into()))?;
        if let Some(selection) = map.remove(&self.id) {
            Ok(DesktopRequestState::Ready(DesktopResponse::Selection(
                selection,
            )))
        } else {
            Ok(DesktopRequestState::Pending)
        }
    }
}

pub struct WebDesktopProvider {
    next_dialog_id: AtomicU32,
    clipboard: Mutex<String>,
    dialog_replies: Arc<Mutex<BTreeMap<u32, Option<DesktopPath>>>>,
    #[cfg(not(target_arch = "wasm32"))]
    opened_dialogs: Mutex<Vec<(u32, String)>>,
}

impl Default for WebDesktopProvider {
    fn default() -> Self {
        Self {
            next_dialog_id: AtomicU32::new(1),
            clipboard: Mutex::new(String::new()),
            dialog_replies: Arc::new(Mutex::new(BTreeMap::new())),
            #[cfg(not(target_arch = "wasm32"))]
            opened_dialogs: Mutex::new(Vec::new()),
        }
    }
}

impl WebDesktopProvider {
    /// Complete a pending in-canvas file dialog request from JS.
    /// `path == None` indicates user cancellation; `Some(rel)` selects a `Mount::Save` path.
    pub fn resolve_file_dialog(&self, id: u32, path: Option<String>) {
        let selection = path.and_then(|raw| {
            let trimmed = raw.trim().replace('\\', "/");
            if trimmed.is_empty() {
                return Some(DesktopPath {
                    mount: Mount::Save,
                    relative: String::new(),
                });
            }
            let normalized = VfsPath::new(Mount::Save, &trimmed).ok()?;
            Some(DesktopPath {
                mount: Mount::Save,
                relative: normalized.relative().to_owned(),
            })
        });
        if let Ok(mut map) = self.dialog_replies.lock() {
            map.insert(id, selection);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_opened_dialogs(&self) -> Vec<(u32, String)> {
        std::mem::take(&mut *self.opened_dialogs.lock().unwrap())
    }
}

impl DesktopProvider for WebDesktopProvider {
    fn begin(
        &self,
        _client: ClientId,
        request: DesktopRequest,
    ) -> Result<Box<dyn DesktopRequestJob>> {
        request.validate()?;
        match request {
            DesktopRequest::ClipboardWrite { text } => {
                *self
                    .clipboard
                    .lock()
                    .map_err(|_| Error::Io("clipboard lock".into()))? = text;
                Ok(Box::new(ReadyJob(Some(DesktopResponse::ClipboardWritten))))
            }
            DesktopRequest::ClipboardClear => {
                self.clipboard
                    .lock()
                    .map_err(|_| Error::Io("clipboard lock".into()))?
                    .clear();
                Ok(Box::new(ReadyJob(Some(DesktopResponse::ClipboardWritten))))
            }
            DesktopRequest::ClipboardRead => {
                let text = self
                    .clipboard
                    .lock()
                    .map_err(|_| Error::Io("clipboard lock".into()))?
                    .clone();
                Ok(Box::new(ReadyJob(Some(DesktopResponse::Text(text)))))
            }
            DesktopRequest::ClipboardImage { .. } => {
                Ok(Box::new(ReadyJob(Some(DesktopResponse::ClipboardWritten))))
            }
            DesktopRequest::WallpaperImage { .. } => {
                Ok(Box::new(ReadyJob(Some(DesktopResponse::WallpaperChanged))))
            }
            DesktopRequest::PulseDisplayActivity => Ok(Box::new(ReadyJob(Some(
                DesktopResponse::DisplayActivityPulsed,
            )))),
            DesktopRequest::OpenUrl { .. } => {
                // Browser sandbox never pops external URLs automatically.
                Ok(Box::new(ReadyJob(Some(DesktopResponse::Opened))))
            }
            DesktopRequest::UserName => Ok(Box::new(ReadyJob(Some(DesktopResponse::Text(
                "Player".into(),
            ))))),
            DesktopRequest::ComputerName => Ok(Box::new(ReadyJob(Some(DesktopResponse::Text(
                "Retrom".into(),
            ))))),
            DesktopRequest::SpecialFolder { .. } => Ok(Box::new(ReadyJob(Some(
                DesktopResponse::SpecialFolder(Some(DesktopPath {
                    mount: Mount::Save,
                    relative: String::new(),
                })),
            )))),
            DesktopRequest::InputMethod { .. } => {
                Err(Error::Unsupported("input method handled by TextInputBroker"))
            }
            DesktopRequest::FileDialog {
                kind,
                title,
                initial,
                default_name,
                filters,
                ..
            } => {
                let id = self.next_dialog_id.fetch_add(1, Ordering::Relaxed);
                let payload = DialogPayload {
                    id,
                    kind: match kind {
                        DesktopDialogKind::OpenFile => "open",
                        DesktopDialogKind::SaveFile => "save",
                        DesktopDialogKind::Folder => "folder",
                    },
                    title,
                    default_name,
                    initial: initial.map(|p| p.relative),
                    filters: filters
                        .into_iter()
                        .map(|f| DialogFilterPayload {
                            label: f.label,
                            extension: f.extension,
                        })
                        .collect(),
                };
                let json = serde_json::to_string(&payload)
                    .map_err(|e| Error::Io(format!("serialize file dialog: {e}")))?;
                #[cfg(target_arch = "wasm32")]
                {
                    js_open_file_dialog(id, &json);
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    self.opened_dialogs.lock().unwrap().push((id, json));
                }
                Ok(Box::new(PendingDialogJob {
                    id,
                    replies: self.dialog_replies.clone(),
                }))
            }
        }
    }
}
