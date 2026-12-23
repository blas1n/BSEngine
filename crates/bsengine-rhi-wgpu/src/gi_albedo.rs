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
//! # Lit custom shaders
//!
//! A renderer drawn by a lit custom shader is its `surface`, which its
//! `Material` is not: a layer of its own, its albedo drawn into its uvs as
//! a chunk's mix is ([`GiAlbedoSource::Lit`]), through the shader's own
//! pipeline (`gi_albedo_lit_wgsl` in `surface.rs`, from the capture module
//! the shader compiles for the probes). The array cannot draw it alone --
//! the pipeline and the groups it binds are the surface's -- so a caller
//! hands it a `LitSurfaces`. One layer per renderer, from the same
//! [`MAX_GI_ALBEDO_LAYERS`], after the textures as a chunk's is; drawn
//! where the renderer is the first time and kept while it moves (Lumen's
//! cards likewise), drawn again when its shader is recompiled or its mesh,
//! material or maps change. Before this every custom-shaded renderer
//! bounced its material: a panel drawn green lit the room the colour its
//! `Material` said. Unity's Meta pass and Godot's `bake_render_uv2` draw a
//! custom material the same way.
//!
//! The layer's alpha is the `surface`'s too, which the tracers clip by
//! (`hit_passes`) as the shader's own passes do: before this it was 1, and a
//! shader cutting holes was a solid wall to the GI. Drawn once, as the colour
//! is, so a dissolve animated by time stays as it was when drawn.
//!
//! # A lit shader's emission
//!
//! What a lit `surface` emits is drawn too, into a second array beside this
//! one at the same layer ([`GI_EMISSION_FORMAT`], half floats): emission is
//! radiance, brighter than 1 as often as not, which an sRGB byte cannot
//! hold. Unity's Meta pass and Lumen's surface cache keep the emissive apart
//! from the albedo the same way, in a format of its own. A tracer reads a
//! renderer's emission there when its emissive layer is
//! [`GI_EMISSION_LAYER_BASE`] or more (`hit_surface`), the layer that number
//! less; below it, an emissive map in this array times the material's
//! factor, as before. Only lit renderers have one, so the array is one
//! layer until a lit renderer has a layer, and then as many as this one.
//! Before this a custom shader's emission was its `Material`'s: a panel its
//! shader lit up lit nothing.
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

use crate::realtime_gi::{GiAlbedoSource, GiLit, GiSplat};

/// Each layer's size, in texels a side.
pub const GI_ALBEDO_SIZE: u32 = 256;
/// The most layers the array grows to: 64 x 256² x 4 bytes with mips, 22 MB.
pub const MAX_GI_ALBEDO_LAYERS: u32 = 64;
/// sRGB, as the colours were: a sample comes back linear, as the mesh
/// shader's does.
pub(crate) const GI_ALBEDO_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const FORMAT: wgpu::TextureFormat = GI_ALBEDO_FORMAT;
/// A lit renderer's emission: linear radiance, which may be over 1.
pub(crate) const GI_EMISSION_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// The emissive layer a tracer reads from the emission array rather than
/// this one: a renderer's emissive layer is this plus its layer of the
/// emission array. The two arrays' layers never exceed
/// [`MAX_GI_ALBEDO_LAYERS`], so no emissive map's layer reaches it.
pub const GI_EMISSION_LAYER_BASE: u32 = MAX_GI_ALBEDO_LAYERS;
const MIPS: u32 = GI_ALBEDO_SIZE.ilog2() + 1;

/// What a layer holds: one texture, one terrain chunk's mix where it is
/// (its model matrix, bit for bit), or one renderer's lit custom shader
/// ([`GiLit`]: the shader, the entity, its mesh, and a hash of its
/// material -- not where it is, see [`GiLit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LayerKey {
    Texture(u64),
    Splat(GiSplat, [u32; 16]),
    Lit {
        shader: u64,
        entity: u64,
        mesh: u64,
        material: u64,
    },
}

