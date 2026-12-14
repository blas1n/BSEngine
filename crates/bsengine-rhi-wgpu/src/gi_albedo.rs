//! The albedo textures a ray into the realtime GI's scene samples where it
//! hits: each material texture the scene names, drawn down to one
//! [`GI_ALBEDO_SIZE`]² layer (with its mips) of one texture array.
//!
//! # Why a copy, and why small
//!
//! The tracers -- the probe update (`realtime_gi`) and the ray-traced
//! reflections (`rt_reflections`) -- find a triangle anywhere in the scene,
//! so they need every material's texture at once. Unreal's and HDRP's
//! hardware ray tracing bind them all (bindless, DXR); WebGPU has no such
//! binding, and a fixed set of sixteen sampled textures a stage. Lumen's
//! software reflections have the same problem and read a low-resolution
//! copy of each surface's material instead (its surface cache): this is
//! that, per texture rather than per card, as one `texture_2d_array` -- one
//! binding, however many textures. A reflection close to a mirror is a
//! little softer than the texture itself; the colour where the ray lands is
//! right, which is what a mean colour per triangle (all the tracers had
//! before) is not.
//!
//! # How it is kept
//!
//! A layer is the texture's for as long as the scene names it, so a
//! triangle can keep its layer number in the geometry built once. It is
//! drawn again when the texture's registry generation changes -- a hot
//! reload, a streamed level in or out -- and freed the update nothing names
//! it. A video texture rewrites itself in place without a new generation and
//! would show its first frame, as `terrain_layers`' arrays do. The array
//! grows by powers of two up to [`MAX_GI_ALBEDO_LAYERS`], drawing every
//! layer again when it does; past that, a texture gets no layer, and its
//! triangles bounce their mean colour as before (warned once).
//!
//! # Terrain chunks
//!
//! A terrain chunk's colour is no one texture: four layers, repeated every
//! `TILE_SIZE` over the world, mixed by the chunk's splat weights. Its layer
//! is that mix drawn once into the chunk's own uvs -- the chunk's mesh
//! rasterised with its uvs as the position, each fragment shading the world
//! point it is as the terrain shader does -- so a ray reads it through the
//! hit's uvs like any material's. Lumen's surface cache keeps a landscape
//! the same way: a card per component, the material drawn into it. Before
//! this a chunk bounced the layers' mean colours mixed by the chunk's mean
//! weights, one colour for the whole chunk however it was painted.
//!
//! A chunk's layer is keyed by its five textures and where it is: the
//! layers are read at the world position, so a chunk moved is another
//! mix. Its mesh is not in the key -- every level of detail covers the same
//! uvs with the same surface -- nor its heights: only x and z reach the
//! layers, and a chunk's transform is a translation. Drawn again when any of
//! the five textures' generations changes: the editor's brush replaces the
//! weights as it paints.
//!
//! Every chunk is a layer of its own, from the same [`MAX_GI_ALBEDO_LAYERS`]
//! as the materials' textures, which are given theirs first: a material's
//! texture is usually shared by many renderers, a chunk's mix by none.
//!
//! # The offline bake
//!
//! `--bake` reads the same layers ([`read_back_layers`]): drawn the same
//! way and copied to the CPU, as `bsengine_bake::BakeInput::textures`. So
//! a lightmap and the realtime probes beside it bounce the same colours --
//! a texture's, a chunk's painted mix -- where before the bake had one mean
//! per surface. Unity's and Godot's bakers likewise read a low-resolution
//! render of each material (their meta pass, their albedo atlas) rather
//! than the material's textures themselves.

use std::collections::HashMap;

use glam::Mat4;

use crate::realtime_gi::{GiAlbedoSource, GiSplat};

/// Each layer's size, in texels a side.
pub const GI_ALBEDO_SIZE: u32 = 256;
/// The most layers the array grows to: 64 x 256² x 4 bytes with mips, 22 MB.
pub const MAX_GI_ALBEDO_LAYERS: u32 = 64;
/// sRGB, as the colours were: a sample comes back linear, as the mesh
/// shader's does.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const MIPS: u32 = GI_ALBEDO_SIZE.ilog2() + 1;

