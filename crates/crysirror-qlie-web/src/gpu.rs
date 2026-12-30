// SPDX-License-Identifier: MPL-2.0
//! Safe WebGPU -> WebGL2 GPU initialization on browser `OffscreenCanvas`.
//! Never touches the live canvas with WebGPU before verifying a WebGPU adapter
//! exists, preventing canvas context lock-in when falling back to WebGL2.
use anyhow::{Context, Result, ensure};
use crysirror_wgpu::{Gpu, Renderer};
use std::sync::Arc;
use web_sys::OffscreenCanvas;

pub struct BrowserGpuSurface {
    pub backend: &'static str,
    pub adapter_name: String,
    pub _instance: wgpu::Instance,
    pub surface: wgpu::Surface<'static>,
    pub gpu: Arc<Gpu>,
    pub renderer: Renderer,
    pub config: wgpu::SurfaceConfiguration,
    pub view_format: wgpu::TextureFormat,
}

impl BrowserGpuSurface {
    pub async fn create(
        canvas: OffscreenCanvas,
        initial_size: [u32; 2],
        prefer_webgl2: bool,
    ) -> Result<Self> {
        let mut use_webgpu = false;
        if !prefer_webgl2 {
            // Probe WebGPU WITHOUT touching the real OffscreenCanvas first.
            let probe = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: wgpu::Backends::BROWSER_WEBGPU,
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            if probe
                .request_adapter(&wgpu::RequestAdapterOptions {
                    apply_limit_buckets: false,
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                })
                .await
                .is_ok()
            {
                use_webgpu = true;
            }
        }

        let (backends, backend_name) = if use_webgpu {
            (wgpu::Backends::BROWSER_WEBGPU, "webgpu")
        } else {
            (wgpu::Backends::GL, "webgl2")
        };

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(canvas))
            .with_context(|| format!("create {backend_name} surface on OffscreenCanvas"))?;
        let gpu = Arc::new(
            Gpu::request(&instance, Some(&surface))
                .await
                .with_context(|| format!("request {backend_name} GPU device"))?,
        );

        let info = gpu.adapter.get_info();
        let actual_backend = match info.backend {
            wgpu::Backend::BrowserWebGpu => "webgpu",
            wgpu::Backend::Gl => "webgl2",
            _ => backend_name,
        };
        let caps = surface.get_capabilities(&gpu.adapter);
        let distinct_srgb = gpu.supports_distinct_srgb_views();

        let format = if distinct_srgb {
            caps.formats
                .iter()
                .copied()
                .find(|f| f.is_srgb())
                .or_else(|| caps.formats.first().copied())
        } else {
            // WebGL2 surfaces cannot expose distinct sRGB view formats; pick UNORM
            // and let `Renderer::new_for_surface` apply explicit sRGB encoding.
            caps.formats
                .iter()
                .copied()
                .find(|f| matches!(f, wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm))
                .or_else(|| caps.formats.first().copied())
        }
        .context("browser surface has no supported texture format")?;

        let view_format = if distinct_srgb {
            format.add_srgb_suffix()
        } else {
            format
        };
        let view_formats = if distinct_srgb && format != view_format {
            vec![view_format]
        } else {
            vec![]
        };

        let max_dim = gpu.device.limits().max_texture_dimension_2d.max(1);
        let width = initial_size[0].clamp(1, max_dim);
        let height = initial_size[1].clamp(1, max_dim);
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let config = wgpu::SurfaceConfiguration {
            color_space: wgpu::SurfaceColorSpace::Auto,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats,
        };
        surface.configure(&gpu.device, &config);

        let renderer = Renderer::new_for_surface(gpu.clone(), view_format);
        // Pre-warm QLIE's StoredByte gamma-hw, filtered-Normal, and fallback
        // fs_stored pipelines during silent GPU init so first use of a blend
        // mode mid-scene never stalls WebGL2/WebGPU or starves audio playback.
        renderer.prewarm_stored_gamma_pipelines();

        Ok(Self {
            backend: actual_backend,
            adapter_name: info.name,
            _instance: instance,
            surface,
            gpu,
            renderer,
            config,
            view_format,
        })
    }

    pub fn ensure_size(&mut self, width: u32, height: u32) -> Result<()> {
        let max_dim = self.gpu.device.limits().max_texture_dimension_2d;
        ensure!(
            width > 0 && height > 0 && width <= max_dim && height <= max_dim,
            "browser canvas {width}x{height} exceeds GPU limit {max_dim}"
        );
        if self.config.width != width || self.config.height != height {
            self.config.width = width;
            self.config.height = height;
            self.surface.configure(&self.gpu.device, &self.config);
        }
        Ok(())
    }

    pub fn create_frame_view(&self, texture: &wgpu::Texture) -> wgpu::TextureView {
        if self.gpu.supports_distinct_srgb_views() && self.view_format != self.config.format {
            texture.create_view(&wgpu::TextureViewDescriptor {
                format: Some(self.view_format),
                ..Default::default()
            })
        } else {
            texture.create_view(&wgpu::TextureViewDescriptor::default())
        }
    }
}
