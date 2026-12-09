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

use std::collections::HashMap;

/// Each layer's size, in texels a side.
pub const GI_ALBEDO_SIZE: u32 = 256;
/// The most layers the array grows to: 64 x 256² x 4 bytes with mips, 22 MB.
pub const MAX_GI_ALBEDO_LAYERS: u32 = 64;
/// sRGB, as the colours were: a sample comes back linear, as the mesh
/// shader's does.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;
const MIPS: u32 = GI_ALBEDO_SIZE.ilog2() + 1;

/// One layer's texture, and its generation when it was drawn.
#[derive(Clone, Copy, Debug)]
struct Layer {
    id: u64,
    generation: u64,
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
    drawn: u64,
    warned_full: bool,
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
            drawn: 0,
            warned_full: false,
        }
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
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::RENDER_ATTACHMENT,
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
        }
    }

    /// Gives each of `wanted` that is on the GPU a layer, drawn now if it is
    /// new or its texture changed, frees the layers nothing wants any more,
    /// and returns which layer each texture has. A texture not on the GPU
    /// yet, or past [`MAX_GI_ALBEDO_LAYERS`], has none.
    pub(crate) fn update(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: Option<&crate::texture::GpuTextureRegistry>,
        wanted: &[u64],
    ) -> HashMap<u64, u32> {
        let mut out = HashMap::new();
        let Some(registry) = registry else {
            return out;
        };
        let wanted: Vec<(u64, u64)> = {
            let mut seen = std::collections::HashSet::new();
            wanted
                .iter()
                .filter(|id| seen.insert(**id))
                .filter_map(|&id| {
                    let generation = registry.generation(id)?;
                    registry.get_view(id)?;
                    Some((id, generation))
                })
                .collect()
        };
        // Free first, so a texture that came in this update can take the
        // layer of one that went out.
        for slot in &mut self.layers {
            if slot.is_some_and(|l| !wanted.iter().any(|(id, _)| *id == l.id)) {
                *slot = None;
            }
        }
        let mut dirty = Vec::new();
        for &(id, generation) in &wanted {
            let layer = match self
                .layers
                .iter()
                .position(|s| s.is_some_and(|l| l.id == id))
            {
                Some(l) => {
                    if self.layers[l].is_some_and(|s| s.generation != generation) {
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
                                 in the scene; the rest bounce and reflect their mean colour"
                            );
                        }
                        continue;
                    };
                    dirty.push(l);
                    l
                }
            };
            self.layers[layer] = Some(Layer { id, generation });
            out.insert(id, layer as u32);
        }
        // Trailing free layers are not kept: the array shrinks no further
        // than its capacity, but a new texture fills from the bottom.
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
            self.draw(device, queue, registry, &dirty);
        }
        out
    }

    /// Draws each of `layers` from its texture: level 0 through the source's
    /// own mips, each level after from the one above it.
    fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        registry: &crate::texture::GpuTextureRegistry,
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
            let Some(source) = registry.get_view(layer.id) else {
                continue;
            };
            for level in 0..MIPS {
                let above = (level > 0).then(|| level_view(l as u32, level - 1));
                let from = above.as_ref().unwrap_or(source);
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
