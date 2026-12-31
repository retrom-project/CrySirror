// SPDX-License-Identifier: MPL-2.0
//! wgpu backend, independent of winit and native VM instruction sets.
#![deny(unsafe_code)]
mod backdrop_mips;
#[cfg(target_arch = "wasm32")]
mod browser_readback;
mod composite;
mod texture_cache;
mod clip_sampling;
mod frame_history;
#[cfg(feature = "full-renderer")]
mod embedded;
#[cfg(feature = "full-renderer")]
pub use embedded::EmbeddedTarget;
pub mod geometry;
mod glyph_run;
#[cfg(feature = "full-renderer")]
mod hardware_rt;
#[cfg(feature = "full-renderer")]
pub mod lights;
#[cfg(feature = "full-renderer")]
pub mod particles;
#[cfg(feature = "full-renderer")]
pub mod pbr;
#[cfg(feature = "full-renderer")]
pub mod probes;
#[cfg(feature = "full-renderer")]
mod nd_title_glow;
#[cfg(feature = "full-renderer")]
mod nd_title_transfer;
#[cfg(feature = "full-renderer")]
mod program;
// The synchronous program service requires Send + Sync. Browser WebGPU
// handles stay on their owning JS thread and the web host uses CPU Canvas.
#[cfg(all(feature = "full-renderer", not(target_arch = "wasm32")))]
pub mod program_device;
mod profile;
mod projected_mesh;
mod stored_blend;
mod coverage;
mod pipeline;
pub use pipeline::PreparationPending;
#[cfg(feature = "full-renderer")]
mod puppet;
mod quad;
#[cfg(feature = "full-renderer")]
mod puppet_backdrop;
#[cfg(feature = "full-renderer")]
mod ray_geometry;
#[cfg(feature = "full-renderer")]
mod raytrace;
#[cfg(feature = "full-renderer")]
mod ray_lite;
#[cfg(feature = "full-renderer")]
pub mod rt_capabilities;
#[cfg(feature = "full-renderer")]
mod rt_pbr;
mod sampling;
pub mod text;
mod transition;
mod render_targets;
#[cfg(feature = "full-renderer")]
mod layer_program;
mod rgba_stencil;
#[cfg(feature = "full-renderer")]
pub mod vfx_gpu;
#[cfg(feature = "full-renderer")]
pub mod vfx_render;
#[cfg(feature = "full-renderer")]
pub mod vfx_reduced;
#[cfg(feature = "full-renderer")]
pub mod heat_displacement;
#[cfg(feature = "full-renderer")]
pub mod vsm;
use anyhow::{ensure, Context, Result};
pub use crysirror_core::graphics::{GraphicsCapabilities, RenderingPath};
use crysirror_core::service::MeshFrameHistoryProvider;
use crysirror_core::state::{ClientId, Color, Rect, SceneState, TextRun, Visual};
use crysirror_runtime::{assets::Assets, model::Scene3d};
use crysirror_scene::{
    layer::{rectangle, Blend, Paint},
    Primitive,
};
use geometry::{Vertex2d, Vertex3d, Viewport};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    sync::{mpsc, Arc},
};
use wgpu::util::DeviceExt;

pub struct Gpu {
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}
// The only unsafe operation in this renderer is the upstream experimental-API
// consent token. It never bypasses shader/AS validation or introduces pointers.
#[allow(unsafe_code)]
fn experimental_ray_query_token() -> wgpu::ExperimentalFeatures {
    // SAFETY: explicit hardware-RT selection opts into wgpu's experimental
    // ray-query contract. Only advertised features and validated bounds are
    // requested; all AS construction/query calls use wgpu's checked APIs.
    unsafe { wgpu::ExperimentalFeatures::enabled() }
}
impl Gpu {
    /// WebGL2 (`Backend::Gl`) does not allow distinct sRGB/non-sRGB view formats on a texture.
    pub fn supports_distinct_srgb_views(&self) -> bool {
        self.adapter.get_info().backend != wgpu::Backend::Gl
    }
    pub fn capabilities(&self) -> GraphicsCapabilities {
        #[cfg(feature = "full-renderer")]
        {
            GraphicsCapabilities {
                raster: true,
                // Compute profile, or the lite fragment profile where compute
                // storage is absent (ray_lite.rs).
                compute_raytrace: (self
                    .adapter
                    .get_downlevel_capabilities()
                    .flags
                    .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
                    && self.device.limits().max_storage_buffers_per_shader_stage >= 1
                    && self.device.limits().max_storage_textures_per_shader_stage >= 1
                    && !ray_lite::preferred(self))
                    || ray_lite::supported(self),
                hardware_raytrace: rt_capabilities::report(&self.adapter, Some(&self.device))
                    .enabled,
            }
        }
        #[cfg(not(feature = "full-renderer"))]
        {
            GraphicsCapabilities {
                raster: true,
                compute_raytrace: false,
                hardware_raytrace: false,
            }
        }
    }
    #[cfg(feature = "full-renderer")]
    pub fn hardware_rt_report(&self) -> rt_capabilities::HardwareRtReport {
        rt_capabilities::report(&self.adapter, Some(&self.device))
    }
    pub async fn request(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self> {
        Self::request_for(instance, surface, RenderingPath::Raster).await
    }
    /// Negotiate the explicitly requested path across compatible adapters. RT
    /// features are never enabled as a side effect of a raster/compute request.
    pub async fn request_for(
        instance: &wgpu::Instance,
        surface: Option<&wgpu::Surface<'_>>,
        path: RenderingPath,
    ) -> Result<Self> {
        let adapter = if path == RenderingPath::HardwareRaytrace {
            #[cfg(not(feature = "full-renderer"))]
            anyhow::bail!("hardware ray tracing disabled in this build");
            #[cfg(feature = "full-renderer")]
            {
            let all = instance.enumerate_adapters(wgpu::Backends::all()).await;
            let mut diagnostics = Vec::new();
            let mut candidates = Vec::new();
            for adapter in all {
                let report = rt_capabilities::report(&adapter, None);
                let compatible = surface.is_none_or(|s| adapter.is_surface_supported(s));
                diagnostics.push(format!(
                    "{} [{}]: {}",
                    report.adapter_name,
                    report.backend,
                    if !compatible {
                        "surface incompatible"
                    } else {
                        report.reason.as_deref().unwrap_or("available")
                    }
                ));
                if report.available && compatible {
                    candidates.push(adapter);
                }
            }
            candidates.sort_by_key(|a| match a.get_info().device_type {
                wgpu::DeviceType::DiscreteGpu => 0,
                wgpu::DeviceType::IntegratedGpu => 1,
                wgpu::DeviceType::VirtualGpu => 2,
                _ => 3,
            });
            candidates.into_iter().next().with_context(|| {
                format!(
                    "hardware ray tracing unavailable; {}",
                    diagnostics.join("; ")
                )
            })?
            }
        } else {
            instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    apply_limit_buckets: false,
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: surface,
                    force_fallback_adapter: false,
                })
                .await
                .context("no suitable GPU adapter")?
        };
        let rt = path == RenderingPath::HardwareRaytrace;
        #[cfg(feature = "full-renderer")]
        let mut limits = if rt {
            rt_capabilities::negotiate_limits(&adapter.limits())?
        } else if adapter.get_info().backend == wgpu::Backend::Gl
            || !adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
        {
            wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
        } else {
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits())
        };
        #[cfg(not(feature = "full-renderer"))]
        let mut limits = if adapter.get_info().backend == wgpu::Backend::Gl
            || !adapter
                .get_downlevel_capabilities()
                .flags
                .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
        {
            wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
        } else {
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits())
        };
        // Direct3D programs may declare constant buffers of 64 KiB.
        let uniform = adapter.limits().max_uniform_buffer_binding_size.min(64 << 10);
        limits.max_uniform_buffer_binding_size = limits.max_uniform_buffer_binding_size.max(uniform);
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("CrySirror"),
                required_features: profile::features(&adapter)
                    | (adapter.features() & wgpu::Features::TEXTURE_COMPRESSION_BC)
                    | (adapter.features() & wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
                    // Filterable R32Float frame copies for program draws.
                    | (adapter.features() & wgpu::Features::FLOAT32_FILTERABLE)
                    | if rt {
                        wgpu::Features::EXPERIMENTAL_RAY_QUERY
                    } else {
                        wgpu::Features::empty()
                    },
                required_limits: limits,
                experimental_features: if rt {
                    experimental_ray_query_token()
                } else {
                    wgpu::ExperimentalFeatures::disabled()
                },
                ..Default::default()
            })
            .await?;
        let gpu = Self {
            adapter,
            device,
            queue,
        };
        gpu.capabilities()
            .require(path)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(gpu)
    }
}

/// The single readback texture of `Paint::Backdrop`.
const BACKDROP_KEY: &str = "backdrop:frame";
/// The World rendered for `Paint::WorldView` this frame.
const WORLD_VIEW_KEY: &str = "world:view";
#[derive(Clone)]
struct Texture {
    bind: wgpu::BindGroup,
    view: wgpu::TextureView,
    texture: wgpu::Texture,
    bytes: u64,
}
struct Depth {
    size: [u32; 2],
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
}
pub struct RenderTarget<'a> {
    pub view: &'a wgpu::TextureView,
    pub size: [u32; 2],
}
struct Draw {
    rgba_contribution: bool,
    output: Option<(String, [u32; 2], u64)>,
    feedback_source: Option<String>,
    owner:u32,
    coverage:crysirror_scene::layer::coverage::Operation,
    key: String,
    range: Range<u32>,
    clip: Option<[f32; 4]>,
    blend: Blend,
    /// Paint::Backdrop's history mode: capture after drawing instead of before.
    capture_after: bool,
    /// (mask texture key, tone-curve texture key) when a layer filter applies.
    filter: Option<(String, String)>,
    /// This frame's layer program draw (`layer_program`).
    program: Option<usize>,
    /// A depth-tested mesh program draw into the frame: whether it writes.
    depth: Option<bool>,
}
/// GPU record of `LayerFilter` (see quad.wgsl).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct FilterGpu {
    a: [f32; 4],
    b: [f32; 4],
    c: [f32; 4],
    d: [f32; 4],
    e: [f32; 4],
    f: [f32; 4],
    g: [f32; 4],
    h: [f32; 4],
    i: [f32; 4],
}
/// Deduplicated per-frame filter table. Slot 0 stays reserved as the neutral
/// sentinel so every active filtered/stored-blend draw gets an index `>= 1`.
pub(crate) struct FilterRecords {
    records: Vec<FilterGpu>,
    dedup: std::collections::HashMap<[u8; std::mem::size_of::<FilterGpu>()], u32>,
}
impl FilterRecords {
    fn new(sentinel: FilterGpu) -> Self {
        Self {
            records: vec![sentinel],
            dedup: std::collections::HashMap::new(),
        }
    }
    pub(crate) fn push(&mut self, record: FilterGpu) -> f32 {
        let key: [u8; std::mem::size_of::<FilterGpu>()] = bytemuck::cast(record);
        if let Some(&idx) = self.dedup.get(&key) {
            return idx as f32;
        }
        let idx = self.records.len() as u32;
        self.records.push(record);
        self.dedup.insert(key, idx);
        idx as f32
    }
    fn len(&self) -> usize {
        self.records.len()
    }
    fn as_slice(&self) -> &[FilterGpu] {
        &self.records
    }
}
fn filter_gpu(f: &crysirror_scene::layer::LayerFilter,_viewport:[f32;4]) -> FilterGpu {
    use crysirror_scene::layer::Distortion;
    let coverage = f.mask.as_ref().and_then(|m|m.coverage);
    let flags = u32::from(f.tone_curve.is_some())
        | u32::from(f.mask.is_some()) << 1
        | u32::from(f.mask.as_ref().is_some_and(|m| m.gray_alpha)) << 2
        | u32::from(f.alpha_test) << 3
        | u32::from(f.ignore_tint_alpha) << 4
        | u32::from(f.encoded_sampling) << 5
        | u32::from(coverage.is_some()) << 14
        | u32::from(coverage.is_some_and(|c|c.canvas.is_some())) << 15
        | u32::from(f.stencil.is_some()) << 16
        | u32::from(f.stencil.as_ref().is_some_and(|s|s.nearest)) << 17
        | u32::from(f.stencil.as_ref().is_some_and(|s|s.outside_zero)) << 18
        | u32::from(f.stencil.as_ref().is_some_and(|s|s.rgba)) << 19;
    let (kind, p) = match f.distortion {
        None => (0., [0.; 5]),
        Some(Distortion::NineTap { offset, center_weight, neighbor_weight }) =>
            (9., [offset[0], offset[1], center_weight, neighbor_weight, 0.]),
        Some(Distortion::Quantized { steps, phase }) =>
            (10., [steps[0], steps[1], phase[0], phase[1], 0.]),
        Some(Distortion::Mosaic { cut, aspect }) => (1., [cut, aspect, 0., 0., 0.]),
        Some(Distortion::Raster {
            vertical,
            fractions,
            waves,
            power,
            progress,
        }) => (
            if vertical { 3. } else { 2. },
            [fractions, waves, power, progress, 0.],
        ),
        Some(Distortion::RadialBlur {
            center,
            power,
            coeff,
        }) => (4., [center[0], center[1], power, coeff, 0.]),
        Some(Distortion::Wave { vertical, amplitude, cycles, phase }) => (
            if vertical { 8. } else { 7. },
            [amplitude, cycles, phase, 0., 0.],
        ),
        Some(Distortion::RadialRipple {
            center,
            phase,
            frequency,
            amplitude,
        }) => (11., [center[0], center[1], phase, frequency, amplitude]),
        Some(Distortion::ThresholdFade {
            fade,
            threshold,
            invert,
        }) => (if invert { 6. } else { 5. }, [fade, threshold, 0., 0., 0.]),
    };
    let curve = f.tone_curve.as_ref();
    let mut record = FilterGpu {
        a: [f.mono, f.invert, f.bright, f.dark],
        b: [f.color_rate, f.color[0], f.color[1], f.color[2]],
        c: [f.add[0], f.add[1], f.add[2], flags as f32],
        d: [
            curve.map_or(0., |t| t.row),
            curve.map_or(0., |t| t.saturation),
            kind,
            p[0],
        ],
        e: [p[1], p[2], p[3], p[4]],
        f: {let weights=f.luma_weights.unwrap_or([0.2989,0.5886,0.1145]);[weights[0],weights[1],weights[2],f.rgb_alpha_power]},
        g: f.mask.as_ref().map_or([0.;4],|mask|{
            use crysirror_scene::layer::{MaskAlphaOperation, MaskChannel};
            let operation = match mask.alpha_operation {
                Some(MaskAlphaOperation::Limit) => 2.,
                Some(MaskAlphaOperation::Subtract) => 3.,
                None => if mask.preserve_source_alpha { 1. } else { 0. },
            };
            [match mask.channel{MaskChannel::Rgba=>0.,MaskChannel::Red=>1.,MaskChannel::Green=>2.,MaskChannel::Blue=>3.,MaskChannel::Alpha=>4.},mask.offset,operation,if mask.source_space {1.}else{0.}]
        }),
        h: [f.mask.as_ref().map_or(1.,|mask|mask.scale),f.multiply[0],f.multiply[1],f.multiply[2]],
        i: [0.;4],
    };
    if let Some(c) = coverage {
        record.g[1] = c.progress;
        record.g[2] = c.feather;
        record.g[3] = c.canvas.map_or(0.,|s|s[0] as f32);
        record.h[0] = c.canvas.map_or(0.,|s|s[1] as f32);
    }
    if let Some(canvas)=f.stencil.as_ref().map(|s|s.canvas).or_else(||coverage.and_then(|c|c.canvas)) {
        record.g[3]=canvas[0] as f32;record.h[0]=canvas[1] as f32;
    }
    if let Some(s)=&f.stencil {record.d[0]=s.origin[0];record.d[1]=s.origin[1];}
    record
}
fn filter_sampling(record:&mut FilterGpu,sampling:crysirror_scene::layer::ImageSampling) {
    use crysirror_scene::layer::{ImageSampleProfile,TextureAddressMode};
    let mut flags=record.c[3] as u32;
    if !sampling.linear { flags|=64; }
    if sampling.profile==ImageSampleProfile::StoredByte128 {
        flags|=32|128;
        flags|=match sampling.address_u {TextureAddressMode::ClampToEdge=>0,TextureAddressMode::Repeat=>256,TextureAddressMode::MirrorRepeat=>512};
        flags|=match sampling.address_v {TextureAddressMode::ClampToEdge=>0,TextureAddressMode::Repeat=>1024,TextureAddressMode::MirrorRepeat=>2048};
    }
    record.c[3]=flags as f32;
}
/// Shared pipeline caches and compatible layouts for one device and output
/// format. Isolated subtree renderers share these objects with their parent.
/// Render targets, uniforms, texture caches and temporal state stay per renderer.
struct DrawPipelines {
    composite: composite::CompositePipeline,
    #[cfg(feature = "full-renderer")]
    puppet: Arc<puppet::PuppetPipelines>,
    transition: Arc<transition::TransitionPipelines>,
    camera_layout: wgpu::BindGroupLayout,
    quads: quad::Quads,
    // Keep startup samples even when a runtime attaches its frame profiler later.
    timings: crysirror_tasks::profile::Profiler,
    mesh_pipeline: wgpu::RenderPipeline,
    ray_composite_pipeline: wgpu::RenderPipeline,
    coverage_layout: wgpu::BindGroupLayout,
    filter_layout: wgpu::BindGroupLayout,
    filter_uses_storage: bool,
    texture_layout: wgpu::BindGroupLayout,
    coverage_white: wgpu::BindGroup,
    _coverage_white_texture: wgpu::Texture,
}
/// Default admissible GPU texture bytes (desktop-class; see
/// [`Renderer::set_texture_budget`]).
pub const DEFAULT_TEXTURE_BUDGET: u64 = 256 * 1024 * 1024;

