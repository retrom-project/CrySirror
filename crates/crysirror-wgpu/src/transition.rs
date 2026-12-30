// SPDX-License-Identifier: MPL-2.0
//! Shared screen transitions over engine-rendered scenes (ADR 0022). Engine
//! Layer/UI/World draws produce the retained GPU inputs. Named engine effects
//! have dedicated shaders; Siglus effects use its attributed unmodified shader.
//! Inputs are raw gamma-encoded bytes, then decoded for sRGB presentation.
use crysirror_scene::layer::TransitionFrame;
use wgpu::util::DeviceExt;

struct FrameTex {
    texture: wgpu::Texture,
    /// View in the presentation format: render passes write through it.
    render: wgpu::TextureView,
    /// Raw (non-sRGB) view: the wipe samples gamma-encoded bytes.
    raw: wgpu::TextureView,
    /// Cached bind group over `render` for present / sRGB-to-gamma passes.
    render_bind: wgpu::BindGroup,
    /// Cached bind group over `raw` for wipe presentation passes.
    raw_bind: wgpu::BindGroup,
}
struct GammaCompose {
    size: [u32; 2],
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind: wgpu::BindGroup,
}
struct Frames {
    size: [u32; 2],
    tex: [FrameTex; 2],
    out: Option<FrameTex>,
    last: usize,
    has_last: bool,
}
pub(super) struct TransitionPipelines {
    format: wgpu::TextureFormat,
    raw_format: wgpu::TextureFormat,
    gamma_format: wgpu::TextureFormat,
    distinct_srgb_views: bool,
    present_layout: wgpu::BindGroupLayout,
    copy_pipeline: wgpu::RenderPipeline,
    /// The copy into an 8-bit UNORM display that needs explicit sRGB encoding.
    encode_pipeline: wgpu::RenderPipeline,
    decode_pipeline: wgpu::RenderPipeline,
    decode_internal_pipeline: wgpu::RenderPipeline,
    /// Explicit sRGB <-> UNORM gamma blits for hosts without distinct sRGB views (WebGL2).
    srgb_to_gamma_pipeline: Option<wgpu::RenderPipeline>,
    gamma_to_srgb_pipeline: Option<wgpu::RenderPipeline>,
    wipe_layout: wgpu::BindGroupLayout,
    wipe_pipeline: wgpu::RenderPipeline,
    ordered_dither_pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    black: wgpu::TextureView,
    white: wgpu::TextureView,
}
pub(crate) struct Transitions {
    pipelines: std::sync::Arc<TransitionPipelines>,
    encode: bool,
    frames: Option<Frames>,
    gamma_compose: Option<GammaCompose>,
    mask: Option<(String, wgpu::Texture, wgpu::TextureView)>,
}
/// Uniform layout of siglus_rs `WipeUniform`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct WipeUniform {
    kind_progress: [f32; 4],
    options: [f32; 16],
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}
fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}
fn pixel(device: &wgpu::Device, queue: &wgpu::Queue, rgba: [u8; 4]) -> wgpu::TextureView {
    device
        .create_texture_with_data(
            queue,
            &wgpu::TextureDescriptor {
                label: Some("transition constant"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            &rgba,
        )
        .create_view(&Default::default())
}

impl TransitionPipelines {
    pub(super) fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        format: wgpu::TextureFormat,
        present_format: wgpu::TextureFormat,
        distinct_srgb_views: bool,
    ) -> Self {
        let raw_format = if distinct_srgb_views {
            format.remove_srgb_suffix()
        } else {
            format
        };
        let present_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("present layout"),
            entries: &[texture_entry(0)],
        });
        let present_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("present shader"),
            source: wgpu::ShaderSource::Wgsl(crysirror_shaders::wgsl::PRESENT.into()),
        });
        let present_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("present"),
            bind_group_layouts: &[Some(&present_layout)],
            immediate_size: 0,
        });
        let present = |entry: &str, target_format: wgpu::TextureFormat| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor { cache: None,
                label: Some("present"),
                layout: Some(&present_pl),
                vertex: wgpu::VertexState {
                    module: &present_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &present_shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(target_format.into())],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
            })
        };
        // `copy_pipeline` and `decode_internal_pipeline` target internal `format`
        // (e.g. Rgba8UnormSrgb for child compositors, snapshots, and sRGB surfaces),
        // while `encode_pipeline` and `decode_pipeline` target `present_format`
        // (e.g. WebGL2 Rgba8Unorm swapchain).
        let copy_pipeline = present("fs_copy", format);
        let encode_pipeline = present("fs_encode", present_format);
        let decode_pipeline = present(
            if present_format.is_srgb() && !raw_format.is_srgb() {
                "fs_decode"
            } else if !present_format.is_srgb() && raw_format.is_srgb() {
                "fs_encode"
            } else {
                "fs_copy"
            },
            present_format,
        );
        let decode_internal_pipeline = present(
            if format.is_srgb() && !raw_format.is_srgb() {
                "fs_decode"
            } else {
                "fs_copy"
            },
            format,
        );
        let gamma_format = format.remove_srgb_suffix();
        let (srgb_to_gamma_pipeline, gamma_to_srgb_pipeline) =
            if !distinct_srgb_views && format.is_srgb() {
                (
                    Some(present("fs_encode", gamma_format)),
                    Some(present("fs_decode", format)),
                )
            } else {
                (None, None)
            };
        let wipe_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("wipe layout"),
            entries: &[
                texture_entry(0),
                sampler_entry(1),
                texture_entry(2),
                sampler_entry(3),
                texture_entry(4),
                sampler_entry(5),
                texture_entry(6),
                sampler_entry(7),
                wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let wipe_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("siglus wipe"),
            source: wgpu::ShaderSource::Wgsl(
                crysirror_shaders::wgsl::WIPE
                    .into(),
            ),
        });
        let wipe_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wipe"),
            bind_group_layouts: &[Some(&wipe_layout)],
            immediate_size: 0,
        });
        let wipe_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor { cache: None,
            label: Some("siglus wipe"),
            layout: Some(&wipe_pl),
            vertex: wgpu::VertexState {
                module: &wipe_shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &wipe_shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(raw_format.into())],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
        });
        let dither_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("engine ordered dither"),
            source: wgpu::ShaderSource::Wgsl(crysirror_shaders::wgsl::ORDERED_DITHER.into()),
        });
        let ordered_dither_pipeline =
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor { cache: None,
                label: Some("engine ordered dither"),
                layout: Some(&wipe_pl),
                vertex: wgpu::VertexState {
                    module: &dither_shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &dither_shader,
                    entry_point: Some("fs_main"),
                    compilation_options: Default::default(),
                    targets: &[Some(raw_format.into())],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
            });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wipe sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            format,
            raw_format,
            gamma_format,
            distinct_srgb_views,
            present_layout,
            copy_pipeline,
            encode_pipeline,
            decode_pipeline,
            decode_internal_pipeline,
            srgb_to_gamma_pipeline,
            gamma_to_srgb_pipeline,
            wipe_layout,
            wipe_pipeline,
            ordered_dither_pipeline,
            sampler,
            black: pixel(device, queue, [0, 0, 0, 255]),
            white: pixel(device, queue, [255; 4]),
        }
    }
    fn frame_tex(&self, device: &wgpu::Device, size: [u32; 2]) -> FrameTex {
        let distinct = self.distinct_srgb_views && self.format != self.raw_format;
        let view_formats: &[wgpu::TextureFormat] = if distinct { &[self.format] } else { &[] };
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("composed frame"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.raw_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats,
        });
        let render = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.format),
            ..Default::default()
        });
        let raw = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(self.raw_format),
            ..Default::default()
        });
        let render_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("present render"),
            layout: &self.present_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&render),
            }],
        });
        let raw_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("present raw"),
            layout: &self.present_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&raw),
            }],
        });
        FrameTex {
            texture,
            render,
            raw,
            render_bind,
            raw_bind,
        }
    }
}