/// A lit custom shader's material, hashed for its [`LayerKey`]: every value
/// its draw binds, so an edited base colour is another layer, drawn again,
/// as an edited texture is. FNV-1a over the bits.
fn lit_material_hash(lit: &GiLit) -> u64 {
    let m = &lit.material;
    let floats = [
        m.metallic,
        m.roughness,
        m.emissive.x,
        m.emissive.y,
        m.emissive.z,
        m.base_color.x,
        m.base_color.y,
        m.base_color.z,
        m.opacity,
        m.normal_scale,
        m.occlusion_strength,
    ]
    .map(|f| u64::from(f.to_bits()));
    let id = |t: Option<u64>| t.unwrap_or(u64::MAX);
    floats
        .into_iter()
        .chain([
            id(lit.texture),
            id(m.normal_texture),
            id(m.orm_texture),
            id(m.emissive_texture),
        ])
        .flat_map(u64::to_le_bytes)
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

/// What draws a lit custom shader's layer: the surface, which holds the
/// shader's pipelines and the groups they bind (`WgpuSurface`'s
/// `LitGiAlbedo`). The array cannot draw one alone, as it draws a texture
/// or a chunk's mix: the colour is the author's `surface`, compiled with
/// the shader.
pub(crate) trait LitSurfaces {
    /// The shader's compile ([`lit_shader_key`](crate::realtime_gi::lit_shader_key)
    /// of its path), or `None` while it has no pipeline to draw a layer
    /// with: not compiled yet, unlit, or a `surface` the capture's module
    /// cannot compile.
    fn generation(&self, shader: u64) -> Option<u64>;
    /// Draws `lit`'s albedo into `target` and its emission into `emission`
    /// -- level 0 of its layer of each array -- from `mesh` where `model`
    /// puts it. `false`, drawing nothing, when it cannot.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        lit: &GiLit,
        mesh: &crate::mesh::GpuMesh,
        model: Mat4,
        target: &wgpu::TextureView,
        emission: &wgpu::TextureView,
    ) -> bool;
}

/// No lit shader can be drawn: what a caller without a surface passes. A
/// renderer whose source is [`GiAlbedoSource::Lit`] then has no layer, and
/// bounces its mean colour.
pub(crate) struct NoLitSurfaces;

impl LitSurfaces for NoLitSurfaces {
    fn generation(&self, _: u64) -> Option<u64> {
        None
    }

    fn draw(
        &self,
        _: &wgpu::Device,
        _: &mut wgpu::CommandEncoder,
        _: &GiLit,
        _: &crate::mesh::GpuMesh,
        _: Mat4,
        _: &wgpu::TextureView,
        _: &wgpu::TextureView,
    ) -> bool {
        false
    }
}

/// A layer a renderer asks for: what it holds, and for a chunk or a lit
/// renderer, the mesh to draw it from and where.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Want {
    key: LayerKey,
    mesh_id: u64,
    model: Mat4,
    lit: Option<GiLit>,
}

impl Want {
    pub(crate) fn new(source: GiAlbedoSource, mesh_id: u64, model: Mat4) -> Self {
        let (key, lit) = match source {
            GiAlbedoSource::Texture(id) => (LayerKey::Texture(id), None),
            GiAlbedoSource::Splat(splat) => (
                LayerKey::Splat(splat, model.to_cols_array().map(f32::to_bits)),
                None,
            ),
            GiAlbedoSource::Lit(lit) => (
                LayerKey::Lit {
                    shader: lit.shader,
                    entity: lit.entity,
                    mesh: mesh_id,
                    material: lit_material_hash(&lit),
                },
                Some(lit),
            ),
        };
        Self {
            key,
            mesh_id,
            model,
            lit,
        }
    }

    /// The key [`GiAlbedoArray::update`]'s map holds the layer under.
    pub(crate) fn key(&self) -> LayerKey {
        self.key
    }