/// What a layer holds: one texture, or one terrain chunk's mix where it is
/// (its model matrix, bit for bit).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LayerKey {
    Texture(u64),
    Splat(GiSplat, [u32; 16]),
}

/// A layer a renderer asks for: what it holds, and for a chunk, the mesh to
/// draw it from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Want {
    key: LayerKey,
    mesh_id: u64,
}

impl Want {
    pub(crate) fn new(source: GiAlbedoSource, mesh_id: u64, model: Mat4) -> Self {
        let key = match source {
            GiAlbedoSource::Texture(id) => LayerKey::Texture(id),
            GiAlbedoSource::Splat(splat) => {
                LayerKey::Splat(splat, model.to_cols_array().map(f32::to_bits))
            }
        };
        Self { key, mesh_id }
    }

    /// The key [`GiAlbedoArray::update`]'s map holds the layer under.
    pub(crate) fn key(&self) -> LayerKey {
        self.key
    }

    /// The registry generations of every texture the layer is drawn from,
    /// or `None` while one of them is not on the GPU (or the chunk's mesh
    /// is not).
    fn generations(
        &self,
        registry: &crate::texture::GpuTextureRegistry,
        meshes: &crate::mesh::GpuMeshRegistry,
    ) -> Option<[u64; 5]> {
        let of = |id: u64| {
            registry.get_view(id)?;
            registry.generation(id)
        };
        match self.key {
            LayerKey::Texture(id) => Some([of(id)?, 0, 0, 0, 0]),
            LayerKey::Splat(splat, _) => {
                meshes.get(self.mesh_id)?;
                let [a, b, c, d] = splat.layers;
                Some([of(splat.weight)?, of(a)?, of(b)?, of(c)?, of(d)?])
            }
        }
    }
}

/// One layer's source, and its textures' generations when it was drawn.
#[derive(Clone, Copy, Debug)]
struct Layer {
    want: Want,
    generations: [u64; 5],
}

/// How the array has been kept, for tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GiAlbedoStats {
    /// Layers holding a texture now.
    pub live: u32,
    /// The array's layers, live or not.
    pub capacity: u32,
    /// Layers drawn, ever.
    pub drawn: u64,
    /// Of `drawn`, terrain chunks' mixes.
    pub splats_drawn: u64,
}

pub(crate) struct GiAlbedoArray {
    /// `layers[l]` is layer `l`'s texture, `None` for a free one.
    layers: Vec<Option<Layer>>,
    capacity: u32,
    texture: crate::profiler::TrackedTexture,
    view: wgpu::TextureView,
    /// What a tracer samples the array with: trilinear, and repeating, as
    /// a material's texture coordinates may run past 0..1 to tile it.
    sampler: wgpu::Sampler,
    pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    blit_layout: std::sync::Arc<wgpu::BindGroupLayout>,
    /// Trilinear and clamped, as `terrain_layers` draws with: a source
    /// larger than a layer is read through its own mips.
    blit_sampler: wgpu::Sampler,
    /// Draws a terrain chunk's mix into its uvs (`SPLAT_WGSL`).
    splat_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    splat_layout: std::sync::Arc<wgpu::BindGroupLayout>,
    drawn: u64,
    splats_drawn: u64,
    warned_full: bool,
}

