//! The GPU backend: the same bake, its texels traced by a compute shader.
//!
//! Everything but the texels' light is the CPU backend's own code -- packing,
//! rasterising, the BVH build, dilation (`crate::prepare` / `crate::finish`)
//! -- so the two compute the same texels at the same places. What runs on
//! the GPU is `gpu.wgsl`, the CPU tracer moved to WGSL step for step: the
//! same tree traversed the same way, the same light formulas, the same path.
//! Two things cannot be the same, and the result is therefore the same
//! *estimate*, not the same bits: WGSL has no 64-bit integers, so the random
//! numbers come from a 32-bit PCG hash rather than SplitMix64, and float
//! arithmetic is ordered differently. `CpuBaker` stays the reference; the
//! tests hold this one to it.
//!
//! # Fitting the WebGPU baseline
//!
//! Four storage buffers per stage is what `downlevel_defaults` guarantees,
//! and the bake uses exactly four (nodes, triangles, texel jobs, output): the
//! triangles are uploaded in the tree's leaf order, so a leaf names its
//! triangles directly and the index buffer the CPU tree keeps is not needed.
//! Lights go in a uniform, the sky in a texture, the surfaces' textures in
//! one `texture_2d_array` ([`crate::BakeTexture`]: one binding however many
//! there are, as the realtime GI keeps them). Those layouts, and the
//! tracing half of the shader, are [`crate::gpu_scene`]'s -- shared with the
//! renderer's realtime GI, so the two trace with the same code.
//!
//! # Not one long dispatch -- and not a thin one either
//!
//! A single dispatch that runs for seconds is what Windows resets a GPU for
//! (TDR), so the work is split and each part submitted and waited for. It is
//! split by *samples*: every pass traces every texel (as many threads as there
//! are texels, which is what keeps the GPU busy) for a slice of the samples,
//! adding into a running sum. A first version split by texels instead, sizing
//! batches by rays: at 1024 samples a batch was 512 texels -- eight workgroups
//! -- and the GPU bake ran ten times slower than the CPU's, and four times
//! slower for twice the samples.

use crate::gpu_scene::{scene_uniform, GpuGeometry, MAX_GPU_LIGHTS};
use crate::{BakeInput, BakeOutput, BakeSettings, LightmapBaker};
use glam::Vec3;
use std::sync::Arc;
use wgpu::util::DeviceExt;

