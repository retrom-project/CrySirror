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
            self.runtime
                .host
                .text_input
                .commit(text)
                .map_err(js_error)
        }

        #[wasm_bindgen(js_name = preeditText)]
        pub fn preedit_text(&mut self, text: &str) -> std::result::Result<(), JsValue> {
            self.runtime
                .host
                .text_input
                .preedit(text, None)
                .map_err(js_error)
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
            self.runtime
                .focused_editor_key(key, mods)
                .map_err(js_error)
        }

        #[wasm_bindgen(js_name = hasFocusedTextField)]
        pub fn has_focused_text_field(&self) -> bool {
            self.runtime
                .host
                .text_input
                .presentation()
                .is_some_and(|info| info.spec.capture)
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

        fn begin_audio(&mut self, delta_ms: u64) -> Result<()> {
            ensure!(self.audio_frame.is_none(), "browser audio frame pending");
            let rt = &mut self.runtime;
            self.scene_audio.sync(
                &mut self.mixer,
                &rt.host.scene,
                rt.restored,
                &rt.assets.io_tasks(),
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
            self.audio_frame = Some((
                rt.restored,
                crysirror_audio::render_job::MixFrame::new(
                    rt.assets.cpu_tasks(),
                    vec![count, native],
                    extra,
                )?,
            ));
            // Admit the audio MixJob immediately so the cooperative wasm task
            // queue renders it between rAF ticks instead of deferring admission
            // to the next frame's poll_audio() (which halves runtime tick rate).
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
                Ok(Some(pcm)) => {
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
                self.runtime.tick(elapsed, input)?;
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
}