pub struct Renderer {
    draw_pipelines: Arc<DrawPipelines>,
    #[cfg(feature = "full-renderer")]
    programs: layer_program::Programs,
    /// Consecutive-frame capture (movies): temporal history carries over from
    /// the previous capture, so only the first capture accumulates warm-up passes.
    movie_capture: bool,
    movie_warmed: bool,
    coverage_planes:BTreeMap<u32,coverage::Plane>,
    blend_origin: [f32;2],
    presentation_scale: crysirror_core::service::PresentationScale,
    histories: Arc<frame_history::Provider>,
    profiler: crysirror_tasks::profile::Profiler,
    profile_frame: u64,
    gpu_timings: profile::GpuTimings,
    profile_intermediate_stages: bool,
    pub gpu: Arc<Gpu>,
    pub format: wgpu::TextureFormat,
    compositor: Option<composite::Compositor>,
    /// Content hashes of plain project images pinned by their first snapshot.
    snapshot_plain_images: std::collections::HashMap<(u32, String), blake3::Hash>,
    snapshot_rasterizations: u64,
    filter_buffer: Option<wgpu::Buffer>,
    /// WebGL2 (`!filter_uses_storage`) Rgba32Float LUT texture holding up to
    /// `16 * max_texture_dimension_2d` deduplicated `FilterGpu` records.
    filter_texture: Option<(wgpu::Texture, wgpu::TextureView, u32)>,
    mask_viewport:[f32;4],
    /// (mask key, curve key) → bind group over this frame's filter buffer.
    filter_binds: std::collections::HashMap<(String, String), wgpu::BindGroup>,
    engine_frame: Vec<Primitive>,
    sampler: wgpu::Sampler,
    /// Level builder of mipmapped backdrops, made on first use.
    backdrop_mips: Option<backdrop_mips::Generator>,
    /// Admissible GPU texture bytes. Desktop-class hosts keep the 256 MiB
    /// default; an embedded mobile host may raise it through
    /// [`Renderer::set_texture_budget`] when a retail frame legitimately
    /// references more (a scene held 325 textures / 268 MB in the Artemis
    /// 七人 boot, 2026-12-09).
    texture_budget: u64,
    /// Retained growable 2D vertex buffer reused across frames.
    quad_buffer: Option<wgpu::Buffer>,
    /// Last uploaded revision for each in-place dynamic `"surface:"` texture.
    surface_revisions: std::collections::HashMap<String, u64>,
    textures: BTreeMap<String, Texture>,
    recent_snapshots: texture_cache::RecentSnapshots,
    /// Explicit capture-only generations are bounded even in a headless host
    /// that prepares images without submitting a normal display frame.
    snapshot_readbacks: std::collections::VecDeque<String>,
    /// Logical scene draws are outside engine_frame; preserve their actual
    /// keys while an immutable capture temporarily installs a probe frame.
    scene_texture_keys: BTreeSet<String>,
    capture_texture_keys: BTreeSet<String>,
    snapshot_readers: BTreeMap<String, Vec<std::sync::Weak<dyn crysirror_core::service::AssetReader>>>,
    target_write_revisions: BTreeMap<String, u64>,
    pending_target_outputs: BTreeSet<String>,
    target_readback_serial: u64,
    flushing_target_writes: bool,
    glyph_cells: BTreeMap<glyph_run::GlyphCellKey, glyph_run::GlyphBitmap>,
    camera_buffer: wgpu::Buffer,
    camera_bind: wgpu::BindGroup,
    scene3d: Option<Scene3d>,
    mesh_buffer: Option<wgpu::Buffer>,
    mesh_count: u32,
    depth: Option<Depth>,
    /// The frame's layer depth buffer for depth-tested mesh programs.
    layer_depth: Option<Depth>,
    path: RenderingPath,
    #[cfg(feature = "full-renderer")]
    raytracer: Option<raytrace::RayTracer>,
    #[cfg(feature = "full-renderer")]
    ray_lite: Option<ray_lite::RayLite>,
    #[cfg(feature = "full-renderer")]
    hardware_rt: Option<hardware_rt::HardwareRt>,
    /// Physically based path (ADR 0010); created on first use.
    #[cfg(feature = "full-renderer")]
    pbr: Option<pbr::PbrRenderer>,
    transitions: transition::Transitions,
    transition: Option<crysirror_scene::layer::TransitionFrame>,
    /// Puppet layer targets and pipelines (ADR 0029).
    #[cfg(feature = "full-renderer")]
    puppets: puppet::PuppetRenderer,
    #[cfg(target_arch = "wasm32")]
    browser_readbacks: browser_readback::BrowserReadbackActor,
}
impl Renderer {
    /// Raises or lowers the admissible GPU texture bytes.
    ///
    /// The budget bounds the textures one presented frame may reference; a
    /// portable host keeps the 256 MiB default, while an embedded mobile
    /// host may raise it when a retail scene legitimately holds more
    /// (per-platform memory budgets: console hosts keep the default).
    pub fn set_texture_budget(&mut self, bytes: u64) {
        self.texture_budget = bytes;
    }

    /// Captures are consecutive movie frames: keep temporal history between
    /// captures instead of re-accumulating warm-up passes for each one.
    pub fn set_movie_capture(&mut self, enabled: bool) {
        self.movie_capture = enabled;
        self.movie_warmed = false;
    }
}

/// Colour and alpha blend components of a layer blend for straight (or, for
/// the premultiplying blends, premultiplied) fragment output.
fn layer_blend(blend: Blend) -> (wgpu::BlendComponent, wgpu::BlendComponent) {
    let fixed_blend = |src_factor, dst_factor| wgpu::BlendComponent { src_factor, dst_factor, operation: wgpu::BlendOperation::Add };
    let color = match blend {
        Blend::Normal => wgpu::BlendState::ALPHA_BLENDING.color,
        Blend::Add => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::SrcAlpha,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        },
        Blend::Subtract => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::SrcAlpha,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::ReverseSubtract,
        },
        Blend::Multiply => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Dst,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        Blend::Screen => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrc,
            operation: wgpu::BlendOperation::Add,
        },
        // Premultiplied source-atop: S·Da + D·(1 - Sa).
        Blend::Atop => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::DstAlpha,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        // Premultiplied PS multiply: S·D + D·(1 - Sa) = D·(1 - a + a·s).
        Blend::AtopMultiply => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Dst,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        },
        // Premultiplied PS screen: S·Da + D·(1 - S).
        Blend::AtopScreen => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::DstAlpha,
            dst_factor: wgpu::BlendFactor::OneMinusSrc,
            operation: wgpu::BlendOperation::Add,
        },
        // Straight colour replaced under the kept alpha: S·Da.
        Blend::AtopCopy => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::DstAlpha,
            dst_factor: wgpu::BlendFactor::Zero,
            operation: wgpu::BlendOperation::Add,
        },
        Blend::SourceOver => fixed_blend(wgpu::BlendFactor::One, wgpu::BlendFactor::OneMinusSrcAlpha),
        Blend::Modulate => fixed_blend(wgpu::BlendFactor::Zero, wgpu::BlendFactor::Src),
        Blend::InverseDestination => fixed_blend(wgpu::BlendFactor::OneMinusDst, wgpu::BlendFactor::Zero),
        Blend::ModulateAdd => fixed_blend(wgpu::BlendFactor::Dst, wgpu::BlendFactor::One),
        Blend::DestinationIn => fixed_blend(wgpu::BlendFactor::Zero, wgpu::BlendFactor::SrcAlpha),
        Blend::DestinationOut => fixed_blend(wgpu::BlendFactor::Zero, wgpu::BlendFactor::OneMinusSrcAlpha),
        Blend::Opaque => wgpu::BlendComponent::REPLACE,
        Blend::StoredByte { .. } => wgpu::BlendComponent::REPLACE,
    };
    // Atop keeps destination alpha; destination-in masks the complete
    // premultiplied destination without introducing source colour.
    let alpha = match blend {
        Blend::Atop | Blend::AtopMultiply | Blend::AtopScreen | Blend::AtopCopy => {
            wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            }
        }
        Blend::Opaque => wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Max,
        },
        Blend::SourceOver | Blend::Modulate | Blend::InverseDestination | Blend::ModulateAdd | Blend::DestinationIn | Blend::DestinationOut | Blend::StoredByte { .. } => color,
        _ => wgpu::BlendComponent::OVER,
    };
    (color, alpha)
}
const LAYER_ATTR: [wgpu::VertexAttribute; 6] =
    wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x2,2=>Float32x4,3=>Float32,4=>Float32x4,5=>Float32x4];
/// Index of a blend in the per-blend pipeline lists.
fn blend_slot(blend: Blend) -> usize {
    match blend {
        Blend::Normal => 0,
        Blend::Add => 1,
        Blend::Subtract => 2,
        Blend::Multiply => 3,
        Blend::Screen => 4,
        Blend::Atop => 5,
        Blend::AtopMultiply => 6,
        Blend::AtopScreen => 7,
        Blend::AtopCopy => 8,
        Blend::SourceOver => 9,
        Blend::Modulate => 10,
        Blend::InverseDestination => 11,
        Blend::ModulateAdd => 12,
        Blend::DestinationIn => 13,
        Blend::DestinationOut => 14,
        Blend::Opaque => 15,
        Blend::StoredByte { .. } => 0,
    }
}
/// Blends whose fragment stage emits premultiplied colour.
fn premultiplied_blend(blend: Blend) -> bool {
    matches!(blend, Blend::Multiply | Blend::Screen | Blend::Atop | Blend::AtopMultiply | Blend::AtopScreen)
}

impl DrawPipelines {
    fn new(gpu: &Gpu, format: wgpu::TextureFormat, present_format: wgpu::TextureFormat) -> Self {
        let timings = crysirror_tasks::profile::Profiler::default();
        let _setup = timings.span(0, "draw_pipelines.setup");
        let d = &gpu.device;
        let texture_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("image layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let quad_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("quad layout"),
            bind_group_layouts: &[Some(&texture_layout)],
            immediate_size: 0,
        });
        let camera_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camera layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let mesh_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mesh layout"),
            bind_group_layouts: &[Some(&camera_layout)],
            immediate_size: 0,
        });
        let filter_uses_storage = d.limits().max_storage_buffers_per_shader_stage > 0;
        let shaders = timings.span(0, "draw_pipelines.shader_modules");
        let quad_wgsl: std::borrow::Cow<'static, str> = if filter_uses_storage {
            crysirror_shaders::wgsl::QUAD_V2.into()
        } else {
            const FILTER_LUT_DECL: &str = "\
@group(1) @binding(0) var filters_tex: texture_2d<f32>;
fn load_filter(index: u32) -> LayerFilter {
    let dims = textureDimensions(filters_tex, 0);
    let max_idx = dims.y * 16u - 1u;
    let clamped = min(index, max_idx);
    let row = i32(clamped >> 4u);
    let col = i32((clamped & 15u) * 9u);
    return LayerFilter(
        textureLoad(filters_tex, vec2<i32>(col + 0, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 1, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 2, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 3, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 4, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 5, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 6, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 7, row), 0),
        textureLoad(filters_tex, vec2<i32>(col + 8, row), 0),
    );
}";
            crysirror_shaders::wgsl::QUAD_V2
                .replace(
                    "@group(1) @binding(0) var<storage, read> filters: array<LayerFilter>;",
                    FILTER_LUT_DECL,
                )
                .replace("filters[in.filter_index]", "load_filter(in.filter_index)")
                .into()
        };
        let quad_shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("quad shader"),
            source: wgpu::ShaderSource::Wgsl(quad_wgsl),
        });
        let mesh_shader = d.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mesh shader"),
            source: wgpu::ShaderSource::Wgsl(crysirror_shaders::wgsl::MESH.into()),
        });
        drop(shaders);
        const QUAD_ATTR: [wgpu::VertexAttribute; 4] =
            wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x2,2=>Float32x4,3=>Float32];
        const LAYER_ATTR: [wgpu::VertexAttribute; 6] =
            wgpu::vertex_attr_array![0=>Float32x4,1=>Float32x2,2=>Float32x4,3=>Float32,4=>Float32x4,5=>Float32x4];
        let filter_binding_ty = if filter_uses_storage {
            wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: None,
            }
        } else {
            wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            }
        };
        let filter_layout = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("layer filter layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: filter_binding_ty,
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });
        let coverage_layout=d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor{label:Some("ordered coverage layout"),entries:&[
            wgpu::BindGroupLayoutEntry{binding:0,visibility:wgpu::ShaderStages::FRAGMENT,ty:wgpu::BindingType::Texture{sample_type:wgpu::TextureSampleType::Float{filterable:true},view_dimension:wgpu::TextureViewDimension::D2,multisampled:false},count:None}
        ]});
        let coverage_white_texture=d.create_texture(&wgpu::TextureDescriptor{label:Some("neutral coverage"),size:wgpu::Extent3d{width:1,height:1,depth_or_array_layers:1},mip_level_count:1,sample_count:1,dimension:wgpu::TextureDimension::D2,format:wgpu::TextureFormat::Rgba8UnormSrgb,usage:wgpu::TextureUsages::TEXTURE_BINDING|wgpu::TextureUsages::COPY_DST,view_formats:&[]});
        gpu.queue.write_texture(wgpu::TexelCopyTextureInfo{texture:&coverage_white_texture,mip_level:0,origin:wgpu::Origin3d::ZERO,aspect:wgpu::TextureAspect::All},&[255;4],wgpu::TexelCopyBufferLayout{offset:0,bytes_per_row:Some(4),rows_per_image:Some(1)},wgpu::Extent3d{width:1,height:1,depth_or_array_layers:1});
        let white_view=coverage_white_texture.create_view(&Default::default());
        let coverage_white=d.create_bind_group(&wgpu::BindGroupDescriptor{label:Some("neutral coverage binding"),layout:&coverage_layout,entries:&[wgpu::BindGroupEntry{binding:0,resource:wgpu::BindingResource::TextureView(&white_view)}]});
        let filtered_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("filtered quad layout"),
            bind_group_layouts: &[Some(&texture_layout), Some(&filter_layout),Some(&coverage_layout)],
            immediate_size: 0,
        });
        const MESH_ATTR: [wgpu::VertexAttribute; 3] =
            wgpu::vertex_attr_array![0=>Float32x3,1=>Float32x3,2=>Float32x4];
        let mesh_pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            cache: None,
            label: Some("3D opaque"),
            layout: Some(&mesh_layout),
            vertex: wgpu::VertexState {
                module: &mesh_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex3d>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &MESH_ATTR,
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &mesh_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: Some(wgpu::DepthStencilState {
                format: wgpu::TextureFormat::Depth32Float,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
        });
        let ray_composite_pipeline = d.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            cache: None,
            label: Some("replace raytraced color"),
            layout: Some(&quad_layout),
            vertex: wgpu::VertexState {
                module: &quad_shader,
                entry_point: Some("vs_plain"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex2d>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &QUAD_ATTR,
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &quad_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
        });
        #[cfg(feature = "full-renderer")]
        let puppet = Arc::new(puppet::PuppetPipelines::new(
            d,
            &texture_layout,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            puppet::premultiplied_format(&gpu.adapter),
            timings.clone(),
        ));
        Self {
            composite: composite::CompositePipeline::new(d, format),
            #[cfg(feature = "full-renderer")]
            puppet,
            transition: Arc::new(transition::TransitionPipelines::new(
                d,
                &gpu.queue,
                format,
                present_format,
                gpu.supports_distinct_srgb_views(),
            )),
            camera_layout, texture_layout, filter_layout, filter_uses_storage, coverage_layout,
            quads: quad::Quads::new(d, format, quad_shader, quad_layout, filtered_layout, timings.clone()),
            timings,
            mesh_pipeline,
            ray_composite_pipeline,
            coverage_white,
            _coverage_white_texture: coverage_white_texture,
        }
    }
}

impl Renderer {
    pub fn new(gpu: Arc<Gpu>, format: wgpu::TextureFormat) -> Self {
        let draw_pipelines = Arc::new(DrawPipelines::new(&gpu, format, format));
        Self::with_draw_pipelines(gpu, format, draw_pipelines, false)
    }

    /// The destination is a display, so an 8-bit UNORM swapchain needs
    /// explicit sRGB encoding in the final pass. Offscreen draws never opt in.
    /// Keep internal render targets (composed frame, backdrop, snapshots, captures)
    /// in sRGB whenever the adapter supports sRGB render attachments (including WebGL2
    /// `SRGB8_ALPHA8`), so screen captures, blurs, blends, and thumbnails never
    /// suffer linear-vs-sRGB double-gamma darkening.
    pub fn new_for_surface(gpu: Arc<Gpu>, surface_format: wgpu::TextureFormat) -> Self {
        let unorm_surface = matches!(
            surface_format,
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
        );
        let srgb_candidate = surface_format.add_srgb_suffix();
        let internal_format = if unorm_surface
            && gpu
                .adapter
                .get_texture_format_features(srgb_candidate)
                .allowed_usages
                .contains(
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                )
        {
            srgb_candidate
        } else {
            surface_format
        };
        let draw_pipelines = Arc::new(DrawPipelines::new(&gpu, internal_format, surface_format));
        let encode = unorm_surface;
        Self::with_draw_pipelines(gpu, internal_format, draw_pipelines, encode)
    }

