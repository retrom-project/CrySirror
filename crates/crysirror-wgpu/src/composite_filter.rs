// Copyright (c) 2026 CrySirror contributors.
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. A copy is available at https://mozilla.org/MPL/2.0/.
//! GPU-local box filtering of isolated transition inputs and grayscale rules.
//! Uses a compute shader on WebGPU/native and a 2-pass separable fragment
//! shader fallback on WebGL2 devices without compute/storage-texture support.
use super::*;
use wgpu::util::DeviceExt;

const FRAGMENT_FILTER_WGSL: &str = r#"
@group(0) @binding(0) var source: texture_2d<f32>;
struct Params { config: vec4<u32>, rect: vec4<f32>, extra: vec4<u32> }
@group(0) @binding(1) var<uniform> params: Params;

@vertex fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    let x = f32(i32(idx == 1u) * 4 - 1);
    let y = f32(i32(idx == 2u) * 4 - 1);
    return vec4<f32>(x, y, 0.0, 1.0);
}

fn gamma(v: vec3<f32>) -> vec3<f32> {
    let x = clamp(v, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(1.055 * pow(x, vec3<f32>(1.0 / 2.4)) - 0.055, x * 12.92, x <= vec3<f32>(0.0031308));
}

fn input_value(pixel: vec2<i32>) -> vec4<f32> {
    let size = vec2<i32>(textureDimensions(source));
    let mode = params.config.w;
    if (mode == 2u) {
        let uv = (vec2<f32>(pixel) - params.rect.xy) / params.rect.zw;
        let p = vec2<i32>(clamp(floor(uv * vec2<f32>(size)), vec2<f32>(0.0), vec2<f32>(size) - 1.0));
        let rgb = floor(gamma(textureLoad(source, p, 0).rgb) * 255.0 + 0.5);
        let gray = floor(dot(rgb, vec3<f32>(54.0, 183.0, 19.0)) / 256.0) / 255.0;
        return vec4<f32>(vec3<f32>(gray), 1.0);
    }
    let lo = vec2<i32>(clamp(floor(params.rect.xy), vec2<f32>(0.0), vec2<f32>(size) - 1.0));
    let hi = max(lo, vec2<i32>(clamp(ceil(params.rect.xy + params.rect.zw) - 1.0, vec2<f32>(0.0), vec2<f32>(size) - 1.0)));
    let value = textureLoad(source, clamp(pixel, lo, hi), 0);
    if (mode == 1u) {
        return vec4<f32>(gamma(value.rgb / max(value.a, 0.000001)) * value.a, value.a);
    }
    return value;
}

@fragment fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let center = pos.xy;
    if (any(center < params.rect.xy) || any(center >= params.rect.xy + params.rect.zw)) {
        return vec4<f32>(0.0);
    }
    let axis = params.config.x;
    let radius = i32(min(params.config.y, 128u));
    let pixel = vec2<i32>(floor(center));
    var sum = vec4<f32>(0.0);
    let step_dir = select(vec2<i32>(1, 0), vec2<i32>(0, 1), axis == 1u);
    for (var d = -radius; d <= radius; d += 1) {
        sum += input_value(pixel + step_dir * d);
    }
    var avg = sum / f32(2 * radius + 1);
    if (axis == 1u && params.extra.x != 0u) {
        avg = vec4<f32>(vec3<f32>(1.0 - avg.r), 1.0);
    }
    return clamp(avg, vec4<f32>(0.0), vec4<f32>(1.0));
}
"#;

pub(super) enum Filter {
    Compute {
        /// Format of the filtered pixels: each is an integer average / 255, so
        /// `Rgba8Unorm` holds it exactly where `Rgba16Float` storage is absent.
        product: wgpu::TextureFormat,
        horizontal: wgpu::ComputePipeline,
        vertical: wgpu::ComputePipeline,
        h_layout: wgpu::BindGroupLayout,
        v_layout: wgpu::BindGroupLayout,
    },
    Fragment {
        pipeline: wgpu::RenderPipeline,
        layout: wgpu::BindGroupLayout,
    },
}

pub(super) struct Product {
    pub view: wgpu::TextureView,
    _texture: wgpu::Texture,
}

