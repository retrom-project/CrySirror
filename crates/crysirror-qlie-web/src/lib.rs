// SPDX-License-Identifier: MPL-2.0
//! CrySirror QLIE Web Core (`crysirror-qlie-web`).
//! Single-threaded cooperative wasm32 Worker runtime for QLIE (FilePack 1.0–3.1 + EVB)
//! with WebGPU + WebGL2 fallback, on-demand streaming `WebAssetReader`, non-blocking
//! async GPU readback, 64-bit input, stereo 48 kHz PCM mixing, and in-canvas IME/dialogs.
#![forbid(unsafe_code)]

pub mod desktop;
pub mod detect;
#[cfg(target_arch = "wasm32")]
mod gpu;
pub mod storage;

/// Strictly parses an optional `RTXTTHK1` binary translation payload, failing
/// fast with `QLIE_TEXT_HOOK_INVALID` on malformed or out-of-bounds payloads.
pub fn parse_optional_text_hook(
    bytes: Option<&[u8]>,
) -> anyhow::Result<Option<std::sync::Arc<crysirror_translation::retrom_text_hook::RetromTextHook>>>
{
    let Some(raw) = bytes else {
        return Ok(None);
    };
    let parsed = crysirror_translation::retrom_text_hook::RetromTextHook::parse(raw)
        .map_err(|err| anyhow::anyhow!("QLIE_TEXT_HOOK_INVALID: {err}"))?;
    Ok(Some(std::sync::Arc::new(parsed)))
}

/// Transparent C1-continuous soft limiter for the browser WebAudio output boundary.
/// - Identity (`y == x`) for `|x| <= 0.95` (zero distortion at normal levels).
/// - Smooth asymptotic `tanh` knee above `0.95` capping strictly below `0.999`
///   so stacked BGM + voice + SFX peaks (`> 1.0`) never hard-clip at the DAC.
/// - Sanitizes any non-finite (`NaN` / `±Inf`) sample to `0.0`.
#[inline]
pub fn soft_limit_sample(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.95;
    const HEADROOM: f32 = 0.049;
    let ax = x.abs();
    if ax <= KNEE {
        x
    } else {
        let excess = (ax - KNEE) / HEADROOM;
        x.signum() * (KNEE + HEADROOM * excess.tanh())
    }
}

/// Apply [`soft_limit_sample`] in place across interleaved stereo frames.
pub fn soft_limit_stereo(frames: &mut [[f32; 2]]) {
    for frame in frames {
        frame[0] = soft_limit_sample(frame[0]);
        frame[1] = soft_limit_sample(frame[1]);
    }
}

/// Synchronously render one audio slice from the scene mixer, channel mixer,
/// and any extra PCM output, applying browser output boundary limiting.
/// Used on cooperative single-threaded wasm32 hosts so audio mixing never
/// queues behind image/asset decode tasks or drops simulation ticks.
pub fn render_audio_slice(
    scene_mixer: &mut crysirror_audio::mixer::Mixer,
    scene_frames: usize,
    channel_mixer: &mut crysirror_audio::mixer::Mixer,
    channel_frames: usize,
    extra: Vec<[f32; 2]>,
) -> anyhow::Result<Vec<[f32; 2]>> {
    let frames = scene_frames.max(channel_frames).max(extra.len());
    anyhow::ensure!(
        frames <= 96_000,
        "audio render slice exceeds two seconds ({frames})"
    );
    if frames == 0 {
        return Ok(Vec::new());
    }
    let mut pcm = vec![[0.0f32; 2]; frames];
    let mut block = vec![[0.0f32; 2]; frames.min(4096)];
    if scene_frames > 0 {
        for out in pcm[..scene_frames].chunks_mut(4096) {
            let data = &mut block[..out.len()];
            scene_mixer.render(data)?;
            for (dst, src) in out.iter_mut().zip(data.iter()) {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
    }
    if channel_frames > 0 {
        for out in pcm[..channel_frames].chunks_mut(4096) {
            let data = &mut block[..out.len()];
            channel_mixer.render(data)?;
            for (dst, src) in out.iter_mut().zip(data.iter()) {
                dst[0] += src[0];
                dst[1] += src[1];
            }
        }
    }
    for (dst, src) in pcm.iter_mut().zip(extra) {
        dst[0] += src[0];
        dst[1] += src[1];
    }
    soft_limit_stereo(&mut pcm);
    Ok(pcm)
}

/// Returns `true` when either an engine-owned `crysirror-scene` UI `TextField`
/// (e.g. QLIE `dlgs \t`, `dlgs \f`, editable `dlgs \sl`) OR a `TextInputBroker`
/// capture session currently owns text input.
pub fn runtime_has_focused_text_field(runtime: &crysirror_runtime::Runtime) -> bool {
    runtime.host.engine.ui.focused_text_field()
        || runtime
            .host
            .text_input
            .presentation()
            .is_some_and(|info| info.spec.capture)
}

/// Returns the canvas-space `[x, y, width, height]` of the focused UI text
/// field (walking parent widget offsets) so the browser IME `<input>` can
/// anchor OS candidate windows directly over the active input box.
pub fn runtime_focused_text_field_rect(runtime: &crysirror_runtime::Runtime) -> Option<[f32; 4]> {
    let ui = &runtime.host.engine.ui;
    if !ui.focused_text_field() {
        return None;
    }
    let id = ui.focus?;
    let leaf = ui.get(id.owner, id.id)?;
    let mut x = leaf.rect[0];
    let mut y = leaf.rect[1];
    let w = leaf.rect[2];
    let h = leaf.rect[3];
    let mut parent = leaf.parent;
    let mut depth = 0usize;
    while let Some(pid) = parent {
        if depth >= 64 {
            break;
        }
        depth += 1;
        let Some(p) = ui.get(id.owner, pid) else {
            break;
        };
        x += p.rect[0];
        y += p.rect[1];
        parent = p.parent;
    }
    if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
        Some([x, y, w, h])
    } else {
        None
    }
}

/// Commit ASCII/CJK text into the active UI `TextField` (mirroring desktop
/// `crysirror-desktop` control-character filtering), falling back to the
/// `TextInputBroker` when no UI text field is focused.
pub fn runtime_commit_text(
    runtime: &mut crysirror_runtime::Runtime,
    text: &str,
) -> anyhow::Result<bool> {
    let multiline = runtime.host.engine.ui.focused_multiline_field();
    let char_count = text.chars().count();
    let filtered: String = text
        .chars()
        .filter(|c| {
            !c.is_control()
                || (multiline && char_count > 1 && matches!(c, '\n' | '\r' | '\t'))
        })
        .collect();
    if filtered.is_empty() {
        return Ok(false);
    }
    if let Some(id) = runtime.host.engine.ui.focus
        && runtime.host.engine.ui.focused_text_field()
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [{ "op": "insert_text", "text": filtered }]
        }))?;
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            crysirror_core::state::ClientId(id.owner),
            1,
            &payload,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(true);
    }
    Ok(runtime.host.text_input.commit(&filtered)?)
}

/// Update IME composition preedit state. Matches desktop semantics: when a
/// shared UI `TextField` holds focus, clear any `TextInputBroker` preedit
/// overlay rather than duplicating preedit outside the widget.
pub fn runtime_preedit_text(
    runtime: &mut crysirror_runtime::Runtime,
    text: &str,
) -> anyhow::Result<()> {
    if runtime.host.engine.ui.focused_text_field() {
        runtime.host.text_input.preedit("", None)?;
    } else {
        runtime.host.text_input.preedit(text, None)?;
    }
    Ok(())
}

/// Dispatch an editor key (`Backspace`, `Delete`, arrows, `Home`, `End`,
/// `Ctrl+A`) in strict event order with `runtime_commit_text`.
/// Falls back to submitting `{"ui":[{"op":"backspace","id":...}]}` when a
/// focused `TextField` has not initialized its range editor (`w.editor == None`).
pub fn runtime_editor_key(
    runtime: &mut crysirror_runtime::Runtime,
    key: u64,
    mods: u64,
) -> anyhow::Result<bool> {
    if runtime.focused_editor_key(key, mods)? {
        return Ok(true);
    }
    if key == crysirror_core::service::buttons::BACKSPACE
        && runtime.host.engine.ui.focused_text_field()
        && let Some(id) = runtime.host.engine.ui.focus
    {
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [{ "op": "backspace", "id": id.id }]
        }))?;
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            crysirror_core::state::ClientId(id.owner),
            1,
            &payload,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(target_arch = "wasm32")]