/// Rays aimed for per pass: texels x samples-in-pass x (bounces + 1) x (1 +
/// lights). Tens of millions is a fraction of a second on a desktop GPU and
/// keeps a software adapter (CI's lavapipe or WARP) under its timeouts.
const RAYS_PER_PASS: u64 = 1 << 25;
/// Most workgroups one dispatch may have along x (`maxComputeWorkgroupsPerDimension`).
const MAX_GROUPS: usize = 65535;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuJob {
    pos: [f32; 3],
    layer: u32,
    normal: [f32; 3],
    xy: u32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct GpuParams {
    total_samples: u32,
    sample_offset: u32,
    sample_count: u32,
    bounces: u32,
    seed: u32,
    job_offset: u32,
    job_count: u32,
    bake_direct: u32,
}

/// Whether an adapter of this type is real hardware, for
/// [`GpuBaker::new_hardware`]. Only `Cpu` is software; `Other` (an adapter
/// that does not say) is given the benefit of the doubt, since a backend that
/// cannot name its device is far more often a real one than a rasteriser.
pub fn is_hardware(device_type: wgpu::DeviceType) -> bool {
    device_type != wgpu::DeviceType::Cpu
}

/// The compute tracer, on one device.
pub struct GpuBaker {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl GpuBaker {
    /// A baker on a device of its own: the first adapter the system offers
    /// (a high-performance one if there is a choice), a software one
    /// included. `Err` when there is none. Blocks until the device is open,
    /// so it exists only with the `native` feature.
    #[cfg(feature = "native")]
    pub fn new() -> Result<Self, String> {
        Self::open(true)
    }

    /// [`Self::new`], but `Err` when the only adapter is a software one --
    /// what `--backend auto` asks for. A software rasteriser (CI's lavapipe,
    /// Windows' WARP) is the CPU emulating a GPU, and [`crate::CpuBaker`] is
    /// the direct way to use those same cores. (Not measured against each
    /// other; Unity's GPU lightmapper likewise falls back to its CPU one when
    /// it finds no suitable GPU, rather than failing the bake.)
    #[cfg(feature = "native")]
    pub fn new_hardware() -> Result<Self, String> {
        Self::open(false)
    }

    #[cfg(feature = "native")]
    fn open(allow_software: bool) -> Result<Self, String> {
        let instance = wgpu::Instance::new(crate::shader_compiler::instance_descriptor());
        // `WGPU_ADAPTER_NAME` first, as the renderer's `request_device` reads
        // it: on a machine with two GPUs the bake otherwise ran on the
        // discrete one whatever the variable named, so a run meant to check
        // the integrated GPU checked the bake on the other -- and its pass
        // said nothing about the traversal that GPU was found to get wrong in
        // the realtime update (DXC's build of it with naga's loop bounding;
        // `realtime_gi::build_pipelines`). The bake's own build is right
        // there with the bounding on.
        let adapter =
            match pollster::block_on(wgpu::util::initialize_adapter_from_env(&instance, None)) {
                Ok(adapter) => adapter,
                Err(_) => {
                    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: None,
                        force_fallback_adapter: false,
                        apply_limit_buckets: false,
                    }))
                    .map_err(|e| format!("no GPU adapter: {e}"))?
                }
            };
        let info = adapter.get_info();
        if !allow_software && !is_hardware(info.device_type) {
            return Err(format!(
                "the only adapter is a software one ({})",
                info.name
            ));
        }
        let have = adapter.limits();
        // The baseline, except for buffer sizes: a scene's triangles and
        // texels are as large as the scene, and the adapter knows its own.
        let limits = wgpu::Limits {
            max_storage_buffer_binding_size: have.max_storage_buffer_binding_size,
            max_buffer_size: have.max_buffer_size,
            ..wgpu::Limits::downlevel_defaults()
        };
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lightmap baker"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            trace: wgpu::Trace::Off,
        }))
        .map_err(|e| format!("cannot open the GPU: {e}"))?;
        Ok(Self::with_device(Arc::new(device), Arc::new(queue)))
    }

    /// A baker on a device the caller already has.
    pub fn with_device(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("lightmap bake"),
            source: wgpu::ShaderSource::Wgsl(
                format!(
                    "{}{}{}",
                    crate::gpu_scene::TRACE_WGSL,
                    crate::gpu_scene::NO_INSTANCES_WGSL,
                    include_str!("gpu.wgsl")
                )
                .into(),
            ),
        });
        use crate::gpu_scene::{sky_layout_entry, storage_layout_entry, uniform_layout_entry};
        let compute = wgpu::ShaderStages::COMPUTE;
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("lightmap bake bgl"),
            entries: &[
                storage_layout_entry(0, compute, true),
                storage_layout_entry(1, compute, true),
                storage_layout_entry(2, compute, true),
                storage_layout_entry(3, compute, false),
                uniform_layout_entry(4, compute),
                uniform_layout_entry(5, compute),
                sky_layout_entry(6, compute),
                wgpu::BindGroupLayoutEntry {
                    binding: 7,
                    visibility: compute,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 8,
                    visibility: compute,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("lightmap bake layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("lightmap bake"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_bake"),
            compilation_options: Default::default(),
            cache: None,
        });
        Self {
            device,
            queue,
            pipeline,
            layout,
        }
    }

    /// Every job's `E / PI` and light direction, traced on the GPU, in passes
    /// of about `rays_per_pass` ([`RAYS_PER_PASS`] but in a test).
    fn trace(
        &self,
        prepared: &crate::Prepared,
        input: &BakeInput,
        settings: &BakeSettings,
        rays_per_pass: u64,
    ) -> Vec<crate::Texel> {
        let jobs = &prepared.jobs;
        if jobs.is_empty() {
            return Vec::new();
        }
        let geometry = GpuGeometry::from_bvh(&prepared.bvh, input.triangles);
        let gpu_jobs: Vec<GpuJob> = jobs
            .iter()
            .map(|j| GpuJob {
                pos: j.position.to_array(),
                layer: j.layer,
                normal: j.normal.to_array(),
                xy: (j.x & 0xffff) | (j.y << 16),
            })
            .collect();
        if input.lights.len() > MAX_GPU_LIGHTS {
            tracing_warn(&format!(
                "the GPU bake takes the first {MAX_GPU_LIGHTS} of {} lights",
                input.lights.len()
            ));
        }
        let (scene, sky_image) = scene_uniform(geometry.node_count, input.lights, input.sky);
        let light_count = scene.light_count();
        let sky = self.device.create_texture_with_data(
            &self.queue,
            &wgpu::TextureDescriptor {
                label: Some("lightmap bake sky"),
                size: wgpu::Extent3d {
                    width: sky_image.width,
                    height: sky_image.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            bytemuck::cast_slice(&sky_image.texels),
        );
        let sky_view = sky.create_view(&Default::default());
        let (_textures, textures_view) = self.textures(input.textures);
        // `BakeTexture::sample`'s filter: bilinear, repeating, no mips.
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lightmap bake textures"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let buffer = |label, contents: &[u8], usage| {
            self.device
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some(label),
                    contents,
                    usage,
                })
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let nodes_buf = buffer("bake nodes", bytemuck::cast_slice(&geometry.nodes), storage);
        let tris_buf = buffer(
            "bake triangles",
            bytemuck::cast_slice(&geometry.tris),
            storage,
        );
        let jobs_buf = buffer("bake jobs", bytemuck::cast_slice(&gpu_jobs), storage);
        let scene_buf = buffer(
            "bake scene",
            bytemuck::bytes_of(&scene),
            wgpu::BufferUsages::UNIFORM,
        );
        // Two vec4s a texel: radiance, then direction and weight (`gpu.wgsl`).
        let out_size = (jobs.len() * 32) as u64;
        let out_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bake out"),
            size: out_size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let params_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bake params"),
            size: std::mem::size_of::<GpuParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lightmap bake bg"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: nodes_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: tris_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: jobs_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: out_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: params_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: scene_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&sky_view),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::TextureView(&textures_view),
                },
                wgpu::BindGroupEntry {
                    binding: 8,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let trace = settings.trace;
        let total = trace.samples.max(1);
        let rays_per_sample =
            jobs.len() as u64 * u64::from(trace.bounces + 1) * (1 + u64::from(light_count));
        let per_pass = (rays_per_pass / rays_per_sample.max(1)).clamp(1, u64::from(total)) as u32;
        let chunk = MAX_GROUPS * 64;
        let mut sample_offset = 0u32;
        while sample_offset < total {
            let sample_count = per_pass.min(total - sample_offset);
            let mut job_offset = 0usize;
            while job_offset < jobs.len() {
                let count = chunk.min(jobs.len() - job_offset);
                let params = GpuParams {
                    total_samples: total,
                    sample_offset,
                    sample_count,
                    bounces: trace.bounces,
                    // The CPU's seed is 64-bit; both halves reach the hash.
                    seed: (trace.seed ^ (trace.seed >> 32)) as u32,
                    job_offset: job_offset as u32,
                    job_count: count as u32,
                    bake_direct: u32::from(settings.bake_direct),
                };
                self.queue
                    .write_buffer(&params_buf, 0, bytemuck::bytes_of(&params));
                let mut encoder =
                    self.device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("lightmap bake"),
                        });
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("lightmap bake"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.pipeline);
                    pass.set_bind_group(0, &bind_group, &[]);
                    pass.dispatch_workgroups((count as u32).div_ceil(64), 1, 1);
                }
                self.queue.submit(Some(encoder.finish()));
                // Waited for here, pass by pass: see the module docs.
                let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
                job_offset += count;
            }
            sample_offset += sample_count;
        }

        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("bake readback"),
            size: out_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bake readback"),
            });
        encoder.copy_buffer_to_buffer(&out_buf, 0, &staging, 0, out_size);
        self.queue.submit(Some(encoder.finish()));
        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv()
            .expect("map_async reported nothing")
            .expect("the bake output could not be read back");
        let values: Vec<[[f32; 4]; 2]> =
            bytemuck::cast_slice(&slice.get_mapped_range().expect("a mapped buffer")).to_vec();
        let n = total as f32;
        values
            .iter()
            .map(|[v, d]| crate::Texel {
                irradiance: Vec3::new(v[0], v[1], v[2]) / n,
                // Both sums carry the same `total_samples` factor, so their
                // ratio is the mean direction as it stands.
                direction: if d[3] > 0.0 {
                    Vec3::new(d[0], d[1], d[2]) / d[3]
                } else {
                    Vec3::ZERO
                },
            })
            .collect()
    }
}

impl GpuBaker {
    /// `textures` as one sRGB array, a layer each, and its array view; a
    /// 1 x 1 white layer when there are none, since the binding is there
    /// either way. Every texture must be the first's size: the realtime
    /// GI's layers, which is what a bake is given, all are.
    fn textures(&self, textures: &[crate::BakeTexture]) -> (wgpu::Texture, wgpu::TextureView) {
        let white = [crate::BakeTexture {
            width: 1,
            height: 1,
            texels: vec![[255; 4]],
        }];
        let textures = if textures.is_empty() {
            &white[..]
        } else {
            textures
        };
        let (width, height) = (textures[0].width.max(1), textures[0].height.max(1));
        let mut bytes = Vec::with_capacity((width * height * 4) as usize * textures.len());
        for t in textures {
            assert!(
                t.width == width
                    && t.height == height
                    && t.texels.len() == (width * height) as usize,
                "every bake texture must be {width} x {height}; one is {} x {}",
                t.width,
                t.height
            );
            bytes.extend(t.texels.iter().flatten());
        }
        let texture = self.device.create_texture_with_data(
            &self.queue,
            &wgpu::TextureDescriptor {
                label: Some("lightmap bake textures"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: textures.len() as u32,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            &bytes,
        );
        // An array view even of one layer: the shader declares
        // `texture_2d_array`, which a one-layer `D2` view does not bind as.
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        (texture, view)
    }
}

fn tracing_warn(message: &str) {
    eprintln!("warning: {message}");
}

impl LightmapBaker for GpuBaker {
    fn name(&self) -> &'static str {
        "gpu"
    }

    fn bake(&self, input: &BakeInput, settings: &BakeSettings) -> BakeOutput {
        let prepared = crate::prepare(input, settings);
        let values = self.trace(&prepared, input, settings, RAYS_PER_PASS);
        crate::finish(prepared, values, settings)
    }
}

#[cfg(all(test, feature = "native"))]
impl GpuBaker {
    /// [`LightmapBaker::bake`] in passes of about `rays_per_pass`: a test's
    /// scene is too small to need a second pass at the real budget, and what
    /// a pass carries to the next is exactly what one pass never exercises.
    fn bake_in_passes(
        &self,
        input: &BakeInput,
        settings: &BakeSettings,
        rays_per_pass: u64,
    ) -> BakeOutput {
        let prepared = crate::prepare(input, settings);
        let values = self.trace(&prepared, input, settings, rays_per_pass);
        crate::finish(prepared, values, settings)
    }
}

// The GPU tests open their device with `GpuBaker::new`, which blocks.
#[cfg(all(test, feature = "native"))]
mod tests {
    use super::*;
    use crate::{
        BakeLight, BakeTriangle, Contribution, CpuBaker, RendererInfo, Sky, TraceSettings,
    };
    use glam::Vec2;
    use std::sync::OnceLock;

