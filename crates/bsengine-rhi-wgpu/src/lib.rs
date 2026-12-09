//! `wgpu`-based GPU surface, pipelines, and buffers for BSEngine.
//!
//! `WgpuRHIPlugin` creates the render target (swapchain or offscreen
//! texture); `GpuMeshRegistry`/`GpuTextureRegistry` and
//! `WgpuSurfaceResource` manage GPU-side mesh, texture, and swapchain
//! state. Also hosts the editor's viewport gizmo and Inspector panel
//! rendering (`gizmo`, `panels` modules), since both need direct GPU
//! surface access.
// Bevy ECS system params (Query<(A, B, C, ...)>, ParamSet<(...)>) routinely
// exceed clippy's type-complexity threshold; that's the idiom, not a real
// complexity problem. Bevy itself disables this lint crate-wide for the
// same reason.
#![allow(clippy::type_complexity)]
#![warn(missing_docs)]

/// Sweeping files nobody has used for a while out of a cache directory,
/// and touching the ones that are used.
/// Rectangular area lights, shaded with linearly transformed cosines.
pub mod area_light;
pub mod cache_sweep;
/// Spot light cookies: a texture projected through the cone.
pub mod cookie;
/// Decals, accumulated into a buffer the opaque pass folds into its albedo.
pub mod decals;
pub mod froxel;
/// Material textures as the GI's tracers sample them: one small layer each.
pub mod gi_albedo;
/// Screen-space translate/rotate gizmo math and drawing.
pub mod gizmo;
mod gles_gate;
/// GPU-simulated particle emitters (compute-shader emit, move, age).
pub mod gpu_particles;
/// HDR display output's UI layer, composited at paper white.
mod hdr_output;
/// Image-based lighting: cubemap helpers, the BRDF integration LUT, and the
/// environment preprocessing passes.
pub mod ibl;
/// Grouping draw calls into instanced batches.
pub mod instancing;
/// Baked lightmaps on the GPU: the array every lightmapped renderer reads.
pub mod lightmap;
/// Automatic lightmap UV unwrap (`Vertex::uv2`).
pub mod lightmap_uv;
/// A material's textures as one bind group (group 3 of the mesh pipelines).
pub mod material_textures;
/// GPU mesh generation and the mesh registry.
pub mod mesh;
/// Minimal glTF parsing + a small dedicated render pipeline for the Asset
/// Browser's mesh thumbnails.
pub mod mesh_thumbnail;
/// Multisample antialiasing: the multisampled geometry targets and the depth resolve.
pub mod msaa;
/// Where a rendered frame goes (window swapchain or offscreen texture) and how
/// to read it back.
mod output;
/// Editor-only egui panels (asset browser, dock, hierarchy, inspector, viewport).
pub mod panels;
/// Billboarded particle quads, drawn instanced.
pub mod particles;
pub mod pipeline_cache;
/// The Bevy plugin that creates the render target and wires up resize handling.
pub mod plugin;
/// Post-processing render passes (bloom, tonemapping, etc).
pub mod post_process;
/// The editor's light-probe display: each probe as a sphere lit by its SH.
pub(crate) mod probe_display;
/// Frame/GPU statistics: texture memory tracking, draw-call/triangle
/// counting, and feature-gated GPU pass timing.
pub mod profiler;
/// The realtime light-probe volume: probes ray traced every frame.
pub mod realtime_gi;
/// What the adapter under a renderer can do that the renderer adapts to.
pub mod render_caps;
/// Ray-traced reflections: the share the screen-space trace missed, traced
/// through the realtime GI's scene.
pub mod rt_reflections;
/// Spherical-harmonic (L2) projection, irradiance evaluation and trilinear
/// blending for light probes.
pub mod sh;
/// Fitting the directional shadow map's frustum to the camera.
pub mod shadow;
/// Compute skinning: blending a skinned mesh's vertices on the GPU, into
/// the vertex buffer every render pass already binds.
pub mod skinning;
/// SMAA 1x on the finished LDR frame.
mod smaa;
/// Spot light shadows: one perspective depth map per spot light.
pub mod spot_shadow;
/// The sRGB encode for an output that cannot do it (an Android GLES surface).
mod srgb_encode;
/// Swapchain/frame lifecycle and the main scene render pass.
pub mod surface;
pub mod taa_jitter;
/// Vertex tangents (MikkTSpace), the frame a normal map is read in.
pub mod tangents;
/// A terrain's layers of one kind as one texture array.
pub mod terrain_layers;
/// GPU texture loading and the texture registry.
pub mod texture;
// ASTC 4x4 encoding for mobile GPUs; an encoder only on desktop hosts.
mod astc;
pub mod theme;
// Which compiler D3D12 shaders go through, here for the runtime's
// `--package` (which ships DXC's libraries): the runtime takes the bake crate
// only off the web, and `--package` is compiled for the web too.
pub use bsengine_bake::shader_compiler;
pub use hdr_output::{resolve_hdr_levels, HdrLevels};
pub use lightmap::LightmapParams;
pub use mesh::{
    capsule_vertices, cube_vertices, cylinder_vertices, plane_vertices, sphere_vertices,
    triangle_vertices, GpuMeshRegistry, Vertex,
};
pub use plugin::{
    GpuQueueResource, MipCacheDirResource, RetainCpuMeshCopies, ShippedMipCacheResource,
    WgpuRHIPlugin,
};
pub use skinning::{GpuVertexSkin, MorphDeltas};
pub use surface::{
    LightData, MaterialParams, PointLightEntry, ProbeVolumeParams, ReflectionProbeParams,
    SpotLightEntry, TerrainDrawCall, WgpuSurfaceResource,
};
pub use texture::{
    precook_mip_cache, CompressionFamily, GpuTextureRegistry, ShippedMipCache, StreamingStep,
    SHIPPED_MIP_DIR,
};