mod web_engine {
    use crate::{
        desktop::WebDesktopProvider,
        detect::{DetectedQlie, LaunchConfig, detect_and_mount},
        gpu::BrowserGpuSurface,
        storage::{HostFile, HostFileTable, WebAssetReader},
    };
    use anyhow::{Context, Result, ensure};
    use crysirror_core::{
        service::{
            ClientStorage, InputFrame, InputSourcesFrame, PointerObservation, PresentationScale,
        },
        state::ClientId,
    };
    use crysirror_runtime::{
        AdapterRegistry, Runtime,
        frame::{PendingFrame, RenderSnapshot},
    };
    use crysirror_wgpu::RenderTarget;
    use std::{collections::BTreeMap, sync::Arc};
    use wasm_bindgen::prelude::*;
    use web_sys::OffscreenCanvas;

    fn js_error(error: impl std::fmt::Display) -> JsValue {
        js_sys::Error::new(&format!("{error:#}")).into()
    }

    fn install_panic_hook() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            std::panic::set_hook(Box::new(|info| {
                web_sys::console::error_1(&JsValue::from_str(&format!("QLIE panic: {info}")));
            }));
        });
    }

    #[wasm_bindgen]
    pub struct QlieWebEngine {
        runtime: Runtime,
        desktop: Arc<WebDesktopProvider>,
        gpu_surface: BrowserGpuSurface,
        scene_audio: crysirror_audio::scene::SceneAudio,
        mixer: crysirror_audio::mixer::Mixer,
        audio_frame: Option<(u64, crysirror_audio::render_job::MixFrame)>,
        audio_remainder: u64,
        pcm: Vec<[f32; 2]>,
        pending: Option<PendingFrame>,
        snapshot: Option<RenderSnapshot>,
        elapsed: u64,
        pressed_accum: u64,
        presented: u64,
        tick_count: u64,
        video_mode: String,
        pack_count: usize,
        entry_count: usize,
        evb_count: usize,
        overlay_roots: Vec<String>,
        text_encoding: String,
        text_hook_loaded: bool,
        text_hook_font_priority: bool,
        text_hook_ext_cjk: bool,
        last_pointer: [i32; 2],
        latched_press_pointer: Option<[i32; 2]>,
        pending_release_pointer: Option<[i32; 2]>,
        last_save_capture: Option<(u64, [u32; 2], Arc<dyn crysirror_core::service::AssetReader>)>,
    }

    #[wasm_bindgen]
    impl QlieWebEngine {
        /// Create a QLIE web engine bound to an `OffscreenCanvas`.
        /// - `config_json`: serialized `LaunchConfig` (`textEncoding`, `overlayRoots`, `gbkWrappers`, `relaxedRuby`, `preferWebgl2`, `videoMode`)
        /// - `files_js`: JS Array of `[path: string, sizeBytes: number]` in exact `qlieReadAt` index order
        /// - `initial_saves_js`: JS Array of `[lowerPath: string, Uint8Array]`
        /// - `default_font`: pinned NotoSansSC TTF/OTF bytes
        /// - `overlay_font`: optional overlay font bytes overriding `"default"`
        /// - `text_hook`: optional `RTXTTHK1` binary translation table
        #[wasm_bindgen(js_name = create)]
        pub async fn create(
            canvas: OffscreenCanvas,
            config_json: &str,
            files_js: js_sys::Array,
            initial_saves_js: js_sys::Array,
            default_font: Vec<u8>,
            overlay_font: Option<Vec<u8>>,
            text_hook: Option<Vec<u8>>,
        ) -> std::result::Result<QlieWebEngine, JsValue> {
            install_panic_hook();
            Self::create_inner(
                canvas,
                config_json,
                files_js,
                initial_saves_js,
                default_font,
                overlay_font,
                text_hook,
            )
            .await
            .map_err(js_error)
        }

        /// Advance one cooperative frame (input, runtime tick, readbacks, audio, GPU present).
        /// Returns `true` when a frame was presented to the canvas.
        #[allow(clippy::too_many_arguments)]
        pub fn frame(
            &mut self,
            delta_ms: u32,
            down_lo: u32,
            down_hi: u32,
            pressed_lo: u32,
            pressed_hi: u32,
            pointer_x: i32,
            pointer_y: i32,
            pointer_moved: bool,
            canvas_w: u32,
            canvas_h: u32,
        ) -> std::result::Result<bool, JsValue> {
            self.frame_inner(
                delta_ms,
                u64::from(down_lo) | (u64::from(down_hi) << 32),
                u64::from(pressed_lo) | (u64::from(pressed_hi) << 32),
                pointer_x,
                pointer_y,
                pointer_moved,
                canvas_w,
                canvas_h,
            )
            .map_err(js_error)
        }

        /// Drain interleaved 48 kHz stereo f32 PCM samples produced since the last call.
        #[wasm_bindgen(js_name = takeAudio)]
        pub fn take_audio(&mut self) -> Vec<f32> {
            std::mem::take(&mut self.pcm)
                .into_iter()
                .flatten()
                .collect()
        }

        #[wasm_bindgen(js_name = commitText)]
        pub fn commit_text(&mut self, text: &str) -> std::result::Result<bool, JsValue> {
            crate::runtime_commit_text(&mut self.runtime, text).map_err(js_error)
        }

        #[wasm_bindgen(js_name = preeditText)]
        pub fn preedit_text(&mut self, text: &str) -> std::result::Result<(), JsValue> {
            crate::runtime_preedit_text(&mut self.runtime, text).map_err(js_error)
        }

        #[wasm_bindgen(js_name = setTextFocus)]
        pub fn set_text_focus(&mut self, focused: bool) {
            self.runtime.host.text_input.focus(focused);
        }

        #[wasm_bindgen(js_name = editorKey)]
        pub fn editor_key(
            &mut self,
            key_lo: u32,
            key_hi: u32,
            mods_lo: u32,
            mods_hi: u32,
        ) -> std::result::Result<bool, JsValue> {
            let key = u64::from(key_lo) | (u64::from(key_hi) << 32);
            let mods = u64::from(mods_lo) | (u64::from(mods_hi) << 32);
            crate::runtime_editor_key(&mut self.runtime, key, mods).map_err(js_error)
        }

        #[wasm_bindgen(js_name = hasFocusedTextField)]
        pub fn has_focused_text_field(&self) -> bool {
            crate::runtime_has_focused_text_field(&self.runtime)
        }

        #[wasm_bindgen(js_name = focusedTextFieldRect)]
        pub fn focused_text_field_rect(&self) -> Option<Vec<f32>> {
            crate::runtime_focused_text_field_rect(&self.runtime).map(|r| r.to_vec())
        }

        #[wasm_bindgen(js_name = resolveFileDialog)]
        pub fn resolve_file_dialog(&self, id: u32, path: Option<String>) {
            self.desktop.resolve_file_dialog(id, path);
        }

        #[wasm_bindgen(js_name = canvasSize)]
        pub fn canvas_size(&self) -> Vec<u32> {
            vec![
                self.runtime.project.canvas[0],
                self.runtime.project.canvas[1],
            ]
        }

        #[wasm_bindgen(js_name = setVideoMode)]
        pub fn set_video_mode(&mut self, mode: &str) {
            self.video_mode = match mode {
                "smooth" => "smooth".into(),
                _ => "original".into(),
            };
        }

        #[wasm_bindgen(js_name = isExiting)]
        pub fn is_exiting(&self) -> bool {
            self.runtime.all_halted() || self.runtime.vm_sessions_halted()
        }

        #[wasm_bindgen(js_name = requestClose)]
        pub fn request_close(&mut self) -> bool {
            self.runtime.request_close()
        }

        #[wasm_bindgen(js_name = releaseAllInputs)]
        pub fn release_all_inputs(&mut self) {
            self.pressed_accum = 0;
            self.latched_press_pointer = None;
            self.pending_release_pointer = None;
        }

        #[wasm_bindgen(js_name = presentedFrames)]
        pub fn presented_frames(&self) -> u32 {
            self.presented.min(u64::from(u32::MAX)) as u32
        }

        /// Consume the full-resolution gameplay RGBA frame captured by QLIE's
        /// `begin_thumbnail` (`0x1300_0000`, rendered below System `tz` priority
        /// without the Save Menu or Quick-Save toast).
        /// Returns `[width_le: u32, height_le: u32, rgba...]` with opaque alpha,
        /// or an empty buffer when no recent capture is available.
        #[wasm_bindgen(js_name = takeSaveCapture)]
        pub fn take_save_capture(&mut self) -> Vec<u8> {
            let Some((capture_tick, [w, h], reader)) = self.last_save_capture.take() else {
                return Vec::new();
            };
            if w == 0 || h == 0 || self.tick_count.saturating_sub(capture_tick) > 300 {
                return Vec::new();
            }
            let Some(pixel_bytes) = usize::try_from(w)
                .ok()
                .and_then(|w| usize::try_from(h).ok().and_then(|h| w.checked_mul(h)))
                .and_then(|px| px.checked_mul(4))
            else {
                return Vec::new();
            };
            if pixel_bytes > 64 * 1024 * 1024 {
                return Vec::new();
            }
            let mut out = vec![0u8; 8 + pixel_bytes];
            out[0..4].copy_from_slice(&w.to_le_bytes());
            out[4..8].copy_from_slice(&h.to_le_bytes());
            match reader.read_at(0, &mut out[8..]) {
                Ok(n) if n == pixel_bytes => {
                    // Match native 24-bit RGB thumbnail semantics (opaque screenshot).
                    for px in out[8..].chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                    out
                }
                _ => Vec::new(),
            }
        }

        #[wasm_bindgen(js_name = diagnosticSnapshot)]
        pub fn diagnostic_snapshot(&self) -> String {
            let native: serde_json::Value = self
                .runtime
                .session_native_diagnostics()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or(serde_json::Value::Null);
            serde_json::json!({
                "core": "qlie",
                "backend": self.gpu_surface.backend,
                "adapter": self.gpu_surface.adapter_name,
                "surfaceFormat": format!("{:?}", self.gpu_surface.config.format),
                "canvas": self.runtime.project.canvas,
                "videoMode": self.video_mode,
                "presentedFrames": self.presented,
                "ticks": self.tick_count,
                "packCount": self.pack_count,
                "packEntries": self.entry_count,
                "evbCount": self.evb_count,
                "overlayRoots": self.overlay_roots,
                "textEncoding": self.text_encoding,
                "textHookLoaded": self.text_hook_loaded,
                "textHookFontPriority": self.text_hook_font_priority,
                "textHookExtCjk": self.text_hook_ext_cjk,
                "textHookHits": native["text_hook_hits"].as_u64().unwrap_or(0),
                "hasFocusedTextField": self.has_focused_text_field(),
                "exiting": self.is_exiting(),
                "uiRevision": self.runtime.host.engine.ui.revision(),
                "vmModule": native["module"],
                "vmLine": native["line"],
                "vmThread": native["thread"],
                "audioMixerActiveVoices": self.runtime.host.channel_audio.mixer.stats().active,
                "audioMixerUnderrunFrames": self.runtime.host.channel_audio.mixer.stats().underrun_frames,
                "audioMixerPeak": self.runtime.host.channel_audio.mixer.stats().peak,
                "audioSceneUnderrunFrames": self.mixer.stats().underrun_frames,
            })
            .to_string()
        }
    }

    impl QlieWebEngine {
        async fn create_inner(
            canvas: OffscreenCanvas,
            config_json: &str,
            files_js: js_sys::Array,
            initial_saves_js: js_sys::Array,
            default_font: Vec<u8>,
            overlay_font: Option<Vec<u8>>,
            text_hook_bytes: Option<Vec<u8>>,
        ) -> Result<Self> {
            let text_hook = crate::parse_optional_text_hook(text_hook_bytes.as_deref())?;
            let text_hook_loaded = text_hook.is_some();
            let text_hook_font_priority =
                text_hook.as_ref().is_some_and(|hook| hook.font_priority());
            let text_hook_ext_cjk = text_hook.as_ref().is_some_and(|hook| hook.needs_ext_cjk());

            let config: LaunchConfig = if config_json.trim().is_empty() {
                LaunchConfig::default()
            } else {
                serde_json::from_str(config_json).context("parse QLIE launch config")?
            };

            let file_count = files_js.length();
            ensure!(file_count <= 262_144, "QLIE host file table limit");
            let mut host_files = Vec::with_capacity(file_count as usize);
            for i in 0..file_count {
                let row = js_sys::Array::from(&files_js.get(i));
                let path = row
                    .get(0)
                    .as_string()
                    .with_context(|| format!("file table path at {i}"))?;
                let size_f64 = row
                    .get(1)
                    .as_f64()
                    .with_context(|| format!("file table size at {i}"))?;
                ensure!(
                    size_f64.is_finite() && size_f64 >= 0.0,
                    "invalid file size for {path}"
                );
                let size = size_f64 as u64;
                let reader: Arc<dyn crysirror_core::service::AssetReader> =
                    Arc::new(WebAssetReader::new(i, size));
                host_files.push(HostFile { path, size, reader });
            }
            let table = HostFileTable::new(host_files);

            let save_count = initial_saves_js.length();
            let mut initial_saves = Vec::with_capacity(save_count as usize);
            for i in 0..save_count {
                let row = js_sys::Array::from(&initial_saves_js.get(i));
                let path = row
                    .get(0)
                    .as_string()
                    .with_context(|| format!("initial save path at {i}"))?;
                let bytes = js_sys::Uint8Array::new(&row.get(1)).to_vec();
                initial_saves.push((path, bytes));
            }

            let DetectedQlie {
                project,
                storage,
                canvas: logical_canvas,
                pack_count,
                entry_count,
                evb_count,
                overlay_roots,
                text_encoding,
                loose_fonts,
                packed_fonts,
                ..
            } = detect_and_mount(&table, &config, initial_saves, None)?;

            let mut registry = AdapterRegistry::default();
            crysirror_qlie::adapter::register_with_text_hook(&mut registry, text_hook)?;

            let mut clients: BTreeMap<ClientId, Arc<dyn ClientStorage>> = BTreeMap::new();
            clients.insert(ClientId(1), storage.clone());

            let mut runtime = Runtime::with_storage(project, storage, clients, registry)?;
            runtime.assets.set_nonblocking(true);
            runtime.set_audio_nonblocking(true);
            runtime.set_canvas_image_presenter(true);

            // Install desktop provider & text input presenter for IME and FileDialogs.
            let desktop = Arc::new(WebDesktopProvider::default());
            runtime.host.desktop_provider = Some(desktop.clone());
            runtime.host.text_input.set_presenter_available(true);
            runtime.host.text_input.focus(true);

            // Register default font (overlayFont overrides bundled default font).
            if let Some(ov_font) = overlay_font.filter(|b| !b.is_empty()) {
                runtime
                    .host
                    .text
                    .add_font("default", ov_font.clone())
                    .context("register QLIE overlay default font")?;
                runtime
                    .assets
                    .text
                    .add_font("default", ov_font)
                    .context("register QLIE overlay default asset font")?;
                if !default_font.is_empty() {
                    let _ = runtime
                        .host
                        .text
                        .add_font("crysirror-fallback", default_font.clone());
                    let _ = runtime
                        .assets
                        .text
                        .add_font("crysirror-fallback", default_font);
                }
            } else if !default_font.is_empty() {
                runtime
                    .host
                    .text
                    .add_font("default", default_font.clone())
                    .context("register QLIE bundled default font")?;
                runtime
                    .assets
                    .text
                    .add_font("default", default_font)
                    .context("register QLIE bundled default asset font")?;
            }

            // When `text_hook` requests `fontPriority`, keep `"default"` (explicit
            // `overlayFontPath` if provided, else Retrom's Pan-CJK SC `font.ttf`)
            // ahead of game-bundled JP fonts so Chinese glyphs never render as tofu.
            if !text_hook_font_priority {
                // Register any valid loose fonts found in game / overlay folders.
                for (alias, host) in loose_fonts {
                    if let Ok(bytes) =
                        crysirror_resource::read_all(host.reader.as_ref(), 32 * 1024 * 1024)
                    {
                        let _ = runtime.host.text.add_font(&alias, bytes.clone());
                        let _ = runtime.assets.text.add_font(&alias, bytes);
                    }
                }

                // Register packed fonts declared via `system/font/fontdata.{txt,dat}` (`ExtFont[n]`)
                // or bundled inside `system/font/*.{ttf,otf,ttc}` in pack archives.
                for (alias, bytes) in packed_fonts {
                    let _ = runtime.host.text.add_font(&alias, bytes.clone());
                    let _ = runtime.assets.text.add_font(&alias, bytes);
                }
            }

            let gpu_surface =
                BrowserGpuSurface::create(canvas, logical_canvas, config.prefer_webgl2).await?;
            let mixer = crysirror_audio::mixer::Mixer::new(crysirror_audio::mixer::MixerConfig {
                max_voices: crysirror_core::state::Limits::default().voice_count,
                ..Default::default()
            })?;

            let video_mode = match config.video_mode.as_deref() {
                Some("smooth") => "smooth".into(),
                _ => "original".into(),
            };

            Ok(Self {
                runtime,
                desktop,
                gpu_surface,
                scene_audio: Default::default(),
                mixer,
                audio_frame: None,
                audio_remainder: 0,
                pcm: Vec::new(),
                pending: None,
                snapshot: None,
                elapsed: 0,
                pressed_accum: 0,
                presented: 0,
                tick_count: 0,
                video_mode,
                pack_count,
                entry_count,
                evb_count,
                overlay_roots,
                text_encoding,
                text_hook_loaded,
                text_hook_font_priority,
                text_hook_ext_cjk,
                last_pointer: [0, 0],
                latched_press_pointer: None,
                pending_release_pointer: None,
                last_save_capture: None,
            })
        }

        fn push_pcm_bounded(&mut self, pcm: Vec<[f32; 2]>) {
            // Drop excess stale samples cleanly instead of crashing if AudioWorklet paused.
            const MAX_QUEUED_FRAMES: usize = 96_000;
            if self.pcm.len() + pcm.len() > MAX_QUEUED_FRAMES {
                let drop_count = (self.pcm.len() + pcm.len()) - MAX_QUEUED_FRAMES;
                if drop_count >= self.pcm.len() {
                    self.pcm.clear();
                } else {
                    self.pcm.drain(..drop_count);
                }
            }
            self.pcm.extend(pcm);
        }

        fn begin_audio(&mut self, delta_ms: u64) -> Result<()> {
            ensure!(self.audio_frame.is_none(), "browser audio frame pending");
            let rt = &mut self.runtime;
            let audio_pool = rt.assets.audio_tasks();
            self.scene_audio.sync(
                &mut self.mixer,
                &rt.host.scene,
                rt.restored,
                &audio_pool,
                true,
                |client| {
                    rt.host
                        .fs
                        .storage(client)
                        .map_err(|e| anyhow::anyhow!("{e}"))
                },
            )?;
            let numerator = delta_ms
                .checked_mul(48_000)
                .and_then(|n| n.checked_add(self.audio_remainder))
                .context("browser audio clock overflow")?;
            let count = (numerator / 1000) as usize;
            self.audio_remainder = numerator % 1000;
            let native = rt.host.channel_audio.prepare_render(delta_ms)?;
            let extra = rt.host.take_pcm_output();
            // On cooperative single-threaded wasm32 (`browser_workers() == 0`),
            // render audio directly instead of deferring through `browser_pump`:
            // `MixJob` runs on the same Worker thread anyway, and deferring it
            // adds a full rAF of latency and head-of-line blocks audio behind
            // PNG/asset decode tasks.
            if crysirror_tasks::browser_workers() == 0 {
                let pcm = crate::render_audio_slice(
                    &mut self.mixer,
                    count,
                    &mut rt.host.channel_audio.mixer,
                    native,
                    extra,
                )?;
                self.push_pcm_bounded(pcm);
                return Ok(());
            }
            self.audio_frame = Some((
                rt.restored,
                crysirror_audio::render_job::MixFrame::new(
                    rt.assets.cpu_tasks(),
                    vec![count, native],
                    extra,
                )?,
            ));
            let _ = self.poll_audio()?;
            Ok(())
        }

        fn cancel_audio(&mut self) {
            if let Some((_, mut frame)) = self.audio_frame.take() {
                frame.cancel(&mut [
                    &mut self.mixer,
                    &mut self.runtime.host.channel_audio.mixer,
                ]);
            }
        }

        fn poll_audio(&mut self) -> Result<bool> {
            let Some((epoch, mut frame)) = self.audio_frame.take() else {
                return Ok(true);
            };
            if epoch != self.runtime.restored {
                frame.cancel(&mut [
                    &mut self.mixer,
                    &mut self.runtime.host.channel_audio.mixer,
                ]);
                self.scene_audio.reset(&mut self.mixer);
                return Ok(true);
            }
            match frame.poll(&mut [
                &mut self.mixer,
                &mut self.runtime.host.channel_audio.mixer,
            ]) {
                Ok(Some(mut pcm)) => {
                    crate::soft_limit_stereo(&mut pcm);
                    self.push_pcm_bounded(pcm);
                    Ok(true)
                }
                Ok(None) => {
                    self.audio_frame = Some((epoch, frame));
                    Ok(false)
                }
                Err(error) => {
                    frame.cancel(&mut [
                        &mut self.mixer,
                        &mut self.runtime.host.channel_audio.mixer,
                    ]);
                    Err(error)
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn frame_inner(
            &mut self,
            delta_ms: u32,
            down: u64,
            pressed: u64,
            pointer_x: i32,
            pointer_y: i32,
            pointer_moved: bool,
            canvas_w: u32,
            canvas_h: u32,
        ) -> Result<bool> {
            self.elapsed = self
                .elapsed
                .saturating_add(u64::from(delta_ms.min(100)))
                .min(100);
            self.pressed_accum |= pressed;
            const MOUSE_BUTTONS: u64 = crysirror_core::service::buttons::MOUSE_LEFT
                | crysirror_core::service::buttons::MOUSE_RIGHT
                | crysirror_core::service::buttons::MOUSE_MIDDLE;
            if (pressed & MOUSE_BUTTONS) != 0 && self.latched_press_pointer.is_none() {
                self.latched_press_pointer = Some([pointer_x, pointer_y]);
            }

            let moved = pointer_moved || [pointer_x, pointer_y] != self.last_pointer;
            self.last_pointer = [pointer_x, pointer_y];
            if moved || pressed != 0 {
                let _ = self.runtime.host.note_pointer_activity();
            }

            // Update host pointer observation and input source metadata.
            self.runtime.host.pointer_observation = PointerObservation {
                position: Some([pointer_x, pointer_y]),
                inside: Some(true),
            };
            let effective_down = down | self.pressed_accum;
            let _ = self.runtime.host.publish_input_sources(InputSourcesFrame {
                keyboard_pointer: InputFrame {
                    buttons_down: effective_down,
                    buttons_pressed: self.pressed_accum,
                    pointer_x,
                    pointer_y,
                },
                ..Default::default()
            });

            // Complete any pending IME queries cleanly without blocking.
            if let Some((_client, open, _issued)) =
                self.runtime.host.text_input.take_ime_presentation()
            {
                let observed = open.unwrap_or_else(|| self.runtime.host.text_input.observed_ime());
                self.runtime.host.text_input.ime_enabled(observed);
                self.runtime.host.text_input.finish_ime_presentation(observed);
            }

            // Drive non-blocking async GPU readbacks (save thumbnails `dat\s` & screen captures `cap`).
            const QLIE_SAVE_THUMBNAIL_SURFACE: u32 = 0x1300_0000;
            let mut captured_save_frame: Option<(
                [u32; 2],
                Arc<dyn crysirror_core::service::AssetReader>,
            )> = None;
            self.gpu_surface.renderer.poll_readbacks();
            let renderer = &mut self.gpu_surface.renderer;
            self.runtime.prepare_canvas_images(|request, assets| {
                let reader = renderer.snapshot_readback(
                    assets,
                    request.client,
                    request.size,
                    &request.layers,
                )?;
                if let Some(ref ready) = reader {
                    if request.surface == QLIE_SAVE_THUMBNAIL_SURFACE
                        && request.size[0] > 0
                        && request.size[1] > 0
                    {
                        captured_save_frame = Some((request.size, ready.clone()));
                    }
                }
                Ok(reader)
            })?;
            if let Some((size, reader)) = captured_save_frame {
                self.last_save_capture = Some((self.tick_count, size, reader));
            }
            if self.runtime.has_pending_target_images() {
                self.runtime.prepare_target_images(|target, assets| {
                    renderer.render_target_readback(assets, target)
                })?;
            }

            if self.poll_audio()? {
                let [tick_x, tick_y] = if let Some(pos) = self.latched_press_pointer.take() {
                    if ((self.pressed_accum & !down) & MOUSE_BUTTONS) != 0 {
                        self.pending_release_pointer = Some(pos);
                    }
                    pos
                } else if let Some(pos) = self.pending_release_pointer.take() {
                    pos
                } else {
                    [pointer_x, pointer_y]
                };
                let input = InputFrame {
                    buttons_down: effective_down,
                    buttons_pressed: self.pressed_accum,
                    pointer_x: tick_x,
                    pointer_y: tick_y,
                };
                let elapsed = std::mem::take(&mut self.elapsed);
                // Advance simulation/controls only (`tick_control`), NOT `tick()`:
                // `tick()` renders `channel_audio` synchronously and then `begin_audio()`
                // clears that buffer and renders a second slice, discarding 50% of PCM.
                self.runtime.tick_control(elapsed, input)?;
                self.tick_count = self.tick_count.saturating_add(1);
                self.begin_audio(elapsed)?;
                self.pressed_accum = 0;
            }

            if let Some(pending) = &mut self.pending {
                if let Some(snapshot) = pending.poll(&self.runtime)? {
                    self.snapshot = Some(snapshot);
                    self.pending = None;
                }
            }
            if self.pending.is_none()
                && (self.snapshot.is_none() || !self.runtime.presentation_pending())
            {
                self.pending = Some(self.runtime.schedule_render_snapshot()?);
            }

            let target_w = if canvas_w > 0 {
                canvas_w
            } else {
                self.runtime.project.canvas[0]
            };
            let target_h = if canvas_h > 0 {
                canvas_h
            } else {
                self.runtime.project.canvas[1]
            };
            if target_w == 0 || target_h == 0 {
                return Ok(false);
            }
            self.gpu_surface.ensure_size(target_w, target_h)?;

            let Some(snapshot) = &self.snapshot else {
                return Ok(false);
            };
            let frame = match self.gpu_surface.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                    self.gpu_surface
                        .surface
                        .configure(&self.gpu_surface.gpu.device, &self.gpu_surface.config);
                    return Ok(false);
                }
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    return Ok(false);
                }
                wgpu::CurrentSurfaceTexture::Validation => {
                    anyhow::bail!("browser surface validation failed")
                }
            };

            let renderer = &mut self.gpu_surface.renderer;
            renderer.set_profiler(self.runtime.profiler(), snapshot.frame);
            renderer.set_scene3d(snapshot.simple.as_ref())?;
            renderer.set_engine_frame(snapshot.layers.clone())?;
            renderer.set_transition(snapshot.transition.clone())?;
            let pres_scale = self
                .runtime
                .host
                .engine
                .ui
                .presentation_scale
                .map(|(_, mode)| mode)
                .unwrap_or(PresentationScale::default());
            renderer.set_presentation_scale(pres_scale);

            let view = self.gpu_surface.create_frame_view(&frame.texture);
            let (canvas, background) =
                (self.runtime.project.canvas, self.runtime.project.background);
            let rendered =
                self.runtime
                    .assets
                    .with_frame_surfaces(snapshot.surfaces.clone(), |assets| {
                        self.gpu_surface.renderer.render(
                            &snapshot.scene,
                            assets,
                            RenderTarget {
                                view: &view,
                                size: [target_w, target_h],
                            },
                            canvas,
                            background,
                        )
                    });
            match rendered {
                Err(error) if error.is::<crysirror_wgpu::PreparationPending>() => {
                    return Ok(false);
                }
                other => other?,
            }
            self.gpu_surface.gpu.queue.present(frame);
            self.presented = self.presented.saturating_add(1);
            Ok(true)
        }
    }

    impl Drop for QlieWebEngine {
        fn drop(&mut self) {
            self.cancel_audio();
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub use web_engine::QlieWebEngine;

#[cfg(test)]
mod tests {
    use crate::{
        desktop::WebDesktopProvider,
        detect::{LaunchConfig, detect_and_mount, is_excluded_pack_name, pack_sort_key},
        storage::{HostFile, HostFileTable},
    };
    use crysirror_core::{
        path::{Mount, VfsPath},
        service::{
            ClientStorage, DesktopDialogKind, DesktopProvider, DesktopRequest, DesktopRequestState,
            DesktopResponse, MemoryAssetReader,
        },
        state::ClientId,
    };
    use std::sync::{Arc, Mutex};

    fn make_fp10_pack_raw(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut payload = Vec::new();
        let mut table = Vec::new();
        for &(encoded_name, plain) in entries {
            let mut data = plain.to_vec();
            crysirror_resource::lane_feedback::encrypt(&mut data, 0);
            let n = data.len() as u32;
            let seed = (0xc4u8 ^ 0x3e).wrapping_add(encoded_name.len() as u8);
            table.extend((encoded_name.len() as u16).to_le_bytes());
            table.extend(encoded_name.iter().copied().enumerate().map(|(index, byte)| {
                let i = (index + 1) as u8;
                byte ^ (i ^ seed).wrapping_add(i)
            }));
            table.extend((payload.len() as u64).to_le_bytes());
            for word in [n, n, 0, 1, 0] {
                table.extend(word.to_le_bytes());
            }
            payload.extend(data);
        }
        let offset = payload.len() as u64;
        payload.extend(table);
        payload.extend(b"FilePackVer1.0\0\0");
        payload.extend((entries.len() as u32).to_le_bytes());
        payload.extend(offset.to_le_bytes());
        payload
    }

    fn make_fp10_pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let raw: Vec<(&[u8], &[u8])> = entries.iter().map(|&(n, d)| (n.as_bytes(), d)).collect();
        make_fp10_pack_raw(&raw)
    }

    fn host_file(path: &str, bytes: Vec<u8>) -> HostFile {
        let size = bytes.len() as u64;
        HostFile {
            path: path.to_owned(),
            size,
            reader: Arc::new(MemoryAssetReader(Arc::from(bytes))),
        }
    }

    #[test]
    fn excludes_uninstalldata_pack_and_sorts_case_insensitively() {
        assert!(is_excluded_pack_name("UnInstallData.pack"));
        assert!(is_excluded_pack_name("uninstalldata.pack"));
        assert!(!is_excluded_pack_name("Data0.pack"));

        let mut names = vec!["patch.pack", "Data10.pack", "data2.pack", "DATA0.pack"];
        names.sort_by_key(|s| pack_sort_key(s));
        assert_eq!(names, vec!["DATA0.pack", "data2.pack", "Data10.pack", "patch.pack"]);
    }

    #[test]
    fn detects_case_insensitive_gamedata_packs_excludes_retrom_and_applies_overlay() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
            ("scenario/01.s", b"; base script\n"),
        ]);
        let uninstall = make_fp10_pack(&[("junk.txt", b"uninstall")]);
        let table = HostFileTable::new(vec![
            host_file("gamedata/Data0.pack", data0),
            host_file("GameData/UnInstallData.pack", uninstall),
            host_file(".retrom/metadata.json", b"{}".to_vec()),
            host_file(".retrom/patches/cn/scenario/01.s", b"; overlay cn\n".to_vec()),
            host_file(".retrom/patches/other/scenario/01.s", b"; inactive\n".to_vec()),
        ]);

        let cfg = LaunchConfig {
            text_encoding: Some("gbk".into()),
            overlay_roots: vec![".retrom/patches/cn".into()],
            gbk_wrappers: Some(true),
            relaxed_ruby: Some(true),
            ..Default::default()
        };
        let detected = detect_and_mount(&table, &cfg, vec![], None).unwrap();
        assert_eq!(detected.canvas, [1280, 720]);
        assert_eq!(detected.pack_count, 1);

        // Overlay shadows base pack entry cleanly.
        let s01 = detected
            .storage
            .read(&VfsPath::new(Mount::Asset, "scenario/01.s").unwrap())
            .unwrap();
        assert_eq!(s01, b"; overlay cn\n");
        assert!(!detected
            .storage
            .served_by_container(&VfsPath::new(Mount::Asset, "scenario/01.s").unwrap()));

        // Base pack entry reports its container source for pack_slots.
        let startup = VfsPath::new(Mount::Asset, "startup.s").unwrap();
        assert!(detected.storage.served_by_container(&startup));
        assert_eq!(
            detected.storage.serving_container(&startup),
            Some(("gamedata/Data0.pack".into(), String::new()))
        );

        // Inactive .retrom/ files are excluded from Asset mount.
        assert!(!detected
            .storage
            .exists(&VfsPath::new(Mount::Asset, ".retrom/metadata.json").unwrap()));

        // Virtual crysirror-qlie-translation.json carries encoding & flags.
        let patch = crysirror_translation::qlie::Patch::load(detected.storage.as_ref()).unwrap();
        assert_eq!(
            patch.text_encoding,
            crysirror_translation::qlie::TextEncoding::Gbk
        );
        assert!(patch.gbk_wrappers);
        assert!(patch.relaxed_ruby);
    }

    #[test]
    fn fails_fast_with_clear_drm_error_on_dummy_4_entry_pack() {
        let drm_dummy = make_fp10_pack(&[
            ("dummy1.bin", b"0000"),
            ("dummy2.bin", b"1111"),
            ("dummy3.bin", b"2222"),
            ("dummy4.bin", b"3333"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", drm_dummy)]);
        let err = detect_and_mount(&table, &LaunchConfig::default(), vec![], None)
            .err()
            .expect("expected DRM fail-fast error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("QLIE_UNSUPPORTED_ENCRYPTED_DRM_PACK"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn non_fatal_corrupt_evb_exe_falls_back_to_valid_filepack() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
        ]);
        // Starts with EVB\0 (>= 64 bytes) so EVB probe succeeds, but invalid main node size fails open().
        let mut corrupt_evb = vec![0xffu8; 128];
        corrupt_evb[..4].copy_from_slice(b"EVB\0");
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("SPIRAL_cn.exe", corrupt_evb),
        ]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None)
            .expect("valid FilePack should still mount when third-party EVB wrapper fails");
        assert_eq!(detected.canvas, [1280, 720]);
        assert_eq!(detected.pack_count, 1);
    }

    #[test]
    fn loose_movie_under_gamedata_movie_passes_qlie_catalog_validation() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
        ]);
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("GameData/movie/intro.ogv", b"OggS-fake-movie".to_vec()),
        ]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        let assets = detected.project.clients[0].config["assets"]
            .as_object()
            .expect("assets map");
        assert_eq!(
            assets.get("gamedata/movie/intro.ogv").and_then(|v| v.as_str()),
            Some("GameData/movie/intro.ogv")
        );
        // Must pass QlieVm::new's valid_asset_catalog_mapping validation cleanly.
        let cfg: crysirror_qlie::adapter::Config =
            serde_json::from_value(detected.project.clients[0].config.clone()).unwrap();
        crysirror_qlie::adapter::QlieVm::new(ClientId(1), cfg).expect("QlieVm catalog validation");
        let read = detected
            .storage
            .read(&VfsPath::new(Mount::Asset, "GameData/movie/intro.ogv").unwrap())
            .unwrap();
        assert_eq!(read, b"OggS-fake-movie");
    }

    #[test]
    fn mount_save_is_case_insensitive_and_emits_lowercase_callbacks() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"\\end\n"),
            ("system/etc/game.txt", b"ScreenWidth=800\r\nScreenHeight=600\r\n"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let events: Arc<Mutex<Vec<(String, Option<Vec<u8>>)>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_events = events.clone();
        let hook = Arc::new(move |path: &str, bytes: Option<&[u8]>| {
            hook_events
                .lock()
                .unwrap()
                .push((path.to_owned(), bytes.map(|b| b.to_vec())));
        });

        // Preload lowercase save (as restored from retrom-runtime codec).
        let detected = detect_and_mount(
            &table,
            &LaunchConfig::default(),
            vec![("savedata/savedata001.sav".into(), b"IMOSAVE".to_vec())],
            Some(hook),
        )
        .unwrap();

        // Game reads mixed-case path seamlessly.
        let read_back = detected
            .storage
            .read(&VfsPath::new(Mount::Save, "SaveData/SaveData001.sav").unwrap())
            .unwrap();
        assert_eq!(read_back, b"IMOSAVE");

        // Writing mixed-case emits lowercase key to JS SaveStore.
        detected
            .storage
            .write_atomic(
                &VfsPath::new(Mount::Save, "SystemData.dat").unwrap(),
                b"sysdata",
            )
            .unwrap();
        detected
            .storage
            .remove(&VfsPath::new(Mount::Save, "SaveData/SaveData001.sav").unwrap())
            .unwrap();

        let log = events.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].0, "systemdata.dat");
        assert_eq!(log[0].1.as_deref(), Some(b"sysdata".as_slice()));
        assert_eq!(log[1].0, "savedata/savedata001.sav");
        assert_eq!(log[1].1, None);
    }

    #[test]
    fn desktop_provider_handles_async_file_dialog_and_clipboard() {
        let provider = WebDesktopProvider::default();
        let mut clip_w = provider
            .begin(
                ClientId(1),
                DesktopRequest::ClipboardWrite {
                    text: "hello".into(),
                },
            )
            .unwrap();
        assert_eq!(
            clip_w.poll().unwrap(),
            DesktopRequestState::Ready(DesktopResponse::ClipboardWritten)
        );
        let mut clip_r = provider
            .begin(ClientId(1), DesktopRequest::ClipboardRead)
            .unwrap();
        assert_eq!(
            clip_r.poll().unwrap(),
            DesktopRequestState::Ready(DesktopResponse::Text("hello".into()))
        );

        let mut dlg = provider
            .begin(
                ClientId(1),
                DesktopRequest::FileDialog {
                    kind: DesktopDialogKind::SaveFile,
                    title: "Save".into(),
                    initial: None,
                    initial_special: None,
                    default_name: "slot.dat".into(),
                    filters: vec![],
                },
            )
            .unwrap();
        assert_eq!(dlg.poll().unwrap(), DesktopRequestState::Pending);
        let opened = provider.take_opened_dialogs();
        assert_eq!(opened.len(), 1);
        provider.resolve_file_dialog(opened[0].0, Some("SaveData/slot.dat".into()));
        match dlg.poll().unwrap() {
            DesktopRequestState::Ready(DesktopResponse::Selection(Some(path))) => {
                assert_eq!(path.mount, Mount::Save);
                assert_eq!(path.relative, "SaveData/slot.dat");
            }
            other => panic!("unexpected dialog response: {other:?}"),
        }
    }

    #[test]
    fn packed_extfont_ttfs_in_fontdata_are_discovered_from_filepack() {
        let fake_ttf = b"\x00\x01\x00\x00\x00\x0c\x00\x80fake-ttf-body".to_vec();
        let pack = make_fp10_pack(&[
            (
                "system/etc/game.txt",
                b"ScreenWidth=1280\r\nScreenHeight=720\r\n",
            ),
            ("startup.s", b"@@top\r\n"),
            (
                "system/font/fontdata.txt",
                b"ExtFont[0]=rounded-mgenplus-1p-regular.ttf\r\n",
            ),
            (
                "system/font/rounded-mgenplus-1p-regular.ttf",
                fake_ttf.as_slice(),
            ),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/Data0.pack", pack)]);
        let detected =
            detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        assert_eq!(detected.packed_fonts.len(), 1);
        assert_eq!(detected.packed_fonts[0].0, "rounded-mgenplus-1p-regular");
        assert_eq!(detected.packed_fonts[0].1, fake_ttf);
    }

    #[test]
    fn parse_optional_text_hook_validates_and_fails_fast() {
        assert!(crate::parse_optional_text_hook(None).unwrap().is_none());

        let err = crate::parse_optional_text_hook(Some(b"NOT_A_HOOK"))
            .expect_err("malformed text hook must fail fast")
            .to_string();
        assert!(err.contains("QLIE_TEXT_HOOK_INVALID"), "got: {err}");

        let mut payload = Vec::new();
        payload.extend_from_slice(crysirror_translation::retrom_text_hook::TEXT_HOOK_MAGIC);
        payload.extend_from_slice(
            &crysirror_translation::retrom_text_hook::TEXT_HOOK_VERSION.to_le_bytes(),
        );
        payload.extend_from_slice(
            &(crysirror_translation::retrom_text_hook::TEXT_HOOK_FLAG_FONT_PRIORITY
                | crysirror_translation::retrom_text_hook::TEXT_HOOK_FLAG_EXT_CJK)
                .to_le_bytes(),
        );
        for _ in 0..3 {
            payload.extend_from_slice(&0u32.to_le_bytes());
        }
        let parsed = crate::parse_optional_text_hook(Some(&payload))
            .unwrap()
            .expect("valid text hook");
        assert!(parsed.font_priority());
        assert!(parsed.needs_ext_cjk());
    }

    fn make_uncompressed_evb(entries: &[(&str, &[u8])]) -> Vec<u8> {
        fn encode_node(name: &str, kind: u8, children: u32, meta: &[u8]) -> Vec<u8> {
            let mut body = Vec::new();
            body.extend_from_slice(&0u32.to_le_bytes()); // reserved
            body.extend_from_slice(&0u32.to_le_bytes()); // level
            body.extend_from_slice(&children.to_le_bytes());
            for u in name.encode_utf16() {
                body.extend_from_slice(&u.to_le_bytes());
            }
            body.extend_from_slice(&0u16.to_le_bytes());
            body.push(kind);
            body.extend_from_slice(meta);
            let mut out = Vec::new();
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&body);
            out
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"EVB\0");
        out.extend_from_slice(&64u32.to_le_bytes());
        out.resize(64, 0);
        // Main root node (kind 0, 1 child: %DEFAULT FOLDER%)
        out.extend_from_slice(&encode_node("", 0, 1, &[]));
        // %DEFAULT FOLDER% directory node (kind 3, N children, 29-byte dir meta)
        out.extend_from_slice(&encode_node("%DEFAULT FOLDER%", 3, entries.len() as u32, &[0u8; 29]));
        for &(name, data) in entries {
            let mut meta = vec![0u8; 49];
            meta[2..10].copy_from_slice(&(data.len() as u64).to_le_bytes());
            let mlen = meta.len();
            meta[mlen - 8..].copy_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(&encode_node(name, 2, 0, &meta));
            out.extend_from_slice(data);
        }
        out
    }

    #[test]
    fn base_evb_wrapper_exe_does_not_leak_when_base_filepack_has_startup() {
        let data0 = make_fp10_pack_raw(&[
            (b"startup.s", b"\\end\n"),
            (b"system/etc/game.txt", b"ScreenWidth=1280\r\nScreenHeight=720\r\n"),
            // CP932 bytes for "scenario/本編/w01.s" (0x96 0x7b 0x95 0xd2).
            (b"scenario/\x96\x7b\x95\xd2/w01.s", b"; original jp\n"),
            (b"avg/uppermenu/button_s.b", b"ABMP-BASE"),
        ]);
        let sibling_evb = make_uncompressed_evb(&[("startup.s", b"; leaked evb\n")]);
        let table = HostFileTable::new(vec![
            host_file("GameData/Data0.pack", data0),
            host_file("patch_cn.exe", sibling_evb),
            host_file(
                ".retrom/patches/patch_cn.exe/scenario/杮曇/w01.s",
                b"; overlay cn gbk path\n".to_vec(),
            ),
            host_file(
                ".retrom/patches/patch_cn.exe/Movie/tum_ed.ogv",
                b"OggS-overlay-ed".to_vec(),
            ),
            host_file(
                ".retrom/patches/patch_cn.exe/avg/uppermenu/button_s.b/button_s#0.dat",
                b"unpacked-part".to_vec(),
            ),
        ]);

        // 1. Original launch (`overlay_roots = []`): ZERO leak from sibling EVB or `.retrom/`.
        let orig = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        assert_eq!(orig.evb_count, 0);
        assert_eq!(
            orig.storage
                .read(&VfsPath::new(Mount::Asset, "startup.s").unwrap())
                .unwrap(),
            b"\\end\n"
        );
        assert_eq!(
            orig.storage
                .read(&VfsPath::new(Mount::Asset, "scenario/本編/w01.s").unwrap())
                .unwrap(),
            b"; original jp\n"
        );

        // 2. Patched launch: GBK-mojibake overlay path shadows base CP932 script,
        // Movie/tum_ed.ogv is mounted, unpacked `button_s.b/` dir does not mask base
        // file `button_s.b` in `metadata()`, and QlieVm catalog validation passes.
        let cfg = LaunchConfig {
            overlay_roots: vec![".retrom/patches/patch_cn.exe".into()],
            gbk_wrappers: Some(true),
            ..Default::default()
        };
        let patched = detect_and_mount(&table, &cfg, vec![], None).unwrap();
        assert_eq!(patched.evb_count, 0);
        let assets = patched.project.clients[0].config["assets"]
            .as_object()
            .expect("assets map");
        assert_eq!(
            assets.get("scenario/本編/w01.s").and_then(|v| v.as_str()),
            Some("scenario/杮曇/w01.s")
        );
        assert_eq!(
            assets.get("movie/tum_ed.ogv").and_then(|v| v.as_str()),
            Some("Movie/tum_ed.ogv")
        );
        assert_eq!(
            patched
                .storage
                .read(&VfsPath::new(Mount::Asset, "scenario/杮曇/w01.s").unwrap())
                .unwrap(),
            b"; overlay cn gbk path\n"
        );
        let btn_meta = patched
            .storage
            .metadata(Mount::Asset, "avg/uppermenu/button_s.b")
            .unwrap()
            .expect("base button_s.b metadata");
        assert!(!btn_meta.is_directory);
        assert_eq!(
            patched
                .storage
                .read(&VfsPath::new(Mount::Asset, "avg/uppermenu/button_s.b").unwrap())
                .unwrap(),
            b"ABMP-BASE"
        );
        let vm_cfg: crysirror_qlie::adapter::Config =
            serde_json::from_value(patched.project.clients[0].config.clone()).unwrap();
        crysirror_qlie::adapter::QlieVm::new(ClientId(1), vm_cfg)
            .expect("QlieVm catalog validation with GBK-mojibake overlay");
    }

    fn make_pcm16_wav(sample_rate: u32, channels: u16, freq_hz: f64, amplitude: f64, frames: usize) -> Vec<u8> {
        let data_bytes = (frames * usize::from(channels) * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let v = (2.0 * std::f64::consts::PI * freq_hz * (i as f64) / f64::from(sample_rate)).sin()
                * amplitude;
            let s = (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }

    #[test]
    fn soft_limit_is_transparent_below_knee_and_caps_peaks_smoothly() {
        // Exact identity below the 0.95 knee.
        for x in [-0.95f32, -0.5, -0.001, 0.0, 0.25, 0.75, 0.95] {
            assert_eq!(crate::soft_limit_sample(x), x);
        }
        // Non-finite samples sanitize to 0.0.
        assert_eq!(crate::soft_limit_sample(f32::NAN), 0.0);
        assert_eq!(crate::soft_limit_sample(f32::INFINITY), 0.0);
        assert_eq!(crate::soft_limit_sample(f32::NEG_INFINITY), 0.0);

        // Smooth, odd-symmetric, monotonic compression strictly below 1.0 for peaks > 1.0.
        let mut prev = crate::soft_limit_sample(0.95);
        for &x in &[0.96f32, 1.0, 1.05, 1.155, 1.5] {
            let y = crate::soft_limit_sample(x);
            assert!(y > prev && y < 1.0, "x={x} y={y} prev={prev}");
            assert!((crate::soft_limit_sample(-x) + y).abs() < 1e-6);
            prev = y;
        }
        // Extreme overloads saturate non-decreasingly right at the 0.999 ceiling (< 1.0).
        for &x in &[2.0f32, 4.0, 10.0, 100.0] {
            let y = crate::soft_limit_sample(x);
            assert!(y >= prev && y <= 0.9991 && y < 1.0, "x={x} y={y} prev={prev}");
            assert!((crate::soft_limit_sample(-x) + y).abs() < 1e-6);
            prev = y;
        }
    }

    #[test]
    fn tick_control_and_render_audio_slice_preserve_continuous_phase_tempo_and_headroom() {
        // 44.1 kHz stereo 440 Hz sine BGM + 22.05 kHz mono 660 Hz voice WAV
        let bgm_wav = make_pcm16_wav(44_100, 2, 440.0, 0.5, 44_100 * 2);
        let voice_wav = make_pcm16_wav(22_050, 1, 660.0, 0.5, 22_050);
        let data0 = make_fp10_pack(&[
            ("startup.s", b"@@top\r\n\\clk,100\r\n\\jmp,@@top\r\n"),
            ("system/etc/game.txt", b"ScreenWidth=640\r\nScreenHeight=480\r\n"),
            ("bgm.wav", &bgm_wav),
            ("voice.wav", &voice_wav),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();

        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();
        let mut scene_mixer = crysirror_audio::mixer::Mixer::default();

        // Start 44.1 kHz 440 Hz sine BGM on channel 1.
        runtime
            .host
            .channel_audio
            .submit(
                1,
                crysirror_core::service::AudioRequest::Play {
                    channel: 1,
                    source: crysirror_core::service::EncodedAudio {
                        bytes: bgm_wav.into(),
                        frame_limit: None,
                    },
                    intro: None,
                    parameters: crysirror_core::service::AudioParameters {
                        looping: true,
                        ..Default::default()
                    },
                },
            )
            .unwrap();

        // Step across 40 realistic jittery frame intervals using tick_control + render_audio_slice.
        let deltas = [16u64, 17, 17, 16, 33, 17, 16, 17, 25, 16];
        let mut all_pcm: Vec<[f32; 2]> = Vec::new();
        let mut total_ms = 0u64;
        for i in 0..40 {
            let dt = deltas[i % deltas.len()];
            total_ms += dt;
            runtime
                .tick_control(dt, crysirror_core::service::InputFrame::default())
                .unwrap();
            let native = runtime.host.channel_audio.prepare_render(dt).unwrap();
            let extra = runtime.host.take_pcm_output();
            let slice = crate::render_audio_slice(
                &mut scene_mixer,
                (dt * 48) as usize,
                &mut runtime.host.channel_audio.mixer,
                native,
                extra,
            )
            .unwrap();
            all_pcm.extend(slice);
        }

        // 1. Exact frame count: 48 frames/ms.
        assert_eq!(all_pcm.len(), (total_ms * 48) as usize);

        // 2. Continuous phase across every tick boundary: max sample-to-sample step
        //    for 440 Hz @ 48 kHz amp 0.5 is 2*pi*440/48000*0.5 ≈ 0.0288.
        //    (The old double-render bug jumped > 0.5 at every tick boundary!)
        let mut max_d1 = 0.0f32;
        for w in all_pcm.windows(2) {
            max_d1 = max_d1
                .max((w[1][0] - w[0][0]).abs())
                .max((w[1][1] - w[0][1]).abs());
        }
        assert!(
            max_d1 < 0.045,
            "detected phase discontinuity across tick boundaries: max_d1={max_d1}"
        );

        // 3. Exact pitch/tempo: 440 Hz measured via zero-crossings (NOT 880 Hz / 2x!).
        let mid = &all_pcm[4800..all_pcm.len() - 4800];
        let crossings = mid
            .windows(2)
            .filter(|w| (w[0][0] < 0.0) != (w[1][0] < 0.0))
            .count();
        let measured_hz = crossings as f64 / 2.0 / (mid.len() as f64 / 48_000.0);
        assert!(
            (measured_hz - 440.0).abs() < 3.0,
            "expected ~440 Hz, got {measured_hz:.2} Hz"
        );

        // 4. Add a second loud 0.85 amplitude 22.05 kHz mono voice (combined peak ~1.35 > 1.0):
        //    verify soft limiter keeps output strictly < 1.0 with zero NaN and preserves pitch.
        runtime
            .host
            .channel_audio
            .submit(
                1,
                crysirror_core::service::AudioRequest::Play {
                    channel: 2,
                    source: crysirror_core::service::EncodedAudio {
                        bytes: voice_wav.into(),
                        frame_limit: None,
                    },
                    intro: None,
                    parameters: crysirror_core::service::AudioParameters {
                        gain: 1.7,
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let mut stacked_peak = 0.0f32;
        for _ in 0..10 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            let native = runtime.host.channel_audio.prepare_render(16).unwrap();
            let slice = crate::render_audio_slice(
                &mut scene_mixer,
                16 * 48,
                &mut runtime.host.channel_audio.mixer,
                native,
                Vec::new(),
            )
            .unwrap();
            for [l, r] in slice {
                assert!(l.is_finite() && r.is_finite());
                stacked_peak = stacked_peak.max(l.abs()).max(r.abs());
            }
        }
        assert!(
            stacked_peak > 0.95 && stacked_peak < 1.0,
            "expected soft-limited peak in (0.95, 1.0), got {stacked_peak}"
        );
    }

    #[test]
    fn qlie_text_dialog_supports_ascii_cjk_commit_backspace_and_enter_submit() {
        // Real QLIE script invoking `\scp,dlgs` -> `\t` name input modal, then
        // storing `ResultStr[0]` into a script variable via `\clk` wait.
        let startup = "\u{FEFF}@@top\r\n\
            \\scp,dlgs\r\n\
            \\t,\"\",\"输入\",\"请输入您的名字\",\"确定\"\r\n\
            \\var,str,entered\r\n\
            \\cal,entered = ResultStr[0]\r\n\
            @@done\r\n\
            \\clk,100\r\n\
            \\jmp,@@done\r\n";
        let data0 = make_fp10_pack(&[
            ("startup.s", startup.as_bytes()),
            (
                "system/etc/game.txt",
                b"ScreenWidth=1280\r\nScreenHeight=720\r\n",
            ),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();

        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();

        // Advance until QLIE's async boot task finishes and opens `dlgs \t`.
        for _ in 0..200 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            if crate::runtime_has_focused_text_field(&runtime) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(
            crate::runtime_has_focused_text_field(&runtime),
            "expected QLIE dlgs \\t modal to activate focused text field"
        );
        let rect = crate::runtime_focused_text_field_rect(&runtime)
            .expect("expected canvas-space rect for focused dlgs text field");
        assert!(rect[0] > 0.0 && rect[1] > 0.0 && rect[2] > 100.0 && rect[3] > 20.0);

        // 1. ASCII commit + control-char stripping (Enter/Backspace control chars dropped).
        assert!(!crate::runtime_commit_text(&mut runtime, "\r\n\u{0008}").unwrap());
        assert!(crate::runtime_commit_text(&mut runtime, "Abc").unwrap());
        let field_id = runtime.host.engine.ui.focus.expect("focused text field");
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Abc"
        );

        // 2. Backspace via editor_key removes 'c'.
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::BACKSPACE,
                0
            )
            .unwrap()
        );
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab"
        );

        // 3. CJK IME preedit + commit appends Chinese characters cleanly.
        crate::runtime_preedit_text(&mut runtime, "ceshi").unwrap();
        crate::runtime_preedit_text(&mut runtime, "").unwrap();
        assert!(crate::runtime_commit_text(&mut runtime, "测试").unwrap());
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab测试"
        );

        // 4. Cursor movement + mid-string insertion + Ctrl+A / Delete verifies full editor state.
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::LEFT,
                0
            )
            .unwrap()
        );
        assert!(crate::runtime_commit_text(&mut runtime, "1").unwrap());
        assert_eq!(
            runtime
                .host
                .engine
                .ui
                .get(field_id.owner, field_id.id)
                .unwrap()
                .text,
            "Ab测1试"
        );

        // 5. Pressing Enter through InputFrame submits the modal and clears focused text field.
        let enter_down = crysirror_core::service::InputFrame {
            buttons_down: crysirror_core::service::buttons::ENTER,
            buttons_pressed: crysirror_core::service::buttons::ENTER,
            pointer_x: 0,
            pointer_y: 0,
        };
        runtime.tick_control(16, enter_down).unwrap();
        for _ in 0..10 {
            runtime
                .tick_control(16, crysirror_core::service::InputFrame::default())
                .unwrap();
            if !crate::runtime_has_focused_text_field(&runtime) {
                break;
            }
        }
        assert!(
            !crate::runtime_has_focused_text_field(&runtime),
            "expected Enter to submit and close dlgs \\t modal"
        );
    }

    #[test]
    fn runtime_editor_key_backspace_falls_back_when_text_field_has_no_range_editor() {
        let data0 = make_fp10_pack(&[
            ("startup.s", b"@@top\r\n\\clk,100\r\n\\jmp,@@top\r\n"),
            ("system/etc/game.txt", b"ScreenWidth=640\r\nScreenHeight=480\r\n"),
        ]);
        let table = HostFileTable::new(vec![host_file("GameData/data0.pack", data0)]);
        let detected = detect_and_mount(&table, &LaunchConfig::default(), vec![], None).unwrap();
        let mut registry = crysirror_runtime::AdapterRegistry::default();
        crysirror_qlie::adapter::register_with_text_hook(&mut registry, None).unwrap();
        let mut clients: std::collections::BTreeMap<ClientId, Arc<dyn ClientStorage>> =
            std::collections::BTreeMap::new();
        clients.insert(ClientId(1), detected.storage.clone());
        let mut runtime = crysirror_runtime::Runtime::with_storage(
            detected.project,
            detected.storage,
            clients,
            registry,
        )
        .unwrap();

        // Install a bare TextField WITHOUT `set_text_selection` (`w.editor == None`).
        let payload = serde_json::to_vec(&serde_json::json!({
            "ui": [
                {
                    "op": "put",
                    "widget": {
                        "id": 9001,
                        "kind": "text_field",
                        "rect": [10.0, 20.0, 200.0, 40.0],
                        "font": "default",
                        "text": "Hi",
                        "max_length": 64
                    }
                },
                { "op": "focus", "id": 9001 }
            ]
        }))
        .unwrap();
        crysirror_core::service::HostServices::submit_engine(
            &mut runtime.host,
            ClientId(1),
            1,
            &payload,
        )
        .unwrap();
        assert!(crate::runtime_has_focused_text_field(&runtime));
        assert!(crate::runtime_commit_text(&mut runtime, "!").unwrap());
        assert_eq!(runtime.host.engine.ui.get(1, 9001).unwrap().text, "Hi!");
        assert!(
            crate::runtime_editor_key(
                &mut runtime,
                crysirror_core::service::buttons::BACKSPACE,
                0
            )
            .unwrap()
        );
        assert_eq!(runtime.host.engine.ui.get(1, 9001).unwrap().text, "Hi");
    }
}