impl Transitions {
    pub(super) fn new(pipelines: std::sync::Arc<TransitionPipelines>, encode: bool) -> Self {
        Self { pipelines, encode, frames: None, gamma_compose: None, mask: None }
    }

    /// True when the host cannot alias sRGB and UNORM views on one texture
    /// (WebGL2), so gamma-space hardware blending uses a retained UNORM target.
    pub(crate) fn needs_gamma_compose_buffer(&self) -> bool {
        !self.pipelines.distinct_srgb_views && self.pipelines.format.is_srgb()
    }

    /// Direct render view of the current composing frame after `begin()`.
    pub(crate) fn composing_render_view(&self) -> Option<&wgpu::TextureView> {
        let f = self.frames.as_ref()?;
        Some(&f.tex[1 - f.last].render)
    }

    /// Direct non-sRGB view of the current composing frame when distinct views
    /// are supported (WebGPU / native desktop) or when the frame is already UNORM.
    pub(crate) fn composing_raw_view(&self) -> Option<&wgpu::TextureView> {
        if self.needs_gamma_compose_buffer() {
            return None;
        }
        let f = self.frames.as_ref()?;
        Some(&f.tex[1 - f.last].raw)
    }

    /// Retained UNORM gamma-space target for WebGL2 hardware StoredByte blending.
    pub(crate) fn ensure_gamma_compose(
        &mut self,
        device: &wgpu::Device,
        size: [u32; 2],
    ) -> &wgpu::TextureView {
        if self.gamma_compose.as_ref().is_none_or(|g| g.size != size) {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("gamma compose frame"),
                size: wgpu::Extent3d {
                    width: size[0],
                    height: size[1],
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.pipelines.gamma_format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&Default::default());
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("gamma compose bind"),
                layout: &self.pipelines.present_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                }],
            });
            self.gamma_compose = Some(GammaCompose {
                size,
                _texture: texture,
                view,
                bind,
            });
        }
        &self.gamma_compose.as_ref().unwrap().view
    }

    /// Retained UNORM gamma-space target view when already initialized by `ensure_gamma_compose`.
    pub(crate) fn gamma_compose_view(&self) -> Option<&wgpu::TextureView> {
        Some(&self.gamma_compose.as_ref()?.view)
    }

    /// Copy the current sRGB composing frame into the retained UNORM gamma target.
    /// Caller must call `ensure_gamma_compose` before encoding.
    pub(crate) fn sync_srgb_to_gamma(&self, encoder: &mut wgpu::CommandEncoder) {
        let (Some(pipeline), Some(gamma), Some(f)) = (
            self.pipelines.srgb_to_gamma_pipeline.as_ref(),
            self.gamma_compose.as_ref(),
            self.frames.as_ref(),
        ) else {
            return;
        };
        let cur = 1 - f.last;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            multiview_mask: None,
            label: Some("srgb to gamma compose"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                depth_slice: None,
                view: &gamma.view,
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
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &f.tex[cur].render_bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// Copy the retained UNORM gamma target back into the current sRGB composing frame.
    pub(crate) fn sync_gamma_to_srgb(&self, encoder: &mut wgpu::CommandEncoder) {
        let (Some(pipeline), Some(gamma), Some(f)) = (
            self.pipelines.gamma_to_srgb_pipeline.as_ref(),
            self.gamma_compose.as_ref(),
            self.frames.as_ref(),
        ) else {
            return;
        };
        let cur = 1 - f.last;
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            multiview_mask: None,
            label: Some("gamma compose to srgb"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                depth_slice: None,
                view: &f.tex[cur].render,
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
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &gamma.bind, &[]);
        pass.draw(0..3, 0..1);
    }

    /// The view this frame composes into.
    pub(crate) fn begin(&mut self, device: &wgpu::Device, size: [u32; 2]) -> &wgpu::TextureView {
        if self.frames.as_ref().map_or(true, |f| f.size != size) {
            self.frames = Some(Frames {
                size,
                tex: [self.pipelines.frame_tex(device, size), self.pipelines.frame_tex(device, size)],
                // Isolated draws and ordinary frames never need a wipe output.
                out: None,
                last: 1,
                has_last: false,
            });
        }
        let f = self.frames.as_ref().unwrap();
        &f.tex[1 - f.last].render
    }
    /// The texture behind `begin`'s view, for `Paint::Backdrop`, with its formats.
    pub(crate) fn composing(&self) -> Option<(wgpu::Texture, wgpu::TextureFormat, wgpu::TextureFormat)> {
        let f = self.frames.as_ref()?;
        Some((f.tex[1 - f.last].texture.clone(), self.pipelines.raw_format, self.pipelines.format))
    }
    /// Keyed mask image (gamma bytes, sampled raw like siglus_rs).
    pub(crate) fn mask_key(&self) -> Option<&str> {
        self.mask.as_ref().map(|m| m.0.as_str())
    }
    pub(crate) fn set_mask(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: String,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        let texture = device.create_texture_with_data(
            queue,
            &wgpu::TextureDescriptor {
                label: Some("transition mask"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            rgba,
        );
        let view = texture.create_view(&Default::default());
        self.mask = Some((key, texture, view));
    }
    /// Present the composed frame, through the wipe when `transition` is active.
    pub(crate) fn finish(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        transition: Option<&TransitionFrame>,
        canvas: [u32; 2],
    ) {
        let f = self.frames.as_mut().expect("begin() before finish()");
        let cur = 1 - f.last;
        let present_bind;
        let pipeline;
        match transition {
            Some(t) => {
                let size = f.size;
                let out = f.out.get_or_insert_with(|| self.pipelines.frame_tex(device, size));
                let mut options = [0f32; 16];
                for (d, s) in options.iter_mut().zip(t.options) {
                    *d = s as f32;
                }
                let uniform = WipeUniform {
                    kind_progress: [
                        t.code as f32,
                        t.progress.clamp(0., 1.),
                        canvas[0] as f32,
                        canvas[1] as f32,
                    ],
                    options,
                };
                let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("wipe uniform"),
                    contents: bytemuck::bytes_of(&uniform),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
                let old = if f.has_last {
                    &f.tex[f.last].raw
                } else {
                    &self.pipelines.black
                };
                let mask = match (&t.mask, &self.mask) {
                    (Some(_), Some(m)) => &m.2,
                    _ => &self.pipelines.white,
                };
                let s = wgpu::BindingResource::Sampler(&self.pipelines.sampler);
                let v = wgpu::BindingResource::TextureView;
                let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("wipe"),
                    layout: &self.pipelines.wipe_layout,
                    entries: &[
                        // `under`: the whole frame is the wiped range, so nothing lies beneath.
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: v(&self.pipelines.black),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: s.clone(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: v(&f.tex[cur].raw),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: s.clone(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: v(old),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: s.clone(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: v(mask),
                        },
                        wgpu::BindGroupEntry {
                            binding: 7,
                            resource: s,
                        },
                        wgpu::BindGroupEntry {
                            binding: 8,
                            resource: buffer.as_entire_binding(),
                        },
                    ],
                });
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor { multiview_mask: None,
                    label: Some("engine screen transition"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { depth_slice: None,
                        view: &out.raw,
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
                pass.set_pipeline(
                    if t.code == crysirror_scene::layer::ORDERED_DITHER_TRANSITION_CODE {
                        &self.pipelines.ordered_dither_pipeline
                    } else {
                        &self.pipelines.wipe_pipeline
                    },
                );
                pass.set_bind_group(0, &bind, &[]);
                pass.draw(0..3, 0..1);
                drop(pass);
                present_bind = &out.raw_bind;
                pipeline = if self.encode {
                    &self.pipelines.decode_pipeline
                } else {
                    &self.pipelines.decode_internal_pipeline
                };
            }
            None => {
                present_bind = &f.tex[cur].render_bind;
                pipeline = if self.encode {
                    &self.pipelines.encode_pipeline
                } else {
                    &self.pipelines.copy_pipeline
                };
            }
        }
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor { multiview_mask: None,
            label: Some("present"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment { depth_slice: None,
                view: target,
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
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, present_bind, &[]);
        pass.draw(0..3, 0..1);
        drop(pass);
        // Outside a transition the frame just shown becomes the retained old scene.
        if transition.is_none() {
            f.last = cur;
            f.has_last = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a real wgpu adapter; execute explicitly"]
    fn direct_presentation_does_not_allocate_a_wipe_output() {
        let gpu = pollster::block_on(crate::Gpu::request(&wgpu::Instance::default(), None)).unwrap();
        let pipelines = std::sync::Arc::new(TransitionPipelines::new(
            &gpu.device,
            &gpu.queue,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            true,
        ));
        let size = [8, 8];
        let target = pipelines.frame_tex(&gpu.device, size);
        let mut presentation = Transitions::new(pipelines, false);
        presentation.begin(&gpu.device, size);

        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        presentation.finish(&gpu.device, &mut encoder, &target.render, None, size);
        let frames = presentation.frames.as_ref().unwrap();
        assert!(frames.has_last);
        assert!(frames.out.is_none());

        let wipe = TransitionFrame {
            owner: 1, serial: 1, code: 0, options: [0; 16], progress: 0.5,
            mask: None, generated_mask: false,
        };
        presentation.finish(&gpu.device, &mut encoder, &target.render, Some(&wipe), size);
        assert!(presentation.frames.as_ref().unwrap().out.is_some());
        gpu.queue.submit([encoder.finish()]);
    }

    #[cfg(feature = "full-renderer")]
    #[test]
    fn ordered_dither_shader_validates_without_a_gpu() {
        let source = crysirror_shaders::wgsl::ORDERED_DITHER;
        let module = naga::front::wgsl::parse_str(source).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }
}
