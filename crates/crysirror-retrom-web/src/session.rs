// SPDX-License-Identifier: MPL-2.0
//! Shared cooperative wasm32 Worker session host (`WebSessionCore<H>`).
//! Owns the CrySirror `Runtime`, `WebDesktopProvider`, `BrowserGpuSurface`,
//! stereo 48 kHz audio mixer, async GPU readbacks, pointer latching, IME
//! forwarding, and frame presentation loop for all Retrom CrySirror web cores.
use crate::{
    desktop::WebDesktopProvider,
    gpu::BrowserGpuSurface,
    register_runtime_fonts,
    storage::{HostFile, HostFileTable, WebAssetReader, WebClientStorage},
};
use anyhow::{Context, Result, ensure};
use crysirror_core::{
    service::{
        ClientStorage, InputFrame, InputSourcesFrame, PointerObservation, PresentationScale,
    },
    state::ClientId,
};
use crysirror_runtime::{
    AdapterRegistry, Project, Runtime,
    frame::{PendingFrame, RenderSnapshot},
};
use crysirror_wgpu::RenderTarget;
use std::{collections::BTreeMap, sync::Arc};
use wasm_bindgen::prelude::*;
use web_sys::OffscreenCanvas;

/// Per-engine hooks customizing `WebSessionCore`.
pub trait WebEngineHooks {
    const CORE_ID: &'static str;
    const SAVE_CAPTURE_SURFACE: Option<u32>;

    fn prewarm_pipelines(&self, renderer: &crysirror_wgpu::Renderer) {
        renderer.prewarm_stored_gamma_pipelines();
    }

    fn extra_diagnostics(
        &self,
        native: &serde_json::Value,
    ) -> serde_json::Map<String, serde_json::Value>;
}

/// Construction parameters for [`WebSessionCore::create`].
pub struct WebSessionInit<H: WebEngineHooks> {
    pub canvas: OffscreenCanvas,
    pub project: Project,
    pub storage: Arc<WebClientStorage>,
    pub registry: AdapterRegistry,
    pub logical_canvas: [u32; 2],
    pub prefer_webgl2: bool,
    pub video_mode: Option<String>,
    pub default_font: Vec<u8>,
    pub overlay_font: Option<Vec<u8>>,
    pub loose_fonts: Vec<(String, HostFile)>,
    pub packed_fonts: Vec<(String, Vec<u8>)>,
    pub text_hook_loaded: bool,
    pub text_hook_font_priority: bool,
    pub text_hook_ext_cjk: bool,
    pub hooks: H,
}

pub fn js_error(error: impl std::fmt::Display) -> JsValue {
    js_sys::Error::new(&format!("{error:#}")).into()
}

pub fn install_panic_hook(label: &'static str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(move |info| {
            web_sys::console::error_1(&JsValue::from_str(&format!("{label} panic: {info}")));
        }));
    });
}

pub fn host_files_from_js(files_js: js_sys::Array, label: &str) -> Result<HostFileTable> {
    let file_count = files_js.length();
    ensure!(file_count <= 262_144, "{label} host file table limit");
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
    Ok(HostFileTable::new(host_files))
}

pub fn initial_saves_from_js(initial_saves_js: js_sys::Array) -> Result<Vec<(String, Vec<u8>)>> {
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
    Ok(initial_saves)
}

pub struct WebSessionCore<H: WebEngineHooks> {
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
    text_hook_loaded: bool,
    text_hook_font_priority: bool,
    text_hook_ext_cjk: bool,
    last_pointer: [i32; 2],
    latched_press_pointer: Option<[i32; 2]>,
    pending_release_pointer: Option<[i32; 2]>,
    last_save_capture: Option<(u64, [u32; 2], Arc<dyn crysirror_core::service::AssetReader>)>,
    hooks: H,
}