    /// One baker -- one device -- for every test: each `request_device`
    /// costs real VRAM, and a dozen of them fail Windows CI with
    /// `OutOfMemory` in whichever test asked last. Panics without an adapter:
    /// a skipped GPU test reads exactly like a passing one.
    fn baker() -> &'static GpuBaker {
        static BAKER: OnceLock<GpuBaker> = OnceLock::new();
        BAKER.get_or_init(|| GpuBaker::new().expect("these tests need a GPU adapter"))
    }

    /// A quad from `min` along `u` and `v`, facing `u x v`, its `uv2` the
    /// unit square.
    fn quad(renderer: u32, min: Vec3, u: Vec3, v: Vec3, albedo: Vec3) -> [BakeTriangle; 2] {
        let n = u.cross(v).normalize();
        let p = [min, min + u, min + u + v, min + v];
        let uv = [
            Vec2::new(0.0, 0.0),
            Vec2::new(1.0, 0.0),
            Vec2::new(1.0, 1.0),
            Vec2::new(0.0, 1.0),
        ];
        let tri = |a: usize, b: usize, c: usize| BakeTriangle {
            positions: [p[a], p[b], p[c]],
            normals: [n; 3],
            uv2: [uv[a], uv[b], uv[c]],
            albedo,
            emissive: Vec3::ZERO,
            renderer,
            uv: [glam::Vec2::ZERO; 3],
            texture: crate::NO_TEXTURE,
            emissive_texture: crate::NO_TEXTURE,
            colors: [Vec3::ONE; 3],
            alpha_clip: 0.0,
        };
        [tri(0, 1, 2), tri(0, 2, 3)]
    }

    /// A unit floor at the origin facing +Y.
    fn floor(renderer: u32, albedo: Vec3) -> [BakeTriangle; 2] {
        quad(
            renderer,
            Vec3::new(0.0, 0.0, 1.0),
            Vec3::X,
            Vec3::NEG_Z,
            albedo,
        )
    }

    fn settings(samples: u32, bounces: u32, bake_direct: bool) -> BakeSettings {
        BakeSettings {
            trace: TraceSettings {
                samples,
                bounces,
                seed: 3,
            },
            texels_per_unit: 8.0,
            layer_size: 64,
            max_layers: 4,
            bake_direct,
        }
    }

    fn renderers(n: usize) -> Vec<RendererInfo> {
        vec![
            RendererInfo {
                resolution_scale: 1.0
            };
            n
        ]
    }

    /// Every texel the renderer's rectangle covers, from a bake.
    fn texels_of(out: &BakeOutput, renderer: usize) -> Vec<Vec3> {
        let p = out.placements[renderer];
        let size = out.layer_size;
        (p.y..p.y + p.side)
            .flat_map(|y| (p.x..p.x + p.side).map(move |x| (x, y)))
            .map(|(x, y)| out.layers[p.layer as usize][(y * size + x) as usize])
            .collect()
    }

    /// [`texels_of`] for the directions.
    fn directions_of(out: &BakeOutput, renderer: usize) -> Vec<Vec3> {
        let p = out.placements[renderer];
        let size = out.layer_size;
        (p.y..p.y + p.side)
            .flat_map(|y| (p.x..p.x + p.side).map(move |x| (x, y)))
            .map(|(x, y)| out.directions[p.layer as usize][(y * size + x) as usize])
            .collect()
    }

    /// Closed form, exactly: an open floor under a uniform sky stores the
    /// sky, every sample alike -- so a traversal that hit something it should
    /// not, or an estimate that is not a plain mean, shows.
    #[test]
    fn an_open_floor_under_a_uniform_sky_stores_the_sky() {
        let tris = floor(0, Vec3::splat(0.5));
        let sky = Sky::Uniform(Vec3::new(0.25, 0.5, 0.75));
        let out = baker().bake(
            &BakeInput {
                triangles: &tris,
                renderers: &renderers(1),
                lights: &[],
                sky: &sky,
                textures: &[],
            },
            &settings(16, 2, false),
        );
        let texels = texels_of(&out, 0);
        assert_eq!(texels.len(), 64, "premise: 1 m2 at 8 texels per unit");
        for t in texels {
            assert!((t - Vec3::new(0.25, 0.5, 0.75)).length() < 1e-5, "{t}");
        }
    }

    /// The GPU traces a `NO_LIGHTMAP` triangle as the CPU does: the red
    /// glowing wall at the floor's edge (`NO_LIGHTMAP`, with a full uv2
    /// chart) reddens the column beside it, and is given no rectangle.
    #[test]
    fn a_triangle_with_no_lightmap_shades_the_bake_on_the_gpu() {
        let mut tris = floor(0, Vec3::splat(0.5)).to_vec();
        tris.extend(
            quad(
                crate::NO_LIGHTMAP,
                Vec3::new(1.01, -100.0, 100.0),
                Vec3::new(0.0, 200.0, 0.0),
                Vec3::new(0.0, 0.0, -200.0),
                Vec3::ZERO,
            )
            .map(|t| BakeTriangle {
                emissive: Vec3::new(1.0, 0.0, 0.0),
                ..t
            }),
        );
        let sky = Sky::Uniform(Vec3::new(0.0, 0.0, 1.0));
        let out = baker().bake(
            &BakeInput {
                triangles: &tris,
                renderers: &renderers(1),
                lights: &[],
                sky: &sky,
                textures: &[],
            },
            &settings(256, 1, false),
        );
        assert_eq!(out.placements.len(), 1, "only the floor is placed");
        let p = out.placements[0];
        let size = out.layer_size;
        let x = p.x + p.side - 1;
        let edge = (p.y..p.y + p.side)
            .map(|y| out.layers[p.layer as usize][(y * size + x) as usize])
            .sum::<Vec3>()
            / p.side as f32;
        // Half the hemisphere each, as the black wall's test has it.
        assert!(
            (edge.x - 0.5).abs() < 0.1 && (edge.z - 0.5).abs() < 0.1,
            "half the wall's red, half the sky's blue: {edge}"
        );
    }