pub(super) fn target(
    gpu: &Gpu,
    canvas: [u32; 2],
    format: wgpu::TextureFormat,
    label: &str,
) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: canvas[0],
            height: canvas[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::STORAGE_BINDING,
        view_formats: &[],
    })
}

fn fragment_target(gpu: &Gpu, canvas: [u32; 2], label: &str) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: canvas[0],
            height: canvas[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

/// The filtered-pixel format: `Rgba16Float` where the GPU writes it as a
/// storage image, else `Rgba8Unorm` (exact for byte averages).
pub(super) fn product_format(gpu: &Gpu) -> wgpu::TextureFormat {
    let wide = wgpu::TextureFormat::Rgba16Float;
    if gpu
        .adapter
        .get_texture_format_features(wide)
        .allowed_usages
        .contains(wgpu::TextureUsages::STORAGE_BINDING)
    {
        wide
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    }
}

impl Filter {
    pub(super) fn supports_compute(gpu: &Gpu) -> bool {
        if !gpu
            .adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::COMPUTE_SHADERS)
        {
            return false;
        }
        let limits = gpu.device.limits();
        if limits.max_storage_textures_per_shader_stage < 1
            || limits.max_compute_workgroup_size_x < 64
            || limits.max_compute_invocations_per_workgroup < 64
            || limits.max_compute_workgroup_storage_size < 5120
        {
            return false;
        }
        for format in [wgpu::TextureFormat::Rgba32Float, product_format(gpu)] {
            let usages = gpu
                .adapter
                .get_texture_format_features(format)
                .allowed_usages;
            if !usages
                .contains(wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING)
            {
                return false;
            }
        }
        true
    }

    pub fn new(gpu: &Gpu) -> Self {
        if !Self::supports_compute(gpu) {
            let layout = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("transition fragment filter"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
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
            let shader = gpu
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("transition fragment box filter"),
                    source: wgpu::ShaderSource::Wgsl(FRAGMENT_FILTER_WGSL.into()),
                });
            let pipeline_layout =
                gpu.device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("transition fragment filter"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
            let pipeline = gpu
                .device
                .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("transition fragment box filter"),
                    layout: Some(&pipeline_layout),
                    cache: None,
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_main"),
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview_mask: None,
                });
            return Self::Fragment { pipeline, layout };
        }
        let make = |format: wgpu::TextureFormat, name: &str| {
            let layout = gpu
                .device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("transition filter"),
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::StorageTexture {
                                access: wgpu::StorageTextureAccess::WriteOnly,
                                format,
                                view_dimension: wgpu::TextureViewDimension::D2,
                            },
                            count: None,
                        },
                    ],
                });
            let source =
                crysirror_shaders::wgsl::COMPOSITE_FILTER.replace("__OUTPUT_FORMAT__", name);
            let shader = gpu
                .device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("transition box filter"),
                    source: wgpu::ShaderSource::Wgsl(source.into()),
                });
            let pipeline_layout =
                gpu.device
                    .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("transition filter"),
                        bind_group_layouts: &[Some(&layout)],
                        immediate_size: 0,
                    });
            let pipeline = gpu
                .device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("transition box filter"),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some("cs_main"),
                    compilation_options: Default::default(),
                    cache: None,
                });
            (pipeline, layout)
        };
        let (horizontal, h_layout) = make(wgpu::TextureFormat::Rgba32Float, "rgba32float");
        let product = product_format(gpu);
        let (vertical, v_layout) = make(
            product,
            if product == wgpu::TextureFormat::Rgba16Float {
                "rgba16float"
            } else {
                "rgba8unorm"
            },
        );
        Self::Compute {
            product,
            horizontal,
            vertical,
            h_layout,
            v_layout,
        }
    }

    fn compute_pass(
        horizontal: &wgpu::ComputePipeline,
        vertical: &wgpu::ComputePipeline,
        h_layout: &wgpu::BindGroupLayout,
        v_layout: &wgpu::BindGroupLayout,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        output: &wgpu::TextureView,
        canvas: [u32; 2],
        rect: [f32; 4],
        radius: [u32; 2],
        axis: u32,
        mode: u32,
        negative: bool,
    ) {
        let values = [
            axis,
            radius[axis as usize],
            radius[0],
            mode,
            rect[0].to_bits(),
            rect[1].to_bits(),
            rect[2].to_bits(),
            rect[3].to_bits(),
            u32::from(negative),
            0,
            0,
            0,
        ];
        let uniform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("transition filter parameters"),
                contents: bytemuck::cast_slice(&values),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let layout = if axis == 0 { h_layout } else { v_layout };
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transition filter"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(output),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("transition separable box"),
            timestamp_writes: None,
        });
        pass.set_pipeline(if axis == 0 { horizontal } else { vertical });
        pass.set_bind_group(0, &bind, &[]);
        if axis == 0 {
            pass.dispatch_workgroups(canvas[0].div_ceil(64), canvas[1], 1);
        } else {
            pass.dispatch_workgroups(canvas[0], canvas[1].div_ceil(64), 1);
        }
    }

    fn fragment_pass(
        pipeline: &wgpu::RenderPipeline,
        layout: &wgpu::BindGroupLayout,
        gpu: &Gpu,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::TextureView,
        output: &wgpu::TextureView,
        rect: [f32; 4],
        radius: [u32; 2],
        axis: u32,
        mode: u32,
        negative: bool,
    ) {
        let values = [
            axis,
            radius[axis as usize],
            radius[0],
            mode,
            rect[0].to_bits(),
            rect[1].to_bits(),
            rect[2].to_bits(),
            rect[3].to_bits(),
            u32::from(negative),
            0,
            0,
            0,
        ];
        let uniform = gpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("transition fragment filter parameters"),
                contents: bytemuck::cast_slice(&values),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let bind = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("transition fragment filter"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(input),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("transition separable fragment box"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: output,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &bind, &[]);
        pass.draw(0..3, 0..1);
    }

    pub fn process(
        &self,
        gpu: &Gpu,
        inputs: &[(&wgpu::TextureView, [u32; 2])],
        canvas: [u32; 2],
        rect: [f32; 4],
        rule: bool,
        negative: bool,
    ) -> Vec<Product> {
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        let mut products = Vec::new();
        match self {
            Self::Compute {
                product,
                horizontal,
                vertical,
                h_layout,
                v_layout,
            } => {
                let temporary = target(
                    gpu,
                    canvas,
                    wgpu::TextureFormat::Rgba32Float,
                    "transition horizontal sums",
                );
                let temporary_view = temporary.create_view(&Default::default());
                for (input, radius) in inputs {
                    let texture = target(gpu, canvas, *product, "transition filtered pixels");
                    let view = texture.create_view(&Default::default());
                    Self::compute_pass(
                        horizontal,
                        vertical,
                        h_layout,
                        v_layout,
                        gpu,
                        &mut encoder,
                        input,
                        &temporary_view,
                        canvas,
                        rect,
                        *radius,
                        0,
                        if rule { 2 } else { 1 },
                        false,
                    );
                    Self::compute_pass(
                        horizontal,
                        vertical,
                        h_layout,
                        v_layout,
                        gpu,
                        &mut encoder,
                        &temporary_view,
                        &view,
                        canvas,
                        rect,
                        *radius,
                        1,
                        0,
                        negative,
                    );
                    products.push(Product {
                        view,
                        _texture: texture,
                    });
                }
            }
            Self::Fragment { pipeline, layout } => {
                let temporary = fragment_target(gpu, canvas, "transition horizontal fragment blur");
                let temporary_view = temporary.create_view(&Default::default());
                for (input, radius) in inputs {
                    let texture = fragment_target(gpu, canvas, "transition filtered pixels");
                    let view = texture.create_view(&Default::default());
                    Self::fragment_pass(
                        pipeline,
                        layout,
                        gpu,
                        &mut encoder,
                        input,
                        &temporary_view,
                        rect,
                        *radius,
                        0,
                        if rule { 2 } else { 1 },
                        false,
                    );
                    Self::fragment_pass(
                        pipeline,
                        layout,
                        gpu,
                        &mut encoder,
                        &temporary_view,
                        &view,
                        rect,
                        *radius,
                        1,
                        0,
                        negative,
                    );
                    products.push(Product {
                        view,
                        _texture: texture,
                    });
                }
            }
        }
        gpu.queue.submit(Some(encoder.finish()));
        products
    }
}