    /// The registry generations of every texture the layer is drawn from
    /// -- and for a lit renderer its shader's compile first -- or `None`
    /// while one of them is not on the GPU (or the mesh is not, or the
    /// shader cannot be drawn: [`LitSurfaces::generation`]). A lit
    /// renderer's layer waits for its material's maps as a chunk's waits
    /// for its layers: drawn before, it would be kept white.
    fn generations(
        &self,
        registry: &crate::texture::GpuTextureRegistry,
        meshes: &crate::mesh::GpuMeshRegistry,
        lit_surfaces: &dyn LitSurfaces,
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
            LayerKey::Lit { shader, .. } => {
                meshes.get(self.mesh_id)?;
                let lit = self.lit.as_ref()?;
                let m = &lit.material;
                // The maps' generations folded into one: five slots, and
                // the shader takes the first.
                let maps = [
                    lit.texture,
                    m.normal_texture,
                    m.orm_texture,
                    m.emissive_texture,
                ]
                .into_iter()
                .flatten()
                .map(of)
                .collect::<Option<Vec<u64>>>()?;
                let mut out = [lit_surfaces.generation(shader)?, 0, 0, 0, 0];
                out[1..1 + maps.len()].copy_from_slice(&maps);
                Some(out)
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
    /// Of `drawn`, lit custom shaders' albedos ([`GiAlbedoSource::Lit`]).
    pub lits_drawn: u64,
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
    /// A lit renderer's emission, at its layer of this array: one layer
    /// until a lit renderer has a layer, then `capacity`.
    emission: crate::profiler::TrackedTexture,
    emission_view: wgpu::TextureView,
    emission_capacity: u32,
    /// The blit, into [`GI_EMISSION_FORMAT`]: the emission's mips.
    emission_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    blit_layout: std::sync::Arc<wgpu::BindGroupLayout>,
    /// Trilinear and clamped, as `terrain_layers` draws with: a source
    /// larger than a layer is read through its own mips.
    blit_sampler: wgpu::Sampler,
    /// Draws a terrain chunk's mix into its uvs (`SPLAT_WGSL`).
    splat_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    splat_layout: std::sync::Arc<wgpu::BindGroupLayout>,
    drawn: u64,
    splats_drawn: u64,
    lits_drawn: u64,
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
        let blit = |format| {
            device.cached_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
                        format,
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
            })
        };
        let pipeline = blit(FORMAT);
        let emission_pipeline = blit(GI_EMISSION_FORMAT);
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
        let (texture, view) = Self::array(device, FORMAT, 1);
        let (emission, emission_view) = Self::array(device, GI_EMISSION_FORMAT, 1);
        Self {
            layers: Vec::new(),
            capacity: 1,
            texture,
            view,
            sampler: filter(wgpu::AddressMode::Repeat),
            pipeline,
            emission,
            emission_view,
            emission_capacity: 1,
            emission_pipeline,
            blit_layout,
            blit_sampler: filter(wgpu::AddressMode::ClampToEdge),
            splat_pipeline,
            splat_layout,
            drawn: 0,
            splats_drawn: 0,
            lits_drawn: 0,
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
        format: wgpu::TextureFormat,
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
                format,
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

    /// The emission array, for a tracer's bind group: read with the same
    /// sampler, at [`GI_EMISSION_LAYER_BASE`] and up.
    pub(crate) fn emission_view(&self) -> &wgpu::TextureView {
        &self.emission_view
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
            lits_drawn: self.lits_drawn,
        }
    }