    /// Closed form: a tall black wall at the floor's edge hides half the
    /// cosine-weighted sky from the texels beside it. The wall is 0.01 off
    /// the floor's +X edge; the column of texels nearest it reads about 0.5.
    #[test]
    fn a_black_wall_beside_the_floor_hides_half_the_sky() {
        let mut tris = floor(0, Vec3::splat(0.5)).to_vec();
        // A 200 x 200 wall in x = 1.01, facing -X.
        tris.extend(quad(
            1,
            Vec3::new(1.01, -100.0, 100.0),
            Vec3::new(0.0, 200.0, 0.0),
            Vec3::new(0.0, 0.0, -200.0),
            Vec3::ZERO,
        ));
        let sky = Sky::Uniform(Vec3::ONE);
        let out = baker().bake(
            &BakeInput {
                triangles: &tris,
                renderers: &renderers(2),
                lights: &[],
                sky: &sky,
                textures: &[],
            },
            &settings(4096, 1, false),
        );
        let p = out.placements[0];
        let size = out.layer_size;
        // The floor's +X edge is uv2.x = 1: its rectangle's last column.
        let x = p.x + p.side - 1;
        let edge: Vec<f32> = (p.y..p.y + p.side)
            .map(|y| out.layers[p.layer as usize][(y * size + x) as usize].x)
            .collect();
        let mean = edge.iter().sum::<f32>() / edge.len() as f32;
        // Half, to well within the noise: 4096 samples give each texel a
        // standard error near 0.008, and the wall's finite height and the half
        // texel to its foot move the answer by far less. (A first version
        // asked for 0.5..0.6, reasoning that the texel sits a little away from
        // the wall -- an effect of 0.0004, under the noise, and the GPU's
        // 0.4965 was within one and a half standard errors of 0.5.)
        assert!(
            (mean - 0.5).abs() < 0.02,
            "about half the sky: {mean} {edge:?}"
        );
    }

    /// The direct term has no noise: a `Baked` sun on an open floor under a
    /// black sky stores exactly its E / pi, and an `Indirect` one stores
    /// nothing -- on both backends, to the same digits.
    #[test]
    fn a_baked_suns_direct_light_matches_the_cpu_exactly() {
        let tris = floor(0, Vec3::splat(0.5));
        let sky = Sky::Uniform(Vec3::ZERO);
        let sun = |contribution| {
            [BakeLight::Directional {
                direction: Vec3::new(0.3, -1.0, 0.2).normalize(),
                color: Vec3::splat(2.0),
                contribution,
            }]
        };
        let bake = |baker: &dyn LightmapBaker, lights: &[BakeLight]| {
            texels_of(
                &baker.bake(
                    &BakeInput {
                        triangles: &tris,
                        renderers: &renderers(1),
                        lights,
                        sky: &sky,
                        textures: &[],
                    },
                    &settings(4, 1, true),
                ),
                0,
            )
        };
        let want = 2.0 * Vec3::new(0.3, -1.0, 0.2).normalize().y.abs() / std::f32::consts::PI;
        for t in bake(baker(), &sun(Contribution::Baked)) {
            assert!((t.x - want).abs() < 1e-5, "{t} vs {want}");
        }
        for t in bake(baker(), &sun(Contribution::Indirect)) {
            assert_eq!(
                t,
                Vec3::ZERO,
                "an Indirect light's direct light is not baked"
            );
        }
        let cpu = bake(&CpuBaker, &sun(Contribution::Baked));
        let gpu = bake(baker(), &sun(Contribution::Baked));
        for (c, g) in cpu.iter().zip(&gpu) {
            assert!((*c - *g).length() < 1e-5, "{c} vs {g}");
        }
        // And the direction it came from: the sun's, exactly, on both --
        // light from one direction, so unit length.
        let directions = |baker: &dyn LightmapBaker| {
            directions_of(
                &baker.bake(
                    &BakeInput {
                        triangles: &tris,
                        renderers: &renderers(1),
                        lights: &sun(Contribution::Baked),
                        sky: &sky,
                        textures: &[],
                    },
                    &settings(4, 1, true),
                ),
                0,
            )
        };
        let toward = -Vec3::new(0.3, -1.0, 0.2).normalize();
        for d in directions(&CpuBaker).iter().chain(&directions(baker())) {
            assert!((*d - toward).length() < 1e-4, "{d} vs {toward}");
        }
    }

    /// The reference: a room of a red wall, a white wall and a floor, lit by
    /// an indirect sun, a baked point light, a baked spot and a baked rect
    /// panel under a blue sky -- every light kind, bounces, occlusion. At
    /// enough samples that Monte Carlo noise is a few percent, the floor's
    /// mean agrees within 3% and 95% of its texels within 15%. A GPU path
    /// that dropped a bounce, a light kind or a shadow would miss by far more.
    #[test]
    fn the_gpu_bake_agrees_with_the_cpu_reference() {
        let mut tris = floor(0, Vec3::splat(0.8)).to_vec();
        tris.extend(quad(
            1,
            Vec3::new(1.0, 0.0, 1.0),
            Vec3::new(0.0, 0.0, -1.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::new(0.9, 0.1, 0.1),
        ));
        tris.extend(quad(
            2,
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, 1.0, 0.0),
            Vec3::splat(0.8),
        ));
        let lights = [
            BakeLight::Directional {
                direction: Vec3::new(0.4, -1.0, -0.3).normalize(),
                color: Vec3::splat(1.5),
                contribution: Contribution::Indirect,
            },
            BakeLight::Point {
                position: Vec3::new(0.5, 0.8, 0.5),
                color: Vec3::new(1.0, 0.9, 0.7),
                intensity: 2.0,
                range: 3.0,
                contribution: Contribution::Baked,
            },
            BakeLight::Spot {
                position: Vec3::new(0.2, 0.9, 0.8),
                direction: Vec3::new(0.2, -1.0, -0.2).normalize(),
                color: Vec3::ONE,
                intensity: 3.0,
                range: 4.0,
                inner_cos: 25f32.to_radians().cos(),
                outer_cos: 35f32.to_radians().cos(),
                contribution: Contribution::Baked,
            },
            BakeLight::Rect {
                position: Vec3::new(0.5, 1.2, 0.5),
                half_width: Vec3::X * 0.2,
                half_height: Vec3::NEG_Z * 0.2,
                radiance: Vec3::splat(4.0),
                range: 5.0,
                contribution: Contribution::Baked,
                tube: false,
            },
        ];
        let sky = Sky::Uniform(Vec3::new(0.1, 0.15, 0.3));
        let bake = |baker: &dyn LightmapBaker| {
            texels_of(
                &baker.bake(
                    &BakeInput {
                        triangles: &tris,
                        renderers: &renderers(3),
                        lights: &lights,
                        sky: &sky,
                        textures: &[],
                    },
                    &settings(512, 3, true),
                ),
                0,
            )
        };
        let cpu = bake(&CpuBaker);
        let gpu = bake(baker());
        let mean = |v: &[Vec3]| v.iter().map(|t| t.x + t.y + t.z).sum::<f32>() / v.len() as f32;
        let (mc, mg) = (mean(&cpu), mean(&gpu));
        assert!(mc > 0.05, "premise: the floor is lit: {mc}");
        assert!((mg / mc - 1.0).abs() < 0.03, "means: cpu {mc}, gpu {mg}");
        let mut errors: Vec<f32> = cpu
            .iter()
            .zip(&gpu)
            .map(|(c, g)| (*c - *g).length() / c.length().max(1e-3))
            .collect();
        errors.sort_by(f32::total_cmp);
        let p95 = errors[errors.len() * 95 / 100];
        assert!(p95 < 0.15, "95th percentile per-texel error {p95}");

        // The directions the two backends bake agree as their irradiance
        // does: every light kind's direction, and the bounce's.
        let dirs = |baker: &dyn LightmapBaker| {
            directions_of(
                &baker.bake(
                    &BakeInput {
                        triangles: &tris,
                        renderers: &renderers(3),
                        lights: &lights,
                        sky: &sky,
                        textures: &[],
                    },
                    &settings(512, 3, true),
                ),
                0,
            )
        };
        let (dc, dg) = (dirs(&CpuBaker), dirs(baker()));
        assert!(
            dc.iter().all(|d| d.length() > 0.1),
            "premise: every floor texel has a direction"
        );
        let mut off: Vec<f32> = dc
            .iter()
            .zip(&dg)
            .map(|(c, g)| (*c - *g).length())
            .collect();
        off.sort_by(f32::total_cmp);
        let p95 = off[off.len() * 95 / 100];
        assert!(p95 < 0.15, "95th percentile direction difference {p95}");
    }