/// A terrain chunk's colour, drawn into its own uvs: the vertex stage puts
/// each vertex at its uv, the fragment stage shades the world point it is --
/// `surface()` in `terrain_surface_wgsl!`, colour alone. The weights are
/// read through a clamping sampler and the layers through a repeating one,
/// as the terrain reads them. The terrain's vertex colour and base colour
/// are white, so the colour is the mix alone.
///
/// The fragments' derivatives are those of a 256-texel target, so the
/// layers are read at the level a texel of the layer covers: a layer whose
/// tiles are finer than that comes out as its mean rather than aliased.
fn splat_wgsl() -> String {
    format!(
        r#"
const TILE_SIZE: f32 = {tile:?};
struct Bake {{ model: mat4x4<f32> }};
@group(0) @binding(0) var t_weight: texture_2d<f32>;
@group(0) @binding(1) var t_l0: texture_2d<f32>;
@group(0) @binding(2) var t_l1: texture_2d<f32>;
@group(0) @binding(3) var t_l2: texture_2d<f32>;
@group(0) @binding(4) var t_l3: texture_2d<f32>;
@group(0) @binding(5) var s_clamp: sampler;
@group(0) @binding(6) var s_repeat: sampler;
@group(0) @binding(7) var<uniform> bake: Bake;

struct Out {{
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) world: vec3<f32>,
}};

@vertex
fn vs(@location(0) position: vec3<f32>, @location(3) uv: vec2<f32>) -> Out {{
    var out: Out;
    // uv (0, 0) is the layer's first texel, top left, as the blit puts it.
    out.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    out.world = (bake.model * vec4<f32>(position, 1.0)).xyz;
    return out;
}}

@fragment
fn fs(in: Out) -> @location(0) vec4<f32> {{
    var w = textureSample(t_weight, s_clamp, in.uv);
    w = w / max(w.r + w.g + w.b + w.a, 0.0001);
    let tiled = in.world.xz / TILE_SIZE;
    let c = textureSample(t_l0, s_repeat, tiled).rgb * w.r
        + textureSample(t_l1, s_repeat, tiled).rgb * w.g
        + textureSample(t_l2, s_repeat, tiled).rgb * w.b
        + textureSample(t_l3, s_repeat, tiled).rgb * w.a;
    return vec4<f32>(c, 1.0);
}}
"#,
        tile = crate::surface::TERRAIN_TILE_SIZE
    )
}