impl<H: WebEngineHooks> WebSessionCore<H> {
    pub async fn create(init: WebSessionInit<H>) -> Result<Self> {
        crate::storage::install_prefetch_hooks();

        let mut clients: BTreeMap<ClientId, Arc<dyn ClientStorage>> = BTreeMap::new();
        clients.insert(ClientId(1), init.storage.clone());

        let mut runtime =
            Runtime::with_storage(init.project, init.storage, clients, init.registry)?;
        runtime.assets.set_nonblocking(true);
        runtime.set_audio_nonblocking(true);
        runtime.set_canvas_image_presenter(true);

        // Install desktop provider & text input presenter for IME and FileDialogs.
        let desktop = Arc::new(WebDesktopProvider::default());
        runtime.host.desktop_provider = Some(desktop.clone());
        runtime.host.text_input.set_presenter_available(true);
        runtime.host.text_input.focus(true);

        register_runtime_fonts(
            &mut runtime,
            init.default_font,
            init.overlay_font,
            init.loose_fonts,
            init.packed_fonts,
            init.text_hook_font_priority,
            H::CORE_ID,
        )?;

        let gpu_surface =
            BrowserGpuSurface::create(init.canvas, init.logical_canvas, init.prefer_webgl2).await?;
        init.hooks.prewarm_pipelines(&gpu_surface.renderer);

        let mixer = crysirror_audio::mixer::Mixer::new(crysirror_audio::mixer::MixerConfig {
            max_voices: crysirror_core::state::Limits::default().voice_count,
            ..Default::default()
        })?;

        let video_mode = match init.video_mode.as_deref() {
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
            text_hook_loaded: init.text_hook_loaded,
            text_hook_font_priority: init.text_hook_font_priority,
            text_hook_ext_cjk: init.text_hook_ext_cjk,
            last_pointer: [0, 0],
            latched_press_pointer: None,
            pending_release_pointer: None,
            last_save_capture: None,
            hooks: init.hooks,
        })
    }

    pub fn take_audio(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.pcm)
            .into_iter()
            .flatten()
            .collect()
    }

    pub fn commit_text(&mut self, text: &str) -> Result<bool> {
        crate::runtime_commit_text(&mut self.runtime, text)
    }

    pub fn preedit_text(&mut self, text: &str) -> Result<()> {
        crate::runtime_preedit_text(&mut self.runtime, text)
    }

    pub fn set_text_focus(&mut self, focused: bool) {
        self.runtime.host.text_input.focus(focused);
    }

    pub fn editor_key(&mut self, key_lo: u32, key_hi: u32, mods_lo: u32, mods_hi: u32) -> Result<bool> {
        let key = u64::from(key_lo) | (u64::from(key_hi) << 32);
        let mods = u64::from(mods_lo) | (u64::from(mods_hi) << 32);
        crate::runtime_editor_key(&mut self.runtime, key, mods)
    }

    pub fn has_focused_text_field(&self) -> bool {
        crate::runtime_has_focused_text_field(&self.runtime)
    }

    pub fn focused_text_field_rect(&self) -> Option<Vec<f32>> {
        crate::runtime_focused_text_field_rect(&self.runtime).map(|r| r.to_vec())
    }

    pub fn resolve_file_dialog(&self, id: u32, path: Option<String>) {
        self.desktop.resolve_file_dialog(id, path);
    }

    pub fn canvas_size(&self) -> Vec<u32> {
        vec![
            self.runtime.project.canvas[0],
            self.runtime.project.canvas[1],
        ]
    }

    pub fn set_video_mode(&mut self, mode: &str) {
        self.video_mode = match mode {
            "smooth" => "smooth".into(),
            _ => "original".into(),
        };
    }

    pub fn is_exiting(&self) -> bool {
        self.runtime.all_halted() || self.runtime.vm_sessions_halted()
    }

    pub fn request_close(&mut self) -> bool {
        self.runtime.request_close()
    }

    pub fn release_all_inputs(&mut self) {
        self.pressed_accum = 0;
        self.latched_press_pointer = None;
        self.pending_release_pointer = None;
    }

    pub fn presented_frames(&self) -> u32 {
        self.presented.min(u64::from(u32::MAX)) as u32
    }

    /// Consume the full-resolution gameplay RGBA frame captured from
    /// `H::SAVE_CAPTURE_SURFACE`, if fresh (within 300 ticks).
    /// Returns `[width_le: u32, height_le: u32, rgba...]` with opaque alpha,
    /// or an empty buffer when no recent capture is available.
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
                for px in out[8..].chunks_exact_mut(4) {
                    px[3] = 255;
                }
                out
            }
            _ => Vec::new(),
        }
    }

    pub fn diagnostic_snapshot(&self) -> String {
        let native: serde_json::Value = self
            .runtime
            .session_native_diagnostics()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or(serde_json::Value::Null);
        let mut map = serde_json::Map::new();
        map.insert("core".into(), serde_json::json!(H::CORE_ID));
        map.insert("backend".into(), serde_json::json!(self.gpu_surface.backend));
        map.insert(
            "adapter".into(),
            serde_json::json!(self.gpu_surface.adapter_name),
        );
        map.insert(
            "surfaceFormat".into(),
            serde_json::json!(format!("{:?}", self.gpu_surface.config.format)),
        );
        map.insert(
            "canvas".into(),
            serde_json::json!(self.runtime.project.canvas),
        );
        map.insert("videoMode".into(), serde_json::json!(self.video_mode));
        map.insert("presentedFrames".into(), serde_json::json!(self.presented));
        map.insert("ticks".into(), serde_json::json!(self.tick_count));
        map.insert(
            "textHookLoaded".into(),
            serde_json::json!(self.text_hook_loaded),
        );
        map.insert(
            "textHookFontPriority".into(),
            serde_json::json!(self.text_hook_font_priority),
        );
        map.insert(
            "textHookExtCjk".into(),
            serde_json::json!(self.text_hook_ext_cjk),
        );
        map.insert(
            "textHookHits".into(),
            serde_json::json!(native["text_hook_hits"].as_u64().unwrap_or(0)),
        );
        map.insert(
            "hasFocusedTextField".into(),
            serde_json::json!(self.has_focused_text_field()),
        );
        map.insert("exiting".into(), serde_json::json!(self.is_exiting()));
        map.insert(
            "uiRevision".into(),
            serde_json::json!(self.runtime.host.engine.ui.revision()),
        );
        let ch_stats = self.runtime.host.channel_audio.mixer.stats();
        map.insert(
            "audioMixerActiveVoices".into(),
            serde_json::json!(ch_stats.active),
        );
        map.insert(
            "audioMixerUnderrunFrames".into(),
            serde_json::json!(ch_stats.underrun_frames),
        );
        map.insert("audioMixerPeak".into(), serde_json::json!(ch_stats.peak));
        map.insert(
            "audioSceneUnderrunFrames".into(),
            serde_json::json!(self.mixer.stats().underrun_frames),
        );
        for (k, v) in self.hooks.extra_diagnostics(&native) {
            map.insert(k, v);
        }
        serde_json::Value::Object(map).to_string()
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
    ) -> Result<bool> {
        let down = u64::from(down_lo) | (u64::from(down_hi) << 32);
        let pressed = u64::from(pressed_lo) | (u64::from(pressed_hi) << 32);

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

        // Drive non-blocking async GPU readbacks (save thumbnails & screen captures).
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
            if let (Some(target_surface), Some(ready)) = (H::SAVE_CAPTURE_SURFACE, reader.as_ref())
            {
                if request.surface == target_surface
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
        let rendered = self
            .runtime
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

impl<H: WebEngineHooks> Drop for WebSessionCore<H> {
    fn drop(&mut self) {
        self.cancel_audio();
    }
}