    /// A tube light bakes the same on both backends: a lone baked tube over
    /// the floor under a black sky, with no bounce to dilute it, so a GPU
    /// that read it as the panel its layout shares -- or as nothing --
    /// misses by far more than the angle samples' noise.
    #[test]
    fn the_gpu_bakes_a_tube_as_the_cpu_does() {
        let tris = floor(0, Vec3::splat(0.5));
        let sky = Sky::Uniform(Vec3::ZERO);
        let lights = [BakeLight::Rect {
            position: Vec3::new(0.5, 0.4, 0.5),
            half_width: Vec3::X * 0.4,
            half_height: Vec3::Y * 0.03,
            radiance: Vec3::splat(10.0),
            range: 5.0,
            contribution: Contribution::Baked,
            tube: true,
        }];
        let bake = |baker: &dyn LightmapBaker| {
            texels_of(
                &baker.bake(
                    &BakeInput {
                        triangles: &tris,
                        renderers: &renderers(1),
                        lights: &lights,
                        sky: &sky,
                        textures: &[],
                    },
                    &settings(4, 1, true),
                ),
                0,
            )
        };
        let (cpu, gpu) = (bake(&CpuBaker), bake(baker()));
        let mean = |v: &[Vec3]| v.iter().map(|t| t.x).sum::<f32>() / v.len() as f32;
        let (mc, mg) = (mean(&cpu), mean(&gpu));
        assert!(mc > 0.05, "premise: the floor is lit: {mc}");
        assert!((mg / mc - 1.0).abs() < 0.02, "means: cpu {mc}, gpu {mg}");
        let worst = cpu
            .iter()
            .zip(&gpu)
            .map(|(c, g)| (c.x - g.x).abs() / c.x.max(1e-3))
            .fold(0.0f32, f32::max);
        assert!(worst < 0.05, "worst texel {worst}");
    }

    /// Six inward-facing quads of a unit box around the origin's cell, every
    /// one with albedo `rho` and emission `e`.
    fn furnace(rho: f32, e: f32) -> Vec<BakeTriangle> {
        let mut tris = Vec::new();
        let faces = [
            // floor (+Y), ceiling (-Y), and the four walls, all facing in.
            (Vec3::new(0.0, 0.0, 1.0), Vec3::X, Vec3::NEG_Z),
            (Vec3::new(0.0, 1.0, 0.0), Vec3::X, Vec3::Z),
            (Vec3::new(0.0, 0.0, 0.0), Vec3::Y, Vec3::Z),
            (Vec3::new(1.0, 0.0, 1.0), Vec3::Y, Vec3::NEG_Z),
            (Vec3::new(0.0, 0.0, 0.0), Vec3::X, Vec3::Y),
            (Vec3::new(1.0, 0.0, 1.0), Vec3::NEG_X, Vec3::Y),
        ];
        for (i, (min, u, v)) in faces.into_iter().enumerate() {
            let mut q = quad(i as u32, min, u, v, Vec3::splat(rho));
            for t in &mut q {
                t.emissive = Vec3::splat(e);
            }
            tris.extend(q);
        }
        tris
    }

    /// Closed form, exactly -- the furnace test: inside a closed box whose
    /// every surface emits `e` with albedo `rho`, every path sees the same
    /// thing, so a texel stores `e * (1 + rho + ... + rho^(B-1))` with no
    /// noise at all. Pins the path's throughput and its bounce count, which
    /// the reference scene is too open to resolve.
    #[test]
    fn the_furnace_stores_the_geometric_series_on_both_backends() {
        let (rho, e, bounces) = (0.5f32, 0.4f32, 3u32);
        let tris = furnace(rho, e);
        let sky = Sky::Uniform(Vec3::splat(100.0));
        let want = e * (1.0 - rho.powi(bounces as i32)) / (1.0 - rho);
        for baker in [baker() as &dyn LightmapBaker, &CpuBaker] {
            let out = baker.bake(
                &BakeInput {
                    triangles: &tris,
                    renderers: &renderers(6),
                    lights: &[],
                    sky: &sky,
                    textures: &[],
                },
                &settings(8, bounces, false),
            );
            for t in texels_of(&out, 0) {
                assert!(
                    (t.x - want).abs() < 1e-4,
                    "{}: {} vs {want} (the sky, 100, would show any leak)",
                    baker.name(),
                    t.x
                );
            }
        }
    }

    /// Direct light has no noise, so its shadow is exact: a plank over the
    /// floor's middle third, a `Baked` sun straight down. Under the plank the
    /// floor stores 0, beside it E / pi, and the GPU agrees with the CPU texel
    /// for texel. The shadow ray is the only thing that tells the two halves
    /// apart.
    #[test]
    fn a_baked_lights_shadow_is_exact_and_matches_the_cpu() {
        let mut tris = floor(0, Vec3::splat(0.5)).to_vec();
        // A plank 0.5 up, over x in [1/3, 2/3], facing up.
        tris.extend(quad(
            1,
            Vec3::new(1.0 / 3.0, 0.5, 1.0),
            Vec3::X / 3.0,
            Vec3::NEG_Z,
            Vec3::splat(0.5),
        ));
        let sky = Sky::Uniform(Vec3::ZERO);
        let lights = [BakeLight::Directional {
            direction: Vec3::NEG_Y,
            color: Vec3::ONE,
            contribution: Contribution::Baked,
        }];
        let bake = |baker: &dyn LightmapBaker| {
            baker.bake(
                &BakeInput {
                    triangles: &tris,
                    renderers: &renderers(2),
                    lights: &lights,
                    sky: &sky,
                    textures: &[],
                },
                // No bounces of interest: the sky is black and the plank's
                // top is what the sun lights, which the floor cannot see.
                &settings(4, 1, true),
            )
        };
        let gpu = bake(baker());
        let cpu = bake(&CpuBaker);
        let p = gpu.placements[0];
        let size = gpu.layer_size;
        let at = |o: &BakeOutput, x: u32| {
            o.layers[p.layer as usize][((p.y + 3) * size + p.x + x) as usize]
        };
        let lit = 1.0 / std::f32::consts::PI;
        assert!(
            (at(&gpu, 0).x - lit).abs() < 1e-5,
            "beside the plank: {}",
            at(&gpu, 0)
        );
        assert_eq!(at(&gpu, 4), Vec3::ZERO, "under the plank: shadowed");
        for x in 0..p.side {
            assert!((at(&gpu, x) - at(&cpu, x)).length() < 1e-5, "x = {x}");
        }
    }