impl GiAlbedoArray {
    pub(crate) fn new(device: &wgpu::Device) -> Self {
        use crate::pipeline_cache::CachedCreate;
        let blit_layout = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gi albedo blit bgl"),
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
        let module = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gi albedo blit"),
            source: wgpu::ShaderSource::Wgsl(crate::cookie::BLIT_WGSL.into()),
        });
        let layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gi albedo blit layout"),
            bind_group_layouts: &[Some(&blit_layout)],
            immediate_size: 0,
        });
        let pipeline = device.cached_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gi albedo blit"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let filter = |address| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("gi albedo sampler"),
                address_mode_u: address,
                address_mode_v: address,
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::MipmapFilterMode::Linear,
                ..Default::default()
            })
        };
        let (splat_pipeline, splat_layout) = Self::splat_pipeline(device);
        let (texture, view) = Self::array(device, 1);
        Self {
            layers: Vec::new(),
            capacity: 1,
            texture,
            view,
            sampler: filter(wgpu::AddressMode::Repeat),
            pipeline,
            blit_layout,
            blit_sampler: filter(wgpu::AddressMode::ClampToEdge),
            splat_pipeline,
            splat_layout,
            drawn: 0,
            splats_drawn: 0,
            warned_full: false,
        }
    }

    fn splat_pipeline(
        device: &wgpu::Device,
    ) -> (
        std::sync::Arc<wgpu::RenderPipeline>,
        std::sync::Arc<wgpu::BindGroupLayout>,
    ) {
        use crate::pipeline_cache::CachedCreate;
        let texture = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let sampler = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        };
        let layout = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gi albedo splat bgl"),
            entries: &[
                texture(0),
                texture(1),
                texture(2),
                texture(3),
                texture(4),
                sampler(5),
                sampler(6),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let module = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gi albedo splat"),
            source: wgpu::ShaderSource::Wgsl(splat_wgsl().into()),
        });
        let pipeline_layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gi albedo splat layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        // Position and uv alone, at their places in the mesh's vertex.
        let attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: std::mem::offset_of!(crate::mesh::Vertex, position) as u64,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: std::mem::offset_of!(crate::mesh::Vertex, uv) as u64,
                shader_location: 3,
            },
        ];
        let pipeline = device.cached_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gi albedo splat"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<crate::mesh::Vertex>() as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &attributes,
                })],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            // Laid out by uv, a triangle faces either way.
            primitive: wgpu::PrimitiveState {
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        (pipeline, layout)
    }

    fn array(
        device: &wgpu::Device,
        layers: u32,
    ) -> (crate::profiler::TrackedTexture, wgpu::TextureView) {
        let texture = crate::profiler::create_tracked_texture(
            device,
            &wgpu::TextureDescriptor {
                label: Some("gi albedo array"),
                size: wgpu::Extent3d {
                    width: GI_ALBEDO_SIZE,
                    height: GI_ALBEDO_SIZE,
                    depth_or_array_layers: layers,
                },
                mip_level_count: MIPS,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                // `COPY_SRC` for [`read_back_layers`].
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
        );
        // Always an array view, even of one layer: the tracers declare
        // `texture_2d_array`, which a one-layer `D2` view does not bind as.
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("gi albedo array view"),
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        (texture, view)
    }

    /// The array, for a tracer's bind group.
    pub(crate) fn view(&self) -> &wgpu::TextureView {
        &self.view
    }

    /// The sampler a tracer reads it with.
    pub(crate) fn sampler(&self) -> &wgpu::Sampler {
        &self.sampler
    }

    pub(crate) fn stats(&self) -> GiAlbedoStats {
        GiAlbedoStats {
            live: self.layers.iter().flatten().count() as u32,
            capacity: self.capacity,
            drawn: self.drawn,
            splats_drawn: self.splats_drawn,
        }
    }

    /// Gives each of `wanted` that is on the GPU a layer, drawn now if it is
    /// new or one of its textures changed, frees the layers nothing wants
    /// any more, and returns which layer each source has. One not on the
    /// GPU yet, or past [`MAX_GI_ALBEDO_LAYERS`], has none. Textures are
    /// given theirs before terrain chunks.
    pub(crate) fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: Option<&crate::texture::GpuTextureRegistry>,
        meshes: &crate::mesh::GpuMeshRegistry,
        wanted: &[Want],
    ) -> HashMap<LayerKey, u32> {
        let mut out = HashMap::new();
        let Some(registry) = registry else {
            return out;
        };
        let wanted: Vec<(Want, [u64; 5])> = {
            let mut seen = std::collections::HashSet::new();
            let mut wanted: Vec<(Want, [u64; 5])> = wanted
                .iter()
                .filter(|w| seen.insert(w.key))
                .filter_map(|&w| Some((w, w.generations(registry, meshes)?)))
                .collect();
            // Stable: within each kind, the order the renderers came in.
            wanted.sort_by_key(|(w, _)| matches!(w.key, LayerKey::Splat(..)));
            wanted
        };
        // Free first, so a source that came in this update can take the
        // layer of one that went out.
        for slot in &mut self.layers {
            if slot.is_some_and(|l| !wanted.iter().any(|(w, _)| w.key == l.want.key)) {
                *slot = None;
            }
        }
        let mut dirty = Vec::new();
        for &(want, generations) in &wanted {
            let layer = match self
                .layers
                .iter()
                .position(|s| s.is_some_and(|l| l.want.key == want.key))
            {
                Some(l) => {
                    if self.layers[l].is_some_and(|s| s.generations != generations) {
                        dirty.push(l);
                    }
                    l
                }
                None => {
                    let free = self.layers.iter().position(Option::is_none).or_else(|| {
                        ((self.layers.len() as u32) < MAX_GI_ALBEDO_LAYERS).then(|| {
                            self.layers.push(None);
                            self.layers.len() - 1
                        })
                    });
                    let Some(l) = free else {
                        if !self.warned_full {
                            self.warned_full = true;
                            tracing::warn!(
                                "realtime GI: more than {MAX_GI_ALBEDO_LAYERS} material textures \
                                 and terrain chunks in the scene; the rest bounce and reflect \
                                 their mean colour"
                            );
                        }
                        continue;
                    };
                    dirty.push(l);
                    l
                }
            };
            // The mesh it is drawn from is the one asked for now (a chunk's
            // level of detail changes it without changing the layer).
            self.layers[layer] = Some(Layer { want, generations });
            out.insert(want.key, layer as u32);
        }
        // Trailing free layers are not kept: the array shrinks no further
        // than its capacity, but a new source fills from the bottom.
        while self.layers.last().is_some_and(Option::is_none) {
            self.layers.pop();
        }
        let needed = (self.layers.len() as u32).max(1);
        if needed > self.capacity {
            self.capacity = needed.next_power_of_two().min(MAX_GI_ALBEDO_LAYERS);
            (self.texture, self.view) = Self::array(device, self.capacity);
            // A new array holds nothing: every live layer is drawn again.
            dirty = (0..self.layers.len())
                .filter(|&l| self.layers[l].is_some())
                .collect();
        }
        if !dirty.is_empty() {
            self.draw(device, queue, registry, meshes, &dirty);
        }
        out
    }

    /// Draws each of `layers` from its source: level 0 from a texture
    /// through its own mips, or a terrain chunk's mix ([`Self::draw_splat`]);
    /// each level after from the one above it.
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: &crate::texture::GpuTextureRegistry,
        meshes: &crate::mesh::GpuMeshRegistry,
        layers: &[usize],
    ) {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gi albedo array"),
        });
        let level_view = |layer: u32, level: u32| {
            self.texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("gi albedo layer level"),
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: layer,
                array_layer_count: Some(1),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        for &l in layers {
            let Some(layer) = self.layers[l] else {
                continue;
            };
            let source = match layer.want.key {
                LayerKey::Texture(id) => match registry.get_view(id) {
                    Some(view) => Some(view),
                    None => continue,
                },
                LayerKey::Splat(splat, model) => {
                    let target = level_view(l as u32, 0);
                    let model = Mat4::from_cols_array(&model.map(f32::from_bits));
                    if !self.draw_splat(
                        device,
                        &mut encoder,
                        registry,
                        meshes,
                        splat,
                        layer.want.mesh_id,
                        model,
                        &target,
                    ) {
                        continue;
                    }
                    self.splats_drawn += 1;
                    None
                }
            };
            for level in 0..MIPS {
                let above = (level > 0).then(|| level_view(l as u32, level - 1));
                let Some(from) = above.as_ref().or(source) else {
                    // A chunk's level 0, drawn above.
                    continue;
                };
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("gi albedo blit bg"),
                    layout: &self.blit_layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(from),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&self.blit_sampler),
                        },
                    ],
                });
                let target = level_view(l as u32, level);
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("gi albedo blit"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
            self.drawn += 1;
        }
        queue.submit(Some(encoder.finish()));
    }

    /// Draws `splat` into `target`, level 0 of its layer: the chunk's mesh
    /// laid out by its uvs ([`splat_wgsl`]). `false`, drawing nothing, if
    /// one of its textures or its mesh is not there.
    #[allow(clippy::too_many_arguments)]
    fn draw_splat(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        registry: &crate::texture::GpuTextureRegistry,
        meshes: &crate::mesh::GpuMeshRegistry,
        splat: GiSplat,
        mesh_id: u64,
        model: Mat4,
        target: &wgpu::TextureView,
    ) -> bool {
        use wgpu::util::DeviceExt;
        let Some(mesh) = meshes.get(mesh_id) else {
            return false;
        };
        let [a, b, c, d] = splat.layers;
        let views = [splat.weight, a, b, c, d].map(|id| registry.get_view(id));
        let [Some(weight), Some(l0), Some(l1), Some(l2), Some(l3)] = views else {
            return false;
        };
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("gi albedo splat model"),
            contents: bytemuck::cast_slice(&model.to_cols_array()),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let entries: Vec<wgpu::BindGroupEntry> = [weight, l0, l1, l2, l3]
            .into_iter()
            .enumerate()
            .map(|(i, view)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: wgpu::BindingResource::TextureView(view),
            })
            .chain([
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(&self.blit_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: uniform.as_entire_binding(),
                },
            ])
            .collect();
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("gi albedo splat bg"),
            layout: &self.splat_layout,
            entries: &entries,
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("gi albedo splat"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                resolve_target: None,
                depth_slice: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(&self.splat_pipeline);
        pass.set_bind_group(0, &bind_group, &[]);
        pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
        pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..mesh.index_count, 0, 0..1);
        true
    }
}

