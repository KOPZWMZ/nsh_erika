//! Linux 的 wgpu 弹幕呈现实验：NSH `gpu_view` + erika 的逐字形 plan。
//!
//! 和 `canvas.rs` 的区别只在“怎么把 erika 的 plan 变成像素”：
//! - canvas：worker 把每条烘成 PNG，cairo 在 CPU 上 blit；
//! - 这里：render thread 每帧拿 `DanmakuRenderPlan`（atlas + 逐字形四边形），
//!   用 wgpu 一次 draw call 画到 `GpuFrame::target`，再由 NSH 合成。
//!
//! ⚠️ Linux 的 `nsh-platform-linux/src/gpu.rs` 目前每帧把 GPU 帧 **readback**
//! 成 `GdkMemoryTexture`（`with_frame` + `MemoryTexture::new`）。所以这条路在
//! 上游改掉 readback 之前可能反而更慢；这个实验就是量它。

use bytemuck::{Pod, Zeroable};
use erika::danmaku::DanmakuGlyphAtlas;
use nsh_core::prelude::*;
use nsh_gpu::{GpuContext, GpuFrame, GpuRenderer, GpuViewExt, wgpu};

use crate::{ErikaDanmakuSession, ErikaPlayer};

/// 把独立弹幕层接到一个已经建好的播放器上（wgpu 呈现版，Linux）。
pub fn danmaku_gpu_layer(player: ErikaPlayer, layer: ErikaDanmakuSession) -> impl IntoElement {
    // 外层的尺寸由调用方给（demo 用视频盒子的 aspect 信号定框），这里只负责
    // 填满父容器 + 挂 renderer。`GpuView` 自己吃 absolute/inset 的尺寸不可靠。
    gpu_view()
        .renderer(move || DanmakuGpu::new(player.clone(), layer.clone()))
        .w_full()
        .h_full()
        .pointer_events(PointerEvents::None)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    fill: [f32; 4],
    outline: [f32; 4],
}

struct Pipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
}

struct DanmakuGpu {
    player: ErikaPlayer,
    layer: ErikaDanmakuSession,
    sampler: Option<wgpu::Sampler>,
    pipeline: Option<Pipeline>,
    atlas: Option<AtlasTextures>,
    vertices: Option<wgpu::Buffer>,
    vertex_bytes: u64,
    atlas_version: u64,
    gpu_probe: bool,
    last_log: std::time::Instant,
    render_count: u64,
}