    /// A surface's back is inside something and gives no light: a floor under
    /// a plank that faces *up*, under a black sky, with the sun lighting the
    /// plank's top. Every ray the floor sends either leaves into the black sky
    /// or meets the plank from behind -- so it stores 0, on the CPU and the
    /// GPU alike. Shading a back face as if it were a front lights it.
    #[test]
    fn a_back_face_gives_no_light() {
        let mut tris = floor(0, Vec3::splat(0.5)).to_vec();
        tris.extend(quad(
            1,
            Vec3::new(-2.0, 0.5, 3.0),
            Vec3::X * 5.0,
            Vec3::NEG_Z * 5.0,
            Vec3::splat(0.9),
        ));
        let sky = Sky::Uniform(Vec3::ZERO);
        let lights = [BakeLight::Directional {
            direction: Vec3::NEG_Y,
            color: Vec3::splat(3.0),
            contribution: Contribution::Indirect,
        }];
        for baker in [baker() as &dyn LightmapBaker, &CpuBaker] {
            let out = baker.bake(
                &BakeInput {
                    triangles: &tris,
                    renderers: &renderers(2),
                    lights: &lights,
                    sky: &sky,
                    textures: &[],
                },
                &settings(64, 2, false),
            );
            for t in texels_of(&out, 0) {
                assert_eq!(t, Vec3::ZERO, "{}", baker.name());
            }
        }
    }

    /// Not a test: the CPU and GPU backends' times on a mid-sized scene, for
    /// the PR. `cargo test -p bsengine-bake --release -- --ignored
    /// --nocapture bench` -- release, because a debug build's times say
    /// nothing about either backend.
    #[test]
    #[ignore]
    fn bench_cpu_against_gpu() {
        let mut tris = Vec::new();
        let mut renderers_n = 0;
        // A 10 x 10 floor and `BENCH_SIDE`^2 half-metre boxes on it (8 x 8 by
        // default), five faces each.
        tris.extend(quad(
            0,
            Vec3::new(-5.0, 0.0, 5.0),
            Vec3::X * 10.0,
            Vec3::NEG_Z * 10.0,
            Vec3::splat(0.7),
        ));
        renderers_n += 1;
        let side = std::env::var("BENCH_SIDE")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8u32);
        let spacing = 9.6 / side as f32;
        for i in 0..side * side {
            let (x, z) = (
                (i % side) as f32 * spacing - 4.8,
                (i / side) as f32 * spacing - 4.8,
            );
            let o = Vec3::new(x, 0.0, z);
            for (min, u, v) in [
                (
                    o + Vec3::new(0.0, 0.5, 0.5),
                    Vec3::X * 0.5,
                    Vec3::NEG_Z * 0.5,
                ),
                (o + Vec3::new(0.0, 0.0, 0.5), Vec3::X * 0.5, Vec3::Y * 0.5),
                (
                    o + Vec3::new(0.5, 0.0, 0.0),
                    Vec3::NEG_X * 0.5,
                    Vec3::Y * 0.5,
                ),
                (o + Vec3::new(0.0, 0.0, 0.0), Vec3::Z * 0.5, Vec3::Y * 0.5),
                (
                    o + Vec3::new(0.5, 0.0, 0.5),
                    Vec3::NEG_Z * 0.5,
                    Vec3::Y * 0.5,
                ),
            ] {
                tris.extend(quad(renderers_n, min, u, v, Vec3::splat(0.6)));
                renderers_n += 1;
            }
        }
        let lights = [BakeLight::Directional {
            direction: Vec3::new(0.3, -1.0, 0.2).normalize(),
            color: Vec3::splat(2.0),
            contribution: Contribution::Baked,
        }];
        let sky = Sky::Uniform(Vec3::new(0.2, 0.3, 0.5));
        let s = BakeSettings {
            trace: TraceSettings {
                samples: std::env::var("BENCH_SAMPLES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(128),
                bounces: 3,
                seed: 0,
            },
            texels_per_unit: 16.0,
            layer_size: 1024,
            max_layers: 4,
            bake_direct: true,
        };
        let input = BakeInput {
            triangles: &tris,
            renderers: &renderers(renderers_n as usize),
            lights: &lights,
            sky: &sky,
            textures: &[],
        };
        let texels = crate::prepare(&input, &s).jobs.len();
        let _warm = baker();
        for b in [&CpuBaker as &dyn LightmapBaker, baker()] {
            let t = std::time::Instant::now();
            b.bake(&input, &s);
            eprintln!(
                "BENCH {}: {} triangles, {texels} texels, {} samples, 3 bounces: {:.2}s",
                b.name(),
                tris.len(),
                s.trace.samples,
                t.elapsed().as_secs_f32()
            );
        }
    }

    /// `auto` refuses only a software rasteriser: every real kind of GPU, and
    /// one that does not say what it is, counts as hardware.
    #[test]
    fn only_a_cpu_adapter_is_software() {
        use wgpu::DeviceType::*;
        assert!(!is_hardware(Cpu));
        for t in [DiscreteGpu, IntegratedGpu, VirtualGpu, Other] {
            assert!(is_hardware(t), "{t:?}");
        }
    }

    /// `TRACE_WGSL` stands on its own: a shader that is not the bake -- its
    /// own entry point, its own bindings, none of the bake's `Params` -- traces
    /// the scene through it and gets the CPU tree's answers. This is the
    /// contract the renderer's realtime GI is written against, so it is held
    /// here rather than discovered there: a shared module that reached for a
    /// bake-only global would fail to build this shader while every bake test
    /// stayed green.
    ///
    /// Rays from a grid of origins in every direction, through a room of
    /// boxes: each ray's nearest hit (or miss) against `Bvh::closest`, and the
    /// sky it sees on a miss against `Sky::radiance` (an equirect sky, so the
    /// texture path is the one exercised).
    #[test]
    fn a_second_shader_traces_the_scene_through_trace_wgsl() {
        // A floor, and a few boxes' worth of quads at different heights.
        let mut tris = floor(0, Vec3::splat(0.5)).to_vec();
        for (i, (y, x)) in [(0.4f32, 0.2f32), (0.7, 0.6), (1.1, 0.3)]
            .iter()
            .enumerate()
        {
            tris.extend(quad(
                i as u32 + 1,
                Vec3::new(*x, *y, 0.7),
                Vec3::X * 0.3,
                Vec3::NEG_Z * 0.3,
                Vec3::splat(0.5),
            ));
        }
        let (w, h) = (8u32, 4u32);
        let sky = Sky::Equirect {
            width: w,
            height: h,
            texels: (0..w * h)
                .map(|i| Vec3::new(i as f32, (i % w) as f32 * 0.1, 1.0))
                .collect(),
        };
        let bvh = crate::bvh::Bvh::build(&tris.iter().map(|t| t.positions).collect::<Vec<_>>());
        let geometry = crate::gpu_scene::GpuGeometry::build(&tris);

        let mut rays: Vec<[[f32; 4]; 2]> = Vec::new();
        let mut rng = crate::sample::Rng::new(5);
        for _ in 0..512 {
            let o = Vec3::new(rng.next_f32(), 0.05 + rng.next_f32() * 1.5, rng.next_f32());
            let d =
                (Vec3::new(rng.next_f32(), rng.next_f32(), rng.next_f32()) * 2.0 - 1.0).normalize();
            rays.push([[o.x, o.y, o.z, 0.0], [d.x, d.y, d.z, 0.0]]);
        }

        let got = trace_through_trace_wgsl(
            bytemuck::cast_slice(&geometry.nodes),
            bytemuck::cast_slice(&geometry.tris),
            geometry.node_count,
            &sky,
            &rays,
            wgpu::ShaderRuntimeChecks::checked(),
        );

        let (mut hits, mut misses) = (0, 0);
        for (ray, g) in rays.iter().zip(&got) {
            let o = Vec3::from_slice(&ray[0][..3]);
            let d = Vec3::from_slice(&ray[1][..3]);
            match bvh.closest(o, d, f32::INFINITY) {
                Some(hit) => {
                    hits += 1;
                    assert!(
                        (g[0] - hit.t).abs() < 1e-4,
                        "t: gpu {} vs cpu {}",
                        g[0],
                        hit.t
                    );
                }
                None => {
                    misses += 1;
                    assert_eq!(g[0], -1.0, "the CPU tree misses; the GPU hit at {}", g[0]);
                    let want = sky.radiance(d);
                    assert!(
                        (Vec3::new(g[1], g[2], g[3]) - want).length() < 1e-4,
                        "sky in {d}: gpu {:?} vs cpu {want}",
                        &g[1..]
                    );
                }
            }
        }
        assert!(
            hits > 50 && misses > 50,
            "premise: rays both hit and miss ({hits} hits, {misses} misses)"
        );
    }