    /// Gives each of `wanted` that is on the GPU a layer, drawn now if it is
    /// new or one of its textures changed, frees the layers nothing wants
    /// any more, and returns which layer each source has. One not on the
    /// GPU yet, or past [`MAX_GI_ALBEDO_LAYERS`], has none. Textures are
    /// given theirs before terrain chunks and lit renderers, which keep the
    /// order they came in: a texture is usually shared by many renderers,
    /// a chunk's mix or a lit renderer's surface by none. A lit renderer's
    /// layer is drawn by `lit_surfaces`.
    pub(crate) fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: Option<&crate::texture::GpuTextureRegistry>,
        meshes: &crate::mesh::GpuMeshRegistry,
        lit_surfaces: &dyn LitSurfaces,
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
                .filter_map(|&w| Some((w, w.generations(registry, meshes, lit_surfaces)?)))
                .collect();
            // Stable: within each kind, the order the renderers came in.
            wanted.sort_by_key(|(w, _)| !matches!(w.key, LayerKey::Texture(_)));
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
                                "realtime GI: more than {MAX_GI_ALBEDO_LAYERS} material textures, \
                                 terrain chunks and lit custom-shaded renderers in the scene; \
                                 the rest bounce and reflect their mean colour"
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
            (self.texture, self.view) = Self::array(device, FORMAT, self.capacity);
            // A new array holds nothing: every live layer is drawn again.
            dirty = (0..self.layers.len())
                .filter(|&l| self.layers[l].is_some())
                .collect();
        }
        // The emission array is as large as this one once a lit renderer
        // has a layer -- before, one layer no tracer reads, as no emissive
        // layer names it. Never smaller after: a lit renderer coming and
        // going would otherwise make it again each time.
        let lit = |l: &Option<Layer>| l.is_some_and(|l| matches!(l.want.key, LayerKey::Lit { .. }));
        if self.emission_capacity < self.capacity && self.layers.iter().any(lit) {
            self.emission_capacity = self.capacity;
            (self.emission, self.emission_view) =
                Self::array(device, GI_EMISSION_FORMAT, self.emission_capacity);
            // It holds nothing, and needs no redraw of its own: it grows
            // only with this array (every live layer dirty above) or when
            // the first lit layer comes in (new, so dirty too) -- once a lit
            // layer lives the two are kept the same size.
        }
        if !dirty.is_empty() {
            self.draw(device, queue, registry, meshes, lit_surfaces, &dirty);
        }
        out
    }

    /// Draws each of `layers` from its source: level 0 from a texture
    /// through its own mips, a terrain chunk's mix ([`Self::draw_splat`]),
    /// or a lit renderer's albedo (`lit_surfaces`); each level after from
    /// the one above it.
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: &crate::texture::GpuTextureRegistry,
        meshes: &crate::mesh::GpuMeshRegistry,
        lit_surfaces: &dyn LitSurfaces,
        layers: &[usize],
    ) {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gi albedo array"),
        });
        let view_of = |texture: &wgpu::Texture, layer: u32, level: u32| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("gi albedo layer level"),
                dimension: Some(wgpu::TextureViewDimension::D2),
                base_array_layer: layer,
                array_layer_count: Some(1),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let level_view = |layer: u32, level: u32| view_of(&self.texture, layer, level);
        let emission_view = |layer: u32, level: u32| view_of(&self.emission, layer, level);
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
                LayerKey::Lit { .. } => {
                    let target = level_view(l as u32, 0);
                    let emission = emission_view(l as u32, 0);
                    let drew = layer.want.lit.is_some_and(|lit| {
                        meshes.get(layer.want.mesh_id).is_some_and(|mesh| {
                            lit_surfaces.draw(
                                device,
                                &mut encoder,
                                &lit,
                                mesh,
                                layer.want.model,
                                &target,
                                &emission,
                            )
                        })
                    });
                    if !drew {
                        continue;
                    }
                    self.lits_drawn += 1;
                    None
                }
            };
            // A lit renderer's emission has its mips too, from its level 0
            // drawn above: blurred by the same footprint as its albedo.
            let emits = matches!(layer.want.key, LayerKey::Lit { .. });
            let chains: &[(
                &dyn Fn(u32, u32) -> wgpu::TextureView,
                &wgpu::RenderPipeline,
            )] = if emits {
                &[
                    (&level_view, &self.pipeline),
                    (&emission_view, &self.emission_pipeline),
                ]
            } else {
                &[(&level_view, &self.pipeline)]
            };
            for (level, &(chain_view, pipeline)) in
                (0..MIPS).flat_map(|level| chains.iter().map(move |c| (level, c)))
            {
                let above = (level > 0).then(|| chain_view(l as u32, level - 1));
                let Some(from) = above.as_ref().or(source) else {
                    // A chunk's or a lit renderer's level 0, drawn above.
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
                let target = chain_view(l as u32, level);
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
                pass.set_pipeline(pipeline);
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
///
/// A lit custom shader's source ([`GiAlbedoSource::Lit`]) has no layer here:
/// its pipelines are the surface's, whose
/// `WgpuSurface::read_back_gi_layers` draws them.
pub fn read_back_layers(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    registry: &crate::texture::GpuTextureRegistry,
    meshes: &crate::mesh::GpuMeshRegistry,
    sources: &[LayerSource],
) -> (Vec<bsengine_bake::BakeTexture>, Vec<Option<u32>>) {
    let read = read_back_layers_with(device, queue, registry, meshes, &NoLitSurfaces, sources);
    (read.textures, read.indices)
}

/// [`read_back_layers`], a lit renderer's layer drawn by `lit_surfaces`,
/// and its emission read back too ([`ReadBackLayers::emission`]).
pub(crate) fn read_back_layers_with(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    registry: &crate::texture::GpuTextureRegistry,
    meshes: &crate::mesh::GpuMeshRegistry,
    lit_surfaces: &dyn LitSurfaces,
    sources: &[LayerSource],
) -> ReadBackLayers {
    let wanted: Vec<Want> = sources
        .iter()
        .map(|s| Want::new(s.source, s.mesh_id, s.model))
        .collect();
    let mut array = GiAlbedoArray::new(device);
    let assigned = array.update(device, queue, Some(registry), meshes, lit_surfaces, &wanted);
    let indices: Vec<Option<u32>> = wanted
        .iter()
        .map(|w| assigned.get(&w.key()).copied())
        .collect();
    // A fresh array fills from layer 0 up, with no gaps.
    let count = assigned.values().map(|l| l + 1).max().unwrap_or(0);
    if count == 0 {
        return ReadBackLayers {
            textures: Vec::new(),
            emission: vec![None; sources.len()],
            indices,
        };
    }
    let mut textures: Vec<bsengine_bake::BakeTexture> =
        read_level_0(device, queue, &array.texture, count, 4)
            .as_chunks::<{ (GI_ALBEDO_SIZE * GI_ALBEDO_SIZE * 4) as usize }>()
            .0
            .iter()
            .map(|layer| bsengine_bake::BakeTexture {
                width: GI_ALBEDO_SIZE,
                height: GI_ALBEDO_SIZE,
                texels: layer.as_chunks::<4>().0.to_vec(),
            })
            .collect();
    // A lit layer's emission, as a texture of its own after the albedo
    // ones: the bake's textures are sRGB bytes, so the layer is divided by
    // its brightest channel, which becomes the triangles' emissive factor
    // -- an HDR emission kept to 1/255 of its peak in sRGB steps, finer
    // where it is dim (Unity's lightmapper likewise takes a meta pass's
    // emission in a scaled 8-bit encoding, RGBM).
    let lit_layers: Vec<u32> = wanted
        .iter()
        .zip(&indices)
        .filter(|(w, _)| matches!(w.key(), LayerKey::Lit { .. }))
        .filter_map(|(_, l)| *l)
        .collect();
    let mut emission_of: HashMap<u32, (u32, f32)> = HashMap::new();
    if !lit_layers.is_empty() {
        let halves = read_level_0(device, queue, &array.emission, count, 8);
        let texels = (GI_ALBEDO_SIZE * GI_ALBEDO_SIZE) as usize;
        for &l in &lit_layers {
            if emission_of.contains_key(&l) {
                continue;
            }
            let bytes = &halves[l as usize * texels * 8..(l as usize + 1) * texels * 8];
            let rgb: Vec<[f32; 3]> = bytes
                .as_chunks::<8>()
                .0
                .iter()
                .map(|t| [0, 2, 4].map(|c| f16_to_f32(u16::from_le_bytes([t[c], t[c + 1]]))))
                .collect();
            let peak = rgb
                .iter()
                .flatten()
                .copied()
                .filter(|c| c.is_finite())
                .fold(0.0f32, f32::max);
            if peak <= 0.0 {
                // Emits nothing: a factor of 0, and no texture to read.
                emission_of.insert(l, (bsengine_bake::NO_TEXTURE, 0.0));
                continue;
            }
            let encode =
                |c: f32| (linear_to_srgb((c / peak).clamp(0.0, 1.0)) * 255.0).round() as u8;
            emission_of.insert(l, (textures.len() as u32, peak));
            textures.push(bsengine_bake::BakeTexture {
                width: GI_ALBEDO_SIZE,
                height: GI_ALBEDO_SIZE,
                texels: rgb
                    .iter()
                    .map(|&[r, g, b]| [encode(r), encode(g), encode(b), 255])
                    .collect(),
            });
        }
    }
    let emission = wanted
        .iter()
        .zip(&indices)
        .map(|(w, l)| match (w.key(), l) {
            (LayerKey::Lit { .. }, Some(l)) => emission_of.get(l).copied(),
            _ => None,
        })
        .collect();
    ReadBackLayers {
        textures,
        indices,
        emission,
    }
}

/// What [`read_back_layers_with`] read: the layers, each source's layer
/// among them, and a lit source's emission.
pub struct ReadBackLayers {
    /// The layers, as `bsengine_bake::BakeInput::textures`: the albedo
    /// layers first, then each lit layer's emission.
    pub textures: Vec<bsengine_bake::BakeTexture>,
    /// Each source's albedo layer among `textures`, `None` for none.
    pub indices: Vec<Option<u32>>,
    /// For a lit source with a layer, its emission: the texture among
    /// `textures` (`bsengine_bake::NO_TEXTURE` where it emits nothing) and
    /// the factor its texels are multiplied by, the layer's brightest
    /// channel. `None` for every other source.
    pub emission: Vec<Option<(u32, f32)>>,
}

/// Level 0 of the first `count` layers of `texture`, `texel` bytes each,
/// read back to the CPU, layer after layer. Blocks until it is read.
fn read_level_0(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    count: u32,
    texel: u32,
) -> Vec<u8> {
    // 256 texels of 4 or 8 bytes is a row of 1024 or 2048: the 256-byte
    // row alignment a copy asks for, as it stands.
    let row = GI_ALBEDO_SIZE * texel;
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
            texture,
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
    slice.get_mapped_range().expect("a mapped buffer").to_vec()
}

/// An IEEE half's value.
fn f16_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((h >> 10) & 0x1f);
    let mantissa = f32::from(h & 0x3ff);
    match exponent {
        0 => sign * mantissa * 2f32.powi(-24),
        31 if mantissa == 0.0 => sign * f32::INFINITY,
        31 => f32::NAN,
        e => sign * (1.0 + mantissa / 1024.0) * 2f32.powi(e - 15),
    }
}

/// The sRGB transfer function, as the GPU's `Rgba8UnormSrgb` encodes.
fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// The array's entry in a tracer's bind group layout.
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