struct AtlasTextures {
    fill: wgpu::Texture,
    outline: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

impl DanmakuGpu {
    fn new(player: ErikaPlayer, layer: ErikaDanmakuSession) -> Self {
        Self {
            player,
            layer,
            sampler: None,
            pipeline: None,
            atlas: None,
            vertices: None,
            vertex_bytes: 0,
            atlas_version: u64::MAX,
            gpu_probe: std::env::var_os("NSH_ERIKA_DANMAKU_GPU_PROBE").is_some(),
            last_log: std::time::Instant::now(),
            render_count: 0,
        }
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.pipeline.as_ref().is_some_and(|p| p.format == format) {
            return;
        }
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nsh-erika-danmaku-gpu-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture_entry = |binding: u32, filterable: bool| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nsh-erika-danmaku-gpu-bgl"),
            entries: &[
                texture_entry(0, true),
                texture_entry(1, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nsh-erika-danmaku-gpu-layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let attributes = wgpu::vertex_attr_array![
            0 => Float32x2,
            1 => Float32x2,
            2 => Float32x4,
            3 => Float32x4,
        ];
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nsh-erika-danmaku-gpu-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &attributes,
                }],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    // 输出是 premultiplied：rgb 已经乘过 alpha。
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                            operation: wgpu::BlendOperation::Add,
                        },
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview_mask: None,
            cache: None,
        });
        self.pipeline = Some(Pipeline {
            pipeline,
            layout,
            format,
        });
    }

    fn ensure_sampler(&mut self, device: &wgpu::Device) {
        if self.sampler.is_some() {
            return;
        }
        self.sampler = Some(device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nsh-erika-danmaku-gpu-sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        }));
    }

    fn ensure_atlas(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        atlas: &DanmakuGlyphAtlas,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) {
        let recreate = self.atlas.as_ref().is_none_or(|current| {
            current.width != atlas.width || current.height != atlas.height
        });
        if recreate {
            let make = |label: &str| {
                device.create_texture(&wgpu::TextureDescriptor {
                    label: Some(label),
                    size: wgpu::Extent3d {
                        width: atlas.width,
                        height: atlas.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                })
            };
            let fill = make("nsh-erika-danmaku-fill");
            let outline = make("nsh-erika-danmaku-outline");
            let fill_view = fill.create_view(&wgpu::TextureViewDescriptor::default());
            let outline_view = outline.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nsh-erika-danmaku-gpu-bind"),
                layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&fill_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&outline_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(sampler),
                    },
                ],
            });
            self.atlas = Some(AtlasTextures {
                fill,
                outline,
                bind_group,
                width: atlas.width,
                height: atlas.height,
            });
            self.atlas_version = u64::MAX;
        }
        if self.atlas_version == atlas.version {
            return;
        }
        self.atlas_version = atlas.version;
        let Some(textures) = self.atlas.as_ref() else {
            return;
        };
        let extent = wgpu::Extent3d {
            width: atlas.width,
            height: atlas.height,
            depth_or_array_layers: 1,
        };
        let layout = wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(atlas.stride as u32),
            rows_per_image: Some(atlas.height),
        };
        for (texture, bytes) in [
            (&textures.fill, atlas.fill_alpha.as_slice()),
            (&textures.outline, atlas.outline_alpha.as_slice()),
        ] {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytes,
                layout,
                extent,
            );
        }
    }

    fn ensure_vertices(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, vertices: &[Vertex]) {
        let bytes = std::mem::size_of_val(vertices) as u64;
        if bytes == 0 {
            return;
        }
        if self.vertices.is_none() || self.vertex_bytes < bytes {
            let capacity = bytes.next_power_of_two().max(4096);
            self.vertices = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-erika-danmaku-gpu-vertices"),
                size: capacity,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.vertex_bytes = capacity;
        }
        if let Some(buffer) = self.vertices.as_ref() {
            queue.write_buffer(buffer, 0, bytemuck::cast_slice(vertices));
        }
    }
}

impl GpuRenderer for DanmakuGpu {
    fn prepare(&mut self, cx: &GpuContext<'_>) {
        if self.gpu_probe {
            eprintln!("[gpu-probe] prepare");
        }
        self.ensure_sampler(cx.device());
    }