/// The array's entry in a tracer's bind group layout.
/// What a renderer's layer is drawn from, for [`read_back_layers`]: its
/// source, and for a terrain chunk the mesh and the place it is drawn at
/// (ignored for a texture), as the realtime GI asks for one.
#[derive(Clone, Copy, Debug)]
pub struct LayerSource {
    /// A texture, or a terrain chunk's layers and weights.
    pub source: GiAlbedoSource,
    /// The chunk's mesh, drawn into its uvs.
    pub mesh_id: u64,
    /// Where the chunk is: its layers are read at the world position.
    pub model: Mat4,
}

/// The layers the realtime GI would draw for `sources`, read back for an
/// offline bake: each drawn as the GI's own array draws it (a texture
/// through its mips, a terrain chunk's mix into its uvs), and level 0 of
/// each copied out as a `BakeTexture` -- with, for each source, the index
/// of its texture among them. `None` for one that has none: not on the GPU
/// yet, or past [`MAX_GI_ALBEDO_LAYERS`] (warned, as the GI warns), whose
/// surfaces then bake with their mean colour as before. Two sources of one
/// texture share it. Blocks until the copy is read.
pub fn read_back_layers(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    registry: &crate::texture::GpuTextureRegistry,
    meshes: &crate::mesh::GpuMeshRegistry,
    sources: &[LayerSource],
) -> (Vec<bsengine_bake::BakeTexture>, Vec<Option<u32>>) {
    let wanted: Vec<Want> = sources
        .iter()
        .map(|s| Want::new(s.source, s.mesh_id, s.model))
        .collect();
    let mut array = GiAlbedoArray::new(device);
    let assigned = array.update(device, queue, Some(registry), meshes, &wanted);
    let indices: Vec<Option<u32>> = wanted
        .iter()
        .map(|w| assigned.get(&w.key()).copied())
        .collect();
    // A fresh array fills from layer 0 up, with no gaps.
    let count = assigned.values().map(|l| l + 1).max().unwrap_or(0);
    if count == 0 {
        return (Vec::new(), indices);
    }
    // 256 texels of 4 bytes is a row of 1024: the 256-byte row alignment
    // a copy asks for, as it stands.
    let row = GI_ALBEDO_SIZE * 4;
    let layer_bytes = u64::from(row * GI_ALBEDO_SIZE);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("gi albedo read back"),
        size: layer_bytes * u64::from(count),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("gi albedo read back"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &array.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: Some(GI_ALBEDO_SIZE),
            },
        },
        wgpu::Extent3d {
            width: GI_ALBEDO_SIZE,
            height: GI_ALBEDO_SIZE,
            depth_or_array_layers: count,
        },
    );
    queue.submit(Some(encoder.finish()));
    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    rx.recv()
        .expect("map_async reported nothing")
        .expect("the gi albedo layers could not be read back");
    let bytes = slice.get_mapped_range().expect("a mapped buffer");
    let textures = bytes
        .chunks_exact(layer_bytes as usize)
        .map(|layer| bsengine_bake::BakeTexture {
            width: GI_ALBEDO_SIZE,
            height: GI_ALBEDO_SIZE,
            texels: layer.as_chunks::<4>().0.to_vec(),
        })
        .collect();
    (textures, indices)
}

pub(crate) fn array_layout_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        count: None,
    }
}

/// Its sampler's entry.
pub(crate) fn sampler_layout_entry(
    binding: u32,
    visibility: wgpu::ShaderStages,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}