    /// The tree walk ends on any tree, because it follows only children that
    /// come after their parent: the realtime GI compiles `trace.wgsl` without
    /// naga's loop bounding (`realtime_gi::build_pipelines`), so nothing else
    /// makes a bad tree's walk finish. Traced the way the GI compiles it.
    ///
    /// Hand-made trees over one floor, under one ray straight down onto it:
    /// node 0 the root over children 1 (a leaf the ray's box misses) and 2.
    /// Well-formed, 2 is the floor's leaf and the ray hits -- the premise.
    /// Then 2 is an inner node whose `start` points *back* at 1, so its
    /// children would be 3 (the floor's leaf) and 1: no cycle, so a walk
    /// without the rule would finish and hit, and the miss is the rule
    /// observed. Last, a root that is its own child: a cycle, which only the
    /// rule ends.
    #[test]
    fn a_tree_walk_follows_only_forward_children() {
        let floor = crate::gpu_scene::GpuGeometry::build(&floor(0, Vec3::splat(0.5)));
        let node = |lo: f32, hi: f32, start: u32, count: u32| -> [u32; 8] {
            let (lo, hi) = (lo.to_bits(), hi.to_bits());
            [lo, lo, lo, start, hi, hi, hi, count]
        };
        let everywhere = |start, count| node(-10.0, 10.0, start, count);
        let elsewhere = node(100.0, 101.0, 0, 2);
        let ray = [[0.5, 1.0, 0.5, 0.0], [0.0, -1.0, 0.0, 0.0]];
        let no_bounding = wgpu::ShaderRuntimeChecks {
            force_loop_bounding: false,
            ..wgpu::ShaderRuntimeChecks::checked()
        };
        let trace = |nodes: &[[u32; 8]]| {
            trace_through_trace_wgsl(
                bytemuck::cast_slice(nodes),
                bytemuck::cast_slice(&floor.tris),
                nodes.len() as u32,
                &Sky::Uniform(Vec3::ONE),
                &[ray],
                no_bounding,
            )[0][0]
        };

        let well_formed = trace(&[everywhere(2, 0), elsewhere, everywhere(0, 2)]);
        assert!(
            (well_formed - 1.0).abs() < 1e-4,
            "premise: the floor's leaf is hit a metre down (t = {well_formed})"
        );
        let backward = trace(&[
            everywhere(2, 0),
            elsewhere,
            everywhere(1, 0),
            everywhere(0, 2),
        ]);
        assert_eq!(
            backward, -1.0,
            "an inner node whose children come before it is not followed"
        );
        let cycle = trace(&[everywhere(0, 0)]);
        assert_eq!(cycle, -1.0, "a root that is its own child ends as a miss");
    }