    fn animating(&self) -> bool {
        true
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        self.render_count += 1;
        if self.gpu_probe && self.render_count <= 3 {
            eprintln!(
                "[gpu-probe] render #{} {}x{} format={:?}",
                self.render_count,
                frame.width(),
                frame.height(),
                frame.format(),
            );
        }
        let format = frame.format();
        let (width, height) = (frame.width(), frame.height());
        let target = frame.target().clone();
        let mut vertices = Vec::new();
        let plan = self.layer.render_plan(self.player.position());

        if let Some(plan) = plan.as_ref() {
            if let Some(atlas) = plan.atlas.as_ref() {
                self.ensure_sampler(frame.device());
                self.ensure_pipeline(frame.device(), format);
                let Some(sampler) = self.sampler.as_ref().cloned() else {
                    return;
                };
                let Some(layout) = self.pipeline.as_ref().map(|p| p.layout.clone()) else {
                    return;
                };
                self.ensure_atlas(frame.device(), frame.queue(), atlas, &layout, &sampler);
                let sx = width as f32 / plan.viewport.width.max(1) as f32;
                let sy = height as f32 / plan.viewport.height.max(1) as f32;
                vertices.reserve(plan.items.len() * 6);
                for glyph in &plan.items {
                    let [x, y, w, h] = glyph.rect;
                    if w <= 0.0 || h <= 0.0 {
                        continue;
                    }
                    let (x0, y0) = (x * sx, y * sy);
                    let (x1, y1) = ((x + w) * sx, (y + h) * sy);
                    let ndc = |px: f32, py: f32| {
                        [
                            px / width.max(1) as f32 * 2.0 - 1.0,
                            1.0 - py / height.max(1) as f32 * 2.0,
                        ]
                    };
                    let [u, v, du, dv] = glyph.tex_rect;
                    let uv0 = [u, v];
                    let uv1 = [u + du, v + dv];
                    let p00 = ndc(x0, y0);
                    let p10 = ndc(x1, y0);
                    let p01 = ndc(x0, y1);
                    let p11 = ndc(x1, y1);
                    for (pos, uv) in [
                        (p00, uv0),
                        (p10, [uv1[0], uv0[1]]),
                        (p01, [uv0[0], uv1[1]]),
                        (p01, [uv0[0], uv1[1]]),
                        (p10, [uv1[0], uv0[1]]),
                        (p11, uv1),
                    ] {
                        vertices.push(Vertex {
                            pos,
                            uv,
                            fill: glyph.color_rgba,
                            outline: glyph.outline_rgba,
                        });
                    }
                }
            }
        }

        if self.gpu_probe && self.last_log.elapsed().as_secs_f32() >= 1.0 {
            eprintln!(
                "[gpu-probe] plan={} items={} atlas_version={} vertices={} size={width}x{height}",
                plan.is_some(),
                plan.as_ref().map_or(0, |plan| plan.items.len()),
                plan.as_ref()
                    .and_then(|plan| plan.atlas.as_ref())
                    .map_or(0, |atlas| atlas.version),
                vertices.len(),
            );
            self.last_log = std::time::Instant::now();
        }
        self.ensure_vertices(frame.device(), frame.queue(), &vertices);
        let encoder = frame.encoder();
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nsh-erika-danmaku-gpu-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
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
            if !vertices.is_empty() {
                if let (Some(pipeline), Some(atlas), Some(buffer)) = (
                    self.pipeline.as_ref(),
                    self.atlas.as_ref(),
                    self.vertices.as_ref(),
                ) {
                    pass.set_pipeline(&pipeline.pipeline);
                    pass.set_bind_group(0, &atlas.bind_group, &[]);
                    pass.set_vertex_buffer(0, buffer.slice(..));
                    pass.draw(0..vertices.len() as u32, 0..1);
                }
            }
        }
    }
}

const SHADER: &str = r#"
struct In {
    @location(0) pos: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) fill: vec4<f32>,
    @location(3) outline: vec4<f32>,
};

struct Out {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) fill: vec4<f32>,
    @location(2) outline: vec4<f32>,
};

@vertex
fn vs(in: In) -> Out {
    return Out(vec4<f32>(in.pos, 0.0, 1.0), in.uv, in.fill, in.outline);
}

@group(0) @binding(0) var fill_texture: texture_2d<f32>;
@group(0) @binding(1) var outline_texture: texture_2d<f32>;
@group(0) @binding(2) var mask_sampler: sampler;

@fragment
fn fs(in: Out) -> @location(0) vec4<f32> {
    let fill = textureSample(fill_texture, mask_sampler, in.uv).r;
    let outline = textureSample(outline_texture, mask_sampler, in.uv).r;
    let fill_a = fill * in.fill.a;
    let outline_a = outline * in.outline.a;
    let alpha = fill_a + outline_a * (1.0 - fill_a);
    if (alpha <= 0.0) {
        discard;
    }
    let rgb = (in.fill.rgb * fill_a + in.outline.rgb * outline_a * (1.0 - fill_a)) / alpha;
    return vec4<f32>(rgb * alpha, alpha);
}
"#;
