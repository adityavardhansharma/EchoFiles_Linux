#![allow(dead_code)]
//! GPU-native `FileList` `Shader` renderer (`iced::widget::shader::Program` + `wgpu`).
//!
//! Architecture:
//! - Single `2048×2048` `D2Array` (`4` layers = 1,024 uniform `128×128` thumbnail & icon tiles)
//!   eliminating per-thumbnail texture binds and `device.poll(Wait)` stalls.
//! - 3-frame instance staging ring (`RING_LEN = 3`) for lock-free 120–240 Hz uploads.
//! - Single instanced SDF rounded-rect + textured quad WGSL draw call (`draw(0..6, 0..N)`).

use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use iced::Rectangle;
use iced::widget::shader::{self, Viewport};
use iced::wgpu;

pub const ATLAS_SIZE: u32 = 2048;
pub const TILE_SIZE: u32 = 128;
pub const TILES_PER_ROW: u32 = ATLAS_SIZE / TILE_SIZE; // 16
pub const TILES_PER_LAYER: u32 = TILES_PER_ROW * TILES_PER_ROW; // 256
pub const ATLAS_LAYERS: u32 = 4; // 1024 tiles total
pub const RING_LEN: usize = 3;

/// One GPU instance drawn by the SDF + atlas shader (16-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct QuadInstance {
    /// Screen-space `[x, y, w, h]` in physical pixels.
    pub rect: [f32; 4],
    /// Linear RGBA fill color (or tint when textured).
    pub color: [f32; 4],
    /// Linear RGBA border color.
    pub border_color: [f32; 4],
    /// `[corner_radius, border_width, atlas_layer_plus_1, tile_index]`.
    /// `atlas_layer_plus_1 == 0.0` draws a solid SDF rounded rect; `>= 1.0` samples `layer = val - 1`.
    pub params: [f32; 4],
}

/// Pending `128×128` RGBA8 tile upload into the `D2Array` atlas.
#[derive(Clone, Debug)]
pub struct TileUpload {
    pub key: u64,
    pub rgba: Arc<Vec<u8>>,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Uniforms {
    resolution: [f32; 2],
    _pad: [f32; 2],
}

/// `iced::widget::shader::Primitive` carrying one frame's visible instances & atlas uploads.
#[derive(Debug, Clone)]
pub struct FileListPrimitive {
    pub instances: Arc<Vec<QuadInstance>>,
    pub uploads: Vec<TileUpload>,
}

/// Shared GPU pipeline, `2048×2048×4` `D2Array` atlas, and 3-frame staging ring.
pub struct FileListPipeline {
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buf: wgpu::Buffer,
    atlas_tex: wgpu::Texture,
    ring_buffers: [wgpu::Buffer; RING_LEN],
    ring_capacities: [usize; RING_LEN],
    ring_idx: usize,
    instance_count: u32,
    tile_slots: HashMap<u64, (u32, u32)>,
    slot_keys: Vec<Option<u64>>,
    next_slot: u32,
}

const WGSL_SHADER: &str = r#"
struct Uniforms {
    resolution: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var atlas_tex: texture_2d_array<f32>;
@group(0) @binding(2) var atlas_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) border_color: vec4<f32>,
    @location(4) params: vec4<f32>,
    @location(5) uv: vec2<f32>,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vid: u32,
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) border_color: vec4<f32>,
    @location(3) params: vec4<f32>,
) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let px = rect.xy + c * rect.zw;
    let ndc = vec2<f32>(
        (px.x / max(u.resolution.x, 1.0)) * 2.0 - 1.0,
        1.0 - (px.y / max(u.resolution.y, 1.0)) * 2.0,
    );
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.local_px = c * rect.zw;
    out.size_px = rect.zw;
    out.color = color;
    out.border_color = border_color;
    out.params = params;
    out.uv = c;
    return out;
}

fn sdf_rounded_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let q = abs(p) - half_size + vec2<f32>(radius, radius);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - radius;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let half = in.size_px * 0.5;
    let radius = min(in.params.x, min(half.x, half.y));
    let border = in.params.y;
    let d = sdf_rounded_box(in.local_px - half, half, radius);
    let aa = clamp(0.5 - d, 0.0, 1.0);
    if (aa <= 0.001) {
        discard;
    }

    let is_tex = in.params.z >= 1.0;
    let layer = max(i32(in.params.z - 1.0), 0);
    let tile = u32(max(in.params.w, 0.0));
    let tx = f32(tile % 16u);
    let ty = f32(tile / 16u);
    let tile_uv = (vec2<f32>(tx, ty) + clamp(in.uv, vec2<f32>(0.01), vec2<f32>(0.99))) / 16.0;
    let texel = textureSample(atlas_tex, atlas_sampler, tile_uv, layer);
    let base = select(in.color, texel * in.color, is_tex);

    if (border > 0.0) {
        let inner = clamp(0.5 - (d + border), 0.0, 1.0);
        let col = mix(in.border_color, base, inner);
        return vec4<f32>(col.rgb, col.a * aa);
    }
    return vec4<f32>(base.rgb, base.a * aa);
}
"#;