    fn with_draw_pipelines(gpu: Arc<Gpu>, format: wgpu::TextureFormat, draw_pipelines: Arc<DrawPipelines>, encode: bool) -> Self {
        let d = &gpu.device;
        let camera_buffer = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("camera"),
            size: 64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let camera_bind = d.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("camera"),
            layout: &draw_pipelines.camera_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buffer.as_entire_binding(),
            }],
        });
        let sampler = d.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("linear image"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        #[cfg(feature = "full-renderer")]
        let puppets = puppet::PuppetRenderer::new(draw_pipelines.puppet.clone());
        let transitions = transition::Transitions::new(draw_pipelines.transition.clone(), encode);
        Self {
            movie_capture: false,
            movie_warmed: false,
            presentation_scale:Default::default(),
            blend_origin: [0.;2],
            histories: frame_history::Provider::new(gpu.clone()),
            gpu_timings: profile::GpuTimings::new(&gpu),
            profile_intermediate_stages: false,
            profiler: Default::default(),
            profile_frame: 0,
            #[cfg(feature = "full-renderer")]
            puppets,
            format,
            #[cfg(feature = "full-renderer")]
            programs: layer_program::Programs::new(d, &draw_pipelines.texture_layout),
            compositor: None,
            snapshot_plain_images: std::collections::HashMap::new(),
            snapshot_rasterizations: 0,
            draw_pipelines,
            mask_viewport:[1.,1.,0.,0.],
            coverage_planes: BTreeMap::new(),
            filter_buffer: None,
            filter_texture: None,
            filter_binds: std::collections::HashMap::new(),
            engine_frame: Vec::new(),
            sampler,
            backdrop_mips: None,
            texture_budget: DEFAULT_TEXTURE_BUDGET,
            quad_buffer: None,
            surface_revisions: std::collections::HashMap::new(),
            textures: BTreeMap::new(),
            recent_snapshots: Default::default(),
            snapshot_readbacks: Default::default(),
            scene_texture_keys: Default::default(),
            capture_texture_keys: Default::default(),
            snapshot_readers: Default::default(),
            target_write_revisions: Default::default(),
            pending_target_outputs: Default::default(),
            target_readback_serial: 0,
            flushing_target_writes: false,
            glyph_cells: BTreeMap::new(),
            camera_buffer,
            camera_bind,
            scene3d: None,
            mesh_buffer: None,
            mesh_count: 0,
            depth: None,
            layer_depth: None,
            path: RenderingPath::Raster,
            #[cfg(feature = "full-renderer")]
            raytracer: None,
            #[cfg(feature = "full-renderer")]
            ray_lite: None,
            #[cfg(feature = "full-renderer")]
            hardware_rt: None,
            #[cfg(feature = "full-renderer")]
            pbr: None,
            transitions,
            transition: None,
            #[cfg(target_arch = "wasm32")]
            browser_readbacks: Default::default(),
            gpu,
        }
    }
    /// Drive any in-flight asynchronous browser GPU readbacks without blocking.
    #[cfg(target_arch = "wasm32")]
    pub fn poll_readbacks(&mut self) {
        self.browser_readbacks.poll(&self.gpu);
    }
    /// The PBR renderer once a PBR scene was set (statistics accessors).
    #[cfg(feature = "full-renderer")]
    pub fn pbr(&self) -> Option<&pbr::PbrRenderer> {
        self.pbr.as_ref()
    }
    /// This frame's screen transition (ADR 0022); `None` presents directly.
    pub fn set_transition(
        &mut self,
        transition: Option<crysirror_scene::layer::TransitionFrame>,
    ) -> Result<()> {
        if let Some(t) = &transition {
            ensure!(
                crysirror_scene::layer::transition_code_supported(t.code) && t.progress.is_finite(),
                "unsupported transition"
            );
            if t.code == crysirror_scene::layer::ORDERED_DITHER_TRANSITION_CODE {
                ensure!(
                    (1..=8192).contains(&t.options[0])
                        && (1..=8192).contains(&t.options[1])
                        && (0..=1).contains(&t.options[2])
                        && (1..=65_536).contains(&t.options[3])
                        && t.mask.is_none()
                        && !t.generated_mask,
                    "invalid ordered dither transition parameters"
                );
            }
        }
        self.transition = transition;
        Ok(())
    }
    fn sync_transition_mask(&mut self, assets: &mut Assets) -> Result<()> {
        let Some((owner, asset)) = self
            .transition
            .as_ref()
            .and_then(|t| Some((t.owner, t.mask.clone()?)))
        else {
            return Ok(());
        };
        let key = Self::dependency_image_key(assets, owner, &asset)?;
        if self.transitions.mask_key() == Some(key.as_str()) {
            return Ok(());
        }
        let (w, h, rgba) = match assets.surface(ClientId(owner), &asset) {
            Some(s) => (s.width, s.height, s.rgba.to_vec()),
            None => {
                let bytes = assets.read_for(ClientId(owner), &asset)?;
                let image = assets.decode_image(ClientId(owner), &asset, bytes.as_ref())?;
                (image.width, image.height, image.rgba)
            }
        };
        let limit = self.gpu.device.limits().max_texture_dimension_2d;
        ensure!(
            w > 0 && h > 0 && w <= limit && h <= limit,
            "transition mask dimensions"
        );
        self.transitions
            .set_mask(&self.gpu.device, &self.gpu.queue, key, w, h, &rgba);
        Ok(())
    }
    /// Select the PBR path with an extracted scene, or the legacy path with `None`.
    pub fn set_pbr_scene(&mut self, scene: Option<crysirror_scene::view::PbrScene>) -> Result<()> {
        #[cfg(not(feature = "full-renderer"))]
        {
            let _ = scene;
            Ok(())
        }
        #[cfg(feature = "full-renderer")]
        {
        let _span = self
            .profiler
            .span(self.profile_frame, "renderer.scene_pipelines");
        if let Some(scene) = &scene {
            let mut quality = scene.environment.raster_quality.unwrap_or_default();
            if low_memory_3d() {
                quality.samples = 1;
                quality.shadow_map_size = quality.shadow_map_size.min(1024);
                quality.anisotropy = quality.anisotropy.min(4);
            }
            let features = |format: wgpu::TextureFormat| {
                if self.gpu.device.features().contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES) {
                    self.gpu.adapter.get_texture_format_features(format)
                } else {
                    format.guaranteed_format_features(self.gpu.device.features())
                }
            };
            let color = features(pbr::HDR).flags;
            let depth = features(pbr::DEPTH).flags;
            quality.samples = [8, 4, 2, 1].into_iter().find(|&samples| {
                samples <= quality.samples && color.sample_count_supported(samples)
                    && depth.sample_count_supported(samples)
                    && (samples == 1 || color.contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE))
            }).unwrap_or(1);
            if self.pbr.as_ref().is_none_or(|p| p.quality != quality) {
                self.pbr = Some(pbr::PbrRenderer::new(self.gpu.clone(), self.format, quality)?);
            }
        }
        if let Some(p) = &mut self.pbr {
            p.set_profiler(self.profiler.clone(), self.profile_frame);
            p.set_hardware_rt(self.path == RenderingPath::HardwareRaytrace)?;
            p.set_scene(scene);
        }
        Ok(())
        }
    }
    fn pbr_active(&self) -> bool {
        #[cfg(feature = "full-renderer")]
        {
            self.pbr.as_ref().is_some_and(|p| p.active())
        }
        #[cfg(not(feature = "full-renderer"))]
        {
            false
        }
    }
    pub fn set_profiler(&mut self, profiler: crysirror_tasks::profile::Profiler, frame: u64) {
        self.profiler = profiler;
        self.profile_frame = frame;
        #[cfg(feature = "full-renderer")]
        if let Some(p) = &mut self.pbr {
            p.set_profiler(self.profiler.clone(), frame);
        }
    }
    /// Also sample the GPU work that produces puppet layer textures before composition.
    pub fn set_intermediate_gpu_profiling(&mut self, enabled: bool) {
        self.profile_intermediate_stages = enabled;
    }

    pub fn profile_report(&mut self) -> Result<serde_json::Value> {
        self.gpu_timings.poll(&self.gpu)?;
        let mut atlases = BTreeSet::new();
        for primitive in &self.engine_frame {
            if let Some(puppet) = &primitive.puppet {
                atlases.extend(puppet.textures.iter().map(|asset| (primitive.owner, asset.as_str())));
            }
        }
        #[cfg(feature = "full-renderer")]
        let mut puppets = self.puppets.resource_counts();
        #[cfg(not(feature = "full-renderer"))]
        let mut puppets = serde_json::json!({});
        puppets["referenced_sources"] = atlases.len().into();
        puppets["output_textures"] = self.textures.keys().filter(|key| key.starts_with("puppet:")).count().into();
        Ok(
            serde_json::json!({"draw_pipelines":self.draw_pipelines.timings.snapshot(),"timings":self.profiler.snapshot(),"cpu_trace":self.profiler.chrome_trace(),"gpu_timestamps_enabled":self.gpu_timings.enabled(),"gpu_samples_pending":self.gpu_timings.pending(),"gpu_samples_dropped":self.gpu_timings.dropped,"gpu_samples_failed":self.gpu_timings.failures,"snapshot_rasterizations":self.snapshot_rasterizations,"frame_history":self.histories.stats(),"puppets":puppets}),
        )
    }
    /// Explicit capture/shutdown completion; interactive frames use profile_report.
    pub fn profile_report_offline(&mut self) -> Result<serde_json::Value> {
        self.gpu_timings.finish_offline(&self.gpu)?;
        self.profile_report()
    }
    pub fn hardware_rt_stats(&self) -> Option<serde_json::Value> {
        #[cfg(feature = "full-renderer")]
        {
            if self.pbr_active() {
                return self.pbr.as_ref()?.hardware_rt_stats();
            }
            let stats = self.hardware_rt.as_ref()?.stats();
            Some(
                serde_json::json!({"builds_encoded":stats.builds_encoded,"primary_dispatches":stats.primary_dispatches,"shadow_dispatches":stats.shadow_dispatches,"triangles":stats.triangles,"blas_builds_encoded":stats.blas_builds_encoded,"tlas_builds_encoded":stats.tlas_builds_encoded,"resident_blas":stats.resident_blas,"instances":stats.instances,"cpu_geometry_hits":stats.cpu_geometry_hits,"cpu_geometry_misses":stats.cpu_geometry_misses}),
            )
        }
        #[cfg(not(feature = "full-renderer"))]
        {
            None
        }
    }
    pub fn set_rendering_path(&mut self, path: RenderingPath) -> Result<()> {
        #[cfg(feature = "full-renderer")]
        {
            self.gpu.capabilities().require(path).map_err(|e| {
                anyhow::anyhow!(
                    "{e}; {}",
                    self.gpu.hardware_rt_report().reason.unwrap_or_default()
                )
            })?;
            if let Some(p) = &mut self.pbr {
                p.set_hardware_rt(path == RenderingPath::HardwareRaytrace)?;
            }
            if path == RenderingPath::ComputeRaytrace && self.raytracer.is_none() && self.ray_lite.is_none() {
                if ray_lite::preferred(&self.gpu) {
                    self.ray_lite = Some(ray_lite::RayLite::new(&self.gpu));
                } else {
                    self.raytracer = Some(raytrace::RayTracer::new(&self.gpu));
                }
            }
        }
        #[cfg(not(feature = "full-renderer"))]
        {
            self.gpu.capabilities().require(path).map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        self.path = path;
        Ok(())
    }
    /// Trace `ComputeRaytrace` scenes through the lite fragment profile even
    /// where compute is available: previews the console profile on desktop
    /// (it is chosen automatically on GPUs without compute storage).
    #[cfg(feature = "full-renderer")]
    pub fn use_lite_rays(&mut self) -> Result<()> {
        ensure!(ray_lite::supported(&self.gpu), "GPU cannot run the lite ray profile");
        self.raytracer = None;
        self.ray_lite = Some(ray_lite::RayLite::new(&self.gpu));
        Ok(())
    }
    pub fn set_scene3d(&mut self, scene: Option<&Scene3d>) -> Result<()> {
        let vertices = match scene {
            Some(s) => geometry::triangles(s)?,
            None => Vec::new(),
        };
        self.mesh_count = u32::try_from(vertices.len())?;
        self.mesh_buffer = if vertices.is_empty() {
            None
        } else {
            Some(
                self.gpu
                    .device
                    .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                        label: Some("static 3D scene"),
                        contents: bytemuck::cast_slice(&vertices),
                        usage: wgpu::BufferUsages::VERTEX,
                    }),
            )
        };
        self.scene3d = scene.cloned();
        Ok(())
    }
    /// Install before VM boot: client-scoped GPU program devices (script
    /// GLSL Canvas programs) on this renderer's device.
    #[cfg(all(feature = "full-renderer", not(target_arch = "wasm32")))]
    pub fn program_device_provider(&self) -> Arc<dyn crysirror_core::service::ProgramDeviceProvider> {
        program_device::ProgramDevices::new(self.gpu.clone())
    }
    /// Install before VM boot; capabilities contain logical layer IDs only.
    pub fn mesh_frame_history_provider(&self) -> Arc<dyn MeshFrameHistoryProvider> {
        #[cfg(not(target_arch = "wasm32"))]
        { self.histories.clone() }
        #[cfg(target_arch = "wasm32")]
        { Arc::new(frame_history::BrowserHistory) }
    }
    /// Advance mesh feedback and isolated subtree input snapshots once per
    /// logical frame, also offscreen. No final framebuffer readback is needed.
    /// Queue submissions establish dependencies without a CPU readback fence.
    pub fn advance_frame_histories(
        &mut self,
        assets: &mut Assets,
        frame: Vec<Primitive>,
        canvas: [u32; 2],
    ) -> Result<()> {
        let composites = frame.iter().any(|p| p.composite.is_some());
        if !self.histories.active() && !composites {
            return Ok(());
        }
        let frame = if composites {
            frame
        } else {
            frame
                .into_iter()
                .filter(|p| {
                    p.puppet.is_some() && self.histories.registered(ClientId(p.owner), p.id)
                })
                .collect()
        };
        let previous = std::mem::take(&mut self.engine_frame);
        let result = self.set_engine_frame(frame).and_then(|()| {
            self.prepare_composites(assets, canvas)?;
            self.prepare_snapshots(assets)?;
            self.prepare(&SceneState::default(), assets, canvas)
                .map(|_| ())
        });
        self.engine_frame = previous;
        result
    }
    pub fn set_engine_frame(&mut self, frame: Vec<Primitive>) -> Result<()> {
        ensure!(frame.len() <= 32768, "extracted frame limit");
        for p in &frame {
            p.paint.validate()?;
            for allocation in p.target.iter().chain(p.output.iter()) {
                allocation.spec.validate()?;
                ensure!(allocation.owner == p.owner && allocation.generation != 0, "render target owner/generation");
            }
            ensure!(p.output.is_none() || !stored_blend::uses_stored(p), "stored-byte routed blending requires target-scoped destination capture");
            ensure!(p.output.is_none() || (p.coverage == crysirror_scene::layer::coverage::Operation::None && p.composite.is_none() && matches!(p.paint, Paint::Solid {..} | Paint::Image {..} | Paint::Text {..} | Paint::GlyphRun {..} | Paint::ProjectedMesh {..} | Paint::Mesh {..})), "unsupported routed composition payload");
            if let Some(filter) = p.filter.as_ref().filter(|filter| {
                cfg!(target_os = "vita")
                    && (filter.stencil.is_some()
                        || filter.mask.as_ref().is_some_and(|mask| mask.coverage.is_some()))
            }) {
                ensure!(filter.distortion.is_none() && !stored_blend::uses_stored(p),
                    "Vita continuous masks and canvas stencils require undistorted GPU blending");
            }
            if p.filter.as_ref().and_then(|f|f.stencil.as_ref()).is_some_and(|s|s.rgba) {
                ensure!(!matches!(p.paint,Paint::ProjectedMesh{..}) && matches!(p.blend,Blend::Normal|Blend::Add|Blend::Subtract|Blend::Multiply|Blend::Screen), "component matte needs a supported 2D blend");
            }
            if p.sampling != crysirror_scene::layer::ImageSampling::default() {
                ensure!(
                    // Shared extraction evaluates retained LegacyMesh into
                    // ProjectedMesh; that raster path already consumes the
                    // same sampler (projected_mesh.rs). Rejecting it here
                    // discarded a valid scene contract before preparation.
                    matches!(p.paint, Paint::Image { .. } | Paint::ProjectedMesh { .. })
                        && p.sampling.valid_uv(p.uv),
                    "invalid extracted image sampling: owner={} layer={} projected_mesh={} uv={:?} sampling={:?}",
                    p.owner, p.id, matches!(p.paint, Paint::ProjectedMesh { .. }), p.uv, p.sampling
                );
            }
            ensure!(
                p.size.iter().all(|v| *v > 0 && *v <= 16384)
                    && p.extent
                        .iter()
                        .all(|v| v.is_finite() && *v > 0. && *v <= 16384.)
                    && p.quad.iter().flatten().all(|v| v.is_finite())
                    && p.quad.iter().all(|v| v[3] > 0.)
                    && p.uv.iter().all(|v| v.is_finite()),
                "invalid extracted primitive"
            );
            if let Some(c) = p.clip {
                ensure!(
                    crysirror_scene::layer::rect_valid(c),
                    "invalid extracted clip"
                );
            }
        }
        self.engine_frame = frame;
        Ok(())
    }
    /// The texture `Paint::Backdrop` samples, in the composed frame's own format.
    fn ensure_backdrop(&mut self, size: [u32; 2]) -> Result<()> {
        let Some((_, raw, format)) = self.transitions.composing() else { return Ok(()) };
        if self.textures.get(BACKDROP_KEY).is_some_and(|t| { let s = t.texture.size(); [s.width, s.height] == size && s.width > 1 }) {
            return Ok(());
        }
        let distinct = self.gpu.supports_distinct_srgb_views() && raw != format;
        let tex_format = if distinct { raw } else { format };
        let view_formats: &[wgpu::TextureFormat] = if distinct { &[format] } else { &[] };
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(BACKDROP_KEY),
            size: wgpu::Extent3d { width: size[0].max(1), height: size[1].max(1), depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: tex_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
            view_formats,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor { format: Some(format), ..Default::default() });
        let bind = self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(BACKDROP_KEY),
            layout: &self.draw_pipelines.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        self.textures.insert(BACKDROP_KEY.to_owned(), Texture { bind, view, texture, bytes });
        Ok(())
    }
    /// A mipmapped backdrop (`Paint::Backdrop { mip_canvas }`): the canvas
    /// at `scale` frame multiples (within the device limit) with a full mip
    /// chain, sampled trilinearly through the frame's view format.
    fn ensure_backdrop_mips(&mut self, scale: [f32; 2], frame: [u32; 2]) -> Result<()> {
        let Some((_, raw, format)) = self.transitions.composing() else { return Ok(()) };
        let max = self.gpu.device.limits().max_texture_dimension_2d;
        let size = [0, 1].map(|i| ((frame[i].max(1) as f32 * scale[i]).ceil() as u32).clamp(1, max));
        let key = backdrop_mips::key(scale);
        let distinct = self.gpu.supports_distinct_srgb_views() && raw != format;
        let tex_format = if distinct { raw } else { format };
        let view_formats: &[wgpu::TextureFormat] = if distinct { &[format] } else { &[] };
        if self.textures.get(&key).is_some_and(|t| { let s = t.texture.size(); [s.width, s.height] == size && t.texture.format() == tex_format }) {
            return Ok(());
        }
        if self.backdrop_mips.as_ref().is_none_or(|g| g.format() != tex_format) {
            self.backdrop_mips = Some(backdrop_mips::Generator::new(&self.gpu.device, tex_format));
        }
        let levels = 32 - size[0].max(size[1]).leading_zeros();
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(&key),
            size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
            mip_level_count: levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: tex_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats,
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor { format: Some(format), ..Default::default() });
        let sampler = self.gpu.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("backdrop trilinear"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let bind = self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&key),
            layout: &self.draw_pipelines.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
            ],
        });
        // Level 0 plus the chain: 4/3 of the canvas.
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4 * 4 / 3;
        self.textures.insert(key, Texture { bind, view, texture, bytes });
        Ok(())
    }
    /// The target `Paint::WorldView` samples: the World at the frame's
    /// viewport size in the frame format, cleared transparent each frame.
    fn ensure_world_view(&mut self, size: [u32; 2]) -> Result<wgpu::TextureView> {
        let size = [size[0].max(1), size[1].max(1)];
        if let Some(t) = self.textures.get(WORLD_VIEW_KEY).filter(|t| {
            let s = t.texture.size();
            [s.width, s.height] == size && t.texture.usage().contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        }) {
            return Ok(t.view.clone());
        }
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(WORLD_VIEW_KEY),
            size: wgpu::Extent3d { width: size[0], height: size[1], depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let bind = self.gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(WORLD_VIEW_KEY),
            layout: &self.draw_pipelines.texture_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&self.sampler) },
            ],
        });
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        self.textures.insert(WORLD_VIEW_KEY.to_owned(), Texture { bind, view: view.clone(), texture, bytes });
        Ok(view)
    }
    fn upload(&mut self, key: String, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
        let limit = self.gpu.device.limits().max_texture_dimension_2d;
        ensure!(
            width > 0 && height > 0 && width <= limit && height <= limit,
            "texture exceeds device dimensions"
        );
        let bytes = u64::from(width) * u64::from(height) * 4;
        ensure!(bytes == rgba.len() as u64, "invalid RGBA length");
        let held = self.trim_recent_snapshots_for(bytes);
        ensure!(
            held + bytes <= self.texture_budget,
            "GPU texture cache exceeds the budget: `{key}` adds {bytes} bytes ({}x{}) over {held} held of {} and {} textures",
            width,
            height,
            self.texture_budget,
            self.textures.len()
        );
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(&key),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&Default::default());
        let bind = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(&key),
                layout: &self.draw_pipelines.texture_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
        self.textures.insert(
            key,
            Texture {
                bind,
                view,
                texture,
                bytes,
            },
        );
        Ok(())
    }
    fn puppet_size(p: &Primitive) -> [u32; 2] {
        #[cfg(feature = "full-renderer")]
        let max_target = puppet::MAX_TARGET;
        #[cfg(not(feature = "full-renderer"))]
        let max_target = 4096u32;
        [
            p.size[0].clamp(1, max_target),
            p.size[1].clamp(1, max_target),
        ]
    }
    /// An empty sRGB texture the GPU renders into (puppet layers).
    fn render_texture(&mut self, key: String, size: [u32; 2]) -> Result<()> {
        let bytes = u64::from(size[0]) * u64::from(size[1]) * 4;
        let held = self.trim_recent_snapshots_for(bytes);
        ensure!(
            held + bytes <= 256 * 1024 * 1024,
            "GPU texture cache exceeds 256 MiB: render target `{key}` adds {bytes} bytes ({}x{}) over {held} held and {} textures",
            size[0],
            size[1],
            self.textures.len()
        );
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(&key),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        let bind = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(&key),
                layout: &self.draw_pipelines.texture_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
        self.textures.insert(
            key,
            Texture {
                bind,
                view,
                texture,
                bytes,
            },
        );
        Ok(())
    }
    /// Texture-cache key of an image asset. Dynamic surfaces keep a stable key
    /// across revisions so video/canvas frames update the GPU texture in place
    /// via `write_texture` instead of destroying and recreating textures.
    fn image_key(assets: &Assets, owner: u32, asset: &str) -> Result<String> {
        Ok(match assets.surface(ClientId(owner), asset) {
            Some(_) => format!("surface:{}", assets.key(ClientId(owner), asset)?),
            None => format!(
                "image:{}@{}",
                assets.key(ClientId(owner), asset)?,
                assets.revision(ClientId(owner))
            ),
        })
    }
    /// Revision-bearing dependency key for transition masks and frame histories
    /// that cache content by key equality rather than syncing through `ensure_image`.
    fn dependency_image_key(assets: &Assets, owner: u32, asset: &str) -> Result<String> {
        Ok(match assets.surface(ClientId(owner), asset) {
            Some(s) => format!(
                "surface:{}@{}",
                assets.key(ClientId(owner), asset)?,
                s.revision
            ),
            None => format!(
                "image:{}@{}",
                assets.key(ClientId(owner), asset)?,
                assets.revision(ClientId(owner))
            ),
        })
    }
    fn ensure_image(
        &mut self,
        assets: &mut Assets,
        owner: u32,
        asset: &str,
        key: &str,
    ) -> Result<bool> {
        if key.starts_with("surface:") {
            let s = assets
                .surface(ClientId(owner), asset)
                .context("surface vanished")?
                .clone();
            if let Some(existing) = self.textures.get(key) {
                if self.surface_revisions.get(key) == Some(&s.revision) {
                    return Ok(true);
                }
                let extent = existing.texture.size();
                if extent.width == s.width && extent.height == s.height {
                    let bytes = u64::from(s.width) * u64::from(s.height) * 4;
                    ensure!(bytes == s.rgba.len() as u64, "invalid RGBA length");
                    self.gpu.queue.write_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: &existing.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        &s.rgba,
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(s.width * 4),
                            rows_per_image: Some(s.height),
                        },
                        wgpu::Extent3d {
                            width: s.width,
                            height: s.height,
                            depth_or_array_layers: 1,
                        },
                    );
                    self.surface_revisions.insert(key.to_owned(), s.revision);
                    return Ok(true);
                }
                // Dimensions changed: evict the old GPU texture and any sampler
                // aliases bound to it before reallocating at the new size.
                self.textures.remove(key);
                self.surface_revisions.remove(key);
                let suffix = format!(":{key}");
                self.textures
                    .retain(|k, _| !(k.starts_with("sampled:") && k.ends_with(&suffix)));
            }
            self.upload(key.to_owned(), s.width, s.height, &s.rgba)?;
            self.surface_revisions.insert(key.to_owned(), s.revision);
            return Ok(true);
        }
        if self.textures.contains_key(key) {
            return Ok(true);
        }
        if key.starts_with("image:") {
            if let Some(texture) = self.recent_snapshots.take(key) {
                self.textures.insert(key.to_owned(), texture);
                return Ok(true);
            }
        }
        let Some(image) = assets.image_for(ClientId(owner), asset)? else {
            return Ok(false);
        };
        self.upload(key.to_owned(), image.width, image.height, &image.rgba)?;
        Ok(true)
    }
    fn prepare(
        &mut self,
        scene: &SceneState,
        assets: &mut Assets,
        canvas: [u32; 2],
    ) -> Result<(Vec<clip_sampling::LayerVertex>, Vec<Draw>)> {
        let mut frame = self.engine_frame.clone();
        for (id, node) in scene.draw_order() {
            let (r, paint) = match &node.visual {
                Visual::Sprite(s) => (
                    s.bounds,
                    Paint::Image {
                        asset: s.asset.relative().into(),
                        tint: s.tint.0,
                    },
                ),
                Visual::Text(t) => (
                    t.bounds,
                    Paint::Text {
                        text: t.text.clone(),
                        font: t.font.clone(),
                        size: t.size_px,
                        color: t.color.0,
                        layout: t.layout_profile.clone(),
                    },
                ),
            };
            frame.push(rectangle(
                id.client.0,
                id.local,
                0,
                [r.x as f32, r.y as f32, r.width as f32, r.height as f32],
                paint,
                None,
                [node.z, 0],
            ));
        }
        // Dynamic puppet frames use the same mesh renderer as rig-driven frames.
        // Their source layer keeps its retained transform/opacity/order and does
        // not need a fictional rig asset merely to publish a worker result.
        for primitive in &mut frame {
            if primitive.puppet.is_some() && !matches!(primitive.paint, Paint::Puppet { .. } | Paint::Mesh { .. }) {
                primitive.paint = Paint::Puppet {
                    asset: String::new(),
                    tint: [255; 4],
                };
            }
        }
        frame.sort_by(crysirror_scene::layer::compare_primitives);
        // Retained runs remain logical engine state; only extraction expands
        // them to independent reusable glyph resources and transformed quads.
        let frame = self.expand_glyph_runs(frame, assets)?;
        // Freeze all old pictures before any new layer is drawn, including
        // mutual/cross-layer references. Duplicate extraction of one immutable
        // declaration does not advance history a second time.
        #[cfg(feature = "full-renderer")]
        let mut history_render = std::collections::BTreeMap::new();
        #[cfg(feature = "full-renderer")]
        let mut history_dependencies = BTreeMap::new();
        #[cfg(feature = "full-renderer")]
        {
            for p in &frame {
                if self.histories.registered(ClientId(p.owner), p.id) {
                    if let Some(mesh) = &p.puppet {
                        let size = Self::puppet_size(p);
                        let key = format!("puppet:{}:{}:{}x{}", p.owner, p.id, size[0], size[1]);
                        if !self.textures.contains_key(&key) {
                            self.render_texture(key.clone(), size)?;
                        }
                        let dependencies = mesh
                            .textures
                            .iter()
                            .map(|t| {
                                if crysirror_core::service::frame_history_layer(t).is_some() {
                                    Ok(t.clone())
                                } else {
                                    Self::dependency_image_key(assets, p.owner, t)
                                }
                            })
                            .collect::<Result<Vec<_>>>()?;
                        let needed = self.histories.begin(
                            p.owner,
                            p.id,
                            size,
                            mesh,
                            &self.textures[&key].texture,
                            &dependencies,
                        )?;
                        history_dependencies.insert((p.owner, p.id), dependencies);
                        history_render.insert((p.owner, p.id), needed);
                    }
                }
            }
            let mut sources = BTreeSet::new();
            for p in &frame {
                if history_render.get(&(p.owner, p.id)) == Some(&false) {
                    continue;
                }
                if let Some(mesh) = &p.puppet {
                    for texture in &mesh.textures {
                        if let Some(layer) = crysirror_core::service::frame_history_layer(texture) {
                            sources.insert((p.owner, layer));
                        }
                    }
                }
            }
            for (owner, layer) in sources {
                self.histories.freeze(owner, layer)?;
            }
        }
        let text = |p: &Primitive| -> Option<TextRun> {
            if let Paint::Text {
                text,
                font,
                size,
                color,
                layout,
            } = &p.paint
            {
                Some(TextRun {
                    text: text.clone(),
                    font: font.clone(),
                    size_px: *size,
                    bounds: Rect {
                        x: 0,
                        y: 0,
                        width: p.size[0],
                        height: p.size[1],
                    },
                    color: Color(*color),
                    layout_profile: layout.clone(),
                })
            } else {
                None
            }
        };
        let keys = frame
            .iter()
            .map(|p| {
                if let Some(target) = &p.target {
                    let key = Self::target_key(assets, target);
                    return Ok(if p.output.as_ref() == Some(target) { format!("{key}:read") } else { key });
                }
                match &p.paint {
                Paint::Solid { .. } => Ok("solid:white".to_string()),
                Paint::ProjectedMesh { .. } => Ok("solid:white".to_string()),
                Paint::LegacyMesh { .. } => anyhow::bail!("legacy mesh must be evaluated by shared layer extraction"),
                Paint::CoverageWrite{..}|Paint::CoverageReset{..}|Paint::GlyphView{..}|Paint::Group { .. } | Paint::OrderedState { .. } => anyhow::bail!("composition command must be consumed by shared layer extraction"),
                Paint::Backdrop { mip_canvas: Some(scale), .. } => Ok(backdrop_mips::key(*scale)),
                Paint::Backdrop { .. } => Ok(BACKDROP_KEY.to_string()),
                Paint::WorldView => Ok(WORLD_VIEW_KEY.to_string()),
                Paint::Snapshot { size, layers } => {
                    Self::snapshot_key(assets, p.owner, *size, layers)
                }
                Paint::Image { asset, .. } => {
                    Self::sampled_image_key(assets, p.owner, asset, p.sampling)
                }
                Paint::Text { .. } => assets.text.for_client(crysirror_core::state::ClientId(p.owner)).key(&text(p).expect("text paint")),
                Paint::GlyphRun { .. } => glyph_run::cached_texture_key(&self.glyph_cells, assets, p.owner, &p.paint),
                Paint::Puppet { .. } | Paint::Mesh { .. } => {
                    let [w, h] = Self::puppet_size(p);
                    Ok(format!("puppet:{}:{}:{w}x{h}", p.owner, p.id))
                }
            }})
            .collect::<Result<Vec<_>>>()?;
        // Layer filters: mask / tone-curve textures (white and identity by default).
        let coverage_owners: BTreeSet<_>=frame.iter().filter(|p|p.coverage!=crysirror_scene::layer::coverage::Operation::None).map(|p|p.owner).collect();
        let filter_keys = frame
            .iter()
            .map(|p| {
                let Some(f) = &p.filter else {
                    return Ok((p.target.as_ref().is_some_and(|t|t.spec.opaque)||coverage_owners.contains(&p.owner)||matches!(p.paint,Paint::ProjectedMesh{..}) || stored_blend::uses_stored(p)
                        ||p.sampling.profile==crysirror_scene::layer::ImageSampleProfile::StoredByte128)
                        .then(||("solid:white".to_string(),"curve:identity".to_string())));
                };
                let mask = match &f.mask {
                    Some(m) => Self::image_key(assets, p.owner, &m.asset)?,
                    None => "solid:white".to_string(),
                };
                let curve = match &f.tone_curve {
                    Some(t) => Self::image_key(assets, p.owner, &t.asset)?,
                    None => match &f.stencil {Some(s)=>Self::image_key(assets,p.owner,&s.asset)?,None=>"curve:identity".to_string()},
                };
                Ok(Some((mask, curve)))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut used: BTreeSet<String> = keys.iter().cloned().collect();
        // A mipmapped backdrop is copied from the plain capture.
        if frame.iter().any(stored_blend::uses_stored) || used.iter().any(|k| backdrop_mips::is_key(k)) { used.insert(BACKDROP_KEY.into()); }
        // Sampling aliases share the admitted image allocation. Keep its base
        // key resident so alias creation never requires a second image upload.
        for p in &frame {
            for target in p.target.iter().chain(p.output.iter()) {
                used.insert(Self::target_key(assets, target));
            }
            if let Paint::Image { asset, .. } = &p.paint {
                if p.target.is_none() {used.insert(Self::image_key(assets, p.owner, asset)?);}
            }
            if let Paint::ProjectedMesh { frame, .. } = &p.paint {
                for part in &frame.parts {
                    if let Some(program) = &part.program {
                        // Keep the exact revision bound by prepare_projected_mesh.
                        // Program images use raw keys, not a part's sampled alias.
                        for asset in program.images.iter().filter_map(|image| image.asset.as_deref()) {
                            used.insert(Self::image_key(assets, p.owner, asset)?);
                        }
                    } else if let Some(asset) = &part.texture {
                        used.insert(Self::image_key(assets,p.owner,asset)?);
                        used.insert(Self::sampled_image_key_filter(assets,p.owner,asset,p.sampling,part.linear)?);
                    }
                }
            }
        }
        let mut puppet_textures: Vec<Vec<String>> = Vec::new();
        for p in &frame {
            let names = match (&p.paint, &p.puppet) {
                (Paint::Puppet { .. } | Paint::Mesh { .. }, Some(f)) => f
                    .textures
                    .iter()
                    .map(|t| match crysirror_core::service::frame_history_layer(t) {
                        Some(id) => {
                            ensure!(
                                self.histories.registered(ClientId(p.owner), id),
                                "unreserved GPU frame history"
                            );
                            Ok(format!("history:{}:{id}", p.owner))
                        }
                        // A mesh may sample what the last Paint::Backdrop captured.
                        None if t == BACKDROP_KEY => Ok(BACKDROP_KEY.to_string()),
                        None => Self::image_key(assets, p.owner, t),
                    })
                    .collect::<Result<Vec<_>>>()?,
                _ => Vec::new(),
            };
            used.extend(names.iter().cloned());
            puppet_textures.push(names);
        }
        #[cfg(feature = "full-renderer")]
        self.puppets.retain(
            &keys
                .iter()
                .filter(|k| k.starts_with("puppet:"))
                .cloned()
                .collect(),
        );
        for (m, c) in filter_keys.iter().flatten() {
            used.insert(m.clone());
            used.insert(c.clone());
        }
        self.preserve_capture_textures(&mut used);
        self.retain_frame_textures(&used);
        self.glyph_cells
            .retain(|_, cell| used.contains(&cell.texture_key));
        if filter_keys.iter().any(Option::is_some) {
            if !self.textures.contains_key("solid:white") {
                self.upload("solid:white".into(), 1, 1, &[255; 4])?;
            }
            if !self.textures.contains_key("curve:identity") {
                let ramp: Vec<u8> = (0..=255u8).flat_map(|v| [v, v, v, 255]).collect();
                self.upload("curve:identity".into(), 256, 1, &ramp)?;
            }
            for (p, fk) in frame.iter().zip(&filter_keys) {
                let (Some(f), Some((mk, ck))) = (&p.filter, fk) else {
                    continue;
                };
                if let Some(m) = &f.mask {
                    self.ensure_image(assets, p.owner, &m.asset, mk)?;
                }
                if let Some(t) = &f.tone_curve {
                    self.ensure_image(assets, p.owner, &t.asset, ck)?;
                }
                if let Some(s)=&f.stencil {self.ensure_image(assets,p.owner,&s.asset,ck)?;}
            }
        }
        let mut records = FilterRecords::new(FilterGpu {
            a: [0.; 4],
            b: [0.; 4],
            c: [0.; 4],
            d: [0.; 4],
            e: [0.; 4],
            f: [0.2989,0.5886,0.1145,0.],
            g: [0.; 4],
            h: [1.; 4],
            i: [0.;4],
        });
        let mut vertices = Vec::with_capacity(frame.len() * 6);
        let mut draws = Vec::new();
        let mut pending_targets = BTreeSet::new();
        for p in &frame {
            for allocation in p.target.iter().chain(p.output.iter()) {
                let key = Self::target_key(assets,allocation);
                if !self.textures.contains_key(&key) { pending_targets.insert(key); }
            }
        }
        #[cfg(feature = "full-renderer")]
        self.programs.frame.clear();
        let mut coverage_active=BTreeMap::new();
        for (((p, key), fkeys), tex_keys) in
            frame.iter().zip(keys).zip(filter_keys).zip(puppet_textures)
        {
            use crysirror_scene::layer::coverage::Operation as C;
            let draw_canvas = p.output.as_ref().map_or(canvas, |t| t.spec.size);
            let output = p.output.as_ref().map(|t| (Self::target_key(assets, t), t.spec.size, t.revision));
            if output.as_ref().is_some_and(|(key,_,revision)| self.target_write_revisions.get(key)==Some(revision)) { continue; }
            if output.as_ref().is_some_and(|(key,_,_)| !self.textures.contains_key(key)) { continue; }
            if p.target.as_ref().is_some_and(|t| !self.textures.contains_key(&Self::target_key(assets,t))) { continue; }
            if p.target.is_some() && p.opacity == 0 { continue; }
            let active=coverage_active.entry(p.owner).or_insert(false);
            let consume=match p.coverage {C::None=>*active && p.output.is_none(),C::Write=>{*active=true;false},C::Reset{value}=>{*active=value!=255;false}};
            if let C::Reset{..}=p.coverage {
                draws.push(Draw{rgba_contribution:false,output:None,feedback_source:None,owner:p.owner,coverage:p.coverage,key:"solid:white".into(),range:0..0,clip:None,blend:Blend::Normal,capture_after:false,filter:None,program:None, depth: None});
                continue;
            }
            if matches!(p.paint,Paint::ProjectedMesh{..}) {
                self.prepare_projected_mesh(p,assets,draw_canvas,output,&mut records,&mut vertices,&mut draws,fkeys,consume)?;
                continue;
            }
            // The capture exists from the first frame a Backdrop layer has drawn.
            if tex_keys.iter().any(|key| (key == BACKDROP_KEY || backdrop_mips::is_key(key)) && !self.textures.contains_key(key)) {
                continue;
            }
            if fkeys.as_ref().is_some_and(|(a, b)| {
                !self.textures.contains_key(a) || !self.textures.contains_key(b)
            }) {
                if let Some((key,_,_)) = &output { pending_targets.insert(key.clone()); }
                continue;
            }
            let color = if p.target.is_some() {match &p.paint {Paint::Image {tint,..}=>*tint,_=>[255;4]}} else { match &p.paint {
                Paint::ProjectedMesh { .. } => unreachable!("projected mesh handled before quads"),
                Paint::LegacyMesh { .. } => unreachable!("legacy mesh evaluated during shared layer extraction"),
                Paint::CoverageWrite{..}|Paint::CoverageReset{..}|Paint::GlyphView{..}|Paint::Group { .. } | Paint::OrderedState { .. } => unreachable!("composition commands consumed during shared layer extraction"),
                Paint::Solid { color } => {
                    if !self.textures.contains_key(&key) {
                        self.upload(key.clone(), 1, 1, &[255; 4])?;
                    }
                    *color
                }
                // A placeholder until the frame's size is known at the copy.
                Paint::Backdrop { .. } => {
                    if !self.textures.contains_key(&key) {
                        self.upload(key.clone(), 1, 1, &[0; 4])?;
                    }
                    [255; 4]
                }
                // Replaced by the World target in `render`; empty without one.
                Paint::WorldView => {
                    if !self.textures.contains_key(&key) {
                        self.upload(key.clone(), 1, 1, &[0; 4])?;
                    }
                    [255; 4]
                }
                Paint::Snapshot { .. } => {
                    // A pending immutable dependency has not published a texture.
                    if !self.textures.contains_key(&key) {
                        continue;
                    }
                    [255; 4]
                }
                Paint::Image { asset, tint } => {
                    if !self.ensure_sampled_image(assets, p.owner, asset, &key, p.sampling)? {
                        if let Some((key,_,_)) = &output { pending_targets.insert(key.clone()); }
                        continue;
                    }
                    *tint
                }
                Paint::Puppet { tint, .. } | Paint::Mesh { tint, .. } => {
                    #[cfg(not(feature = "full-renderer"))]
                    {
                        let _ = tint;
                        anyhow::bail!("puppet/mesh rendering disabled in this build");
                    }
                    #[cfg(feature = "full-renderer")]
                    {
                    let size = Self::puppet_size(p);
                    if !self.textures.contains_key(&key) {
                        self.render_texture(key.clone(), size)?;
                    }
                    let mut ready = true;
                    if let Some(f) = &p.puppet {
                        for (t, k) in f.textures.iter().zip(&tex_keys) {
                            if let Some(id) = crysirror_core::service::frame_history_layer(t) {
                                let texture = self.histories.history(p.owner, id)?;
                                let view = texture.create_view(&Default::default());
                                let bind =
                                    self.gpu
                                        .device
                                        .create_bind_group(&wgpu::BindGroupDescriptor {
                                            label: Some("frame history binding"),
                                            layout: &self.draw_pipelines.texture_layout,
                                            entries: &[
                                                wgpu::BindGroupEntry {
                                                    binding: 0,
                                                    resource: wgpu::BindingResource::TextureView(
                                                        &view,
                                                    ),
                                                },
                                                wgpu::BindGroupEntry {
                                                    binding: 1,
                                                    resource: wgpu::BindingResource::Sampler(
                                                        &self.sampler,
                                                    ),
                                                },
                                            ],
                                        });
                                self.textures.insert(
                                    k.clone(),
                                    Texture {
                                        texture,
                                        view,
                                        bind,
                                        bytes: 0,
                                    },
                                );
                            } else {
                                ready &= self.ensure_image(assets, p.owner, t, k)?;
                            }
                        }
                    }
                    if !ready {
                        continue;
                    }
                    let textures = &self.textures;
                    if history_render.get(&(p.owner, p.id)) != Some(&false) {
                        let mut encoder = self.gpu.device.create_command_encoder(
                            &wgpu::CommandEncoderDescriptor { label: Some("puppet") },
                        );
                        let sample = if self.profile_intermediate_stages {
                            self.gpu_timings.begin(&mut encoder, self.profiler.clone(), self.profile_frame, "puppet")
                        } else {
                            None
                        };
                        self.puppets.encode(
                            &self.gpu.device,
                            &mut encoder,
                            &self.draw_pipelines.texture_layout,
                            &self.sampler,
                            &key,
                            size,
                            p.puppet.as_deref(),
                            &|i| {
                                tex_keys
                                    .get(i as usize)
                                    .and_then(|k| textures.get(k))
                                    .map(|t| &t.bind)
                            },
                            &textures[&key].view,
                        )?;
                        self.gpu_timings.end(&mut encoder, sample);
                        self.gpu.queue.submit(Some(encoder.finish()));
                        self.gpu_timings.submitted(&self.gpu, sample);
                        if let Some(mesh) = &p.puppet {
                            self.histories.complete(
                                p.owner,
                                p.id,
                                mesh.clone(),
                                textures[&key].texture.clone(),
                                history_dependencies
                                    .remove(&(p.owner, p.id))
                                    .unwrap_or_default(),
                            )?;
                        }
                    }
                    *tint
                    }
                }
                Paint::Text { color, .. } => {
                    if !self.textures.contains_key(&key) {
                        let run = text(p).expect("text paint");
                        let pixels = assets.text.for_client(crysirror_core::state::ClientId(p.owner)).rasterize(&run)?;
                        self.upload(key.clone(), p.size[0], p.size[1], &pixels)?;
                    }
                    *color
                }
                Paint::GlyphRun { color, .. } => {
                    if !self.textures.contains_key(&key) {
                        let cell_key = glyph_run::cell_key(assets, p.owner, &p.paint)?;
                        let cell = self
                            .glyph_cells
                            .get(&cell_key)
                            .context("glyph resource vanished")?;
                        let (width, height, rgba) = (cell.width, cell.height, cell.rgba.clone());
                        self.upload(key.clone(), width, height, &rgba)?;
                    }
                    *color
                }
            }};
            if p.filter.as_ref().and_then(|f|f.stencil.as_ref()).is_some_and(|s|s.rgba) {
                self.prepare_rgba_stencil(p,draw_canvas,color,key,fkeys,output,consume,&mut records,&mut vertices,&mut draws,assets)?;
                continue;
            }
            let start = vertices.len() as u32;
            let mut quad = clip_sampling::quad(p, draw_canvas, color);
            // Transparent solid containers (common VM group roots) cannot
            // change any pixel under these blends: the unfiltered shader
            // emits white·colour, and each blend is the identity for it.
            // Rasterising them anyway costs a full-target fill per layer.
            if p.target.is_none() && matches!(p.paint,Paint::Solid{..}) && !consume && p.filter.is_none()
                && p.coverage==C::None
                && p.sampling.profile!=crysirror_scene::layer::ImageSampleProfile::StoredByte128 {
                let alpha_zero=quad.iter().all(|v|v.color[3]==0.);
                let all_zero=quad.iter().all(|v|v.color==[0.;4]);
                if match p.blend {
                    Blend::Normal|Blend::Add|Blend::Subtract=>alpha_zero,
                    Blend::SourceOver|Blend::Screen=>all_zero,
                    _=>false,
                } {
                    continue;
                }
            }
            if p.target.as_ref().is_some_and(|t|t.spec.opaque) || consume || p.filter.is_some() || matches!(p.blend,Blend::StoredByte{..})
                ||p.sampling.profile==crysirror_scene::layer::ImageSampleProfile::StoredByte128 {
                let mut record=filter_gpu(&p.filter.clone().unwrap_or_default(),if p.output.is_some(){[1.,1.,0.,0.]}else{self.mask_viewport});
                filter_sampling(&mut record,p.sampling);
                stored_blend::configure(&mut record,p.blend,if p.output.is_some(){[0.;2]}else{self.blend_origin},p.opacity);
                if p.target.as_ref().is_some_and(|t|t.spec.opaque) { record.i[3]=(record.i[3] as u32 | 1) as f32; }
                coverage::configure(&mut record,consume);
                let index = records.push(record);
                for v in &mut quad {
                    v.filter = index;
                }
            }
            let program = match p.filter.as_ref().and_then(|f| f.program.as_ref()) {
                Some(program) => {
                    #[cfg(feature = "full-renderer")]
                    {
                        let mut extra_keys = Vec::new();
                        let mut ready = true;
                        for asset in &program.images {
                            let k = Self::image_key(assets, p.owner, asset)?;
                            ready &= self.ensure_image(assets, p.owner, asset, &k)?;
                            extra_keys.push(k);
                        }
                        if !ready {
                            if let Some((key,_,_)) = &output { pending_targets.insert(key.clone()); }
                            continue;
                        }
                        let extra: Vec<&wgpu::TextureView> = extra_keys.iter().map(|k| &self.textures[k].view).collect();
                        Some(self.programs.prepare(&self.gpu.device, &self.draw_pipelines, self.format, &self.sampler, program, p.blend, &self.textures[&key].view, &extra)?)
                    }
                    #[cfg(not(feature = "full-renderer"))]
                    {
                        let _ = program;
                        anyhow::bail!("layer shader programs disabled in this build");
                    }
                }
                None => None,
            };
            vertices.extend_from_slice(&quad);
            draws.push(Draw { depth: None,
                program,
                rgba_contribution:false,
                output,
                feedback_source: p.target.as_ref().filter(|t|p.output.as_ref()==Some(*t)).map(|t|Self::target_key(assets,t)),
                owner:p.owner,coverage:p.coverage,
                key,
                range: start..start + 6,
                clip: p.clip,
                blend: p.blend,
                capture_after: matches!(p.paint, Paint::Backdrop { history: true, .. }),
                filter: fkeys,
            });
        }
        // Each destination is admitted as one dependency set. No partial
        // alpha writes are replayed when a later image/curve finishes loading.
        loop {
            let before = pending_targets.len();
            for p in &frame {
                if let (Some(source),Some(destination)) = (&p.target,&p.output) {
                    if pending_targets.contains(&Self::target_key(assets,source)) {
                        pending_targets.insert(Self::target_key(assets,destination));
                    }
                }
            }
            if pending_targets.len()==before { break; }
        }
        draws.retain(|draw|draw.output.as_ref().is_none_or(|(key,_,_)|!pending_targets.contains(key)));
        self.pending_target_outputs = pending_targets;
        // Upload this frame's deduplicated filter records and (re)build mask/curve bind groups.
        self.filter_binds.clear();
        if records.len() > 1 || draws.iter().any(|d| d.filter.is_some()) {
            let filter_resource: wgpu::BindingResource<'_> = if self.draw_pipelines.filter_uses_storage {
                let bytes: &[u8] = bytemuck::cast_slice(records.as_slice());
                let required_size = (bytes.len() as u64).next_power_of_two();
                if self
                    .filter_buffer
                    .as_ref()
                    .map_or(true, |b| b.size() < required_size)
                {
                    self.filter_buffer = Some(self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("layer filters"),
                        size: required_size,
                        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    }));
                }
                let buffer = self.filter_buffer.as_ref().unwrap();
                self.gpu.queue.write_buffer(buffer, 0, bytes);
                buffer.as_entire_binding()
            } else {
                const FILTERS_PER_ROW: usize = 16;
                const TEXELS_PER_FILTER: u32 = 9;
                const LUT_WIDTH: u32 = (FILTERS_PER_ROW as u32) * TEXELS_PER_FILTER; // 144 texels -> 2304 B/row
                let max_rows = self.gpu.device.limits().max_texture_dimension_2d.max(1);
                let max_filters = (max_rows as usize).saturating_mul(FILTERS_PER_ROW);
                let slice = records.as_slice();
                let count = slice.len().min(max_filters);
                let used_rows = count.div_ceil(FILTERS_PER_ROW).max(1) as u32;
                let needs_alloc = self
                    .filter_texture
                    .as_ref()
                    .is_none_or(|(_, _, h)| *h < used_rows);
                if needs_alloc {
                    let alloc_rows = used_rows.next_power_of_two().min(max_rows);
                    let tex = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("layer filters lut"),
                        size: wgpu::Extent3d {
                            width: LUT_WIDTH,
                            height: alloc_rows,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::Rgba32Float,
                        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                        view_formats: &[],
                    });
                    let view = tex.create_view(&Default::default());
                    self.filter_texture = Some((tex, view, alloc_rows));
                }
                let (tex, view, _) = self.filter_texture.as_ref().unwrap();
                let padded_len = (used_rows as usize) * FILTERS_PER_ROW;
                let mut padded = Vec::with_capacity(padded_len);
                padded.extend_from_slice(&slice[..count]);
                padded.resize(padded_len, slice[0]);
                self.gpu.queue.write_texture(
                    tex.as_image_copy(),
                    bytemuck::cast_slice(&padded),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(LUT_WIDTH * 16),
                        rows_per_image: Some(used_rows),
                    },
                    wgpu::Extent3d {
                        width: LUT_WIDTH,
                        height: used_rows,
                        depth_or_array_layers: 1,
                    },
                );
                wgpu::BindingResource::TextureView(view)
            };
            for d in &draws {
                let Some((mk, ck)) = &d.filter else { continue };
                if self.filter_binds.contains_key(&(mk.clone(), ck.clone())) {
                    continue;
                }
                let bind = self
                    .gpu
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("layer filter"),
                        layout: &self.draw_pipelines.filter_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: filter_resource.clone(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::TextureView(
                                    &self.textures[mk].view,
                                ),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: wgpu::BindingResource::TextureView(
                                    &self.textures[ck].view,
                                ),
                            },
                            wgpu::BindGroupEntry {
                                binding:3,
                                resource:wgpu::BindingResource::TextureView(&self.textures
                                    .get(BACKDROP_KEY).unwrap_or(&self.textures["solid:white"]).view),
                            },
                        ],
                    });
                self.filter_binds.insert((mk.clone(), ck.clone()), bind);
            }
        }
        Ok((vertices, draws))
    }
    fn depth(&mut self, size: [u32; 2]) {
        if self.depth.as_ref().is_some_and(|d| d.size == size) {
            return;
        }
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("depth"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        self.depth = Some(Depth {
            size,
            _texture: texture,
            view,
        });
    }
    pub fn set_presentation_scale(&mut self, mode:crysirror_core::service::PresentationScale) {
        self.presentation_scale=mode;
    }
    pub fn render(
        &mut self,
        scene: &SceneState,
        assets: &mut Assets,
        target: RenderTarget<'_>,
        canvas: [u32; 2],
        background: [u8; 4],
    ) -> Result<()> {
        ensure!(
            target.size.iter().all(|n| *n > 0) && canvas.iter().all(|n| *n > 0),
            "zero-size render target"
        );
        ensure!(
            target
                .size
                .iter()
                .all(|n| *n <= self.gpu.device.limits().max_texture_dimension_2d),
            "render target too large"
        );
        self.scene_texture_keys = Self::scene_cache_keys(assets, scene)?;
        self.prepare_render_targets(assets)?;
        self.prepare_snapshots(assets)?;
        self.prepare_composites(assets, canvas)?;
        //Destination bindings are built during prepare. Admit the actual
        //composition texture first, including on the renderer's first frame,
        //so StoredByte never retains the neutral fallback in its bind group.
        if !self.flushing_target_writes { self.transitions.begin(&self.gpu.device,target.size); }
        let blend_viewport=Viewport::with_mode(canvas,target.size,self.presentation_scale);
        self.mask_viewport=[target.size[0] as f32/blend_viewport.width,target.size[1] as f32/blend_viewport.height,
            blend_viewport.x/blend_viewport.width,blend_viewport.y/blend_viewport.height];
        self.blend_origin=[blend_viewport.x.max(0.).floor(),blend_viewport.y.max(0.).floor()];
        // A layer program over a Backdrop paint binds the capture texture
        // while preparing, so it is admitted at its size before too.
        let pbr_active = !self.flushing_target_writes && self.pbr_active();
        let frame_alpha_always_opaque = !self.flushing_target_writes
            && background[3] == 255
            && !pbr_active
            && self.path == RenderingPath::Raster
            && self.engine_frame.iter().all(primitive_preserves_opaque_alpha);
        if self.engine_frame.iter().any(|p| {
            matches!(p.paint, Paint::Backdrop { .. })
                || stored_blend::needs_backdrop_capture(
                    p,
                    self.flushing_target_writes,
                    frame_alpha_always_opaque,
                )
        }) {
            let vp=Viewport::with_mode(canvas,target.size,self.presentation_scale);
            let size=[vp.width.ceil() as u32,vp.height.ceil() as u32];
            self.ensure_backdrop(size)?;
            let scales:Vec<[f32;2]>=self.engine_frame.iter().filter_map(|p|match p.paint {Paint::Backdrop{mip_canvas:Some(scale),..}=>Some(scale),_=>None}).collect();
            for scale in scales { self.ensure_backdrop_mips(scale,size)?; }
        }
        let owners=self.engine_frame.iter().filter(|p|p.coverage!=crysirror_scene::layer::coverage::Operation::None).map(|p|p.owner).collect();
        self.ensure_coverage(&owners,target.size)?;
        let (vertices, draws) = self.prepare(scene, assets, canvas)?;
        let draws = coalesce_draws(
            draws,
            self.flushing_target_writes,
            frame_alpha_always_opaque,
        );
        let world_target = if !self.flushing_target_writes && draws.iter().any(|d| d.key == WORLD_VIEW_KEY) {
            let vp = Viewport::with_mode(canvas, target.size, self.presentation_scale);
            let size = [vp.width.ceil() as u32, vp.height.ceil() as u32];
            Some((self.ensure_world_view(size)?, size))
        } else {
            None
        };
        self.sync_transition_mask(assets)?;
        if !self.flushing_target_writes { self.depth(target.size); }
        if draws.iter().any(|d| d.depth.is_some()) && self.layer_depth.as_ref().is_none_or(|d| d.size != target.size) {
            let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("layer depth"),
                size: wgpu::Extent3d { width: target.size[0], height: target.size[1], depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Depth32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            self.layer_depth = Some(Depth { size: target.size, _texture: texture, view });
        }
        let layer_depth = self.layer_depth.as_ref().filter(|_| draws.iter().any(|d| d.depth.is_some())).map(|d| d.view.clone());
        if let Some(s) = self.scene3d.as_ref().filter(|_|!self.flushing_target_writes) {
            self.gpu.queue.write_buffer(
                &self.camera_buffer,
                0,
                bytemuck::bytes_of(&geometry::camera(s, canvas)),
            );
        }
        let has_quads = !vertices.is_empty();
        if has_quads {
            let bytes: &[u8] = bytemuck::cast_slice(&vertices);
            let required = (bytes.len() as u64).next_power_of_two().max(4096);
            if self.quad_buffer.as_ref().is_none_or(|b| b.size() < required) {
                self.quad_buffer = Some(self.gpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("2D frame"),
                    size: required,
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            self.gpu
                .queue
                .write_buffer(self.quad_buffer.as_ref().unwrap(), 0, bytes);
        }
        self.gpu_timings.poll(&self.gpu)?;
        let _profile_span = self
            .profiler
            .span(self.profile_frame, "renderer.prepare_encode_submit");
        let vp = Viewport::with_mode(canvas, target.size, self.presentation_scale);
        let color = geometry::tint(background);
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        // Each render owns a fresh encoder and submits internally on success.
        // Any tokens left by a prior error belong to an abandoned encoder.
        #[cfg(feature = "full-renderer")]
        if !self.flushing_target_writes {
            if let Some(p) = &mut self.pbr { p.cancel_unsubmitted_vfx()?; }
        }
        let gpu_sample =
            self.gpu_timings
                .begin(&mut encoder, self.profiler.clone(), self.profile_frame, "frame");
        // Compose into a retained frame; `transitions.finish` presents it.
        let flushing_target_writes = self.flushing_target_writes;
        if !flushing_target_writes { self.transitions.begin(&self.gpu.device, target.size); }
        let draw_uses_gamma_hw = |draw: &Draw, alpha_opaque: bool| -> Option<stored_blend::GammaHwBlend> {
            if flushing_target_writes
                || draw.output.is_some()
                || draw.coverage != crysirror_scene::layer::coverage::Operation::None
                || draw.depth.is_some()
                || draw.program.is_some()
                || draw.rgba_contribution
            {
                return None;
            }
            stored_blend::gamma_hw_blend(draw.blend, alpha_opaque)
        };
        let needs_backdrop_source = draws.iter().any(|draw| {
            draw.key == BACKDROP_KEY
                || backdrop_mips::is_key(&draw.key)
                || (matches!(draw.blend, Blend::StoredByte { .. })
                    && draw_uses_gamma_hw(draw, frame_alpha_always_opaque).is_none())
        });
        let backdrop_source = if needs_backdrop_source {
            self.ensure_backdrop([vp.width.ceil() as u32, vp.height.ceil() as u32])?;
            self.transitions.composing()
        } else {
            None
        };
        let needs_gamma_buf = !flushing_target_writes
            && self.transitions.needs_gamma_compose_buffer();
        if needs_gamma_buf
            && draws
                .iter()
                .any(|draw| draw_uses_gamma_hw(draw, frame_alpha_always_opaque).is_some())
        {
            let _ = self.transitions.ensure_gamma_compose(&self.gpu.device, target.size);
        }
        let frame_view = if flushing_target_writes {
            target.view
        } else {
            self.transitions
                .composing_render_view()
                .context("composing render view")?
        };
        ensure!(
            !(pbr_active && self.path == RenderingPath::ComputeRaytrace),
            "the PBR scene renders on the raster path only; compute ray tracing of PBR materials is not implemented"
        );
        #[cfg(feature = "full-renderer")]
        let ray_texture = if !self.flushing_target_writes && self.path == RenderingPath::HardwareRaytrace && !pbr_active {
            let scene = self
                .scene3d
                .as_ref()
                .context("hardware RT requires a 3D scene")?;
            let triangles = ray_geometry::simple(scene)?;
            let inverse =
                glam::Mat4::from_cols_array_2d(&geometry::camera(scene, canvas)).inverse();
            if self.hardware_rt.is_none() {
                self.hardware_rt = Some(hardware_rt::HardwareRt::new(&self.gpu)?);
            }
            Some(
                self.hardware_rt
                    .as_mut()
                    .context("hardware RT missing")?
                    .encode_primary(
                        &self.gpu,
                        &triangles,
                        inverse.to_cols_array_2d(),
                        canvas,
                        color,
                        &mut encoder,
                    )?,
            )
        } else if let (false, RenderingPath::ComputeRaytrace, Some(lite)) = (self.flushing_target_writes, self.path, &self.ray_lite) {
            Some(lite.encode(
                &self.gpu,
                self.scene3d.as_ref().context("compute raytrace requires a 3D scene")?,
                canvas,
                background,
                &mut encoder,
            )?)
        } else if !self.flushing_target_writes && self.path == RenderingPath::ComputeRaytrace {
            Some(
                self.raytracer
                    .as_ref()
                    .context("ray tracer missing")?
                    .encode(
                        &self.gpu,
                        self.scene3d
                            .as_ref()
                            .context("compute raytrace requires a 3D scene")?,
                        canvas,
                        background,
                        &mut encoder,
                    )?,
            )
        } else {
            None
        };
        let mut frame_has_srgb_content = false;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                multiview_mask: None,
                label: Some("3D/background"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    depth_slice: None,
                    view: frame_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: color[0] as f64,
                            g: color[1] as f64,
                            b: color[2] as f64,
                            a: color[3] as f64,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: if self.flushing_target_writes { None } else { Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth.as_ref().context("depth target")?.view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }) },
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            if let Some(buffer) = self
                .mesh_buffer
                .as_ref()
                .filter(|_| !self.flushing_target_writes && self.path == RenderingPath::Raster && !pbr_active)
            {
                frame_has_srgb_content = true;
                pass.set_viewport(vp.x, vp.y, vp.width, vp.height, 0., 1.);
                pass.set_pipeline(&self.draw_pipelines.mesh_pipeline);
                pass.set_bind_group(0, &self.camera_bind, &[]);
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..self.mesh_count, 0..1);
            }
        }
        // A WorldView layer takes the World into its own target, composited
        // in retained order below.
        if let Some((view, size)) = &world_target {
            let (view, size) = (view, *size);
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                multiview_mask: None,
                label: Some("world view clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    depth_slice: None,
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT), store: wgpu::StoreOp::Store },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            #[cfg(feature = "full-renderer")]
            if pbr_active {
                let pbr = self.pbr.as_mut().unwrap();
                pbr.photo_alpha = true;
                let encoded = pbr.encode(assets, &mut encoder, view, pbr_raster_canvas(canvas), [0., 0., size[0] as f32, size[1] as f32]);
                pbr.photo_alpha = false;
                encoded?;
            }
            #[cfg(not(feature = "full-renderer"))]
            let _ = size;
        } else if pbr_active {
            frame_has_srgb_content = true;
            #[cfg(feature = "full-renderer")]
            self.pbr.as_mut().unwrap().encode(
                assets,
                &mut encoder,
                frame_view,
                pbr_raster_canvas(canvas),
                [vp.x, vp.y, vp.width, vp.height],
            )?;
        }
        #[cfg(feature = "full-renderer")]
        if let Some(texture) = ray_texture {
            frame_has_srgb_content = true;
            let view = texture.create_view(&Default::default());
            let bind = self
                .gpu
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("raytrace composite"),
                    layout: &self.draw_pipelines.texture_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.sampler),
                        },
                    ],
                });
            let vertices = geometry::quad(
                crysirror_core::state::Rect {
                    x: 0,
                    y: 0,
                    width: canvas[0],
                    height: canvas[1],
                },
                canvas,
                [255; 4],
            );
            let buffer = self
                .gpu
                .device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("raytrace fullscreen quad"),
                    contents: bytemuck::cast_slice(&vertices),
                    usage: wgpu::BufferUsages::VERTEX,
                });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                multiview_mask: None,
                label: Some("raytrace composite"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    depth_slice: None,
                    view: frame_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_viewport(vp.x, vp.y, vp.width, vp.height, 0., 1.);
            pass.set_pipeline(&self.draw_pipelines.ray_composite_pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.set_vertex_buffer(0, buffer.slice(..));
            pass.draw(0..6, 0..1);
        }
        let quad_buffer = has_quads.then(|| self.quad_buffer.as_ref().unwrap());
        if let Some(buffer) = quad_buffer {
            use crysirror_scene::layer::coverage::Operation as C;
            #[derive(Clone, PartialEq, Eq)]
            enum PassTarget {
                FrameSrgb,
                FrameGamma,
                Coverage(u32),
                Output(String),
            }
            #[derive(Clone, PartialEq, Eq)]
            enum BackdropOwner {
                Frame,
                Coverage(u32),
                Output(String),
            }
            let mut active = BTreeSet::new();
            // Consecutive draws into the same attachment share one render
            // pass. A pass per draw reloads/stores the whole target each time,
            // which on tile-based GPUs costs full-frame bandwidth per sprite.
            // Passes end only at ordering fences: coverage clears, backdrop
            // copies and attachment changes.
            let mut open: Option<((PassTarget, bool), wgpu::RenderPass<'static>)> = None;
            // The layer depth buffer is cleared by its first pass of the frame.
            let mut depth_cleared = false;
            // WebGL2 retained UNORM gamma-compose synchronization state.
            let raw_clear = wgpu::Color {
                r: f64::from(background[0]) / 255.0,
                g: f64::from(background[1]) / 255.0,
                b: f64::from(background[2]) / 255.0,
                a: f64::from(background[3]) / 255.0,
            };
            let mut gamma_initialized = false;
            let mut gamma_dirty = false;
            let mut srgb_dirty = frame_has_srgb_content;
            // Fallback `fs_stored` backdrop dirty-bbox / disjoint coalescing state.
            // Invariant: for every pixel in `backdrop_covered \ backdrop_dirty`,
            // `BACKDROP_KEY` matches `backdrop_owner`.
            let mut backdrop_owner: Option<BackdropOwner> = None;
            let mut backdrop_covered: Option<[u32; 4]> = None;
            let mut backdrop_dirty: Option<[u32; 4]> = None;
            let draw_scissor = |draw: &Draw, draw_canvas: [u32; 2], draw_size: [u32; 2], draw_vp: Viewport| -> [u32; 4] {
                let c = draw
                    .clip
                    .unwrap_or([0., 0., draw_canvas[0] as f32, draw_canvas[1] as f32]);
                let x = (draw_vp.x + c[0] * draw_vp.width / draw_canvas[0] as f32)
                    .floor()
                    .clamp(0., draw_size[0] as f32) as u32;
                let y = (draw_vp.y + c[1] * draw_vp.height / draw_canvas[1] as f32)
                    .floor()
                    .clamp(0., draw_size[1] as f32) as u32;
                let right = (draw_vp.x + (c[0] + c[2]) * draw_vp.width / draw_canvas[0] as f32)
                    .ceil()
                    .clamp(0., draw_size[0] as f32) as u32;
                let bottom = (draw_vp.y + (c[1] + c[3]) * draw_vp.height / draw_canvas[1] as f32)
                    .ceil()
                    .clamp(0., draw_size[1] as f32) as u32;
                [x, y, right, bottom]
            };
            let draw_owner = |draw: &Draw| -> BackdropOwner {
                if draw.coverage == C::Write {
                    BackdropOwner::Coverage(draw.owner)
                } else if let Some((key, _, _)) = &draw.output {
                    BackdropOwner::Output(key.clone())
                } else {
                    BackdropOwner::Frame
                }
            };
            for (draw_idx, draw) in draws.iter().enumerate() {
                let writing = draw.coverage == C::Write;
                if let C::Reset { value } = draw.coverage {
                    open = None;
                    if backdrop_owner == Some(BackdropOwner::Coverage(draw.owner)) {
                        backdrop_owner = None;
                        backdrop_covered = None;
                        backdrop_dirty = None;
                    }
                    if value == 255 {
                        active.remove(&draw.owner);
                    } else {
                        let view = &self.coverage_planes[&draw.owner].view;
                        let shade = geometry::tint([value, value, value, 255]);
                        let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("uniform ordered coverage"),
                            multiview_mask: None,
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: shade[0] as f64,
                                        g: shade[1] as f64,
                                        b: shade[2] as f64,
                                        a: 1.,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                        });
                        active.insert(draw.owner);
                    }
                    continue;
                }
                if writing && active.insert(draw.owner) {
                    open = None;
                    if backdrop_owner == Some(BackdropOwner::Coverage(draw.owner)) {
                        backdrop_owner = None;
                        backdrop_covered = None;
                        backdrop_dirty = None;
                    }
                    //A newly admitted coverage writer starts on zero. Later
                    //writers blend over the same plane until an ordered reset.
                    let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("initial ordered coverage"),
                        multiview_mask: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &self.coverage_planes[&draw.owner].view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: None,
                        occlusion_query_set: None,
                    });
                }
                if draw.range.is_empty() {
                    continue;
                }
                if let Some(source) = &draw.feedback_source {
                    open = None;
                    let source = &self.textures[source].texture;
                    let destination = &self.textures[&draw.key].texture;
                    encoder.copy_texture_to_texture(
                        source.as_image_copy(),
                        destination.as_image_copy(),
                        source.size(),
                    );
                }
                let draw_canvas = draw.output.as_ref().map_or(canvas, |(_, size, _)| *size);
                let draw_size = draw.output.as_ref().map_or(target.size, |(_, size, _)| *size);
                let draw_vp = if draw.output.is_some() {
                    Viewport::with_mode(
                        draw_canvas,
                        draw_size,
                        crysirror_core::service::PresentationScale::default(),
                    )
                } else {
                    vp
                };
                let [x, y, right, bottom] = draw_scissor(draw, draw_canvas, draw_size, draw_vp);
                let cur_owner = draw_owner(draw);
                let gamma_hw_mode = draw_uses_gamma_hw(draw, frame_alpha_always_opaque);
                let fallback_stored =
                    matches!(draw.blend, Blend::StoredByte { .. }) && gamma_hw_mode.is_none();
                let backdrop = draw.key == BACKDROP_KEY || backdrop_mips::is_key(&draw.key);
                let copy_source = || -> Option<wgpu::Texture> {
                    if writing {
                        Some(self.coverage_planes[&draw.owner].texture.clone())
                    } else if let Some((key, _, _)) = &draw.output {
                        Some(self.textures[key].texture.clone())
                    } else {
                        backdrop_source.as_ref().map(|(source, _, _)| source.clone())
                    }
                };
                let copy_bounds = |source: &wgpu::Texture, destination: &wgpu::Texture| -> ([u32; 2], [u32; 2]) {
                    let extent = destination.size();
                    let origin = [draw_vp.x.max(0.) as u32, draw_vp.y.max(0.) as u32];
                    let w = extent.width.min(source.width().saturating_sub(origin[0]));
                    let h = extent.height.min(source.height().saturating_sub(origin[1]));
                    (origin, [w, h])
                };
                let capture_full = |encoder: &mut wgpu::CommandEncoder,
                                        gamma_dirty: &mut bool,
                                        backdrop_owner: &mut Option<BackdropOwner>,
                                        backdrop_covered: &mut Option<[u32; 4]>,
                                        backdrop_dirty: &mut Option<[u32; 4]>|
                 -> Result<()> {
                    if cur_owner == BackdropOwner::Frame && *gamma_dirty {
                        self.transitions.sync_gamma_to_srgb(encoder);
                        *gamma_dirty = false;
                    }
                    if let Some(source) = copy_source() {
                        let destination = &self
                            .textures
                            .get(BACKDROP_KEY)
                            .context("backdrop texture")?
                            .texture;
                        let (origin, [w, h]) = copy_bounds(&source, destination);
                        if w > 0 && h > 0 {
                            let copy = wgpu::Extent3d {
                                width: w,
                                height: h,
                                depth_or_array_layers: 1,
                            };
                            encoder.copy_texture_to_texture(
                                wgpu::TexelCopyTextureInfo {
                                    texture: &source,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d {
                                        x: origin[0],
                                        y: origin[1],
                                        z: 0,
                                    },
                                    aspect: wgpu::TextureAspect::All,
                                },
                                wgpu::TexelCopyTextureInfo {
                                    texture: destination,
                                    mip_level: 0,
                                    origin: wgpu::Origin3d::ZERO,
                                    aspect: wgpu::TextureAspect::All,
                                },
                                copy,
                            );
                            *backdrop_owner = Some(cur_owner.clone());
                            *backdrop_covered = Some([0, 0, w, h]);
                            *backdrop_dirty = None;
                            // A mipmapped backdrop: the capture at its canvas
                            // origin (the rest stays transparent), then levels.
                            if backdrop_mips::is_key(&draw.key) {
                                let mips = &self
                                    .textures
                                    .get(&draw.key)
                                    .context("mipmapped backdrop texture")?
                                    .texture;
                                let size = mips.size();
                                let mip_copy = wgpu::Extent3d {
                                    width: copy.width.min(size.width),
                                    height: copy.height.min(size.height),
                                    depth_or_array_layers: 1,
                                };
                                encoder.copy_texture_to_texture(
                                    destination.as_image_copy(),
                                    mips.as_image_copy(),
                                    mip_copy,
                                );
                                self.backdrop_mips
                                    .as_ref()
                                    .context("backdrop mip generator")?
                                    .generate(&self.gpu.device, encoder, mips);
                            }
                        }
                    }
                    Ok(())
                };
                if right <= x || bottom <= y {
                    if backdrop && !draw.capture_after {
                        open = None;
                        capture_full(
                            &mut encoder,
                            &mut gamma_dirty,
                            &mut backdrop_owner,
                            &mut backdrop_covered,
                            &mut backdrop_dirty,
                        )?;
                    } else if backdrop && draw.capture_after {
                        open = None;
                        capture_full(
                            &mut encoder,
                            &mut gamma_dirty,
                            &mut backdrop_owner,
                            &mut backdrop_covered,
                            &mut backdrop_dirty,
                        )?;
                    }
                    continue;
                }
                let draw_rect = if backdrop_source.is_some() || writing || draw.output.is_some() {
                    if let (Some(source), Some(dest)) =
                        (copy_source(), self.textures.get(BACKDROP_KEY))
                    {
                        let (origin, extent) = copy_bounds(&source, &dest.texture);
                        draw_backdrop_rect(
                            &vertices,
                            draw.range.clone(),
                            draw_vp,
                            [x, y, right, bottom],
                            origin,
                            extent,
                        )
                    } else {
                        None
                    }
                } else {
                    None
                };
                if backdrop && !draw.capture_after {
                    open = None;
                    capture_full(
                        &mut encoder,
                        &mut gamma_dirty,
                        &mut backdrop_owner,
                        &mut backdrop_covered,
                        &mut backdrop_dirty,
                    )?;
                } else if fallback_stored {
                    if let Some(rect) = draw_rect {
                        let needs_copy = backdrop_owner.as_ref() != Some(&cur_owner)
                            || backdrop_covered.is_none_or(|c| !rect_contains(c, rect))
                            || backdrop_dirty.is_some_and(|d| rect_intersects(d, rect));
                        if needs_copy {
                            open = None;
                            if cur_owner == BackdropOwner::Frame && gamma_dirty {
                                self.transitions.sync_gamma_to_srgb(&mut encoder);
                                gamma_dirty = false;
                            }
                            if let Some(source) = copy_source() {
                                let destination = &self
                                    .textures
                                    .get(BACKDROP_KEY)
                                    .context("backdrop texture")?
                                    .texture;
                                let (origin, extent) = copy_bounds(&source, destination);
                                // Look ahead across consecutive disjoint fallback `fs_stored`
                                // draws on the same target so they share one scoped copy
                                // and one render pass.
                                let mut copy_rect = rect;
                                for next_draw in &draws[draw_idx + 1..] {
                                    if next_draw.range.is_empty()
                                        || next_draw.feedback_source.is_some()
                                        || matches!(next_draw.coverage, C::Reset { .. })
                                        || next_draw.key == BACKDROP_KEY
                                        || backdrop_mips::is_key(&next_draw.key)
                                        || draw_owner(next_draw) != cur_owner
                                    {
                                        break;
                                    }
                                    let next_fallback =
                                        matches!(next_draw.blend, Blend::StoredByte { .. })
                                            && draw_uses_gamma_hw(
                                                next_draw,
                                                frame_alpha_always_opaque,
                                            )
                                            .is_none();
                                    if !next_fallback {
                                        break;
                                    }
                                    let next_scissor =
                                        draw_scissor(next_draw, draw_canvas, draw_size, draw_vp);
                                    if next_scissor[2] <= next_scissor[0]
                                        || next_scissor[3] <= next_scissor[1]
                                    {
                                        continue;
                                    }
                                    let Some(next_rect) = draw_backdrop_rect(
                                        &vertices,
                                        next_draw.range.clone(),
                                        draw_vp,
                                        next_scissor,
                                        origin,
                                        extent,
                                    ) else {
                                        continue;
                                    };
                                    if rect_intersects(copy_rect, next_rect) {
                                        break;
                                    }
                                    copy_rect = rect_union(copy_rect, next_rect);
                                }
                                let cw = copy_rect[2] - copy_rect[0];
                                let ch = copy_rect[3] - copy_rect[1];
                                if cw > 0 && ch > 0 {
                                    encoder.copy_texture_to_texture(
                                        wgpu::TexelCopyTextureInfo {
                                            texture: &source,
                                            mip_level: 0,
                                            origin: wgpu::Origin3d {
                                                x: origin[0] + copy_rect[0],
                                                y: origin[1] + copy_rect[1],
                                                z: 0,
                                            },
                                            aspect: wgpu::TextureAspect::All,
                                        },
                                        wgpu::TexelCopyTextureInfo {
                                            texture: destination,
                                            mip_level: 0,
                                            origin: wgpu::Origin3d {
                                                x: copy_rect[0],
                                                y: copy_rect[1],
                                                z: 0,
                                            },
                                            aspect: wgpu::TextureAspect::All,
                                        },
                                        wgpu::Extent3d {
                                            width: cw,
                                            height: ch,
                                            depth_or_array_layers: 1,
                                        },
                                    );
                                    if backdrop_owner.as_ref() == Some(&cur_owner)
                                        && backdrop_covered
                                            .is_some_and(|c| rect_contains(c, copy_rect))
                                        && backdrop_dirty
                                            .is_none_or(|d| rect_contains(copy_rect, d))
                                    {
                                        backdrop_dirty = None;
                                    } else {
                                        backdrop_owner = Some(cur_owner.clone());
                                        backdrop_covered = Some(copy_rect);
                                        backdrop_dirty = None;
                                    }
                                }
                            }
                        }
                    } else {
                        // Draw lies completely outside the viewport/backdrop region.
                        continue;
                    }
                }
                let pass_target = if writing {
                    PassTarget::Coverage(draw.owner)
                } else if let Some((key, _, _)) = &draw.output {
                    PassTarget::Output(key.clone())
                } else if gamma_hw_mode.is_some() {
                    PassTarget::FrameGamma
                } else {
                    PassTarget::FrameSrgb
                };
                let target_key = (pass_target.clone(), draw.depth.is_some());
                if open.as_ref().is_none_or(|(key, _)| *key != target_key) {
                    drop(open.take());
                    let (view, color_load) = match &pass_target {
                        PassTarget::Coverage(owner) => {
                            (&self.coverage_planes[owner].view, wgpu::LoadOp::Load)
                        }
                        PassTarget::Output(key) => {
                            (&self.textures[key].view, wgpu::LoadOp::Load)
                        }
                        PassTarget::FrameGamma => {
                            if needs_gamma_buf {
                                let load = if srgb_dirty {
                                    self.transitions.sync_srgb_to_gamma(&mut encoder);
                                    srgb_dirty = false;
                                    gamma_initialized = true;
                                    wgpu::LoadOp::Load
                                } else if !gamma_initialized {
                                    gamma_initialized = true;
                                    wgpu::LoadOp::Clear(raw_clear)
                                } else {
                                    wgpu::LoadOp::Load
                                };
                                (
                                    self.transitions
                                        .gamma_compose_view()
                                        .context("gamma compose view")?,
                                    load,
                                )
                            } else {
                                (
                                    self.transitions
                                        .composing_raw_view()
                                        .context("composing raw view")?,
                                    wgpu::LoadOp::Load,
                                )
                            }
                        }
                        PassTarget::FrameSrgb => {
                            if gamma_dirty {
                                self.transitions.sync_gamma_to_srgb(&mut encoder);
                                gamma_dirty = false;
                            }
                            (frame_view, wgpu::LoadOp::Load)
                        }
                    };
                    let depth_attachment = if target_key.1 {
                        let load = if depth_cleared {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(1.)
                        };
                        depth_cleared = true;
                        Some(wgpu::RenderPassDepthStencilAttachment {
                            view: layer_depth.as_ref().context("layer depth buffer")?,
                            depth_ops: Some(wgpu::Operations {
                                load,
                                store: wgpu::StoreOp::Store,
                            }),
                            stencil_ops: None,
                        })
                    } else {
                        None
                    };
                    let mut pass = encoder
                        .begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("ordered 2D draws"),
                            multiview_mask: None,
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: color_load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: depth_attachment,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                        })
                        .forget_lifetime();
                    pass.set_viewport(draw_vp.x, draw_vp.y, draw_vp.width, draw_vp.height, 0., 1.);
                    pass.set_vertex_buffer(0, buffer.slice(..));
                    open = Some((target_key, pass));
                }
                let pass = &mut open.as_mut().context("ordered 2D pass")?.1;
                pass.set_scissor_rect(x, y, right - x, bottom - y);
                if let Some(index) = draw.program {
                    #[cfg(feature = "full-renderer")]
                    {
                        let (pipeline, image, params, varyings) =
                            self.programs.pipeline(index).context("layer program draw")?;
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, image, &[]);
                        pass.set_bind_group(1, &self.programs.empty, &[]);
                        pass.set_bind_group(2, &self.programs.empty, &[]);
                        pass.set_bind_group(3, params, &[]);
                        if let Some(varyings) = varyings {
                            // The varyings buffer starts at this draw's first vertex.
                            let stride = std::mem::size_of::<clip_sampling::LayerVertex>() as u64;
                            pass.set_vertex_buffer(
                                0,
                                buffer.slice(u64::from(draw.range.start) * stride..),
                            );
                            pass.set_vertex_buffer(1, varyings.slice(..));
                            pass.draw(0..draw.range.len() as u32, 0..1);
                            pass.set_vertex_buffer(0, buffer.slice(..));
                        } else {
                            pass.draw(draw.range.clone(), 0..1);
                        }
                        if pass_target == PassTarget::FrameSrgb && needs_gamma_buf {
                            srgb_dirty = true;
                        }
                        if backdrop_owner.as_ref() == Some(&cur_owner) {
                            backdrop_dirty = match (backdrop_dirty, draw_rect) {
                                (Some(d), Some(r)) => Some(rect_union(d, r)),
                                (None, Some(r)) => Some(r),
                                (_, None) => backdrop_covered,
                            };
                        }
                        continue;
                    }
                    #[cfg(not(feature = "full-renderer"))]
                    {
                        let _ = index;
                        anyhow::bail!("layer shader programs disabled in this build");
                    }
                }
                let filtered = draw.filter.is_some()
                    || draw.rgba_contribution
                    || matches!(draw.blend, Blend::StoredByte { .. });
                let pipeline = if let Some(hw_mode) = gamma_hw_mode {
                    self.draw_pipelines.quads.get_stored_gamma(hw_mode)
                } else {
                    self.draw_pipelines
                        .quads
                        .get(draw.blend, filtered, draw.rgba_contribution)
                };
                pass.set_pipeline(pipeline);
                if filtered {
                    let key = draw.filter.as_ref().context("missing layer filter record")?;
                    pass.set_bind_group(
                        1,
                        self.filter_binds.get(key).context("filter bind group")?,
                        &[],
                    );
                }
                pass.set_bind_group(
                    0,
                    &self
                        .textures
                        .get(&draw.key)
                        .context("prepared texture disappeared")?
                        .bind,
                    &[],
                );
                if filtered {
                    let coverage = if !writing && active.contains(&draw.owner) {
                        &self.coverage_planes[&draw.owner].bind
                    } else {
                        &self.draw_pipelines.coverage_white
                    };
                    pass.set_bind_group(2, coverage, &[]);
                }
                pass.draw(draw.range.clone(), 0..1);
                if needs_gamma_buf {
                    match pass_target {
                        PassTarget::FrameGamma => gamma_dirty = true,
                        PassTarget::FrameSrgb => srgb_dirty = true,
                        _ => {}
                    }
                }
                if backdrop_owner.as_ref() == Some(&cur_owner) {
                    if let Some(r) = draw_rect {
                        backdrop_dirty = Some(match backdrop_dirty {
                            Some(d) => rect_union(d, r),
                            None => r,
                        });
                    }
                }

                if backdrop && draw.capture_after {
                    open = None;
                    capture_full(
                        &mut encoder,
                        &mut gamma_dirty,
                        &mut backdrop_owner,
                        &mut backdrop_covered,
                        &mut backdrop_dirty,
                    )?;
                }
            }
            drop(open);
            if gamma_dirty {
                self.transitions.sync_gamma_to_srgb(&mut encoder);
            }
        }
        if !self.flushing_target_writes { self.transitions.finish(
            &self.gpu.device,
            &mut encoder,
            target.view,
            self.transition.as_ref(),
            canvas,
        ); }
        self.gpu_timings.end(&mut encoder, gpu_sample);
        self.gpu.queue.submit(Some(encoder.finish()));
        for draw in &draws {
            if let Some((key,_,revision)) = &draw.output { self.target_write_revisions.insert(key.clone(),*revision); }
        }
        self.gpu_timings.submitted(&self.gpu, gpu_sample);
        #[cfg(feature = "full-renderer")]
        if !self.flushing_target_writes && self.path == RenderingPath::HardwareRaytrace && !pbr_active {
            if let Some(rt) = &mut self.hardware_rt {
                rt.mark_submitted();
            }
        }
        #[cfg(feature = "full-renderer")]
        if pbr_active {
            if let Some(p) = &mut self.pbr {
                p.after_submit()?;
            }
        }
        Ok(())
    }
    /// Renders through the same GPU pipelines, then maps a padded COPY_SRC readback.
    /// No fake/software-only screenshot is substituted when GPU initialization fails.
    pub fn capture(
        &mut self,
        scene: &SceneState,
        assets: &mut Assets,
        canvas: [u32; 2],
        background: [u8; 4],
    ) -> Result<image::RgbaImage> {
        self.capture_scaled(scene, assets, canvas, background, 1)
    }

    pub fn capture_scaled(
        &mut self,
        scene: &SceneState,
        assets: &mut Assets,
        canvas: [u32; 2],
        background: [u8; 4],
        scale: u32,
    ) -> Result<image::RgbaImage> {
        ensure!(
            matches!(self.format, wgpu::TextureFormat::Rgba8UnormSrgb | wgpu::TextureFormat::Bgra8UnormSrgb),
            "capture renderer must use RGBA8 or BGRA8 sRGB"
        );
        ensure!(matches!(scale, 1 | 2 | 4), "capture scale");
        let scaled = (canvas[0].saturating_mul(scale), canvas[1].saturating_mul(scale));
        let (width, height) = std::env::var("CRYSIRROR_CAPTURE_TARGET")
            .ok()
            .and_then(|value| {
                let (w, h) = value.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or(scaled);
        let limit = self.gpu.device.limits().max_texture_dimension_2d.min(8192);
        ensure!(
            width > 0 && height > 0 && width <= limit && height <= limit,
            "capture size"
        );
        let texture = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("capture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&Default::default());
        // TAA needs history: a still capture accumulates jittered frames.
        #[cfg(feature = "full-renderer")]
        let passes = if self.movie_capture && self.movie_warmed {
            1
        } else {
            self.pbr
                .as_ref()
                .filter(|p| p.active())
                .map_or(1, |p| p.warmup_frames())
        };
        #[cfg(feature = "full-renderer")]
        {
            self.movie_warmed = self.pbr.as_ref().is_some_and(|p| p.active());
        }
        #[cfg(not(feature = "full-renderer"))]
        let passes = 1usize;
        for _ in 0..passes {
            self.render(
                scene,
                assets,
                RenderTarget {
                    view: &view,
                    size: [width, height],
                },
                canvas,
                background,
            )?;
        }
        self.read_texture(&texture, width, height)
    }
    /// Render an isolated World view. Its color/depth and animation history are independent
    /// of the main camera. The returned reader holds the GPU target until its worker fence.
    #[cfg(all(feature = "full-renderer", not(target_arch = "wasm32")))]
    pub fn world_photo(
        &self,
        scene: crysirror_scene::view::PbrScene,
        size: [u32; 2],
        assets: &mut Assets,
    ) -> Result<Arc<dyn crysirror_core::service::AssetReader>> {
        ensure!(
            !size.contains(&0) && u64::from(size[0]) * u64::from(size[1]) <= 1024 * 1024,
            "World photo size"
        );
        ensure!(
            size.iter()
                .all(|&s| s <= self.gpu.device.limits().max_texture_dimension_2d),
            "World photo exceeds device dimensions"
        );
        let mut photo = Self::new(self.gpu.clone(), wgpu::TextureFormat::Rgba8UnormSrgb);
        photo.set_pbr_scene(Some(scene))?;
        photo
            .pbr
            .as_mut()
            .expect("installed photo scene")
            .photo_alpha = true;
        let target = self.gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("World photo"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let nonblocking = assets.is_nonblocking();
        assets.set_nonblocking(false);
        let result = photo.render(
            &SceneState::default(),
            assets,
            RenderTarget { view: &view, size },
            size,
            [0; 4],
        );
        assets.set_nonblocking(nonblocking);
        result?;
        Ok(self.texture_readback_reader(target, size))
    }
    #[cfg(target_arch = "wasm32")]
    pub fn world_photo(
        &self,
        _: crysirror_scene::view::PbrScene,
        _: [u32; 2],
        _: &mut Assets,
    ) -> Result<Arc<dyn crysirror_core::service::AssetReader>> {
        anyhow::bail!("World photo requires native GPU readback")
    }
    /// Read back an RGBA8/BGRA8 sRGB texture with COPY_SRC usage (captures;
    /// a window surface configured with COPY_SRC for diagnostics).
    pub fn read_texture(
        &self,
        texture: &wgpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<image::RgbaImage> {
        frame_history::read_texture(&self.gpu, texture, width, height)
    }
}

#[cfg(feature = "full-renderer")]
pub mod effect;


/// Explicit opt-in for checking the console-style asset/target budgets on
/// desktop. Traditional 2D composition, input and authored scene data stay
/// unchanged. This does not override the console host's negotiated tier.
pub(crate) fn low_memory_3d() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("CRYSIRROR_LOW_MEMORY_3D").is_some_and(|v| v == "1"))
}

/// Keep the presentation viewport and UI canvas unchanged. Only the private
/// PBR attachments use this lower extent; the final resolve scales to the
/// original viewport. Never upscale a small source.
fn pbr_raster_canvas(canvas: [u32; 2]) -> [u32; 2] {
    if !low_memory_3d() { return canvas; }
    fit_raster_canvas(canvas, [1280, 720])
}

fn fit_raster_canvas(canvas: [u32;2], limit: [u32;2]) -> [u32;2] {
    let [w,h] = canvas.map(|n| u64::from(n.max(1)));
    let [max_w,max_h] = limit.map(u64::from);
    if w <= max_w && h <= max_h { return canvas; }
    if w * max_h >= h * max_w {
        [max_w as u32, (h * max_w / w).max(1) as u32]
    } else {
        [(w * max_h / h).max(1) as u32, max_h as u32]
    }
}

/// Conservative check whether a blend mode preserves opaque (`alpha == 1.0`)
/// destination pixels when composited onto an already-opaque target.
fn blend_preserves_opaque_alpha(blend: Blend) -> bool {
    use crysirror_image::rgb_lut::ConstantByteBlend as M;
    match blend {
        Blend::Normal
        | Blend::Add
        | Blend::Subtract
        | Blend::Multiply
        | Blend::Screen
        | Blend::Atop
        | Blend::AtopMultiply
        | Blend::AtopScreen
        | Blend::AtopCopy
        | Blend::SourceOver
        | Blend::Opaque => true,
        Blend::StoredByte {
            force_output_opaque: true,
            ..
        } => true,
        Blend::StoredByte {
            mode: M::Scalar256 | M::Table { alpha_channel: false, .. },
            force_output_opaque: false,
            ..
        } => false,
        Blend::StoredByte { .. } => true,
        Blend::Modulate
        | Blend::InverseDestination
        | Blend::ModulateAdd
        | Blend::DestinationIn
        | Blend::DestinationOut => false,
    }
}

fn primitive_preserves_opaque_alpha(p: &Primitive) -> bool {
    if p.output.is_some() || p.coverage != crysirror_scene::layer::coverage::Operation::None {
        return true;
    }
    if p.filter.as_ref().is_some_and(|f| {
        f.program.is_some() || f.stencil.as_ref().is_some_and(|s| s.rgba)
    }) {
        return false;
    }
    if let Paint::ProjectedMesh { frame, .. } = &p.paint {
        return frame.parts.iter().all(|part| {
            part.program.is_none() && blend_preserves_opaque_alpha(part.blend.unwrap_or(p.blend))
        });
    }
    blend_preserves_opaque_alpha(p.blend)
}

#[inline]
fn rect_contains(outer: [u32; 4], inner: [u32; 4]) -> bool {
    outer[0] <= inner[0]
        && outer[1] <= inner[1]
        && outer[2] >= inner[2]
        && outer[3] >= inner[3]
}

#[inline]
fn rect_intersects(a: [u32; 4], b: [u32; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}

#[inline]
fn rect_union(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

/// Screen-space bounding box of `vertices[range]` in backdrop-local pixel
/// coordinates (`[x0, y0, x1, y1]`), intersected with `scissor` and clamped to
/// `[0..extent[0], 0..extent[1]]`. Returns `None` if empty.
fn draw_backdrop_rect(
    vertices: &[clip_sampling::LayerVertex],
    range: Range<u32>,
    draw_vp: Viewport,
    scissor: [u32; 4],
    origin: [u32; 2],
    extent: [u32; 2],
) -> Option<[u32; 4]> {
    if extent[0] == 0 || extent[1] == 0 || scissor[2] <= scissor[0] || scissor[3] <= scissor[1] {
        return None;
    }
    let slice = vertices.get(range.start as usize..range.end as usize)?;
    if slice.is_empty() {
        return None;
    }
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut conservative = false;
    for v in slice {
        let w = v.position[3];
        if !w.is_finite() || w <= 1e-6 {
            conservative = true;
            break;
        }
        let ndc_x = v.position[0] / w;
        let ndc_y = v.position[1] / w;
        if !ndc_x.is_finite() || !ndc_y.is_finite() {
            conservative = true;
            break;
        }
        let px = draw_vp.x + (ndc_x * 0.5 + 0.5) * draw_vp.width;
        let py = draw_vp.y + (0.5 - ndc_y * 0.5) * draw_vp.height;
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    let (sx0, sy0, sx1, sy1) = if conservative {
        (scissor[0], scissor[1], scissor[2], scissor[3])
    } else {
        let vx0 = (min_x.floor() - 1.0).max(0.0) as u32;
        let vy0 = (min_y.floor() - 1.0).max(0.0) as u32;
        let vx1 = (max_x.ceil() + 1.0).max(0.0) as u32;
        let vy1 = (max_y.ceil() + 1.0).max(0.0) as u32;
        (
            vx0.max(scissor[0]),
            vy0.max(scissor[1]),
            vx1.min(scissor[2]),
            vy1.min(scissor[3]),
        )
    };
    if sx1 <= sx0 || sy1 <= sy0 {
        return None;
    }
    let bx0 = sx0.saturating_sub(origin[0]).min(extent[0]);
    let by0 = sy0.saturating_sub(origin[1]).min(extent[1]);
    let bx1 = sx1.saturating_sub(origin[0]).min(extent[0]);
    let by1 = sy1.saturating_sub(origin[1]).min(extent[1]);
    (bx1 > bx0 && by1 > by0).then_some([bx0, by0, bx1, by1])
}

/// Merge adjacent draws with identical pipeline/bindings/scissor/target into
/// one `draw()` call whenever they do not require an intermediate backdrop
/// readback (either ordinary fixed-function blends or hardware gamma `StoredByte`).
fn coalesce_draws(
    draws: Vec<Draw>,
    flushing_target_writes: bool,
    frame_alpha_always_opaque: bool,
) -> Vec<Draw> {
    use crysirror_scene::layer::coverage::Operation as C;
    let can_batch = |d: &Draw| -> bool {
        if d.range.is_empty()
            || d.feedback_source.is_some()
            || d.program.is_some()
            || d.capture_after
            || matches!(d.coverage, C::Reset { .. })
            || d.key == BACKDROP_KEY
            || backdrop_mips::is_key(&d.key)
        {
            return false;
        }
        if matches!(d.blend, Blend::StoredByte { .. }) {
            !flushing_target_writes
                && d.output.is_none()
                && d.coverage == C::None
                && d.depth.is_none()
                && !d.rgba_contribution
                && stored_blend::gamma_hw_blend(d.blend, frame_alpha_always_opaque).is_some()
        } else {
            true
        }
    };
    let mut merged: Vec<Draw> = Vec::with_capacity(draws.len());
    for draw in draws {
        if let Some(prev) = merged.last_mut() {
            if can_batch(prev)
                && can_batch(&draw)
                && prev.range.end == draw.range.start
                && prev.output == draw.output
                && prev.owner == draw.owner
                && prev.coverage == draw.coverage
                && prev.depth == draw.depth
                && prev.rgba_contribution == draw.rgba_contribution
                && prev.key == draw.key
                && prev.blend == draw.blend
                && prev.filter == draw.filter
                && prev.clip == draw.clip
            {
                prev.range.end = draw.range.end;
                continue;
            }
        }
        merged.push(draw);
    }
    merged
}

#[cfg(test)]
#[test]
fn gamma_hw_blend_selects_hardware_modes_and_falls_back_on_exotic_or_transparent_opaque_targets() {
    use crysirror_image::rgb_lut::ConstantByteBlend as M;
    use stored_blend::{GammaHwBlend as G, gamma_hw_blend};
    for (mode, expected) in [
        (M::Normal, G::Normal),
        (M::Screen, G::Screen),
        (M::Multiply, G::Multiply),
        (M::Lighten, G::Lighten),
        (M::Darken, G::Darken),
        (M::Add, G::Add),
        (M::Subtract, G::Subtract),
        (M::LinearBurn, G::LinearBurn),
    ] {
        assert_eq!(
            gamma_hw_blend(
                Blend::StoredByte {
                    mode,
                    force_source_opaque: false,
                    force_output_opaque: true,
                },
                true,
            ),
            Some(expected)
        );
        // Transparent target with `force_output_opaque: true` must fall back to
        // `fs_stored` so alpha is forced to 1.0 (e.g. Paint::Snapshot).
        assert_eq!(
            gamma_hw_blend(
                Blend::StoredByte {
                    mode,
                    force_source_opaque: false,
                    force_output_opaque: true,
                },
                false,
            ),
            None
        );
    }
    // Exotic modes always fall back to `fs_stored`.
    for mode in [
        M::Overlay,
        M::HardLight,
        M::Difference,
        M::Exclusion,
        M::LinearLight,
        M::PinLight,
        M::Scalar256,
        M::AlphaOver255,
    ] {
        assert_eq!(
            gamma_hw_blend(
                Blend::StoredByte {
                    mode,
                    force_source_opaque: false,
                    force_output_opaque: false,
                },
                true,
            ),
            None
        );
    }
}

#[cfg(test)]
#[test]
fn coalesce_draws_batches_hardware_stored_byte_but_preserves_exotic_boundaries() {
    use crysirror_image::rgb_lut::ConstantByteBlend as M;
    use crysirror_scene::layer::coverage::Operation as C;
    let make = |range: Range<u32>, mode: M| Draw {
        rgba_contribution: false,
        output: None,
        feedback_source: None,
        owner: 1,
        coverage: C::None,
        key: "image:snow".into(),
        range,
        clip: None,
        blend: Blend::StoredByte {
            mode,
            force_source_opaque: false,
            force_output_opaque: true,
        },
        capture_after: false,
        filter: Some(("solid:white".into(), "curve:identity".into())),
        program: None,
        depth: None,
    };
    let merged = coalesce_draws(
        vec![
            make(0..6, M::Normal),
            make(6..12, M::Normal),
            make(12..18, M::Normal),
            make(18..24, M::Overlay),
            make(24..30, M::Overlay),
        ],
        false,
        true,
    );
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[0].range, 0..18);
    assert_eq!(merged[1].range, 18..24);
    assert_eq!(merged[2].range, 24..30);
    // When target alpha is not opaque (`Paint::Snapshot`), `force_output_opaque`
    // draws fall back to `fs_stored` and are not coalesced.
    let unmerged = coalesce_draws(vec![make(0..6, M::Normal), make(6..12, M::Normal)], false, false);
    assert_eq!(unmerged.len(), 2);
}

#[cfg(test)]
#[test]
fn draw_backdrop_rect_clips_disjoint_quads_accurately() {
    let vp = Viewport::with_mode(
        [1280, 720],
        [1280, 720],
        crysirror_core::service::PresentationScale::default(),
    );
    let left_prim = rectangle(1, 1, 0, [10.0, 20.0, 100.0, 50.0], Paint::Solid { color: [255; 4] }, None, [0, 0]);
    let right_prim = rectangle(1, 2, 0, [500.0, 400.0, 80.0, 60.0], Paint::Solid { color: [255; 4] }, None, [0, 0]);
    let mut verts = Vec::new();
    verts.extend_from_slice(&clip_sampling::quad(&left_prim, [1280, 720], [255; 4]));
    verts.extend_from_slice(&clip_sampling::quad(&right_prim, [1280, 720], [255; 4]));
    let a = draw_backdrop_rect(&verts, 0..6, vp, [0, 0, 1280, 720], [0, 0], [1280, 720]).unwrap();
    let b = draw_backdrop_rect(&verts, 6..12, vp, [0, 0, 1280, 720], [0, 0], [1280, 720]).unwrap();
    assert!(!rect_intersects(a, b));
    assert!(rect_contains(a, [10, 20, 110, 70]));
    assert!(rect_contains(b, [500, 400, 580, 460]));
}

#[cfg(test)]
#[test]
fn low_memory_internal_raster_preserves_aspect_and_does_not_upscale() {
    assert_eq!(fit_raster_canvas([1920,1080],[1280,720]),[1280,720]);
    assert_eq!(fit_raster_canvas([1600,1200],[1280,720]),[960,720]);
    assert_eq!(fit_raster_canvas([1080,1920],[1280,720]),[405,720]);
    assert_eq!(fit_raster_canvas([640,480],[1280,720]),[640,480]);
}

#[cfg(test)]
#[test]
fn filter_records_deduplicate_identical_entries_while_preserving_slot_zero() {
    let sentinel = FilterGpu {
        a: [0.; 4],
        b: [0.; 4],
        c: [0.; 4],
        d: [0.; 4],
        e: [0.; 4],
        f: [0.2989, 0.5886, 0.1145, 0.],
        g: [0.; 4],
        h: [1.; 4],
        i: [0.; 4],
    };
    let mut table = FilterRecords::new(sentinel);
    let mut normal_stored = sentinel;
    normal_stored.i[0] = 1.0;
    let mut screen_stored = sentinel;
    screen_stored.i[0] = 2.0;

    // 250 identical particle draws collapse to 1 unique slot, leaving room for Screen.
    let first = table.push(normal_stored);
    assert_eq!(first, 1.0);
    for _ in 0..250 {
        assert_eq!(table.push(normal_stored), 1.0);
    }
    assert_eq!(table.push(screen_stored), 2.0);
    assert_eq!(table.len(), 3);
    // Neutral sentinel is not deduplicated against slot 0 so active draws stay >= 1.
    assert_eq!(table.push(sentinel), 3.0);
    assert_eq!(table.push(sentinel), 3.0);
}

#[cfg(test)]
#[test]
fn gamma_hw_blend_all_covers_every_slot_uniquely() {
    let mut seen = [false; stored_blend::GammaHwBlend::COUNT];
    for mode in stored_blend::GammaHwBlend::ALL {
        let idx = mode.index();
        assert!(!seen[idx], "duplicate GammaHwBlend index {idx}");
        seen[idx] = true;
    }
    assert!(seen.into_iter().all(|v| v));
}