    fn trace_through_trace_wgsl(
        nodes: &[u8],
        tris: &[u8],
        node_count: u32,
        sky: &Sky,
        rays: &[[[f32; 4]; 2]],
        checks: wgpu::ShaderRuntimeChecks,
    ) -> Vec<[f32; 4]> {
        // Every triangle stops a ray: a consumer with no textures has no
        // alpha to clip by, and this one's scene clips nothing.
        const PROBE_WGSL: &str = r#"
fn hit_passes(i: u32, instance: u32, o: vec3<f32>, d: vec3<f32>) -> bool { return true; }
struct Ray { o: vec4<f32>, d: vec4<f32> };
@group(0) @binding(0) var<storage, read> nodes: array<Node>;
@group(0) @binding(1) var<storage, read> tris: array<Tri>;
@group(0) @binding(2) var<storage, read> rays: array<Ray>;
@group(0) @binding(3) var<storage, read_write> out: array<vec4<f32>>;
@group(0) @binding(4) var<uniform> scene: Scene;
@group(0) @binding(5) var sky: texture_2d<f32>;
@compute @workgroup_size(64, 1, 1)
fn cs_probe(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= arrayLength(&rays) { return; }
    let r = rays[gid.x];
    let hit = traverse(r.o.xyz, r.d.xyz, 3.0e38, false);
    let missed = hit.tri == NO_HIT;
    out[gid.x] = vec4<f32>(select(hit.t, -1.0, missed), sky_radiance(r.d.xyz));
}
"#;
        let (scene, sky_image) = crate::gpu_scene::scene_uniform(node_count, &[], sky);
        let g = baker();
        let device = &g.device;
        // SAFETY: test shaders; `checks` is what the caller is testing under.
        let module = unsafe {
            device.create_shader_module_trusted(
                wgpu::ShaderModuleDescriptor {
                    label: Some("trace_wgsl consumer"),
                    source: wgpu::ShaderSource::Wgsl(
                        format!(
                            "{}{}{PROBE_WGSL}",
                            crate::gpu_scene::TRACE_WGSL,
                            crate::gpu_scene::NO_INSTANCES_WGSL
                        )
                        .into(),
                    ),
                },
                checks,
            )
        };
        use crate::gpu_scene::{sky_layout_entry, storage_layout_entry, uniform_layout_entry};
        let compute = wgpu::ShaderStages::COMPUTE;
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[
                storage_layout_entry(0, compute, true),
                storage_layout_entry(1, compute, true),
                storage_layout_entry(2, compute, true),
                storage_layout_entry(3, compute, false),
                uniform_layout_entry(4, compute),
                sky_layout_entry(5, compute),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("trace_wgsl consumer"),
            layout: Some(&pipeline_layout),
            module: &module,
            entry_point: Some("cs_probe"),
            compilation_options: Default::default(),
            cache: None,
        });
        let init = |contents: &[u8], usage| {
            device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents,
                usage,
            })
        };
        let storage = wgpu::BufferUsages::STORAGE;
        let nodes = init(nodes, storage);
        let tri_buf = init(tris, storage);
        let ray_buf = init(bytemuck::cast_slice(rays), storage);
        let out_size = (rays.len() * 16) as u64;
        let out = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: out_size,
            usage: storage | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let scene_buf = init(bytemuck::bytes_of(&scene), wgpu::BufferUsages::UNIFORM);
        let sky_tex = device.create_texture_with_data(
            &g.queue,
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: sky_image.width,
                    height: sky_image.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            bytemuck::cast_slice(&sky_image.texels),
        );
        let sky_view = sky_tex.create_view(&Default::default());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: nodes.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: tri_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: ray_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: out.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: scene_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&sky_view),
                },
            ],
        });
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: out_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.dispatch_workgroups((rays.len() as u32).div_ceil(64), 1, 1);
        }
        encoder.copy_buffer_to_buffer(&out, 0, &staging, 0, out_size);
        g.queue.submit(Some(encoder.finish()));
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| {
            r.expect("map the consumer's output")
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        let got: Vec<[f32; 4]> =
            bytemuck::cast_slice(&slice.get_mapped_range().expect("a mapped buffer")).to_vec();
        got
    }

    /// The same bake twice is the same bytes: every texel seeds from where it
    /// is, and nothing races.
    #[test]
    fn a_gpu_bake_is_deterministic() {
        let mut tris = floor(0, Vec3::splat(0.8)).to_vec();
        tris.extend(quad(
            1,
            Vec3::new(0.0, 0.5, 1.0),
            Vec3::X,
            Vec3::NEG_Z,
            Vec3::splat(0.8),
        ));
        let sky = Sky::Uniform(Vec3::ONE);
        let bake = || {
            baker().bake(
                &BakeInput {
                    triangles: &tris,
                    renderers: &renderers(2),
                    lights: &[],
                    sky: &sky,
                    textures: &[],
                },
                &settings(32, 2, false),
            )
        };
        let bits = |o: &BakeOutput| -> Vec<u32> {
            o.layers
                .iter()
                .flatten()
                .flat_map(|v| v.to_array().map(f32::to_bits))
                .collect()
        };
        assert_eq!(bits(&bake()), bits(&bake()));
    }

    /// How many passes a bake is split into does not change it: each sample
    /// seeds from its own index, and each pass adds to what the last left --
    /// the irradiance's sum and the directions' weighted sum alike. A baked
    /// sun makes the second visible: its direct term is added in the first
    /// pass only, so a pass that started its directions from zero would end
    /// with the sky's direction and lose the sun's.
    #[test]
    fn a_bake_in_many_passes_is_the_bake_in_one() {
        let tris = floor(0, Vec3::splat(0.5));
        let sky = Sky::Uniform(Vec3::splat(0.5));
        let sun = [BakeLight::Directional {
            direction: Vec3::new(0.6, -1.0, 0.2).normalize(),
            color: Vec3::splat(2.0),
            contribution: Contribution::Baked,
        }];
        let input = BakeInput {
            triangles: &tris,
            renderers: &renderers(1),
            lights: &sun,
            sky: &sky,
            textures: &[],
        };
        let s = settings(16, 1, true);
        let one = baker().bake(&input, &s);
        // A floor's 64 texels x 2 bounces x (1 + 1 light) = 256 rays a
        // sample: a budget of 256 is a pass per sample, 16 passes.
        let many = baker().bake_in_passes(&input, &s, 256);
        let (t1, tn) = (texels_of(&one, 0), texels_of(&many, 0));
        let (d1, dn) = (directions_of(&one, 0), directions_of(&many, 0));
        assert!(
            d1.iter().all(|d| d.x < -0.05),
            "premise: the sun, shining toward +x, pulls every direction toward -x: {:?}",
            &d1[..4]
        );
        for (a, b) in t1.iter().zip(&tn).chain(d1.iter().zip(&dn)) {
            assert!((*a - *b).length() < 1e-4, "{a} vs {b}");
        }
    }

    /// The GPU reads a hit's texture as the CPU does -- the same texel at
    /// the same uv, the texture repeating past 1, the factor applied --
    /// for an albedo texture and for an emissive map: the same colours
    /// over each half of the striped floor (`crate::fixtures`).
    #[test]
    fn the_gpu_reads_a_hits_texture_as_the_cpu_does() {
        use crate::fixtures::*;
        for glow in [false, true] {
            let tris = striped_floor(glow);
            let textures = [red_green()];
            let input = BakeInput {
                triangles: &tris,
                renderers: &renderers(2),
                lights: &striped_lights(glow),
                sky: &Sky::Uniform(Vec3::ONE),
                textures: &textures,
            };
            let gpu = baker().bake(&input, &striped_settings());
            let cpu = CpuBaker.bake(&input, &striped_settings());
            let (left, right) = (mean_of(&gpu, 0), mean_of(&gpu, 1));
            assert_striped(left, right, glow);
            for (g, c) in [(left, mean_of(&cpu, 0)), (right, mean_of(&cpu, 1))] {
                assert!(
                    (g - c).length() < 0.03 * c.length(),
                    "glow {glow}: gpu {g} vs cpu {c}"
                );
            }
        }
    }

    /// The GPU lets a ray through a cutout where the CPU does: under the
    /// roof clipped by its texture's alpha (`crate::fixtures::cutout_roof`),
    /// the same light under its hole and under its solid half, for the
    /// sky's gathering rays and the sun's shadow rays -- and the solid half
    /// solid, which a GPU letting every ray through would not keep.
    #[test]
    fn the_gpu_lets_rays_through_a_cutout_as_the_cpu_does() {
        use crate::fixtures::*;
        for sun in [false, true] {
            let (lights, sky, settings) = cutout_light(sun);
            let tris = cutout_roof(true, 0.5);
            let textures = [holes()];
            let input = BakeInput {
                triangles: &tris,
                renderers: &renderers(2),
                lights: &lights,
                sky: &sky,
                textures: &textures,
            };
            let gpu = baker().bake(&input, &settings);
            let cpu = CpuBaker.bake(&input, &settings);
            let (hole, solid) = (mean_of(&gpu, 0), mean_of(&gpu, 1));
            assert!(
                hole.x > 0.6 && solid.x < 0.2,
                "sun {sun}: lit under the hole alone: {hole}, {solid}"
            );
            for (g, c) in [(hole, mean_of(&cpu, 0)), (solid, mean_of(&cpu, 1))] {
                assert!(
                    (g - c).length() < 0.03 * c.length().max(0.1),
                    "sun {sun}: gpu {g} vs cpu {c}"
                );
            }
        }
        // An untextured roof is alpha 1: under a cutoff of 1.5 (its opacity
        // under its cutoff) it is all hole, on the GPU as on the CPU.
        let (lights, sky, settings) = cutout_light(false);
        let tris = cutout_roof(false, 1.5);
        let gpu = baker().bake(
            &BakeInput {
                triangles: &tris,
                renderers: &renderers(2),
                lights: &lights,
                sky: &sky,
                textures: &[holes()],
            },
            &settings,
        );
        let (left, right) = (mean_of(&gpu, 0).x, mean_of(&gpu, 1).x);
        assert!(
            left > 0.8 && right > 0.8,
            "an alpha of 1 under a cutoff of 1.5 is all hole: {left}, {right}"
        );
    }

    /// The GPU mixes a hit's vertex colours as the CPU does: the same
    /// colour under each receiver over the painted floor
    /// (`crate::fixtures`).
    #[test]
    fn the_gpu_mixes_a_hits_vertex_colours_as_the_cpu_does() {
        use crate::fixtures::*;
        let tris = painted_floor();
        let input = BakeInput {
            triangles: &tris,
            renderers: &renderers(2),
            lights: &[],
            sky: &Sky::Uniform(Vec3::ONE),
            textures: &[],
        };
        let gpu = baker().bake(&input, &striped_settings());
        let cpu = CpuBaker.bake(&input, &striped_settings());
        let (left, right) = (mean_of(&gpu, 0), mean_of(&gpu, 1));
        assert_painted(left, right);
        for (g, c) in [(left, mean_of(&cpu, 0)), (right, mean_of(&cpu, 1))] {
            assert!((g - c).length() < 0.03 * c.length(), "gpu {g} vs cpu {c}");
        }
    }
}