fn make_ring_buffer(device: &wgpu::Device, capacity: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("echofiles.file_list.instances"),
        size: (capacity.max(64) * std::mem::size_of::<QuadInstance>()) as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl shader::Pipeline for FileListPipeline {
    fn new(device: &wgpu::Device, _queue: &wgpu::Queue, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("echofiles.file_list.wgsl"),
            source: wgpu::ShaderSource::Wgsl(WGSL_SHADER.into()),
        });

        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("echofiles.file_list.uniforms"),
            size: std::mem::size_of::<Uniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let atlas_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("echofiles.file_list.d2array_atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: ATLAS_LAYERS,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        let atlas_view = atlas_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("echofiles.file_list.sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("echofiles.file_list.bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("echofiles.file_list.bg"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: uniform_buf.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&atlas_view) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&sampler) },
            ],
        });

        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("echofiles.file_list.layout"),
            bind_group_layouts: &[&bgl],
            push_constant_ranges: &[],
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("echofiles.file_list.pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x4,
                        1 => Float32x4,
                        2 => Float32x4,
                        3 => Float32x4,
                    ],
                }],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let cap = 512;
        let ring_buffers = [
            make_ring_buffer(device, cap),
            make_ring_buffer(device, cap),
            make_ring_buffer(device, cap),
        ];

        Self {
            pipeline,
            bind_group,
            uniform_buf,
            atlas_tex,
            ring_buffers,
            ring_capacities: [cap; RING_LEN],
            ring_idx: 0,
            instance_count: 0,
            tile_slots: HashMap::new(),
            slot_keys: vec![None; (ATLAS_LAYERS * TILES_PER_LAYER) as usize],
            next_slot: 0,
        }
    }
}

impl FileListPipeline {
    fn upload_tile(&mut self, queue: &wgpu::Queue, upload: &TileUpload) {
        let expected = (TILE_SIZE * TILE_SIZE * 4) as usize;
        if upload.rgba.len() != expected || self.tile_slots.contains_key(&upload.key) {
            return;
        }
        let total = ATLAS_LAYERS * TILES_PER_LAYER;
        let slot = self.next_slot % total;
        self.next_slot = self.next_slot.wrapping_add(1);
        if let Some(evicted) = self.slot_keys[slot as usize].replace(upload.key) {
            self.tile_slots.remove(&evicted);
        }
        let layer = slot / TILES_PER_LAYER;
        let in_layer = slot % TILES_PER_LAYER;
        let x = (in_layer % TILES_PER_ROW) * TILE_SIZE;
        let y = (in_layer / TILES_PER_ROW) * TILE_SIZE;
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.atlas_tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: layer },
                aspect: wgpu::TextureAspect::All,
            },
            &upload.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(TILE_SIZE * 4),
                rows_per_image: Some(TILE_SIZE),
            },
            wgpu::Extent3d { width: TILE_SIZE, height: TILE_SIZE, depth_or_array_layers: 1 },
        );
        self.tile_slots.insert(upload.key, (layer, in_layer));
    }
}

impl shader::Primitive for FileListPrimitive {
    type Pipeline = FileListPipeline;

    fn prepare(
        &self,
        pipeline: &mut Self::Pipeline,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _bounds: &Rectangle,
        viewport: &Viewport,
    ) {
        let size = viewport.physical_size();
        let u = Uniforms { resolution: [size.width as f32, size.height as f32], _pad: [0.0; 2] };
        queue.write_buffer(&pipeline.uniform_buf, 0, bytemuck::bytes_of(&u));

        for upload in &self.uploads {
            pipeline.upload_tile(queue, upload);
        }

        pipeline.ring_idx = (pipeline.ring_idx + 1) % RING_LEN;
        let idx = pipeline.ring_idx;
        let need = self.instances.len();
        if need > pipeline.ring_capacities[idx] {
            let next_cap = need.next_power_of_two().max(512);
            pipeline.ring_buffers[idx] = make_ring_buffer(device, next_cap);
            pipeline.ring_capacities[idx] = next_cap;
        }
        if need > 0 {
            queue.write_buffer(&pipeline.ring_buffers[idx], 0, bytemuck::cast_slice(&self.instances));
        }
        pipeline.instance_count = need as u32;
    }

    fn draw(&self, pipeline: &Self::Pipeline, render_pass: &mut wgpu::RenderPass<'_>) -> bool {
        if pipeline.instance_count == 0 {
            return true;
        }
        render_pass.set_pipeline(&pipeline.pipeline);
        render_pass.set_bind_group(0, &pipeline.bind_group, &[]);
        render_pass.set_vertex_buffer(0, pipeline.ring_buffers[pipeline.ring_idx].slice(..));
        render_pass.draw(0..6, 0..pipeline.instance_count);
        true
    }
}

/// Iced `shader::Program` wrapper for embedding the GPU-native `FileList` surface.
#[allow(dead_code)]
pub struct FileListShader {
    pub instances: Arc<Vec<QuadInstance>>,
    pub uploads: Vec<TileUpload>,
}

impl<Message> shader::Program<Message> for FileListShader {
    type State = ();
    type Primitive = FileListPrimitive;

    fn draw(&self, _state: &Self::State, _cursor: iced::mouse::Cursor, _bounds: Rectangle) -> Self::Primitive {
        FileListPrimitive { instances: self.instances.clone(), uploads: self.uploads.clone() }
    }
}
