use crate::mesh::GpuMeshRegistry;
use crate::pipeline_cache::CachedCreate;
use crate::render_caps::RenderCaps;
use bsengine_ecs::Resource;
use glam::{Mat4, Vec3};
use std::sync::Arc;

const MAX_POINT_LIGHTS: usize = 8;
const MAX_SPOT_LIGHTS: usize = 8;
// Every shaded spot light has a shadow layer -- the layer index *is* the
// light's index -- so the two caps must move together.
const _: () = assert!(MAX_SPOT_LIGHTS == crate::spot_shadow::MAX_SPOT_SHADOWS);

/// How many named render passes `render_frame` can time in a single frame.
/// The frame today has at most 6 (directional shadow, the point-light shadow
/// loop collapsed to one aggregate timing, main, sky, transparent, egui) --
/// 16 leaves comfortable headroom without the query set growing unbounded.
const MAX_TIMED_PASSES: u32 = 16;
/// Two timestamp queries (begin + end) per timed pass.
const TIMESTAMP_QUERY_COUNT: u32 = MAX_TIMED_PASSES * 2;

/// Every attribute of a [`Vertex`](crate::Vertex), at the locations every
/// pipeline drawing one reads it from -- the mesh pipelines and custom shaders
/// alike. One table, so a new vertex attribute reaches custom shaders too: a
/// shader may leave any of them undeclared (an attribute a shader does not
/// read is legal), but it cannot read one the layout does not offer.
/// A vertex's position last frame, at `@location(6)` from vertex buffer slot 1
/// (`GpuMesh::previous_vertex_buffer`): the skinned mesh's previous pose, or
/// the mesh's own vertices for one that does not deform. A skinned mesh's
/// motion is in its vertices, not its model matrix, so `prev_model` alone
/// gave a running character the velocity of its root and none of its limbs
/// -- TAA then blended a swinging arm with where it no longer was, and motion
/// blur left it sharp. Every other mesh binds its own buffer here and reads
/// back the very position it reads at location 0, so its velocity is
/// exactly what it was.
const PREVIOUS_POSITION_ATTRIBUTE: [wgpu::VertexAttribute; 1] = [wgpu::VertexAttribute {
    format: wgpu::VertexFormat::Float32x3,
    offset: 0,
    shader_location: 6,
}];

const MESH_VERTEX_ATTRIBUTES: [wgpu::VertexAttribute; 6] = [
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x3,
        offset: 0,
        shader_location: 0,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x3,
        offset: 12,
        shader_location: 1,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x3,
        offset: 24,
        shader_location: 2,
    },
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 36,
        shader_location: 3,
    },
    // The lightmap coordinates.
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x2,
        offset: 44,
        shader_location: 4,
    },
    // The tangent, for normal maps.
    wgpu::VertexAttribute {
        format: wgpu::VertexFormat::Float32x4,
        offset: 52,
        shader_location: 5,
    },
];

/// `normal_mapped`: the shading normal a tangent-space normal map gives,
/// shared by [`MESH_WGSL`] and [`PROBE_CAPTURE_WGSL`] -- one copy, so a probe
/// captures a normal-mapped surface lit as the camera sees it. Expects the
/// including shader to declare `t_normal` and `s_normal` (group 3, bindings
/// 2 and 3, `material_textures`). `bsengine-shadergraph` carries a copy for
/// its `Normal` node (a crate of its own, it cannot `concat!` this one);
/// `the_shadergraph_normal_map_matches_the_mesh_pipelines` keeps the two
/// byte-identical.
macro_rules! normal_map_wgsl {
    () => {
        r#"
// The shading normal a tangent-space normal map gives. The tangent is made
// perpendicular to the interpolated normal first (Gram-Schmidt): neither is
// unit or orthogonal after interpolation, and a morph target moves the normal
// and not the tangent. The bitangent is `cross(n, t) * w` -- glTF's and
// MikkTSpace's convention, which is what the map was baked in. glTF's
// `normalTexture.scale` multiplies x and y before normalising. A tangent with
// nothing left of it (degenerate UVs) gives back the normal untouched.
fn normal_mapped(n: vec3<f32>, tangent: vec4<f32>, uv: vec2<f32>, scale: f32) -> vec3<f32> {
    // Sampled first: a `textureSample` after the per-fragment early return
    // below would be in non-uniform control flow, which WGSL refuses (the
    // implicit derivatives it needs are undefined there).
    let m = textureSample(t_normal, s_normal, uv).xyz * 2.0 - vec3<f32>(1.0);
    let t = tangent.xyz - n * dot(n, tangent.xyz);
    let len = length(t);
    if (len < 1e-6) {
        return n;
    }
    let tt = t / len;
    let b = cross(n, tt) * select(1.0, -1.0, tangent.w < 0.0);
    return normalize(tt * (m.x * scale) + b * (m.y * scale) + n * m.z);
}
"#
    };
}

/// The two fragment stages [`MESH_WGSL`] and a lit custom shader share. Both
/// ask `surface` what is there, which each of the two defines its own way.
macro_rules! mesh_entry_points_wgsl {
    () => {
        r#"
@fragment
fn fs_ssr_normal(in: VertOut) -> SsrSurfaceOut {
    let s = surface(in);
    // As `fs_main` clips: a clipped pixel's normal here would be the trace's
    // idea of a surface the frame does not have, over the one it does.
    if (s.alpha < model_data.alpha_cutoff) {
        discard;
    }
    var out: SsrSurfaceOut;
    out.normal_roughness = vec4<f32>(normalize(s.normal), max(s.roughness, 0.04));
    out.velocity = fragment_velocity(in);
    return out;
}

// The depth prepass for a lit custom shader's draw with an `alpha_cutoff`
// (`LitCustomPipelines::depth_clip`): clipped by its `surface`'s alpha, as
// `fs_main` and `fs_ssr_normal` clip it. `fs_depth_clip` asks only the
// material's albedo texture, which is the standard material's alpha but
// not a custom surface's: a shader cutting holes by noise left the prepass
// solid where the frame had holes, so the decals landed on the air in them
// and the reflections' trace took that air for a surface. The standard
// material keeps `fs_depth_clip`, which samples one texture where `surface`
// samples four.
@fragment
fn fs_depth_clip_surface(in: VertOut) {
    if (surface(in).alpha < model_data.alpha_cutoff) {
        discard;
    }
}

@fragment
fn fs_main(in: VertOut) -> SceneOut {
    let s = surface(in);
    // Alpha clipping (`Material::alpha_cutoff`). After `surface` samples its
    // textures, so their derivatives are taken in uniform control flow; a
    // cutoff of 0 clips nothing, since no alpha is below it.
    if (s.alpha < model_data.alpha_cutoff) {
        discard;
    }
    return shade(in, s);
}

// `fs_main` for a draw with an `alpha_cutoff` in a multisampled frame, its
// pipeline's alpha-to-coverage on (`coverage_mesh_desc`): the alpha it
// returns picks how many of the pixel's samples the draw covers, so a hole's
// edge is smoothed as a triangle's is. `fs_main` discards a whole pixel at a
// time, which MSAA cannot smooth.
//
// The alpha is not returned as it is -- a soft texture would fade over its
// whole ramp, in the coverage's dithered steps -- but sharpened to a pixel
// about the cutoff (`(a - cutoff) / fwidth(a) + 0.5`, as Unity URP's
// alpha-to-mask does). Where the alpha does not change across the pixel
// there is no edge to smooth, and the test is `fs_main`'s: the ratio would
// otherwise give half coverage to a solid surface clipped at exactly its own
// alpha (a cutoff of 1).
@fragment
fn fs_main_coverage(in: VertOut) -> SceneOut {
    let s = surface(in);
    let width = fwidth(s.alpha);
    var coverage = step(model_data.alpha_cutoff, s.alpha);
    if (width > 1e-5) {
        coverage = clamp((s.alpha - model_data.alpha_cutoff) / width + 0.5, 0.0, 1.0);
    }
    if (coverage <= 0.0) {
        discard;
    }
    var out = shade(in, s);
    out.colour.a = coverage;
    return out;
}
"#
    };
}

/// Where the mesh shader reads a reflection probe's capture: binding 13 and
/// the one function that samples it. A macro so [`MESH_WGSL`] can stay a
/// `concat!` of literals; [`with_reflection_layout`] swaps it, whole, for
/// [`REFLECTION_FACES_WGSL`] on an adapter without cube-map arrays.
macro_rules! reflection_cubes_wgsl {
    () => {
        r#"
@group(2) @binding(13) var reflection_cubes: texture_cube_array<f32>;
// Probe `slot`'s capture toward `dir`, at mip `level` (the roughness's).
fn reflection_capture(dir: vec3<f32>, slot: i32, level: f32) -> vec3<f32> {
    return textureSampleLevel(reflection_cubes, ibl_sampler, dir, slot, level).rgb;
}
"#
    };
}

/// [`reflection_cubes_wgsl`] for an adapter without cube-map arrays (OpenGL
/// ES 3.1, `RenderCaps::cube_arrays`): the same 24 faces -- probe `slot`'s
/// at layers `6 * slot ..` in wgpu's cube order, +X, -X, +Y, -Y, +Z, -Z --
/// bound as a 2D array, and the face and its texel picked here the way the
/// cube sampler would: the major axis picks the face, the other two divided
/// by it are the texel. The per-face axes are the inverse of
/// `ibl::cube_face_direction`, which renders those faces; a wrong sign
/// mirrors one face and still looks like a reflection, which is why
/// `pixels_reflection_probe::without_cube_arrays_*` compares every pixel of
/// a mirror ball with the cube path's.
///
/// What it cannot do is filter across a face's edge: a cube sampler blends
/// the neighbouring face there, a 2D array clamps (`ibl_sampler` is
/// clamp-to-edge, so it never wraps to the face's far side). It shows only
/// at the blurred mips a rough surface reads, as a faint seam. Unity's URP
/// (Forward+) likewise keeps its probes in a 2D atlas, octahedrally
/// mapped, rather than in a cube array every platform would have to have;
/// faces kept as they are captured need no remapping pass.
const REFLECTION_FACES_WGSL: &str = r#"
@group(2) @binding(13) var reflection_cubes: texture_2d_array<f32>;
// Probe `slot`'s capture toward `dir`, at mip `level` (the roughness's).
fn reflection_capture(dir: vec3<f32>, slot: i32, level: f32) -> vec3<f32> {
    let m = abs(dir);
    var face = 0;
    var a = 0.0;
    var b = 0.0;
    var major = 1.0;
    if (m.x >= m.y && m.x >= m.z) {
        major = m.x;
        if (dir.x > 0.0) {
            face = 0;
            a = -dir.z;
        } else {
            face = 1;
            a = dir.z;
        }
        b = -dir.y;
    } else if (m.y >= m.z) {
        major = m.y;
        a = dir.x;
        if (dir.y > 0.0) {
            face = 2;
            b = dir.z;
        } else {
            face = 3;
            b = -dir.z;
        }
    } else {
        major = m.z;
        b = -dir.y;
        if (dir.z > 0.0) {
            face = 4;
            a = dir.x;
        } else {
            face = 5;
            a = -dir.x;
        }
    }
    let uv = vec2<f32>(a, b) / max(major, 1e-6) * 0.5 + vec2<f32>(0.5);
    return textureSampleLevel(reflection_cubes, ibl_sampler, uv, slot * 6 + face, level).rgb;
}
"#;

/// `wgsl` -- [`MESH_WGSL`], or a lit custom shader built on
/// [`MESH_LIT_WGSL`] -- for an adapter with or without cube-map arrays
/// (`RenderCaps::cube_arrays`); see [`REFLECTION_FACES_WGSL`]. The text it
/// replaces is checked to be there, so a reworded declaration fails loudly
/// rather than leave a cube array in front of a GLES driver.
fn with_reflection_layout(wgsl: &str, cube_arrays: bool) -> std::borrow::Cow<'_, str> {
    if cube_arrays {
        return std::borrow::Cow::Borrowed(wgsl);
    }
    let cubes = reflection_cubes_wgsl!();
    assert!(
        wgsl.contains(cubes),
        "a mesh shader without `reflection_cubes_wgsl!()` cannot take the 2D-array layout"
    );
    std::borrow::Cow::Owned(wgsl.replacen(cubes, REFLECTION_FACES_WGSL, 1))
}

/// The view dimension of the reflection probes' faces as the mesh shader
/// reads them (binding 13), and of the view the light bind group holds.
fn reflection_view_dimension(cube_arrays: bool) -> wgpu::TextureViewDimension {
    if cube_arrays {
        wgpu::TextureViewDimension::CubeArray
    } else {
        wgpu::TextureViewDimension::D2Array
    }
}

/// How many layers the reflection probes' texture has: six faces a probe,
/// and without cube arrays one more. wgpu's OpenGL backend makes any square
/// 2D texture whose layer count is a multiple of six a cube-map array
/// (wgpu-hal `gles::Texture::get_info_from_desc`, "detect a cube map"), whatever
/// it is then viewed as -- which is exactly the texture type OpenGL ES 3.1
/// lacks, and a 2D-array view of it would not bind. The spare layer keeps
/// it a plain `GL_TEXTURE_2D_ARRAY`.
fn reflection_layers(cube_arrays: bool) -> u32 {
    let faces = (bsengine_core::MAX_REFLECTION_PROBES * 6) as u32;
    if cube_arrays {
        faces
    } else {
        crate::render_caps::plain_array_layers(faces)
    }
}

/// [`MESH_WGSL`] but for `surface` and the entry points: the bindings, the
/// vertex stage and all of the lighting.
macro_rules! mesh_shading_wgsl {
    () => {
        concat!(
            r#"
const MAX_POINT_LIGHTS: u32 = 8u;
const MAX_SPOT_LIGHTS: u32 = 8u;
const PI: f32 = 3.14159265358979323846;
// `unjittered_view_proj` and `prev_view_proj` (last frame's, also
// unjittered) and the model's `prev_model` exist for the velocity output:
// motion is measured between the cameras the player saw, not between the
// jittered ones TAA rasterises with, which would chase the jitter.
struct CameraUniform {
    view_proj: mat4x4<f32>,
    cascade_view_proj: array<mat4x4<f32>, 4>,
    cam_pos: vec3<f32>,
    time: f32,
    cam_forward: vec3<f32>,
    cascade_blend: f32,
    cascade_splits: vec4<f32>,
    cascade_count: u32,
    shadow_filter: u32,
    unjittered_view_proj: mat4x4<f32>,
    prev_view_proj: mat4x4<f32>,
};
struct ModelUniform {
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    // Below this alpha a pixel is clipped (`Material::alpha_cutoff`); 0 is off.
    alpha_cutoff: f32,
    _pad1: f32,
    emissive: vec3<f32>,
    _pad2: f32,
    base_color: vec3<f32>,
    opacity: f32,
    prev_model: mat4x4<f32>,
    // Baked lighting: the rectangle of the lightmap this object owns
    // (`uv2 * xy + zw`) and the array layer it reads, negative for none.
    lightmap_scale_offset: vec4<f32>,
    lightmap_layer: f32,
    // How far the normal map tilts the normal; 0 for no normal map.
    normal_scale: f32,
    // How much of the ORM map's occlusion (R) darkens the indirect light:
    // glTF's `occlusionTexture.strength`, 0 for a map without occlusion.
    occlusion_strength: f32,
    // 1 for a directional lightmap (`lightmap_directionality`), 0 otherwise.
    lightmap_directional: f32,
};
struct PointLightEntry {
    position: vec3<f32>,
    // Atlas layer of the light's cookie, or -1.0 for none (`point_cookie`).
    cookie_layer: f32,
    color: vec3<f32>,
    intensity: f32,
    range: f32,
    // The light's rotation as a quaternion's x, y, z; w is the positive root.
    cookie_qx: f32,
    cookie_qy: f32,
    cookie_qz: f32,
};
struct SpotLightEntry {
    position: vec3<f32>,
    // Roll about `direction` from `cookie_basis` (see `cookie.rs`).
    cookie_roll: f32,
    direction: vec3<f32>,
    inner_cos: f32,
    color: vec3<f32>,
    outer_cos: f32,
    intensity: f32,
    range: f32,
    // Atlas layer of the light's cookie, or -1.0 for none.
    cookie_layer: f32,
    // Layer of the light's shadow map (`spot_shadow`), or -1.0 for none.
    shadow_layer: f32,
};
struct LightUniform {
    direction: vec3<f32>,
    // The lights whose direct light is in the lightmaps: a lightmapped draw
    // skips them (`LightBakeMode::Baked`). The sun's flag, then one bit per
    // point light; the spot lights' bits are `spot_baked_mask` below. These
    // took padding slots, so the other shaders' `_pad` spellings still match.
    sun_baked: u32,
    color: vec3<f32>,
    point_baked_mask: u32,
    ambient: vec3<f32>,
    num_point_lights: u32,
    point_lights: array<PointLightEntry, 8>,
    num_spot_lights: u32,
    // Two of the three spare floats that used to sit here. Every shader that
    // reads this uniform buffer must declare this struct identically (the
    // terrain's is this very text, `TERRAIN_WGSL`).
    ibl_enabled: u32,
    ibl_max_mip: f32,
    spot_baked_mask: u32,
    spot_lights: array<SpotLightEntry, 8>,
};
@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> model_data: ModelUniform;
@group(2) @binding(0) var<uniform> light: LightUniform;
@group(2) @binding(1) var shadow_sampler: sampler_comparison;
@group(2) @binding(2) var shadow_map: texture_depth_2d_array;
@group(2) @binding(4) var point_shadow_map: texture_2d_array<f32>;
// Image-based lighting. These are always bound -- with 1x1 dummies when no
// skybox is loaded -- because a bind group layout cannot vary per frame;
// `light.ibl_enabled` is what actually decides whether they are read.
@group(2) @binding(5) var irradiance_cube: texture_cube<f32>;
@group(2) @binding(6) var prefilter_cube: texture_cube<f32>;
@group(2) @binding(7) var brdf_lut: texture_2d<f32>;
// Binding 8, not 3: 3 is already taken in the bind group layout by the point
// shadow sampler, which no shader declares (the cube lookup uses textureLoad)
// but which is bound all the same, as a non-filtering sampler.
@group(2) @binding(8) var ibl_sampler: sampler;
// The light-probe grid (`ProbeGrid` and its lookup are
// `realtime_gi::probe_grid_wgsl`, shared with the realtime update). A storage
// buffer of two halves of MAX_PROBES (4096) probes, allocated once and bound in
// every frame, exactly like the IBL maps: a bind group layout is fixed at
// creation, so a scene with no volume uploads `enabled: 0` rather than
// skipping the binding.
@group(2) @binding(9) var<storage, read> probes: ProbeGrid;
// The decal buffers, one texture of two layers (one binding of the 16 a stage
// may sample): 0 is the colour -- premultiplied colour in rgb and "how much
// of the base albedo survives" in alpha -- and 1 the normal, whose rgb holds
// `sum(encoded * a)` and alpha `product(1 - a)`, so the decals' contribution
// decodes as `2 * rgb - (1 - a)`, which is `a * n` -- making the blend a plain
// weighted sum of "what the surface had" and "what the decals put there".
// Read with textureLoad at the fragment's own pixel -- screen-space buffers,
// no uv to sample and no filtering to want. The colour layer was written
// through an sRGB view and reads back encoded here (the array is the linear
// format the normal needs), so `decal_colour` decodes it, as the sRGB view's
// own read would have.
@group(2) @binding(10) var decal_buffers: texture_2d_array<f32>;
fn decal_srgb_to_linear(c: f32) -> f32 {
    if (c <= 0.04045) {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}
fn decal_colour(p: vec2<i32>) -> vec4<f32> {
    let e = textureLoad(decal_buffers, p, 0, 0);
    return vec4<f32>(
        decal_srgb_to_linear(e.r),
        decal_srgb_to_linear(e.g),
        decal_srgb_to_linear(e.b),
        e.a
    );
}
fn decal_normal(p: vec2<i32>) -> vec4<f32> {
    return textureLoad(decal_buffers, p, 1, 0);
}
// This frame's screen-space reflections, traced before this pass from the
// prepass's depth and normals and last frame's lit scene
// (`post_process::trace_ssr`): premultiplied light in rgb, in alpha the share
// of the specular environment the screen found. Zero where it found nothing,
// and everywhere when the camera has none. Read at the fragment's own pixel.
@group(2) @binding(11) var ssr_tex: texture_2d<f32>;
// Reflection probes: each a captured, prefiltered cubemap (six layers of
// `reflection_cubes` per probe, mips by roughness exactly like
// `prefilter_cube`) and the box it governs. Bound every frame; `count` 0
// means none, and the IBL specular stands.
struct ReflectionProbeEntry {
    center: vec3<f32>,
    intensity: f32,
    half_extents: vec3<f32>,
    box_projection: u32,
    // x the blend distance; the rest padding.
    blend: vec4<f32>,
};
struct ReflectionProbeUniform {
    count: u32,
    max_mip: f32,
    _pad0: u32,
    _pad1: u32,
    entries: array<ReflectionProbeEntry, 4>,
};
@group(2) @binding(12) var<uniform> reflection_probes: ReflectionProbeUniform;
"#,
            reflection_cubes_wgsl!(),
            r#"

struct VertIn {
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
    // The lightmap coordinates (`Vertex::uv2`).
    @location(4) uv2: vec2<f32>,
    // The tangent a normal map is read against (`Vertex::tangent`): xyz
    // along +u, w the handedness.
    @location(5) tangent: vec4<f32>,
    // Where this vertex was last frame, in model space -- a skinned mesh's
    // previous pose, `pos` itself for any other (`PREVIOUS_POSITION_ATTRIBUTE`).
    @location(6) prev_pos: vec3<f32>,
}
struct VertOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) col: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) world_pos: vec3<f32>,
    // Where this vertex is this frame and was last frame, both unjittered:
    // interpolated as clip positions and divided per fragment, which is
    // what keeps the velocity right across a triangle under perspective.
    @location(4) curr_clip: vec4<f32>,
    @location(5) prev_clip: vec4<f32>,
    // This vertex's place in the lightmap, already moved into the rectangle
    // its object owns.
    @location(6) lm_uv: vec2<f32>,
    // The tangent in world space, and its handedness.
    @location(7) world_tangent: vec4<f32>,
}
@vertex
fn vs_main(in: VertIn) -> VertOut {
    var out: VertOut;
    let world_pos4 = model_data.model * vec4<f32>(in.pos, 1.0);
    out.clip_pos = camera.view_proj * world_pos4;
    out.curr_clip = camera.unjittered_view_proj * world_pos4;
    out.prev_clip = camera.prev_view_proj * (model_data.prev_model * vec4<f32>(in.prev_pos, 1.0));
    out.world_pos = world_pos4.xyz;
    out.col = in.col;
    let normal_matrix = mat3x3<f32>(
        model_data.model[0].xyz,
        model_data.model[1].xyz,
        model_data.model[2].xyz,
    );
    out.world_normal = normalize(normal_matrix * in.normal);
    // A direction in the surface, so the model's linear part as it is (the
    // normal takes the same matrix here -- correct under uniform scale, the
    // simplification the renderer already makes). Not normalised: the
    // fragment stage makes it perpendicular to the interpolated normal and
    // normalises then.
    out.world_tangent = vec4<f32>(normal_matrix * in.tangent.xyz, in.tangent.w);
    out.uv = in.uv;
    out.lm_uv = in.uv2 * model_data.lightmap_scale_offset.xy + model_data.lightmap_scale_offset.zw;
    return out;
}

// The directional shadow lookup, filtered. `soft` is `camera.shadow_filter`
// (`ShadowSettings::soft`): hard reads the one texel the point falls in;
// soft averages a 3x3 grid of the comparison sampler's own bilinear
// lookups, one texel apart -- a ~4-texel tent around the point, which is
// what Unity URP's medium soft shadows and Godot's default PCF filter do.
// Without it a shadow's edge is the shadow map's texel grid, stepped and
// crawling as the camera moves. The comparison sampler is linear for both:
// sampled at a texel's exact centre, its bilinear weights put everything on
// that texel, which is what keeps hard exactly what it was.
fn shadow_filtered(uv: vec2<f32>, layer: i32, depth: f32, soft: u32) -> f32 {
    let size = vec2<f32>(textureDimensions(shadow_map));
    if (soft == 0u) {
        let centre = (floor(uv * size) + vec2<f32>(0.5, 0.5)) / size;
        return textureSampleCompareLevel(shadow_map, shadow_sampler, centre, layer, depth);
    }
    let texel = vec2<f32>(1.0, 1.0) / size;
    var sum = 0.0;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let offset = vec2<f32>(f32(x), f32(y)) * texel;
            sum += textureSampleCompareLevel(shadow_map, shadow_sampler, uv + offset, layer, depth);
        }
    }
    return sum / 9.0;
}
// One cascade's lookup. Returns 1.0 (fully lit) outside the cascade, which is
// what lets the caller fall through to a wider one.
fn shadow_sample(world_pos: vec3<f32>, vp: mat4x4<f32>, layer: i32) -> f32 {
    let lsp = vp * vec4<f32>(world_pos, 1.0);
    let proj = lsp.xyz / lsp.w;
    let uv = proj.xy * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    let depth = proj.z;
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0 || depth < 0.0 || depth > 1.0) {
        return 1.0;
    }
    // `...Level`, not `textureSampleCompare`: this runs after the early
    // return above, which is non-uniform control flow, where WGSL forbids the
    // implicit-derivative form. naga lets it through, but a browser's compiler
    // (Tint) rejects the whole shader -- and the frame with it. The shadow
    // maps have one mip level, so level 0 is the only one either reads.
    return shadow_filtered(uv, layer, depth - 0.003, camera.shadow_filter);
}
// Which cascade covers this fragment, chosen by distance along the view axis --
// the same axis the cascades were sliced along. Radial distance would disagree
// at the screen edges and could name a cascade whose slice does not contain
// the point.
fn cascade_for(view_depth: f32) -> i32 {
    var layer = 0;
    if (view_depth >= camera.cascade_splits.x) { layer = 1; }
    if (view_depth >= camera.cascade_splits.y) { layer = 2; }
    if (view_depth >= camera.cascade_splits.z) { layer = 3; }
    return min(layer, i32(camera.cascade_count) - 1);
}
fn cascade_far(layer: i32) -> f32 {
    if (layer == 0) { return camera.cascade_splits.x; }
    if (layer == 1) { return camera.cascade_splits.y; }
    if (layer == 2) { return camera.cascade_splits.z; }
    return camera.cascade_splits.w;
}
fn shadow_factor(world_pos: vec3<f32>) -> f32 {
    let view_depth = dot(world_pos - camera.cam_pos, camera.cam_forward);
    let layer = cascade_for(view_depth);
    var lit = shadow_sample(world_pos, camera.cascade_view_proj[layer], layer);
    // Fade across the boundary rather than switching hard. Neighbouring
    // cascades have different texel densities, so the seam is visible as a
    // step in shadow sharpness without this. Unreal fades by default; Unity
    // and Godot default it off, and `cascade_blend = 0` reproduces their hard
    // edge exactly.
    let last = i32(camera.cascade_count) - 1;
    if (camera.cascade_blend > 0.0 && layer < last) {
        let far = cascade_far(layer);
        let band = far * camera.cascade_blend;
        if (band > 0.0 && view_depth > far - band) {
            let t = clamp((view_depth - (far - band)) / band, 0.0, 1.0);
            let next = shadow_sample(world_pos, camera.cascade_view_proj[layer + 1], layer + 1);
            lit = mix(lit, next, t);
        }
    }
    return lit;
}
// Linear-distance cube shadow lookup: `to_frag` is the direction from the
// light to the fragment (world-space, unnormalized). Selects the cube face
// whose axis has the largest magnitude, derives that face's UV analytically
// (matching point_light_face_view_projs's Rust-side look_at_rh/perspective
// construction exactly -- verified by hand against glam's look_at_rh
// convention), then compares against the stored linear distance for that
// face/light layer instead of using a depth-compare sampler (R32Float isn't
// natively filterable without an unrequested device feature, so this reads
// a raw texel via textureLoad rather than textureSample).
fn point_shadow_factor(light_index: u32, to_frag: vec3<f32>) -> f32 {
    let ax = abs(to_frag.x);
    let ay = abs(to_frag.y);
    let az = abs(to_frag.z);
    var face: u32;
    var u: f32;
    var v: f32;
    var ma: f32;
    if (ax >= ay && ax >= az) {
        ma = ax;
        if (to_frag.x > 0.0) {
            face = 0u;
            u = -to_frag.z;
            v = -to_frag.y;
        } else {
            face = 1u;
            u = to_frag.z;
            v = -to_frag.y;
        }
    } else if (ay >= ax && ay >= az) {
        ma = ay;
        if (to_frag.y > 0.0) {
            face = 2u;
            u = to_frag.x;
            v = to_frag.z;
        } else {
            face = 3u;
            u = to_frag.x;
            v = -to_frag.z;
        }
    } else {
        ma = az;
        if (to_frag.z > 0.0) {
            face = 4u;
            u = to_frag.x;
            v = -to_frag.y;
        } else {
            face = 5u;
            u = -to_frag.x;
            v = -to_frag.y;
        }
    }
    let ndc = vec2<f32>(u, v) / max(ma, 0.0001);
    let uv = ndc * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    // Must match POINT_SHADOW_MAP_SIZE in bsengine-rhi-wgpu/src/surface.rs.
    let size = 512.0;
    let px = vec2<i32>(clamp(uv, vec2<f32>(0.0), vec2<f32>(0.999999)) * size);
    let layer = i32(light_index * 6u + face);
    let stored = textureLoad(point_shadow_map, px, layer, 0).r;
    let dist = length(to_frag);
    if (dist - 0.1 > stored) {
        return 0.0;
    }
    return 1.0;
}
fn distribution_ggx(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let denom = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / (PI * denom * denom);
}
fn geometry_schlick_ggx(ndotx: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = r * r / 8.0;
    return ndotx / (ndotx * (1.0 - k) + k);
}
fn geometry_smith(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    return geometry_schlick_ggx(n_dot_v, roughness) * geometry_schlick_ggx(n_dot_l, roughness);
}
fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0, 1.0, 1.0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}
// Schlick with a roughness term. The plain Fresnel is derived for a perfect
// mirror and over-brightens rough metals at grazing angles.
fn fresnel_schlick_roughness(cos_theta: f32, f0: vec3<f32>, roughness: f32) -> vec3<f32> {
    let inv_rough = vec3<f32>(1.0 - roughness);
    return f0 + (max(inv_rough, f0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}
// Probe `e`'s share at `world_pos`: none outside its box, all of it deeper
// inside than its blend distance from every face, and in between in
// proportion -- measured inward, as Unreal's transition distance and Godot's
// and Unity HDRP's blend distances are. A blend distance of 0 is a hard edge.
fn reflection_probe_weight(e: ReflectionProbeEntry, world_pos: vec3<f32>) -> f32 {
    let inside = e.half_extents - abs(world_pos - e.center);
    if (any(inside < vec3<f32>(0.0))) {
        return 0.0;
    }
    if (e.blend.x <= 0.0) {
        return 1.0;
    }
    return clamp(min(inside.x, min(inside.y, inside.z)) / e.blend.x, 0.0, 1.0);
}

// Probe `e`'s box's volume: what the blend orders probes by.
fn reflection_probe_volume(e: ReflectionProbeEntry) -> f32 {
    return e.half_extents.x * e.half_extents.y * e.half_extents.z;
}

// The direction to look up in probe `e`'s cube for reflection ray `r` leaving
// `world_pos`. Without box projection that is `r` itself: the capture is
// treated as infinitely far away, like the sky. With it, the ray is followed
// to the box wall it leaves through and the cube is read toward that point as
// seen from the capture position -- so a reflected door sits where the door
// is, instead of sliding with the viewer. (The per-axis far-plane distance is
// the larger of the two slab intersections; the nearest of those is the exit.)
fn reflection_probe_dir(e: ReflectionProbeEntry, world_pos: vec3<f32>, r: vec3<f32>) -> vec3<f32> {
    if (e.box_projection == 0u) {
        return r;
    }
    let to_max = (e.center + e.half_extents - world_pos) / r;
    let to_min = (e.center - e.half_extents - world_pos) / r;
    let far = max(to_max, to_min);
    let t = min(min(far.x, far.y), far.z);
    return world_pos + r * t - e.center;
}

struct SceneOut {
    @location(0) colour: vec4<f32>,
    // World normal in rgb, roughness in alpha -- what a reflection ray needs to
    // know about the surface it starts from. Written here rather than
    // reconstructed from depth later, because this is where the normal the
    // surface was actually shaded with exists, decals included.
    @location(1) normal_roughness: vec4<f32>,
    // How far this surface moved on screen since last frame, in uv units
    // (y down): now minus then. Its own motion and the camera's together,
    // so TAA and motion blur find a moving object where it was rather than
    // where the camera alone would put it. See `VELOCITY_FORMAT`.
    @location(2) velocity: vec2<f32>,
    // The indirect diffuse light this surface was given -- the sky's, the
    // light probes' or the lightmap's -- and the reflectance it was
    // multiplied by: what screen-space GI replaces where it can see better.
    // Six numbers across two targets to stay within WebGPU's 32 bytes a
    // sample (`post_process::GI_INDIRECT_FORMAT`): the light in rgb and the
    // reflectance's red in alpha, then its green and blue.
    @location(3) gi_indirect: vec4<f32>,
    @location(4) gi_albedo: vec2<f32>,
};

// The reflections' prepass: the normal and roughness `fs_main` shades with,
// but for the decals (whose own pass runs on this prepass's depth, so has
// not run yet) -- what the screen-space reflections are traced from, before
// this frame's opaque pass has written its own normals.
//
// And its velocity, as `fs_main` writes it: the trace runs before the opaque
// pass, so this is the only velocity this frame has when a hit on a moving
// surface needs to be found where it was last frame.
struct SsrSurfaceOut {
    @location(0) normal_roughness: vec4<f32>,
    @location(1) velocity: vec2<f32>,
};

// What a surface is, before any light has touched it: everything a material
// decides and nothing a light does. `surface` makes one and `shade` lights it,
// and that seam is all a lit custom shader is -- its author replaces the first
// half. The fields are the ones Unity's Shader Graph, Unreal's material outputs
// and Godot's `fragment()` converge on.
struct Surface {
    // Linear colour, before the decals are painted on it.
    albedo: vec3<f32>,
    // World space, before the decals; `shade` normalises what comes out of them.
    normal: vec3<f32>,
    metallic: f32,
    // `shade` keeps it from 0, where the highlight has no width.
    roughness: f32,
    // How much of the indirect light gets here: 1 for all of it.
    occlusion: f32,
    emissive: vec3<f32>,
    // How opaque this pixel is, 0 to 1: the alpha the transparent pass
    // blends with (Unity's Shader Graph `Alpha`, Unreal's `Opacity`, Godot's
    // `ALPHA`). Only a draw in that pass shows it -- the material's opacity
    // below 1, or a lit shader opening with `// bsengine: lit transparent`
    // (`SURFACE_BLENDS`); the opaque pass writes it without blending.
    alpha: f32,
};

// How far this fragment moved on screen since last frame. Behind last frame's
// camera there is no previous screen position: the "no velocity" value hands
// the pixel back to camera reprojection, which gives up on it the same way.
fn fragment_velocity(in: VertOut) -> vec2<f32> {
    if in.prev_clip.w <= 1e-5 {
        return vec2<f32>(65504.0);
    }
    let curr_ndc = in.curr_clip.xy / in.curr_clip.w;
    let prev_ndc = in.prev_clip.xy / in.prev_clip.w;
    return (curr_ndc - prev_ndc) * vec2<f32>(0.5, -0.5);
}

fn shade(in: VertOut, s: Surface) -> SceneOut {
    // A decal is painted onto the surface as it is, bumps and all, so it blends
    // with the mapped normal. A surface with no decal reads (0, 0, 0, 1) here
    // and keeps its own normal exactly.
    let dnorm = decal_normal(vec2<i32>(in.clip_pos.xy));
    let n = normalize(
        s.normal * dnorm.a + (2.0 * dnorm.rgb - vec3<f32>(1.0 - dnorm.a))
    );
    let v = normalize(camera.cam_pos - in.world_pos);
    // Decals, before a single light has touched it. This is the whole reason
    // the buffer exists: a decal blended after lighting would stay bright in a
    // shadow, because nothing about the surface would have changed.
    let dbuf = decal_colour(vec2<i32>(in.clip_pos.xy));
    let albedo = s.albedo * dbuf.a + dbuf.rgb;
    let metallic = s.metallic;
    let roughness = max(s.roughness, 0.04);
    let f0 = mix(vec3<f32>(0.04, 0.04, 0.04), albedo, metallic);
    let n_dot_v = max(dot(n, v), 0.0001);
    let lit = shadow_factor(in.world_pos);
    let emitted = s.emissive;

    var lo = vec3<f32>(0.0, 0.0, 0.0);
    // A lightmapped draw has every `Baked` light's direct light and shadow in
    // its lightmap already, so it skips those lights here; drawing them too
    // would light it twice. Everything else -- a moving object, a surface with
    // no lightmap -- is lit by them as before. `lightmap_layer` is the draw's,
    // so every branch below is uniform across it.
    let lightmapped = model_data.lightmap_layer >= 0.0;
    if !(lightmapped && light.sun_baked != 0u) {
        let l = normalize(-light.direction);
        let h = normalize(v + l);
        let n_dot_l = max(dot(n, l), 0.0);
        let n_dot_h = max(dot(n, h), 0.0);
        let h_dot_v = max(dot(h, v), 0.0);
        let ndf = distribution_ggx(n_dot_h, roughness);
        let g = geometry_smith(n_dot_v, n_dot_l, roughness);
        let f = fresnel_schlick(h_dot_v, f0);
        let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
        let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
        lo += (kd * albedo / PI + specular) * light.color * n_dot_l * lit;
    }
    for (var i: u32 = 0u; i < light.num_point_lights; i++) {
        if lightmapped && ((light.point_baked_mask >> i) & 1u) != 0u {
            continue;
        }
        let pl = light.point_lights[i];
        let to_light = pl.position - in.world_pos;
        let dist = length(to_light);
        if dist < pl.range {
            let l = normalize(to_light);
            let h = normalize(v + l);
            let n_dot_l = max(dot(n, l), 0.0);
            let n_dot_h = max(dot(n, h), 0.0);
            let h_dot_v = max(dot(h, v), 0.0);
            let t = 1.0 - dist / pl.range;
            let ndf = distribution_ggx(n_dot_h, roughness);
            let g = geometry_smith(n_dot_v, n_dot_l, roughness);
            let f = fresnel_schlick(h_dot_v, f0);
            let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
            let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
            let pt_lit = point_shadow_factor(i, -to_light);
            lo += (kd * albedo / PI + specular) * pl.color * point_cookie(pl, in.world_pos) * (pl.intensity * t * t) * n_dot_l * pt_lit;
        }
    }
    for (var j: u32 = 0u; j < light.num_spot_lights; j++) {
        if lightmapped && ((light.spot_baked_mask >> j) & 1u) != 0u {
            continue;
        }
        let sl = light.spot_lights[j];
        let to_light = sl.position - in.world_pos;
        let dist = length(to_light);
        if dist < sl.range {
            let light_dir = normalize(to_light);
            let cos_angle = dot(-light_dir, sl.direction);
            let spot_factor = smoothstep(sl.outer_cos, sl.inner_cos, cos_angle);
            if spot_factor > 0.0 {
                let l = light_dir;
                let h = normalize(v + l);
                let n_dot_l = max(dot(n, l), 0.0);
                let n_dot_h = max(dot(n, h), 0.0);
                let h_dot_v = max(dot(h, v), 0.0);
                let t = 1.0 - dist / sl.range;
                let ndf = distribution_ggx(n_dot_h, roughness);
                let g = geometry_smith(n_dot_v, n_dot_l, roughness);
                let f = fresnel_schlick(h_dot_v, f0);
                let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
                let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
                lo += (kd * albedo / PI + specular) * sl.color * spot_cookie(sl, in.world_pos) * spot_shadow(sl, in.world_pos, camera.shadow_filter) * (sl.intensity * t * t * spot_factor) * n_dot_l;
            }
        }
    }
    // Rect lights (see `crate::area_light`): their whole contribution,
    // diffuse and specular, already integrated over each rectangle.
    lo += rect_light_radiance(
        n, v, in.world_pos, albedo, f0, metallic, roughness, camera.shadow_filter,
        select(0u, rect_lights.baked_mask, lightmapped),
    );
    // With no skybox this is exactly the old flat-ambient term, evaluated by
    // exactly the old expression -- the branch is on a uniform, so every
    // no-skybox frame stays bit-for-bit what it was before IBL existed.
    //
    // No ambient-occlusion factor multiplies the IBL term: SSAO here is a
    // post-process pass over the depth buffer, so no AO value exists at this
    // point in the frame, and SSAO keeps attenuating the composited result
    // exactly as it does today.
    //
    // The diffuse/specular energy split is hoisted out of the IBL branch
    // because the probe path below needs `kd_ibl` too, and a probe volume in a
    // scene with no skybox still has to light something. It depends only on the
    // material and the view angle, so computing it unconditionally changes no
    // pixel: `ambient_term` is still exactly `light.ambient * albedo` whenever
    // both branches are skipped.
    let f_ibl = fresnel_schlick_roughness(n_dot_v, f0, roughness);
    let kd_ibl = (vec3<f32>(1.0) - f_ibl) * (1.0 - metallic);
    // The ambient term is kept as its two halves until the end -- diffuse
    // and specular -- because the two kinds of probe each replace one half:
    // a light probe the diffuse, a reflection probe the specular. Summed once
    // at the bottom by the same `+` the old single expressions used, so a
    // frame with neither kind of probe is bit-for-bit what it was.
    var specular_ibl = vec3<f32>(0.0, 0.0, 0.0);
    var diffuse_term = light.ambient * albedo;
    // What the irradiance in `diffuse_term` is multiplied by: the albedo for
    // the flat ambient, and its diffuse share as well for the sky, the probes
    // and the lightmap -- kept beside it for screen-space GI (`gi_albedo`).
    var diffuse_factor = albedo;
    let r = reflect(-v, n);
    if (light.ibl_enabled != 0u) {
        let irradiance = textureSample(irradiance_cube, ibl_sampler, n).rgb;
        diffuse_term = irradiance * albedo * kd_ibl;
        diffuse_factor = albedo * kd_ibl;

        let prefiltered = textureSampleLevel(
            prefilter_cube, ibl_sampler, r, roughness * light.ibl_max_mip
        ).rgb;
        let brdf = textureSample(brdf_lut, ibl_sampler, vec2<f32>(n_dot_v, roughness)).rg;
        specular_ibl = prefiltered * (f_ibl * brdf.x + brdf.y);
    }
    // Inside a light probe volume the probes also stand in for the sky's
    // specular -- what a surface reflects where no reflection probe and no
    // screen trace (both applied below, over this) say otherwise. Without
    // it the sky is reflected wherever the sky cannot be seen: a covered
    // room's metal floor showed blue, and stayed bright with every light
    // off. Both halves are read from one blend of the probes (`n` for the
    // diffuse, applied further down, and the reflection `r`), whose
    // visibility weights are the surface's either way.
    //
    // By roughness, the two reference constructions:
    //
    // - Rough: the probes' irradiance facing `r`, through the same
    //   `F * brdf` -- Lumen's, which hands every surface rougher than
    //   `MaxRoughnessToTrace` (0.4) to the diffuse GI. A rough lobe is
    //   about as wide as the cosine lobe the probes already are.
    // - Smooth: the sky's own reflection, scaled by how much of the sky's
    //   light the probes say arrives from `r` -- HDRP's APV "reflection
    //   probe normalization". A mirror keeps the sky's picture, which the
    //   probes do not have, and loses its brightness where the sky is
    //   hidden; under an open sky the two agree and nothing changes.
    //   Never above 1: a lamp-lit room is not a brighter sky, and its
    //   light reaches a smooth surface through the rough half's blend or
    //   the screen and reflection probes, not as a sky tinted like it.
    //
    // Between 0.4 and 0.6, a linear blend of the two.
    var probe_diffuse = vec3<f32>(0.0);
    let in_probes = probes.enabled != 0u && inside_probe_volume(in.world_pos);
    if (in_probes) {
        let probe_light = eval_probe_sh_pair(in.world_pos, n, r);
        probe_diffuse = probe_light.along_n;
        let gi_brdf = textureSampleLevel(
            brdf_lut, ibl_sampler, vec2<f32>(n_dot_v, roughness), 0.0
        ).rg;
        let rough_gi = probe_light.along_dir * (f_ibl * gi_brdf.x + gi_brdf.y);
        var smooth_gi = vec3<f32>(0.0);
        if (light.ibl_enabled != 0u) {
            // Level 0: this branch depends on the position, so no implicit
            // derivatives; the irradiance cube is one level anyway.
            let sky_irradiance = textureSampleLevel(irradiance_cube, ibl_sampler, r, 0.0).rgb;
            let lum = vec3<f32>(0.2126, 0.7152, 0.0722);
            let ratio = clamp(
                dot(probe_light.along_dir, lum) / max(dot(sky_irradiance, lum), 1e-6),
                0.0,
                1.0,
            );
            smooth_gi = specular_ibl * ratio;
        }
        specular_ibl = mix(
            smooth_gi,
            rough_gi,
            clamp((roughness - 0.4) / 0.2, 0.0, 1.0),
        );
    }
    if (reflection_probes.count > 0u) {
        // REPLACES the sky's specular, never adds to it: a probe captured the
        // sky too, wherever it could see it, so adding would reflect the sky
        // twice. The probes whose boxes hold the surface blend smallest box
        // first -- so a probe placed inside a room covered by a larger hall
        // probe wins inside the room, whatever their order in the list
        // (Unreal sorts its captures by size the same way; Unity's and
        // Godot's importance/priority defaults amount to it for nested
        // boxes) -- each taking its share of what the ones before it left;
        // the sky's specular has the rest, all of it only outside every box.
        // Works without a skybox as well -- the BRDF LUT is built at startup
        // and always bound, and a probe in a sky-less scene is exactly where
        // the room's own reflection matters most.
        //
        // Each turn picks the next box up by volume (ties by slot) rather
        // than sorting into a local array: FXC cannot unroll a loop that
        // writes a function-local array at a computed index (X3511), and
        // D3D12 is what Windows players run.
        //
        // `textureSampleLevel`, not `textureSample`: this branch depends on
        // the fragment's position, and implicit-derivative sampling is only
        // allowed in uniform control flow. The LUT has one mip, so level 0 is
        // the same read.
        let brdf = textureSampleLevel(
            brdf_lut, ibl_sampler, vec2<f32>(n_dot_v, roughness), 0.0
        ).rg;
        var left = 1.0;
        var reflected = vec3<f32>(0.0);
        var last_volume = -1.0;
        var last = -1;
        for (var k = 0u; k < 4u; k = k + 1u) {
            var next = -1;
            var next_volume = 3.4e38;
            for (var i = 0u; i < min(reflection_probes.count, 4u); i = i + 1u) {
                let e = reflection_probes.entries[i];
                if (reflection_probe_weight(e, in.world_pos) <= 0.0) {
                    continue;
                }
                let v = reflection_probe_volume(e);
                let after_last = v > last_volume || (v == last_volume && i32(i) > last);
                let before_next = v < next_volume || (v == next_volume && i32(i) < next);
                if (after_last && before_next) {
                    next = i32(i);
                    next_volume = v;
                }
            }
            if (next < 0) {
                break;
            }
            let e = reflection_probes.entries[next];
            let share = reflection_probe_weight(e, in.world_pos) * left;
            let dir = reflection_probe_dir(e, in.world_pos, r);
            let captured = reflection_capture(
                dir, next, roughness * reflection_probes.max_mip
            );
            reflected = reflected + captured * (f_ibl * brdf.x + brdf.y) * e.intensity * share;
            left = left - share;
            last_volume = next_volume;
            last = next;
        }
        specular_ibl = reflected + specular_ibl * left;
    }
    // Screen-space reflections first, then the probes, then the sky -- HDRP's
    // order: where the screen found what this surface reflects, that is its
    // specular environment, in place of the probes' and the sky's, never on
    // top of them (which would reflect the room twice); what it did not find
    // keeps theirs. Through the same `F * brdf` the probes go through, so a
    // gold mirror reflects gold. Only an opaque draw's: the trace is of the
    // opaque surface at this pixel, and a transparent one in front of it is
    // not that surface (`opacity < 1` is how `render_frame` splits them, and
    // a transparent lit shader, whose draws all go there: `SURFACE_BLENDS`).
    // A pixel's own alpha cannot decide it: a pixel of 1 drawn in the
    // transparent pass is still over the opaque surface the trace found.
    if (model_data.opacity >= 1.0 && !SURFACE_BLENDS) {
        let ssr = textureLoad(ssr_tex, vec2<i32>(in.clip_pos.xy), 0);
        if (ssr.a > 0.0) {
            let ssr_brdf = textureSampleLevel(
                brdf_lut, ibl_sampler, vec2<f32>(n_dot_v, roughness), 0.0
            ).rg;
            specular_ibl = ssr.rgb * (f_ibl * ssr_brdf.x + ssr_brdf.y)
                + specular_ibl * (1.0 - ssr.a);
        }
    }
    if (in_probes) {
        // REPLACES the ambient/IBL irradiance, never adds to it. The probes
        // captured the real scene *including the skybox background and the flat
        // ambient term*, so their SH already carries the sky's contribution;
        // adding would double-count sky light and wash the scene out. Their
        // part in the specular half was played above, under the reflection
        // probes and the screen.
        let probe_irradiance = probe_diffuse;
        diffuse_term = probe_irradiance * albedo * kd_ibl;
        diffuse_factor = albedo * kd_ibl;
    }
    if (model_data.lightmap_layer >= 0.0) {
        // A baked lightmap REPLACES the diffuse ambient/IBL/probe term, the
        // same way a probe replaces the sky's: the bake already holds the sky
        // and every bounce, so adding it would count them twice. It wins over
        // a probe volume because it is the more specific record -- baked for
        // this very surface rather than interpolated between probes. The
        // specular half stays whatever IBL or a reflection probe made it.
        //
        // The layer is the object's, a uniform: this branch is taken or
        // skipped for the whole draw, so the sample is in uniform control flow.
        var baked = lightmap_irradiance(model_data.lightmap_layer, in.lm_uv);
        // A directional lightmap shades the surface's own normal -- the
        // normal map's, the decals' -- by where the baked light came from;
        // the bake's normal was the vertex normal. Also per draw, so uniform.
        if (model_data.lightmap_directional > 0.5) {
            baked = baked * lightmap_directionality(
                model_data.lightmap_layer, in.lm_uv, n, normalize(in.world_normal)
            );
        }
        diffuse_term = baked * albedo * kd_ibl;
        diffuse_factor = albedo * kd_ibl;
    }
    // Occlusion darkens the light that arrives from everywhere -- ambient,
    // IBL, probes, the lightmap, the reflections -- and not a light's direct
    // light, whose shadow already says what blocks it (glTF: "the occlusion
    // values are linearly sampled... and should be applied to indirect
    // lighting"; Unity and Unreal alike).
    let occlusion = s.occlusion;
    let ambient_term = (diffuse_term + specular_ibl) * occlusion;
    let color = ambient_term + lo + emitted;
    var out: SceneOut;
    out.colour = vec4<f32>(color, s.alpha);
    out.normal_roughness = vec4<f32>(n, roughness);
    let gi_reflectance = diffuse_factor * occlusion;
    out.gi_indirect = vec4<f32>(diffuse_term * occlusion, gi_reflectance.r);
    out.gi_albedo = gi_reflectance.gb;
    out.velocity = fragment_velocity(in);
    return out;
}
"#,
            crate::area_light::rect_light_wgsl!(),
            crate::cookie::cookie_wgsl!(),
            crate::lightmap::lightmap_wgsl!(),
            crate::spot_shadow::spot_shadow_wgsl!(),
            crate::realtime_gi::probe_grid_wgsl!()
        )
    };
}

/// The standard material's half of [`MESH_WGSL`]: its textures (group 3,
/// `material_textures`) and `material_surface`, which reads them. Apart
/// from [`mesh_shading_wgsl`] because the terrain shades through that same
/// text with a group 3 of its own (its layer arrays and weights,
/// [`TERRAIN_WGSL`]) -- and two declarations of one binding would not
/// compile.
macro_rules! material_surface_wgsl {
    () => {
        concat!(
            r#"
@group(3) @binding(0) var t_diffuse: texture_2d<f32>;
@group(3) @binding(1) var s_diffuse: sampler;
// The material's tangent-space normal map, linear, with its own sampler
// (`material_textures`). Read only when `model_data.normal_scale` is not 0.
@group(3) @binding(2) var t_normal: texture_2d<f32>;
@group(3) @binding(3) var s_normal: sampler;
// Occlusion, roughness and metallic in R, G and B -- glTF's packing -- linear;
// white (no map) leaves the factors as they are.
@group(3) @binding(4) var t_orm: texture_2d<f32>;
@group(3) @binding(5) var s_orm: sampler;
// Emitted colour, sRGB like the albedo; multiplies `model_data.emissive`.
@group(3) @binding(6) var t_emissive: texture_2d<f32>;
@group(3) @binding(7) var s_emissive: sampler;

// The vertex normal, or the material's normal map on it. `normal_scale` is per
// draw, so the branch is uniform.
fn surface_normal(in: VertOut) -> vec3<f32> {
    let n = normalize(in.world_normal);
    if (model_data.normal_scale != 0.0) {
        return normal_mapped(n, in.world_tangent, in.uv, model_data.normal_scale);
    }
    return n;
}

// The entity's `Material`, as a `Surface`. A lit custom shader starts from
// this and changes what it means to change, so whatever it leaves alone keeps
// following the material the entity was given.
fn material_surface(in: VertOut) -> Surface {
    var s: Surface;
    let base = textureSample(t_diffuse, s_diffuse, in.uv);
    s.albedo = base.rgb * in.col * model_data.base_color;
    s.normal = surface_normal(in);
    // The ORM map scales the factors, as glTF defines it: roughness by G,
    // metallic by B. Sampled whatever the material names -- the default is
    // white, which a texel decodes to exactly 1.0, so no map changes nothing.
    let orm = textureSample(t_orm, s_orm, in.uv).rgb;
    s.metallic = model_data.metallic * orm.b;
    s.roughness = model_data.roughness * orm.g;
    s.occlusion = mix(1.0, orm.r, model_data.occlusion_strength);
    s.emissive = model_data.emissive * textureSample(t_emissive, s_emissive, in.uv).rgb;
    // The material's opacity times the albedo texture's alpha, as glTF
    // defines a base colour's alpha and Unity, Unreal and Godot all read
    // it: what the transparent pass blends with and what the clip
    // (`alpha_cutoff`) compares. `fs_depth_clip` computes the same product
    // for the depth prepass, which has no `surface` to ask.
    s.alpha = base.a * model_data.opacity;
    return s;
}

// The depth prepass for a draw with an `alpha_cutoff`: the alpha
// `material_surface` gives `fs_main` to clip by, and the same comparison, so
// the depth the decals and the reflections read has the holes the frame
// has. Without it a clipped pixel would keep the cut-away surface's depth:
// a decal behind a hole would land on the air in it, and the reflection
// trace would take that air for a surface.
@fragment
fn fs_depth_clip(in: VertOut) {
    let alpha = textureSample(t_diffuse, s_diffuse, in.uv).a * model_data.opacity;
    if (alpha < model_data.alpha_cutoff) {
        discard;
    }
}
"#,
            normal_map_wgsl!()
        )
    };
}

/// `pub(crate)` only so that
/// `post_process::tests::the_injection_pass_ports_point_shadow_factor_verbatim`
/// can compare this text against the froxel injection shader's copy of
/// `point_shadow_factor`. Nothing outside a test reads it.
pub(crate) const MESH_WGSL: &str = concat!(
    mesh_shading_wgsl!(),
    material_surface_wgsl!(),
    mesh_entry_points_wgsl!(),
    r#"
// The standard material: what the entity's `Material` says, unchanged.
fn surface(in: VertOut) -> Surface {
    return material_surface(in);
}
// Drawn in the transparent pass only by its opacity (`shade`).
const SURFACE_BLENDS: bool = false;
"#
);

/// World units one terrain layer texture spans, the `TILE_SIZE` of
/// `terrain_surface_wgsl!`: realtime GI draws a chunk's layers with it too
/// (`gi_albedo`), and `the_terrain_tile_size_is_the_shaders` holds the two
/// to one value.
pub(crate) const TERRAIN_TILE_SIZE: f32 = 2.0;

/// The terrain's `surface`: its group 3 (the layer arrays, the weights and
/// their flags) and the layers blended into one `Surface`. A macro so the
/// opaque pass ([`TERRAIN_WGSL`]) and the probe captures
/// ([`TERRAIN_CAPTURE_WGSL`]) shade one terrain, as the mesh's
/// `material_surface` is shared by the mesh shader and the capture.
macro_rules! terrain_surface_wgsl {
    () => {
        r#"
// World units one layer texture spans: the layers are mapped by world
// position, not by the chunk's uvs, so neighbouring chunks tile seamlessly.
const TILE_SIZE: f32 = 2.0;
// The four layers' colours, one array layer each (`terrain_layers`).
@group(3) @binding(0) var t_layers: texture_2d_array<f32>;
@group(3) @binding(1) var t_weight: texture_2d<f32>;
@group(3) @binding(2) var s_terrain: sampler;
// What the layers are read through: repeating, as `tiled_uv` runs over the
// whole terrain, and trilinear. The weights keep `s_terrain`, which clamps --
// a weight texture repeated would blend a chunk's edge with its far side.
// Before this the layers were read through `s_terrain` too, so a layer tiled
// once, in the 2 m square at the world origin, and everywhere else was its
// edge texels stretched out (one texel past both x and z of 2 m), at one mip
// level picked nearest.
@group(3) @binding(6) var s_layers: sampler;
// Each layer's tangent-space normal map, the same way. A layer without one
// has nothing in its array layer, and `has_normal` says so.
@group(3) @binding(3) var t_layer_normals: texture_2d_array<f32>;
struct TerrainLayers {
    // 1.0 for a layer whose normal map is in `t_layer_normals`, 0.0 for one
    // without, which is shaded with no map -- exactly +z, not an eight-bit
    // texel's approximation of it.
    has_normal: vec4<f32>,
    // 1.0 for a layer whose ORM map is in `t_layer_orms`; see `layer_orm`.
    has_orm: vec4<f32>,
};
@group(3) @binding(4) var<uniform> terrain_layers: TerrainLayers;
// Each layer's ORM map -- occlusion, roughness, metallic in R, G, B, as glTF
// and the mesh shader's `t_orm` pack them -- the same way.
@group(3) @binding(5) var t_layer_orms: texture_2d_array<f32>;
// The shading normal the blended layer normal maps give. Terrain has no
// vertex tangents and needs none: its layers are mapped by world position
// (`tiled_uv` is world xz), so u runs along world +x and v along world +z
// everywhere, and the tangent frame is those two axes laid onto the surface.
// The tangent is +x made perpendicular to the normal (Gram-Schmidt), and the
// bitangent `cross(t, n)` -- +z on flat ground, the direction v grows in.
// That is what MikkTSpace gives a mesh with the same uvs (tangent +x, w = -1,
// so `cross(n, t) * w` is this), so a normal map reads the same on terrain as
// on a plane mapped the same way. `m` is the decoded tangent-space normal.
// A normal with no +x left in it (a cliff facing straight along x) has no
// frame, and keeps its own normal.
// Layer `l`'s decoded tangent-space normal, or exactly +z for a layer without
// a map. Sampled either way and chosen after, so the sample is never under a
// branch -- the flag is per draw, so one would be uniform, but `select` keeps
// that from having to be argued.
fn layer_normal(l: i32, uv: vec2<f32>) -> vec3<f32> {
    let mapped = textureSample(t_layer_normals, s_layers, uv, l).xyz * 2.0 - vec3<f32>(1.0);
    return select(vec3<f32>(0.0, 0.0, 1.0), mapped, terrain_layers.has_normal[l] > 0.5);
}
// Layer `l`'s occlusion, roughness and metallic. A layer with an ORM map
// takes them from the map; one without has the terrain's own roughness and
// metallic (`model_data`, what every layer had before layers had ORM maps)
// and no occlusion. The map *replaces* the terrain's values rather than
// scaling them as the mesh shader's factors do: the terrain's are fixed
// (rough, not metallic), so a factor of 0 metallic would leave a metallic
// map nothing to show. Unity's terrain does the same with a layer's mask map.
fn layer_orm(l: i32, uv: vec2<f32>) -> vec3<f32> {
    let mapped = textureSample(t_layer_orms, s_layers, uv, l).rgb;
    let own = vec3<f32>(1.0, model_data.roughness, model_data.metallic);
    return select(own, mapped, terrain_layers.has_orm[l] > 0.5);
}
fn terrain_normal_mapped(n: vec3<f32>, m: vec3<f32>) -> vec3<f32> {
    let t = vec3<f32>(1.0, 0.0, 0.0) - n * n.x;
    let len = length(t);
    if (len < 1e-6) {
        return n;
    }
    let tt = t / len;
    let b = cross(tt, n);
    return normalize(tt * m.x + b * m.y + n * m.z);
}
// The terrain as a `Surface`: its layers blended by the splat weights --
// colour, normal map and ORM alike, so a layer boundary is halfway between
// the two layers' surfaces -- and then lit by `shade`, the very text that
// lights a mesh. Unity's terrain is a surface on its standard lighting in
// the same way, Unreal's landscape a material on its, and so the terrain
// gets the sky, the light probes, the reflection probes and the
// screen-space reflections a mesh gets, and whatever is added to them.
// Before this it was lit by a copy of the direct lighting with a flat
// ambient term, and nothing reflected off it.
fn surface(in: VertOut) -> Surface {
    var w = textureSample(t_weight, s_terrain, in.uv);
    let w_sum = max(w.r + w.g + w.b + w.a, 0.0001);
    w = w / w_sum;
    let tiled_uv = in.world_pos.xz / TILE_SIZE;
    var s: Surface;
    // The layers' normal maps, blended in tangent space by the same weights
    // as their colours and then laid onto the surface once -- what Unity's
    // terrain shader does. `shade` puts the decals on top, as on a mesh.
    s.normal = terrain_normal_mapped(
        normalize(in.world_normal),
        layer_normal(0, tiled_uv) * w.r + layer_normal(1, tiled_uv) * w.g
            + layer_normal(2, tiled_uv) * w.b + layer_normal(3, tiled_uv) * w.a
    );
    let c0 = textureSample(t_layers, s_layers, tiled_uv, 0).rgb;
    let c1 = textureSample(t_layers, s_layers, tiled_uv, 1).rgb;
    let c2 = textureSample(t_layers, s_layers, tiled_uv, 2).rgb;
    let c3 = textureSample(t_layers, s_layers, tiled_uv, 3).rgb;
    s.albedo = (c0 * w.r + c1 * w.g + c2 * w.b + c3 * w.a) * in.col * model_data.base_color;
    let orm = layer_orm(0, tiled_uv) * w.r + layer_orm(1, tiled_uv) * w.g
        + layer_orm(2, tiled_uv) * w.b + layer_orm(3, tiled_uv) * w.a;
    s.occlusion = orm.r;
    s.metallic = orm.b;
    s.roughness = orm.g;
    s.emissive = model_data.emissive;
    s.alpha = model_data.opacity;
    return s;
}
"#
    };
}

/// A lit custom shader, without the author's half: everything [`MESH_WGSL`]
/// has except its `surface`, which is what the author wrote. A lit custom
/// surface is therefore lit by this very text rather than by a copy of it --
/// every feature the standard material gains, it gains.
const MESH_LIT_WGSL: &str = concat!(
    mesh_shading_wgsl!(),
    material_surface_wgsl!(),
    mesh_entry_points_wgsl!()
);

const TERRAIN_WGSL: &str = concat!(
    mesh_shading_wgsl!(),
    mesh_entry_points_wgsl!(),
    terrain_surface_wgsl!(),
    "\nconst SURFACE_BLENDS: bool = false;\n"
);

/// A lit custom shader's whole source: the author's half (`wgsl`, whose first
/// line is the directive), whether it blends, and the standard lighting after
/// it -- after, so a mistake in the author's half is reported at the line the
/// author sees in their file. `SURFACE_BLENDS` is a constant of the module
/// rather than something `shade` could learn per draw because it is what the
/// directive says of the whole shader; `render_frame` puts every draw of a
/// blending one in the transparent pass by the same flag
/// (`LitCustomPipelines::blends`).
fn lit_shader_source(wgsl: &str, cube_arrays: bool) -> String {
    let blends = bsengine_shadergraph::is_transparent_lit_shader(wgsl);
    // The same layout as the standard mesh shader: both bind the one
    // light group, whose binding 13 follows `cube_arrays`.
    format!(
        "{wgsl}\nconst SURFACE_BLENDS: bool = {blends};\n{}",
        with_reflection_layout(MESH_LIT_WGSL, cube_arrays)
    )
}

/// The instanced shadow shaders' view of the model buffer.
///
/// `_tail` is load-bearing: a WGSL array's stride is its element size, and
/// this array aliases the very buffer the main pass reads as a uniform at
/// `MODEL_STRIDE` (256). `ModelUniformData` is 208 bytes, and
/// 208 + 3 * 16 = 256, so the padding is what keeps the two views agreeing
/// on where object N begins.
const INSTANCED_MODEL_DECL: &str = r#"
struct ModelEntry {
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    _p0: f32,
    _p1: f32,
    emissive: vec3<f32>,
    _p2: f32,
    base_color: vec3<f32>,
    opacity: f32,
    prev_model: mat4x4<f32>,
    lightmap_scale_offset: vec4<f32>,
    lightmap_layer: vec4<f32>,
    _tail: array<vec4<f32>, 3>,
};
@group(1) @binding(0) var<storage, read> models: array<ModelEntry>;
@group(1) @binding(1) var<storage, read> slots: array<u32>;
"#;

/// The per-object shadow shaders' view, used on adapters without
/// `DownlevelFlags::VERTEX_STORAGE`.
const UNIFORM_MODEL_DECL: &str = r#"
struct ModelUniform {
    model: mat4x4<f32>,
};
@group(1) @binding(0) var<uniform> model_data: ModelUniform;
"#;

/// How an instanced shadow shader reaches its instance's model matrix.
const INSTANCED_MODEL_FETCH: &str = "models[slots[in.instance]].model";

/// How a per-object shadow shader reaches its object's model matrix.
const UNIFORM_MODEL_FETCH: &str = "model_data.model";

/// Picks the model declaration and access expression for a shadow shader.
fn model_access(instanced: bool) -> (&'static str, &'static str) {
    if instanced {
        (INSTANCED_MODEL_DECL, INSTANCED_MODEL_FETCH)
    } else {
        (UNIFORM_MODEL_DECL, UNIFORM_MODEL_FETCH)
    }
}

/// Directional shadow depth pass.
///
/// Built from one body with only the model access substituted, so the
/// instanced and per-object variants cannot drift apart.
fn shadow_wgsl(instanced: bool) -> String {
    let (decl, fetch) = model_access(instanced);
    format!(
        r#"
struct CascadeUniform {{
    light_view_proj: mat4x4<f32>,
}};
@group(0) @binding(0) var<uniform> cascade: CascadeUniform;
{decl}
struct VertIn {{
    @builtin(instance_index) instance: u32,
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
}}

@vertex
fn vs_shadow(in: VertIn) -> @builtin(position) vec4<f32> {{
    let world = {fetch} * vec4<f32>(in.pos, 1.0);
    return cascade.light_view_proj * world;
}}
"#
    )
}

/// Point shadow pass: distance-to-light rendered into one cube face.
fn point_shadow_wgsl(instanced: bool) -> String {
    let (decl, fetch) = model_access(instanced);
    format!(
        r#"
struct ShadowUniform {{
    view_proj: mat4x4<f32>,
    light_pos: vec3<f32>,
}};
@group(0) @binding(0) var<uniform> shadow_uniform: ShadowUniform;
{decl}
struct VertIn {{
    @builtin(instance_index) instance: u32,
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
}}
struct VertOut {{
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
}}

@vertex
fn vs_point_shadow(in: VertIn) -> VertOut {{
    var out: VertOut;
    let world = {fetch} * vec4<f32>(in.pos, 1.0);
    out.clip_pos = shadow_uniform.view_proj * world;
    out.world_pos = world.xyz;
    return out;
}}

@fragment
fn fs_point_shadow(in: VertOut) -> @location(0) vec4<f32> {{
    let dist = length(in.world_pos - shadow_uniform.light_pos);
    return vec4<f32>(dist, 0.0, 0.0, 1.0);
}}
"#
    )
}

/// What a clipping shadow shader reads of its draw: the model uniform up to
/// `opacity` (a prefix of `ModelUniformData`, as [`UNIFORM_MODEL_DECL`] is)
/// and the material's albedo texture at group 2 -- the material group's
/// layout, bound where these pipelines have a third group.
///
/// Always the per-object uniform, never the instanced storage view: a
/// clipping draw needs its own material's texture bound, which no instanced
/// batch (one mesh, any materials) can give it. So clipped casters are
/// drawn one at a time, through `model_bind_group`, on every adapter.
const SHADOW_CLIP_DECL: &str = r#"
struct ModelUniform {
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    alpha_cutoff: f32,
    _p1: f32,
    emissive: vec3<f32>,
    _p2: f32,
    base_color: vec3<f32>,
    opacity: f32,
};
@group(1) @binding(0) var<uniform> model_data: ModelUniform;
@group(2) @binding(0) var t_diffuse: texture_2d<f32>;
@group(2) @binding(1) var s_diffuse: sampler;
struct VertIn {
    @builtin(instance_index) instance: u32,
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
}
// The test `fs_depth_clip` makes for the depth prepass, and `fs_main` for
// the colour: albedo texture alpha times opacity, against the cutoff. The
// same rule in all three, or a pane's shadow has holes where the pane has
// none (or the other way round).
fn clip_by_alpha(uv: vec2<f32>) {
    let alpha = textureSample(t_diffuse, s_diffuse, uv).a * model_data.opacity;
    if (alpha < model_data.alpha_cutoff) {
        discard;
    }
}
"#;

/// The directional (and spot) shadow pass for a draw with an
/// `alpha_cutoff`. `shadow_wgsl` has no fragment stage at all -- depth
/// comes from rasterisation alone, which is what makes it cheap -- so a
/// cut-out pane cast a solid rectangle. This adds the one fragment stage
/// that can drop a texel, for the casters that need it.
fn shadow_clip_wgsl() -> String {
    format!(
        r#"
struct CascadeUniform {{
    light_view_proj: mat4x4<f32>,
}};
@group(0) @binding(0) var<uniform> cascade: CascadeUniform;
{SHADOW_CLIP_DECL}
struct VertOut {{
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}}

@vertex
fn vs_shadow_clip(in: VertIn) -> VertOut {{
    var out: VertOut;
    out.clip_pos = cascade.light_view_proj * model_data.model * vec4<f32>(in.pos, 1.0);
    out.uv = in.uv;
    return out;
}}

@fragment
fn fs_shadow_clip(in: VertOut) {{
    clip_by_alpha(in.uv);
}}
"#
    )
}

/// The point shadow pass for a draw with an `alpha_cutoff`: `fs_point_shadow`
/// with the same clip in front of it.
fn point_shadow_clip_wgsl() -> String {
    format!(
        r#"
struct ShadowUniform {{
    view_proj: mat4x4<f32>,
    light_pos: vec3<f32>,
}};
@group(0) @binding(0) var<uniform> shadow_uniform: ShadowUniform;
{SHADOW_CLIP_DECL}
struct VertOut {{
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) uv: vec2<f32>,
}}

@vertex
fn vs_point_shadow_clip(in: VertIn) -> VertOut {{
    var out: VertOut;
    let world = model_data.model * vec4<f32>(in.pos, 1.0);
    out.clip_pos = shadow_uniform.view_proj * world;
    out.world_pos = world.xyz;
    out.uv = in.uv;
    return out;
}}

@fragment
fn fs_point_shadow_clip(in: VertOut) -> @location(0) vec4<f32> {{
    clip_by_alpha(in.uv);
    let dist = length(in.world_pos - shadow_uniform.light_pos);
    return vec4<f32>(dist, 0.0, 0.0, 1.0);
}}
"#
    )
}

const SKYBOX_WGSL: &str = r#"
const PI: f32 = 3.14159265358979323846;
struct SkyUniform {
    inv_vp: mat4x4<f32>,
};
@group(0) @binding(0) var<uniform> sky: SkyUniform;
@group(1) @binding(0) var t_sky: texture_2d<f32>;
@group(1) @binding(1) var s_sky: sampler;
struct SkyOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) ndc: vec2<f32>,
};
@vertex
fn vs_sky(@builtin(vertex_index) vi: u32) -> SkyOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    let p = positions[vi];
    var out: SkyOut;
    // z = w so NDC depth = 1.0; LessEqual test passes only where no geometry wrote depth
    out.clip_pos = vec4<f32>(p.x, p.y, 1.0, 1.0);
    out.ndc = p;
    return out;
}
@fragment
fn fs_sky(in: SkyOut) -> @location(0) vec4<f32> {
    let world = sky.inv_vp * vec4<f32>(in.ndc.x, in.ndc.y, 1.0, 1.0);
    let dir = normalize(world.xyz);
    let phi = atan2(dir.z, dir.x);
    let theta = asin(clamp(dir.y, -1.0, 1.0));
    let u = phi / (2.0 * PI) + 0.5;
    let v = 0.5 - theta / PI;
    return textureSample(t_sky, s_sky, vec2<f32>(u, v));
}
"#;

/// The scene shader used to capture light probes.
///
/// A near-copy of [`MESH_WGSL`] with exactly two deliberate differences:
///
///  1. The camera comes from a per-face dynamic-offset uniform instead of
///     `camera`, because one bake renders `probes * 6` views inside a single
///     command encoder and `queue.write_buffer` cannot vary between passes of
///     one submission -- the same reason the point-shadow pass has its own
///     per-face uniform.
///  2. **It shades direct light only**: the directional light, the point
///     lights, the spot lights, the flat ambient term and emissive. It never
///     samples the IBL cubes and never samples probes.
///
/// Point 2 is not an optimisation, it is what makes the bake terminate.
/// Probe irradiance is *derived from* what this shader outputs; if this
/// shader also read probe or IBL irradiance, the bake would be feeding its
/// own output back in -- probes lighting probes, and (with IBL) sky light
/// counted twice, since the skybox is already captured as this pass's
/// background. The result is deliberately **one bounce**.
///
/// `LightUniform` must stay byte-identical to the copies in [`MESH_WGSL`] and
/// [`TERRAIN_WGSL`]: all three read the same `light_buffer`.
macro_rules! capture_shading_wgsl {
    () => {
        concat!(
            r#"
const MAX_POINT_LIGHTS: u32 = 8u;
const MAX_SPOT_LIGHTS: u32 = 8u;
const PI: f32 = 3.14159265358979323846;
struct CaptureUniform {
    view_proj: mat4x4<f32>,
    light_view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    probe_pos: vec3<f32>,
    cascade_layer: u32,
    // The face's view direction and the frame's `camera.time`, for the
    // `camera` a lit custom shader's `surface` reads (below).
    face_forward: vec3<f32>,
    time: f32,
    // The point light a lit custom shader's clipped caster is drawn into
    // (`fs_point_shadow_clip_lit`), whose distance that pass stores. Unread
    // by a capture.
    light_pos: vec3<f32>,
    _light_pad: f32,
};
// `MESH_WGSL`'s camera, field for field, as the probe is the camera here:
// a lit custom shader's `surface` is written against the opaque pass, where
// `camera` is its uniform, and reads `camera.time` (a shader graph's `Time`
// node) or `camera.cam_pos` (a rim) like any other name in that pass.
// Without one the capture could not compile such a surface at all, and
// captured it as the standard material instead -- a lit panel drawn green
// on screen was reflected in the colour its `Material` happened to say.
// Private, filled by `fs_capture` from this face's uniform before it calls
// `surface`, so no binding changes: the eye is the probe, looking along
// the face, at the frame's time. The cascades are left zero (the capture
// samples its one nominated layer, `capture.cascade_layer`, and never
// through `camera`), and the previous camera is this one: a probe does not
// move between the faces of one capture.
struct CameraUniform {
    view_proj: mat4x4<f32>,
    cascade_view_proj: array<mat4x4<f32>, 4>,
    cam_pos: vec3<f32>,
    time: f32,
    cam_forward: vec3<f32>,
    cascade_blend: f32,
    cascade_splits: vec4<f32>,
    cascade_count: u32,
    shadow_filter: u32,
    unjittered_view_proj: mat4x4<f32>,
    prev_view_proj: mat4x4<f32>,
};
var<private> camera: CameraUniform;
fn capture_camera() -> CameraUniform {
    var c: CameraUniform;
    c.view_proj = capture.view_proj;
    c.cam_pos = capture.probe_pos;
    c.time = capture.time;
    c.cam_forward = capture.face_forward;
    c.unjittered_view_proj = capture.view_proj;
    c.prev_view_proj = capture.view_proj;
    return c;
}
// The whole of `MESH_WGSL`'s, though the lightmap fields go unread: the
// material's map fields sit after `prev_model`, and a prefix stopping at
// `opacity` could not reach them.
struct ModelUniform {
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    // Below this alpha a pixel is clipped (`Material::alpha_cutoff`); 0 is off.
    alpha_cutoff: f32,
    _pad1: f32,
    emissive: vec3<f32>,
    _pad2: f32,
    base_color: vec3<f32>,
    opacity: f32,
    prev_model: mat4x4<f32>,
    lightmap_scale_offset: vec4<f32>,
    lightmap_layer: f32,
    normal_scale: f32,
    occlusion_strength: f32,
    lightmap_directional: f32,
};
struct PointLightEntry {
    position: vec3<f32>,
    // Atlas layer of the light's cookie, or -1.0 for none (`point_cookie`).
    cookie_layer: f32,
    color: vec3<f32>,
    intensity: f32,
    range: f32,
    // The light's rotation as a quaternion's x, y, z; w is the positive root.
    cookie_qx: f32,
    cookie_qy: f32,
    cookie_qz: f32,
};
struct SpotLightEntry {
    position: vec3<f32>,
    // Roll about `direction` from `cookie_basis` (see `cookie.rs`).
    cookie_roll: f32,
    direction: vec3<f32>,
    inner_cos: f32,
    color: vec3<f32>,
    outer_cos: f32,
    intensity: f32,
    range: f32,
    // Atlas layer of the light's cookie, or -1.0 for none.
    cookie_layer: f32,
    // Layer of the light's shadow map (`spot_shadow`), or -1.0 for none.
    shadow_layer: f32,
};
struct LightUniform {
    direction: vec3<f32>,
    _pad0: f32,
    color: vec3<f32>,
    _pad1: f32,
    ambient: vec3<f32>,
    num_point_lights: u32,
    point_lights: array<PointLightEntry, 8>,
    num_spot_lights: u32,
    ibl_enabled: u32,
    ibl_max_mip: f32,
    _pad4: f32,
    spot_lights: array<SpotLightEntry, 8>,
};
@group(0) @binding(0) var<uniform> capture: CaptureUniform;
@group(1) @binding(0) var<uniform> model_data: ModelUniform;
@group(2) @binding(0) var<uniform> light: LightUniform;
@group(2) @binding(1) var shadow_sampler: sampler_comparison;
@group(2) @binding(2) var shadow_map: texture_depth_2d_array;
@group(2) @binding(4) var point_shadow_map: texture_2d_array<f32>;
// Bindings 3 and 5..8 of group 2 exist in the layout (the point-shadow
// sampler and the three IBL resources) and are deliberately NOT declared
// here: an unused binding is legal, and declaring the IBL cubes is the first
// step toward accidentally sampling them.
// Group 3 is the surface's own: the material's maps
// (`material_surface_wgsl`) for a mesh, the layer arrays
// (`terrain_surface_wgsl`) for the terrain. A probe captures a surface as
// the camera sees it: without the maps a normal-mapped wall was captured
// flat, a metal by its ORM map captured as the factor's, and an emissive
// map's dark texels captured glowing -- what the probe then lit or
// reflected was a different material from the one on screen. Without the
// terrain's own capture the ground was the chunk's plain-mesh copy, white.

// What a surface is before any light touches it -- `MESH_WGSL`'s `Surface`,
// field for field, so the same `surface` functions fill both.
struct Surface {
    albedo: vec3<f32>,
    normal: vec3<f32>,
    metallic: f32,
    roughness: f32,
    occlusion: f32,
    emissive: vec3<f32>,
    // Unread here: a probe captures a surface whole, as the GI does.
    alpha: f32,
};

struct VertIn {
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
    @location(4) uv2: vec2<f32>,
    @location(5) tangent: vec4<f32>,
}
// `MESH_WGSL`'s `VertOut`, every field by the same name, for the same reason
// as `CameraUniform` above: a lit `surface` may read any of them. The
// locations need not match the opaque pass's, only the names. The velocity
// pair is the clip position twice (a probe sees nothing move).
struct VertOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) col: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) world_pos: vec3<f32>,
    @location(4) world_tangent: vec4<f32>,
    @location(5) curr_clip: vec4<f32>,
    @location(6) prev_clip: vec4<f32>,
    @location(7) lm_uv: vec2<f32>,
}
@vertex
fn vs_capture(in: VertIn) -> VertOut {
    return capture_vertex(in);
}
// `vs_capture`'s body, which `vs_gi_albedo` (`gi_albedo_lit_wgsl`) starts
// from too: an entry point cannot be called.
fn capture_vertex(in: VertIn) -> VertOut {
    var out: VertOut;
    let world_pos4 = model_data.model * vec4<f32>(in.pos, 1.0);
    out.clip_pos = capture.view_proj * world_pos4;
    out.world_pos = world_pos4.xyz;
    out.col = in.col;
    let normal_matrix = mat3x3<f32>(
        model_data.model[0].xyz,
        model_data.model[1].xyz,
        model_data.model[2].xyz,
    );
    out.world_normal = normalize(normal_matrix * in.normal);
    out.world_tangent = vec4<f32>(normal_matrix * in.tangent.xyz, in.tangent.w);
    out.uv = in.uv;
    out.curr_clip = out.clip_pos;
    out.prev_clip = out.clip_pos;
    out.lm_uv = in.uv2 * model_data.lightmap_scale_offset.xy + model_data.lightmap_scale_offset.zw;
    return out;
}
// The directional shadow lookup, filtered. `soft` is `camera.shadow_filter`
// (`ShadowSettings::soft`): hard reads the one texel the point falls in;
// soft averages a 3x3 grid of the comparison sampler's own bilinear
// lookups, one texel apart -- a ~4-texel tent around the point, which is
// what Unity URP's medium soft shadows and Godot's default PCF filter do.
// Without it a shadow's edge is the shadow map's texel grid, stepped and
// crawling as the camera moves. The comparison sampler is linear for both:
// sampled at a texel's exact centre, its bilinear weights put everything on
// that texel, which is what keeps hard exactly what it was.
fn shadow_filtered(uv: vec2<f32>, layer: i32, depth: f32, soft: u32) -> f32 {
    let size = vec2<f32>(textureDimensions(shadow_map));
    if (soft == 0u) {
        let centre = (floor(uv * size) + vec2<f32>(0.5, 0.5)) / size;
        return textureSampleCompareLevel(shadow_map, shadow_sampler, centre, layer, depth);
    }
    let texel = vec2<f32>(1.0, 1.0) / size;
    var sum = 0.0;
    for (var y = -1; y <= 1; y++) {
        for (var x = -1; x <= 1; x++) {
            let offset = vec2<f32>(f32(x), f32(y)) * texel;
            sum += textureSampleCompareLevel(shadow_map, shadow_sampler, uv + offset, layer, depth);
        }
    }
    return sum / 9.0;
}
// One cascade's lookup. Returns 1.0 (fully lit) outside the cascade, which is
// what lets the caller fall through to a wider one.
fn shadow_sample(world_pos: vec3<f32>, vp: mat4x4<f32>, layer: i32) -> f32 {
    let lsp = vp * vec4<f32>(world_pos, 1.0);
    let proj = lsp.xyz / lsp.w;
    let uv = proj.xy * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    let depth = proj.z;
    if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0 || depth < 0.0 || depth > 1.0) {
        return 1.0;
    }
    return shadow_filtered(uv, layer, depth - 0.003, 0u);
}
fn shadow_factor(world_pos: vec3<f32>) -> f32 {
    // One cascade, named by the CPU (the widest one), because a probe capture
    // has no camera whose view axis the cascade split would be measured along.
    return shadow_sample(world_pos, capture.light_view_proj, i32(capture.cascade_layer));
}
fn point_shadow_factor(light_index: u32, to_frag: vec3<f32>) -> f32 {
    let ax = abs(to_frag.x);
    let ay = abs(to_frag.y);
    let az = abs(to_frag.z);
    var face: u32;
    var u: f32;
    var v: f32;
    var ma: f32;
    if (ax >= ay && ax >= az) {
        ma = ax;
        if (to_frag.x > 0.0) {
            face = 0u;
            u = -to_frag.z;
            v = -to_frag.y;
        } else {
            face = 1u;
            u = to_frag.z;
            v = -to_frag.y;
        }
    } else if (ay >= ax && ay >= az) {
        ma = ay;
        if (to_frag.y > 0.0) {
            face = 2u;
            u = to_frag.x;
            v = to_frag.z;
        } else {
            face = 3u;
            u = to_frag.x;
            v = -to_frag.z;
        }
    } else {
        ma = az;
        if (to_frag.z > 0.0) {
            face = 4u;
            u = to_frag.x;
            v = -to_frag.y;
        } else {
            face = 5u;
            u = -to_frag.x;
            v = -to_frag.y;
        }
    }
    let ndc = vec2<f32>(u, v) / max(ma, 0.0001);
    let uv = ndc * vec2<f32>(0.5, -0.5) + vec2<f32>(0.5, 0.5);
    let size = 512.0;
    let px = vec2<i32>(clamp(uv, vec2<f32>(0.0), vec2<f32>(0.999999)) * size);
    let layer = i32(light_index * 6u + face);
    let stored = textureLoad(point_shadow_map, px, layer, 0).r;
    let dist = length(to_frag);
    if (dist - 0.1 > stored) {
        return 0.0;
    }
    return 1.0;
}
fn distribution_ggx(n_dot_h: f32, roughness: f32) -> f32 {
    let a = roughness * roughness;
    let a2 = a * a;
    let denom = n_dot_h * n_dot_h * (a2 - 1.0) + 1.0;
    return a2 / (PI * denom * denom);
}
fn geometry_schlick_ggx(ndotx: f32, roughness: f32) -> f32 {
    let r = roughness + 1.0;
    let k = r * r / 8.0;
    return ndotx / (ndotx * (1.0 - k) + k);
}
fn geometry_smith(n_dot_v: f32, n_dot_l: f32, roughness: f32) -> f32 {
    return geometry_schlick_ggx(n_dot_v, roughness) * geometry_schlick_ggx(n_dot_l, roughness);
}
fn fresnel_schlick(cos_theta: f32, f0: vec3<f32>) -> vec3<f32> {
    return f0 + (vec3<f32>(1.0, 1.0, 1.0) - f0) * pow(clamp(1.0 - cos_theta, 0.0, 1.0), 5.0);
}
@fragment
fn fs_capture(in: VertOut) -> @location(0) vec4<f32> {
    // The surface as the opaque pass has it -- the material's maps, or the
    // terrain's layers -- without the decals, which are screen-space and
    // have no buffer from a probe's point of view.
    camera = capture_camera();
    let s = surface(in);
    // Clipped as `fs_main` clips (`Material::alpha_cutoff`), or a probe
    // would reflect a cut-out pane as the solid quad the screen does not
    // show.
    if (s.alpha < model_data.alpha_cutoff) {
        discard;
    }
    let n = s.normal;
    // The "eye" for this capture is the probe itself: what the probe records
    // is the radiance leaving each surface *toward the probe*.
    let v = normalize(capture.probe_pos - in.world_pos);
    let albedo = s.albedo;
    let metallic = s.metallic;
    let roughness = max(s.roughness, 0.04);
    let f0 = mix(vec3<f32>(0.04, 0.04, 0.04), albedo, metallic);
    let n_dot_v = max(dot(n, v), 0.0001);
    let lit = shadow_factor(in.world_pos);

    var lo = vec3<f32>(0.0, 0.0, 0.0);
    {
        let l = normalize(-light.direction);
        let h = normalize(v + l);
        let n_dot_l = max(dot(n, l), 0.0);
        let n_dot_h = max(dot(n, h), 0.0);
        let h_dot_v = max(dot(h, v), 0.0);
        let ndf = distribution_ggx(n_dot_h, roughness);
        let g = geometry_smith(n_dot_v, n_dot_l, roughness);
        let f = fresnel_schlick(h_dot_v, f0);
        let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
        let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
        lo += (kd * albedo / PI + specular) * light.color * n_dot_l * lit;
    }
    for (var i: u32 = 0u; i < light.num_point_lights; i++) {
        let pl = light.point_lights[i];
        let to_light = pl.position - in.world_pos;
        let dist = length(to_light);
        if dist < pl.range {
            let l = normalize(to_light);
            let h = normalize(v + l);
            let n_dot_l = max(dot(n, l), 0.0);
            let n_dot_h = max(dot(n, h), 0.0);
            let h_dot_v = max(dot(h, v), 0.0);
            let t = 1.0 - dist / pl.range;
            let ndf = distribution_ggx(n_dot_h, roughness);
            let g = geometry_smith(n_dot_v, n_dot_l, roughness);
            let f = fresnel_schlick(h_dot_v, f0);
            let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
            let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
            let pt_lit = point_shadow_factor(i, -to_light);
            lo += (kd * albedo / PI + specular) * pl.color * point_cookie(pl, in.world_pos) * (pl.intensity * t * t) * n_dot_l * pt_lit;
        }
    }
    for (var j: u32 = 0u; j < light.num_spot_lights; j++) {
        let sl = light.spot_lights[j];
        let to_light = sl.position - in.world_pos;
        let dist = length(to_light);
        if dist < sl.range {
            let light_dir = normalize(to_light);
            let cos_angle = dot(-light_dir, sl.direction);
            let spot_factor = smoothstep(sl.outer_cos, sl.inner_cos, cos_angle);
            if spot_factor > 0.0 {
                let l = light_dir;
                let h = normalize(v + l);
                let n_dot_l = max(dot(n, l), 0.0);
                let n_dot_h = max(dot(n, h), 0.0);
                let h_dot_v = max(dot(h, v), 0.0);
                let t = 1.0 - dist / sl.range;
                let ndf = distribution_ggx(n_dot_h, roughness);
                let g = geometry_smith(n_dot_v, n_dot_l, roughness);
                let f = fresnel_schlick(h_dot_v, f0);
                let kd = (vec3<f32>(1.0, 1.0, 1.0) - f) * (1.0 - metallic);
                let specular = (ndf * g * f) / (4.0 * n_dot_v * n_dot_l + 0.0001);
                lo += (kd * albedo / PI + specular) * sl.color * spot_cookie(sl, in.world_pos) * spot_shadow(sl, in.world_pos, 0u) * (sl.intensity * t * t * spot_factor) * n_dot_l;
            }
        }
    }
    // The flat ambient term stays -- it is a *direct* constant light in this
    // engine's model, not a bounce, so it cannot make the bake recursive.
    // What is deliberately missing is the image-based-lighting branch
    // MESH_WGSL has at this exact point: see this shader's doc comment.
    // Occlusion darkens it, as it darkens `MESH_WGSL`'s indirect light: the
    // flat ambient is light from everywhere, which is what occlusion blocks.
    let occlusion = s.occlusion;
    let ambient_term = light.ambient * albedo * occlusion;
    let emitted = s.emissive;
    let color = ambient_term + lo + emitted;
    return vec4<f32>(color, 1.0);
}
"#,
            crate::cookie::cookie_wgsl!(),
            crate::spot_shadow::spot_shadow_wgsl!()
        )
    };
}

/// [`capture_shading_wgsl`] for a mesh: the material's maps.
const PROBE_CAPTURE_WGSL: &str = concat!(
    capture_shading_wgsl!(),
    material_surface_wgsl!(),
    r#"
fn surface(in: VertOut) -> Surface {
    return material_surface(in);
}
"#
);

/// A lit custom shader's albedo drawn into its mesh's uvs, for a layer of
/// `gi_albedo` (`LitCustomPipelines::gi_albedo`): what the realtime GI's
/// tracers and the offline bake read where a ray lands, as they read a
/// material's texture or a terrain chunk's painted mix. Unity's Meta pass,
/// Godot's `bake_render_uv2` and Lumen's surface-cache cards draw the
/// real material the same way; before this every custom-shaded surface
/// bounced its `Material` -- a panel drawn green on screen lit the room
/// with the colour its material happened to say.
///
/// Entry points of the capture module, which already has every name a lit
/// `surface` reads (`PROBE_CAPTURE_LIT_WGSL`): one more pair of pipelines
/// from a module the shader compiles anyway, checked by the same naga pass.
///
/// - The vertex stage puts each vertex at its uv (0, 0 the layer's top
///   left, as `gi_albedo`'s blit and terrain chunks put it), everything
///   else as the capture has it: the world position and normal where the
///   renderer is when the layer is drawn.
/// - The vertex colour is white. The tracers multiply each hit by the
///   triangle's own vertex colour, as they do every layer (`hit_surface`);
///   a surface that multiplies `in.col` -- `material_surface` does -- would
///   otherwise have it twice.
/// - The eye looks straight at each point, one unit off it along its
///   normal, at the time the layer is drawn: a surface that reads
///   `camera.cam_pos` (a rim, a fresnel) is drawn as seen head-on, as
///   Lumen's cards are captured along their normal. The layer holds one
///   colour per texel whatever direction a ray comes from.
macro_rules! gi_albedo_lit_wgsl {
    () => {
        r#"
@vertex
fn vs_gi_albedo(in: VertIn) -> VertOut {
    var out = capture_vertex(in);
    out.clip_pos = vec4<f32>(in.uv.x * 2.0 - 1.0, 1.0 - in.uv.y * 2.0, 0.0, 1.0);
    out.curr_clip = out.clip_pos;
    out.prev_clip = out.clip_pos;
    out.col = vec3<f32>(1.0, 1.0, 1.0);
    return out;
}
// The albedo, and what it emits as radiance, unclamped (`gi_albedo`'s
// emission array): a surface emitting 4 lights the room four times as much
// as one emitting 1.
struct GiAlbedoOut {
    @location(0) albedo: vec4<f32>,
    @location(1) emission: vec4<f32>,
};
@fragment
fn fs_gi_albedo(in: VertOut) -> GiAlbedoOut {
    camera = capture_camera();
    camera.cam_pos = in.world_pos + in.world_normal;
    camera.cam_forward = -in.world_normal;
    let s = surface(in);
    var out: GiAlbedoOut;
    // The surface's alpha beside its colour: where a clipped renderer's
    // holes are, for the tracers (`hit_passes`). Not the albedo texture's,
    // which a shader cutting holes by noise does not use. A texel the mesh's
    // uvs do not cover keeps the clear's 1, so it stops a ray.
    out.albedo = vec4<f32>(s.albedo, s.alpha);
    out.emission = vec4<f32>(s.emissive, 1.0);
    return out;
}
"#
    };
}

/// A lit custom shader's shadow casters with an `alpha_cutoff`
/// (`LitCustomPipelines::shadow_clip`), clipped by its `surface`'s alpha as
/// `fs_main` clips it. `shadow_clip_wgsl` asks the material's albedo texture,
/// which is not what a custom surface's alpha is: a shader cutting holes by
/// noise cast a shadow with the albedo texture's holes, or none.
///
/// Entry points of the capture module for the reason `gi_albedo_lit_wgsl`'s
/// are: it already has every name a lit `surface` reads, and none of the
/// opaque pass's lighting group -- a shadow pass cannot bind that group, which
/// holds the very shadow maps it draws into. The view is a capture uniform's
/// slot of `clip_view_buffer`: the light's matrix as `view_proj`, and as the
/// camera the frame's own (`probe_pos`, `face_forward`, `time`), so a
/// surface reading `camera.cam_pos` cuts the shadow's holes where the
/// screen shows them. Unity's ShadowCaster pass keeps
/// `_WorldSpaceCameraPos` the camera's in the same way.
macro_rules! shadow_clip_lit_wgsl {
    () => {
        r#"
@vertex
fn vs_shadow_clip_lit(in: VertIn) -> VertOut {
    return capture_vertex(in);
}
@fragment
fn fs_shadow_clip_lit(in: VertOut) {
    camera = capture_camera();
    if (surface(in).alpha < model_data.alpha_cutoff) {
        discard;
    }
}
// `fs_point_shadow`'s distance, for the texels the surface keeps.
@fragment
fn fs_point_shadow_clip_lit(in: VertOut) -> @location(0) vec4<f32> {
    camera = capture_camera();
    if (surface(in).alpha < model_data.alpha_cutoff) {
        discard;
    }
    return vec4<f32>(length(in.world_pos - capture.light_pos), 0.0, 0.0, 1.0);
}
"#
    };
}

/// [`capture_shading_wgsl`] for a lit custom shader: the material's maps,
/// for the `material_surface` its `surface` starts from, and the author's
/// `surface` itself put in front (`compile_and_store_shader`), as the opaque
/// pass puts it in front of `MESH_LIT_WGSL`. Before this a capture drew
/// every custom-shaded mesh with [`PROBE_CAPTURE_WGSL`] -- its `Material`,
/// not what it was drawn as -- so a probe lit or reflected a different
/// surface from the one on screen, as it did a normal-mapped wall before
/// the capture read the maps.
const PROBE_CAPTURE_LIT_WGSL: &str = concat!(
    capture_shading_wgsl!(),
    material_surface_wgsl!(),
    gi_albedo_lit_wgsl!(),
    shadow_clip_lit_wgsl!()
);

/// [`capture_shading_wgsl`] for the terrain: its layers, through the same
/// `surface` the terrain's opaque pass shades ([`terrain_surface_wgsl`]).
/// Group 3 is the terrain's own, so it is a pipeline of its own.
const TERRAIN_CAPTURE_WGSL: &str = concat!(capture_shading_wgsl!(), terrain_surface_wgsl!());

/// The skybox, drawn as the background of every probe capture face.
///
/// A separate module rather than another entry point in
/// [`PROBE_CAPTURE_WGSL`]: the sky texture would have to occupy a
/// `@group @binding` slot that shader already gives a different type, and two
/// conflicting declarations of one binding is a WGSL validation error whether
/// or not both entry points use them.
///
/// The probe must see the sky, because sky light reaching a wall and bouncing
/// onto the floor is exactly the effect probes exist to capture. Sampling the
/// sky here (as *background radiance*) is not the same as sampling IBL: this
/// is the environment itself, at one texel, not an irradiance convolution fed
/// back into the shading.
const PROBE_CAPTURE_SKY_WGSL: &str = r#"
const PI: f32 = 3.14159265358979323846;
struct CaptureUniform {
    view_proj: mat4x4<f32>,
    light_view_proj: mat4x4<f32>,
    inv_view_proj: mat4x4<f32>,
    probe_pos: vec3<f32>,
    cascade_layer: u32,
};
@group(0) @binding(0) var<uniform> capture: CaptureUniform;
@group(1) @binding(0) var t_sky: texture_2d<f32>;
@group(1) @binding(1) var s_sky: sampler;
struct SkyOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) ndc: vec2<f32>,
};
@vertex
fn vs_capture_sky(@builtin(vertex_index) vi: u32) -> SkyOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    let p = positions[vi];
    var out: SkyOut;
    // z = w so NDC depth = 1.0; LessEqual passes only where no geometry drew.
    out.clip_pos = vec4<f32>(p.x, p.y, 1.0, 1.0);
    out.ndc = p;
    return out;
}
@fragment
fn fs_capture_sky(in: SkyOut) -> @location(0) vec4<f32> {
    // Same equirectangular lookup SKYBOX_WGSL does, through this face's own
    // inverse view-projection instead of the camera's.
    let world = capture.inv_view_proj * vec4<f32>(in.ndc.x, in.ndc.y, 1.0, 1.0);
    let dir = normalize(world.xyz);
    let phi = atan2(dir.z, dir.x);
    let theta = asin(clamp(dir.y, -1.0, 1.0));
    let u = phi / (2.0 * PI) + 0.5;
    let v = 0.5 - theta / PI;
    return textureSample(t_sky, s_sky, vec2<f32>(u, v));
}
"#;

pub(crate) const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;
/// Says so, once, when a frame had more objects than [`MAX_OBJECTS`] can hold.
///
/// The ceiling's silence was worse than its height. Before PR #1833 measured
/// it, a 2,000-object scene rendered a little over a thousand of its objects
/// and reported nothing at all -- the author's only clue was that things were
/// missing from the picture. A cap is a reasonable engineering limit; an
/// invisible one is a bug in disguise.
///
/// Warned once per process rather than per frame, because a scene that exceeds
/// the cap exceeds it every frame and the message would otherwise bury every
/// other line in the log.
fn warn_if_truncated(what: &str, wanted: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);

    if wanted <= MAX_OBJECTS {
        return;
    }
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        "{what}: {wanted} objects exceeds MAX_OBJECTS ({MAX_OBJECTS}); \
         {} were not drawn. Everything past the cap is skipped, so the scene \
         on screen is not the scene you authored.",
        wanted - MAX_OBJECTS
    );
}

/// How many objects one frame can draw.
///
/// This is a **buffer capacity, not a hardware limit**. The 16 KiB
/// `max_uniform_buffer_binding_size` applies to the *bound range* — one
/// `ModelUniformData` — not to the whole buffer, and `max_buffer_size` is
/// 256 MiB, so the value is ours to choose. It was 1024 (a 256 KB buffer)
/// until PR #1833's scale sweep measured that scenes past it were being
/// silently truncated: 2,000 and 5,000 objects rendered byte-identically.
///
/// 16384 is headroom rather than a target. At the ~7µs per draw call that
/// sweep measured, 16384 objects is already about 115ms a frame, so the cap
/// now sits well beyond anything usable and `warn_if_truncated` covers whoever
/// still reaches it.
const MAX_OBJECTS: usize = 16384;
const MODEL_STRIDE: u64 = 256;

/// How many instance slots one frame can hold across all of its passes.
///
/// A slot is a `u32` index into the model buffer. Like [`MAX_OBJECTS`] this
/// is a **buffer capacity, not a hardware limit**: 1 Mi slots is 4 MiB,
/// far under `downlevel_defaults()`'s 128 MiB storage-binding ceiling.
///
/// It is much larger than `MAX_OBJECTS` on purpose. A frame holds one slot
/// list for the directional pass plus one per point light, and each list
/// is padded to a dynamic-offset boundary, so the slot total legitimately
/// runs to several times the object count.
const MAX_SLOTS: usize = 1 << 20;

/// How many bytes of the slot array one batch's binding can see.
///
/// A dynamically-offset binding is a *window*, not the whole buffer: wgpu
/// requires `offset + window <= buffer_size`, so binding the full buffer
/// (`size: None`) makes every non-zero offset a validation error, while
/// binding too small a window makes `slots[1]` an out-of-bounds read --
/// which WGSL clamps to index 0, silently handing every instance the
/// batch's first transform.
///
/// One batch can hold at most `MAX_OBJECTS` slots, so that is the window.
/// [`SLOT_BUFFER_BYTES`] adds it as headroom past `MAX_SLOTS` so any
/// in-range `slot_base` can be offset to.
const SLOT_WINDOW_BYTES: u64 = MAX_OBJECTS as u64 * std::mem::size_of::<u32>() as u64;

/// Size of the slot buffer: [`MAX_SLOTS`] usable slots plus one window of
/// headroom, so the highest usable offset still has a full window behind it.
const SLOT_BUFFER_BYTES: u64 =
    MAX_SLOTS as u64 * std::mem::size_of::<u32>() as u64 + SLOT_WINDOW_BYTES;

/// Warns once per process when a frame needs more instance slots than
/// [`MAX_SLOTS`].
///
/// Separate from [`warn_if_truncated`] because that one's threshold is
/// `MAX_OBJECTS`; reusing it here would fire on ordinary frames, since a
/// frame legitimately holds far more slots than objects.
fn warn_if_slots_truncated(wanted: usize) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);

    if wanted <= MAX_SLOTS {
        return;
    }
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!(
        "instance slots: {wanted} exceeds MAX_SLOTS ({MAX_SLOTS}); some objects \
         were not drawn into shadow maps this frame, so shadows on screen are \
         not the shadows the scene calls for.",
    );
}
// view_proj(64) + cascade_view_proj(4*64=256) + cam_pos(12)+time(4) +
// cam_forward(12)+cascade_blend(4) + cascade_splits(16) + cascade_count(4)+pad(12) = 384
const CAMERA_UNIFORM_SIZE: u64 = 512;

/// Per-cascade dynamic-offset stride for `cascade_uniform_buffer`, following
/// the same 256-byte convention as `POINT_SHADOW_STRIDE` (the payload is one
/// 64-byte matrix; 256 satisfies wgpu's minimum uniform offset alignment on
/// every backend).
const CASCADE_STRIDE: u64 = 256;

/// Profiler labels for the directional shadow passes.
///
/// One name per cascade rather than one shared name, so the profiler panel
/// reports what each cascade costs. Reusing a single label across four passes
/// would fold them into one row and make a four-cascade frame look like the
/// one-pass frame it replaced.
///
/// This does spend 4 of [`MAX_TIMED_PASSES`]'s 16 slots where the single
/// directional pass spent 1, leaving 8 rather than 11 for the point-shadow
/// faces that follow. Those were already truncated -- 8 lights x 6 faces is 48
/// passes competing for 11 slots -- so the trade is 3 more untimed point-shadow
/// faces in exchange for per-cascade figures. `next_timed_pass` returns `None`
/// past the cap rather than failing, so the effect is missing rows in the
/// profiler panel, not a broken frame.
const CASCADE_PASS_NAMES: [&str; crate::shadow::MAX_CASCADES] = [
    "directional_shadow_c0",
    "directional_shadow_c1",
    "directional_shadow_c2",
    "directional_shadow_c3",
];
// inv_vp mat4x4<f32> = 64 bytes
const SKY_UNIFORM_SIZE: u64 = 64;
// direction(16) + color(16) + ambient+count(16) + 8×PointLightGpu(48=384) +
// num_spot+pad(16) + 8×SpotLightGpu(64=512) = 960
// `pub(crate)`: the froxel injection pass binds this same buffer, and its own
// layout has to declare the identical `min_binding_size`.
pub(crate) const LIGHT_UNIFORM_SIZE: u64 = 960;
// The IBL flags took two of the three spare floats in that `num_spot+pad(16)`
// block rather than growing the struct, so this must still hold. It is also
// the layout's `min_binding_size`, so a mismatch would be a bind group
// validation failure at runtime rather than here.
const _: () = assert!(
    std::mem::size_of::<LightUniformData>() as u64 == LIGHT_UNIFORM_SIZE,
    "LightUniformData must stay exactly LIGHT_UNIFORM_SIZE bytes"
);
// Vertex stride: position(12) + color(12) + normal(12) + uv(8) + uv2(8) +
// tangent(16) = 68 bytes, asserted where `Vertex` is defined.
use crate::mesh::VERTEX_STRIDE;
/// Edge length of one directional shadow cascade, in texels.
///
/// 1024 across [`crate::shadow::MAX_CASCADES`] layers is 4 x 1024 x 1024 x 4
/// bytes of Depth32Float -- exactly the 16 MiB the single 2048-square map cost
/// before cascades. **The total is deliberately unchanged.**
///
/// That is not a free choice, it is the one two of the three reference engines
/// make: Unity's shadow atlas and Godot's `directional_shadow_size` are both a
/// fixed total divided among the cascades, while Unreal allocates each cascade
/// at full resolution. Keeping the total fixed still buys the near field a
/// large density win, because the near cascade covers a few units instead of
/// the whole shadow distance.
///
/// It was first written as 2048 per cascade, which is 67 MiB. Raising it back
/// is a VRAM decision, not a tuning knob.
///
/// (Concurrent GPU tests on this machine do fail intermittently with "Not
/// enough memory left", in a different test each run. That was initially read
/// as evidence for this constant, but `master` reproduces it without cascades
/// at all, so it is a pre-existing limit of the test environment and *not* a
/// reason for the number chosen here. The reason is the engine precedent
/// above.)
///
/// `pub(crate)` because [`crate::shadow`] fits the light's frustum to the
/// camera and snaps it to whole texels of *this* texture. A second copy of the
/// number over there would not fail loudly when the two drifted apart — the
/// shadows would quietly start shimmering again.
pub(crate) const SHADOW_MAP_SIZE: u32 = 1024;
/// Deliberately much smaller than `SHADOW_MAP_SIZE` — at this size, 48 layers
/// (`MAX_POINT_LIGHTS` * 6 faces) of `R32Float` is ~48 MiB; at 2048 it would be
/// ~768 MiB, unreasonable for a secondary shadow feature.
const POINT_SHADOW_MAP_SIZE: u32 = 512;
/// Per-face dynamic-offset stride for `point_shadow_uniform_buffer`, mirroring
/// `MODEL_STRIDE`'s 256-byte convention (`PointShadowUniformData` is 80 bytes;
/// 256 satisfies wgpu's minimum uniform buffer offset alignment on every backend).
const POINT_SHADOW_STRIDE: u64 = 256;

/// Edge length, in texels, of one cube face of a probe capture.
///
/// Deliberately tiny. The capture's entire purpose is to be reduced to nine
/// SH coefficients immediately afterward, and an L2 expansion cannot represent
/// anything finer than a very broad lobe -- every texel above this resolution
/// is work whose result is thrown away by the projection. 16x16x6 is already
/// 1536 samples per probe, far more than nine coefficients need.
const PROBE_FACE_SIZE: u32 = 16;
/// Per-face dynamic-offset stride for `probe_capture_uniform_buffer`, same
/// 256-byte convention as `MODEL_STRIDE` and `POINT_SHADOW_STRIDE`
/// (`ProbeCaptureUniformData` is 240 bytes).
const PROBE_CAPTURE_STRIDE: u64 = 256;
/// The first point-light face's slot of `clip_view_buffer`: before it, one
/// slot per slot of `cascade_uniform_buffer` (the cascades, then the spot and
/// rect layers), at the same index, so a shadow pass's clip view is found
/// where its cascade uniform is.
const CLIP_VIEW_POINT_BASE: usize = crate::shadow::MAX_CASCADES + crate::spot_shadow::SHADOW_LAYERS;
/// Every slot of `clip_view_buffer`: the cascade buffer's, then six faces per
/// point light, in the order of `point_shadow_uniform_buffer`.
const CLIP_VIEW_SLOTS: usize = CLIP_VIEW_POINT_BASE + MAX_POINT_LIGHTS * 6;
/// Far plane of each probe capture frustum. A probe integrates the whole
/// sphere around it, so this is "how far away scene geometry still counts",
/// not a light range -- generous, because a wall that falls outside it simply
/// vanishes from the probe and its colour never bleeds.
const PROBE_CAPTURE_RANGE: f32 = 200.0;
/// Colour format of the probe capture target. HDR, like the main scene buffer:
/// probe radiance is pre-tonemap and routinely exceeds 1.0, and clipping it to
/// 8-bit here would quietly cap how much light a probe can carry.
const PROBE_CAPTURE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
/// Bytes of [`ProbeGridHeader`]: the part of `ProbeGrid` in [`MESH_WGSL`]
/// before its runtime-sized `coeffs` array.
pub(crate) const PROBE_GRID_HEADER_SIZE: u64 = 64;
/// Bytes of one probe's coefficients: nine `vec4<f32>`.
pub(crate) const PROBE_COEFFS_SIZE: u64 = (crate::sh::SH_COEFF_COUNT * 16) as u64;
/// Bytes of one probe's distance moments: 16 x 16 octahedral texels as two
/// f16 each, four to a `vec4`, each `vec4` written by one thread.
pub(crate) const PROBE_MOMENTS_SIZE: u64 = 64 * 16;
/// Bytes of one probe's relocation entry: where it moved to (`OFFSETS_BASE`
/// in `realtime_gi`'s shader).
pub(crate) const PROBE_OFFSET_SIZE: u64 = 16;
/// A brick's entries: the minimum corner, the size, and the 64 probe indices
/// four to an entry.
pub(crate) const PROBE_BRICK_ENTRIES: u64 = 2 + 64 / 4;

/// Where everything is in the probe buffer of `capacity` probes a half, in
/// `vec4` entries after the header -- the CPU's copy of what
/// `realtime_gi::probe_grid_wgsl` computes from the header's `capacity` (the
/// two are held together by the GPU tests at more than one capacity).
///
/// Two halves of SH (a baked volume uses the first; a realtime one
/// alternates, `crate::realtime_gi`), two halves of every probe's distance
/// moments, two of its relocation offsets; then an adaptive volume's tables
/// (`bsengine_bake::probe_bricks`), one copy written by the CPU when its
/// layout changes -- per probe its position and spacing, the brick tree's
/// nodes (a group replaces one leaf with 27, so under twice the bricks), and
/// the bricks. A buffer holds `capacity / 8` bricks.
///
/// It starts at [`bsengine_core::MAX_PROBES`] (9.7 MiB, whatever the scene)
/// and grows, doubling, when an adaptive layout needs more
/// (`WgpuSurface::grow_probe_buffer`), up to
/// [`bsengine_core::MAX_ADAPTIVE_PROBES`]; it never shrinks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProbeGridLayout {
    pub(crate) capacity: u64,
}

impl ProbeGridLayout {
    pub(crate) const DEFAULT: Self = Self {
        capacity: bsengine_core::MAX_PROBES as u64,
    };

    /// The smallest layout -- a power of two, at least the default -- that
    /// holds `probes` probes, or the largest there is.
    pub(crate) fn for_probes(probes: usize) -> Self {
        let n = probes
            .max(bsengine_core::MAX_PROBES)
            .next_power_of_two()
            .min(bsengine_core::MAX_ADAPTIVE_PROBES);
        Self { capacity: n as u64 }
    }

    pub(crate) fn moments_base(self) -> u64 {
        2 * 9 * self.capacity
    }
    pub(crate) fn offsets_base(self) -> u64 {
        self.moments_base() + 2 * (PROBE_MOMENTS_SIZE / 16) * self.capacity
    }
    pub(crate) fn positions_base(self) -> u64 {
        self.offsets_base() + 2 * (PROBE_OFFSET_SIZE / 16) * self.capacity
    }
    pub(crate) fn nodes_base(self) -> u64 {
        self.positions_base() + 2 * self.capacity
    }
    pub(crate) fn max_bricks(self) -> u64 {
        self.capacity / 8
    }
    pub(crate) fn max_nodes(self) -> u64 {
        2 * self.max_bricks()
    }
    pub(crate) fn bricks_base(self) -> u64 {
        self.nodes_base() + self.max_nodes() / 4
    }
    /// The whole buffer, header included, in bytes.
    pub(crate) fn size(self) -> u64 {
        PROBE_GRID_HEADER_SIZE + (self.bricks_base() + PROBE_BRICK_ENTRIES * self.max_bricks()) * 16
    }
}

/// The header of `ProbeGrid` in [`MESH_WGSL`]; the coefficients follow it in
/// the same buffer, written separately (see [`WgpuSurface::bake_probes`]) so
/// that no 576 KiB struct is ever built on a stack.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct ProbeGridHeader {
    /// World-space minimum corner of the volume.
    pub(crate) origin: [f32; 3],
    /// Nonzero when probe GI should be sampled at all. Zero is what a scene
    /// with no volume uploads: a bind group layout is fixed at creation, so
    /// the binding cannot simply be skipped.
    pub(crate) enabled: u32,
    /// World-space size of the volume (full extent, not half).
    pub(crate) extent: [f32; 3],
    /// Bit 0: the distance moments are filled, so shading weighs probes by
    /// visibility (a realtime volume; a baked one has none). Bit 1: the
    /// probes are an adaptive volume's bricks, found through the tables at
    /// [`ProbeGridLayout::positions_base`] on.
    pub(crate) flags: u32,
    /// Probes per axis, on the grid's lattice points; for an adaptive
    /// volume, its top-level bricks per axis.
    pub(crate) resolution: [u32; 3],
    /// The half to shade with, as a probe index: 0 or `capacity`.
    pub(crate) coeff_offset: u32,
    /// Probes per half: [`ProbeGridLayout::capacity`] of the buffer this
    /// header is in. Every header written says it, or the shader finds its
    /// tables in the wrong place.
    pub(crate) capacity: u32,
    pub(crate) _pad: [u32; 3],
}

// The coefficients are written at this offset, and the shader reads them from
// the end of its header: a header that grew on one side only would leave the
// shader reading the volume's bounds out of coefficient data.
const _: () = assert!(
    std::mem::size_of::<ProbeGridHeader>() as u64 == PROBE_GRID_HEADER_SIZE,
    "ProbeGridHeader must stay exactly PROBE_GRID_HEADER_SIZE bytes"
);

/// What [`WgpuSurface::read_probe_grid`] read: the header's fields, and nine
/// coefficients per probe of the half shading reads.
#[doc(hidden)]
pub struct ProbeGridReadback {
    pub enabled: u32,
    pub origin: [f32; 3],
    pub extent: [f32; 3],
    pub resolution: [u32; 3],
    pub coeffs: Vec<[[f32; 4]; crate::sh::SH_COEFF_COUNT]>,
    /// Per probe of the same half: `xyz` where relocation moved it from its
    /// lattice point (`w` unused) -- by the update, or by the bake for baked
    /// bricks. All zero for a grid baked by capture.
    pub offsets: Vec<[f32; 4]>,
    /// Per probe of the same half: its 256 moment texels, as packed
    /// (`pack2x16float`, the mean in the low half).
    pub moments: Vec<Vec<u32>>,
}

/// The world-space box and grid one probe bake was performed for.
///
/// [`WgpuSurface::render_frame`] takes this per frame and re-bakes only when it
/// differs from the last bake, which is what turns "bake once after load" into
/// a rule the render system can enforce without a second ECS system or any
/// `Added`/`Changed` bookkeeping.
///
/// It describes the **volume**, not the scene inside it. Moving a wall after
/// load does not re-bake, and the floor keeps the colour the wall used to
/// bleed onto it -- the accepted cost of baking once rather than every frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeVolumeParams {
    /// World-space minimum corner of the box.
    pub origin: Vec3,
    /// World-space size of the box (full extent, not half).
    pub extent: Vec3,
    /// Probes per axis, already through
    /// [`bsengine_core::LightProbeVolume::clamped_resolution`].
    pub resolution: [u32; 3],
}

/// Where [`WgpuSurface::capture_cube_faces`] renders to, and how.
/// A terrain chunk as the probe captures draw it: its mesh, the model-buffer
/// slot `render_frame` wrote its matrix into (`terrain_plan`) and its layer
/// group (`terrain_bind_groups`) -- what the opaque pass draws it with.
#[derive(Clone, Copy)]
struct TerrainCapture<'a> {
    mesh_id: u64,
    slot: usize,
    group: &'a wgpu::BindGroup,
}

struct CubeCaptureTarget<'a> {
    /// Six layers per captured position.
    texture: &'a wgpu::Texture,
    /// Depth for one face at the texture's size, cleared per face.
    depth_view: &'a wgpu::TextureView,
    /// The mesh pipeline; its front face must match `flip_y`.
    pipeline: &'a wgpu::RenderPipeline,
    /// The terrain's, the same way (`TERRAIN_CAPTURE_WGSL`).
    terrain_pipeline: &'a wgpu::RenderPipeline,
    /// Lay the faces out in the hardware cube convention.
    flip_y: bool,
}

/// One reflection probe as [`WgpuSurface::render_frame`] receives it: where
/// its capture is taken and the box it governs.
///
/// Captured whole under the same rule as [`ProbeVolumeParams`]: when the list
/// of these differs from the last capture, not when the scene inside changes.
/// A `realtime` one is also captured again, a face a frame, all the time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReflectionProbeParams {
    /// World-space capture position and box centre.
    pub center: Vec3,
    /// World-space half-size of the box.
    pub half_extents: Vec3,
    /// Whether reflections are box-projected onto the box's walls.
    pub box_projection: bool,
    /// Brightness multiplier on the reflection.
    pub intensity: f32,
    /// Kept up to date (`bsengine_core::ProbeUpdate::Realtime`): captured
    /// again one cube face a frame, and filtered into its slot once all six
    /// are in.
    pub realtime: bool,
    /// How far in from the box's faces the probe fades out, in world units
    /// (`bsengine_core::ReflectionProbe::blend_distance`); 0 is a hard edge.
    pub blend_distance: f32,
}

/// Where the realtime reflection refresh is: the probe slot being captured
/// again, and the face it captures next.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ReflectionRefresh {
    slot: usize,
    face: usize,
}

/// Side of one captured reflection-probe face, and of each face of the
/// prefiltered cube it becomes. The same size as the sky's prefiltered map
/// ([`crate::ibl::PREFILTER_CUBE_SIZE`]), because the capture *is* fed to that
/// same prefilter and copied mip for mip into the probe's slot.
const REFLECTION_FACE_SIZE: u32 = crate::ibl::PREFILTER_CUBE_SIZE;

/// Mirrors the WGSL `ReflectionProbeEntry`: two vec3 + scalar rows and the
/// blend distance's, 48 bytes.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ReflectionProbeEntryData {
    center: [f32; 3],
    intensity: f32,
    half_extents: [f32; 3],
    box_projection: u32,
    /// `[blend_distance, 0, 0, 0]`.
    blend: [f32; 4],
}

/// Mirrors the WGSL `ReflectionProbeUniform`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ReflectionProbeUniformData {
    count: u32,
    max_mip: f32,
    _pad: [u32; 2],
    entries: [ReflectionProbeEntryData; bsengine_core::MAX_REFLECTION_PROBES],
}

/// World positions of one volume's probes, in the order the scene shader
/// indexes them: x fastest, then y, then z.
///
/// The first probe on each axis sits exactly on the box's minimum face and the
/// last exactly on its maximum face. Trilinear interpolation is defined by the
/// eight *corners* of a cell, so lattice-point placement is what makes the
/// interpolation well-formed; probes at cell centres would leave the outer
/// half-cell of the volume extrapolating instead.
fn probe_positions(params: &ProbeVolumeParams) -> Vec<Vec3> {
    let [rx, ry, rz] = params.resolution;
    let mut out = Vec::with_capacity((rx * ry * rz) as usize);
    // `clamped_resolution` guarantees at least 2 per axis; a single probe on an
    // axis has no cell to span, so it sits on the minimum face.
    let t = |i: u32, r: u32| {
        if r <= 1 {
            0.0
        } else {
            i as f32 / (r - 1) as f32
        }
    };
    for z in 0..rz {
        for y in 0..ry {
            for x in 0..rx {
                out.push(params.origin + params.extent * Vec3::new(t(x, rx), t(y, ry), t(z, rz)));
            }
        }
    }
    out
}

/// An IEEE half float's bits as an `f32`, for [`WgpuSurface::read_velocity`].
fn f16_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = ((bits >> 10) & 0x1f) as i32;
    let mantissa = (bits & 0x3ff) as f32;
    match exponent {
        0 => sign * mantissa * 2f32.powi(-24),
        31 if mantissa == 0.0 => sign * f32::INFINITY,
        31 => f32::NAN,
        e => sign * (1.0 + mantissa / 1024.0) * 2f32.powi(e - 15),
    }
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct CameraUniformData {
    view_proj: [[f32; 4]; 4],
    /// One view-projection per cascade. Always `MAX_CASCADES` entries, of
    /// which `cascade_count` are live — a uniform array has to be a fixed
    /// size, and the shader clamps its layer index to the live count.
    cascade_view_proj: [[[f32; 4]; 4]; crate::shadow::MAX_CASCADES],
    cam_pos: [f32; 3],
    /// Seconds elapsed since app startup — was an unused padding field
    /// (`cam_pos: vec3<f32>` needs 16-byte alignment; this fills the
    /// remaining 4 bytes), now exposed to shaders as `camera.time`.
    time: f32,
    /// The camera's forward axis, so the fragment stage can measure depth
    /// along the axis the cascades were sliced along. Radial distance from
    /// `cam_pos` would disagree at the screen edges.
    cam_forward: [f32; 3],
    /// Width of the cross-fade at each cascade boundary, as a fraction of
    /// that cascade's far distance. Zero is a hard switch.
    cascade_blend: f32,
    /// Far distance of each cascade. Entries past `cascade_count` are set
    /// beyond any reachable depth so the shader's comparison chain falls
    /// through to the last live cascade without needing to know the count.
    cascade_splits: [f32; 4],
    cascade_count: u32,
    /// 0 hard, 1 soft: `ShadowSettings::soft`, read by `shadow_filtered`.
    /// In what was the first padding word, so every other WGSL copy of this
    /// struct -- which do not name it -- keeps its layout.
    shadow_filter: u32,
    _pad: [u32; 2],
    /// This frame's view-projection without the TAA jitter, and last
    /// frame's (also unjittered): the velocity output measures motion
    /// between the two. See `MESH_WGSL`'s `SceneOut::velocity`.
    unjittered_view_proj: [[f32; 4]; 4],
    prev_view_proj: [[f32; 4]; 4],
}

/// One cascade's light matrix, bound per shadow pass through a dynamic offset.
///
/// Separate from [`CameraUniformData`] because the shadow pass needs to be told
/// *which* cascade it is rendering, and a pass cannot index an array by
/// anything but a binding offset.
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct CascadeUniformData {
    light_view_proj: [[f32; 4]; 4],
}

/// Material parameters uploaded per draw call.
///
/// `Copy`, so a lit custom shader's GI layer can carry the material it is
/// drawn with (`realtime_gi::GiLit`) as the draw calls do.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaterialParams {
    /// 0 = fully dielectric, 1 = fully metallic, PBR-style.
    pub metallic: f32,
    /// Surface microfacet roughness, 0 = mirror-smooth, 1 = fully rough.
    pub roughness: f32,
    /// Self-illumination color added regardless of lighting.
    pub emissive: Vec3,
    /// Base albedo color multiplied with the surface texture (if any).
    pub base_color: Vec3,
    /// 1.0 = opaque. Below that the draw leaves the opaque pass for the sorted
    /// transparent one.
    pub opacity: f32,
    /// Below this alpha (the albedo texture's alpha times `opacity`) a pixel
    /// is clipped: no colour, no depth. 0 is off. `Material::alpha_cutoff`.
    pub alpha_cutoff: f32,
    /// The baked lightmap this draw is lit from, if any. It replaces the
    /// diffuse ambient/IBL/probe term; a texture that is not on the GPU yet
    /// is no lightmap, so the draw shades as it would without one.
    pub lightmap: Option<crate::lightmap::LightmapParams>,
    /// The tangent-space normal map, by registry id, uploaded linear. `None`,
    /// or an id not on the GPU yet, shades with the vertex normal.
    pub normal_texture: Option<u64>,
    /// How far the map's x and y tilt the normal: glTF's
    /// `normalTexture.scale`, 1 as authored.
    pub normal_scale: f32,
    /// Occlusion, roughness and metallic in R, G and B (glTF's packing), by
    /// registry id, uploaded linear. G and B scale `roughness` and
    /// `metallic`; R darkens the indirect light by `occlusion_strength`.
    pub orm_texture: Option<u64>,
    /// How much the ORM map's R darkens the indirect light: glTF's
    /// `occlusionTexture.strength`, 1 as authored, 0 for a map whose R is
    /// not occlusion.
    pub occlusion_strength: f32,
    /// The emitted colour's texture (sRGB), multiplying `emissive`.
    pub emissive_texture: Option<u64>,
}

impl Default for MaterialParams {
    fn default() -> Self {
        Self {
            metallic: 0.0,
            roughness: 0.5,
            emissive: Vec3::ZERO,
            base_color: Vec3::ONE,
            opacity: 1.0,
            alpha_cutoff: 0.0,
            lightmap: None,
            normal_texture: None,
            normal_scale: 1.0,
            orm_texture: None,
            occlusion_strength: 1.0,
            emissive_texture: None,
        }
    }
}

/// How many of a frame's draws each kind of material map reached
/// ([`WgpuSurface::mapped_draws`]).
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MappedDraws {
    /// Normal maps.
    pub normal: u32,
    /// ORM maps.
    pub orm: u32,
    /// Emissive maps.
    pub emissive: u32,
}

/// The textures a draw's material group 3 holds: the draw's albedo id (the
/// draw call's third field) and its material's maps.
fn material_texture_ids(
    albedo: Option<u64>,
    mat: &MaterialParams,
) -> crate::material_textures::MaterialTextureIds {
    crate::material_textures::MaterialTextureIds {
        albedo,
        normal: mat.normal_texture,
        orm: mat.orm_texture,
        emissive: mat.emissive_texture,
    }
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct ModelUniformData {
    model: [[f32; 4]; 4],
    metallic: f32,
    roughness: f32,
    /// `MaterialParams::alpha_cutoff`. Was `_pad0`: the slot was free, so
    /// the clip threshold costs the uniform nothing.
    alpha_cutoff: f32,
    _pad1: f32,
    emissive: [f32; 3],
    _pad2: f32,
    base_color: [f32; 3],
    // Was `_pad3`. The slot the padding occupied is exactly where opacity
    // belongs, so carrying it costs nothing in size or alignment.
    opacity: f32,
    /// Last frame's model matrix, for the velocity output: the same as
    /// `model` for anything that did not move. Fits inside `MODEL_STRIDE`
    /// (112 + 64 of its 256 bytes), so the buffer does not grow.
    prev_model: [[f32; 4]; 4],
    /// `[scale_x, scale_y, offset_x, offset_y]` of this object's rectangle of
    /// its lightmap layer; read as `uv2 * scale + offset`.
    lightmap_scale_offset: [f32; 4],
    /// Which lightmap atlas layer this object reads, `-1.0` for none (the
    /// shader's "no lightmap"). 208 of `MODEL_STRIDE`'s 256 bytes.
    lightmap_layer: f32,
    /// [`MaterialParams::normal_scale`], or 0 for "no normal map" -- the
    /// first of what were three floats of padding, so the struct is the
    /// same size and the instanced shadow shaders' view (`lightmap_layer`
    /// as a `vec4`) still lines up.
    normal_scale: f32,
    /// [`MaterialParams::occlusion_strength`], the second of those floats.
    occlusion_strength: f32,
    /// 1 when the lightmap is directional -- its directions are in the atlas
    /// `MAX_LIGHTMAPS` layers above -- 0 otherwise: the last of them.
    lightmap_directional: f32,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct PointShadowUniformData {
    view_proj: [[f32; 4]; 4],
    light_pos: [f32; 3],
    _pad: f32,
}

/// One probe capture face's camera, addressed by dynamic offset. Mirrors
/// `CaptureUniform` in [`PROBE_CAPTURE_WGSL`] and [`PROBE_CAPTURE_SKY_WGSL`].
#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct ProbeCaptureUniformData {
    view_proj: [[f32; 4]; 4],
    light_view_proj: [[f32; 4]; 4],
    /// Rotation-only inverse of `view_proj`, for the sky background.
    inv_view_proj: [[f32; 4]; 4],
    /// The probe's world position, which is this capture's eye point.
    probe_pos: [f32; 3],
    /// Which shadow-map layer this capture samples. A probe has no camera to
    /// measure a cascade split along, so the CPU nominates one.
    cascade_layer: u32,
    /// The face's view direction: a lit custom shader's `camera.cam_forward`.
    face_forward: [f32; 3],
    /// The frame's `camera.time`, for a lit custom shader's `surface`.
    time: f32,
    /// The point light whose cube face this view is, for a lit custom
    /// shader's clipped caster (`clip_view_buffer`); zero for a capture.
    light_pos: [f32; 3],
    _light_pad: f32,
}

// The dynamic offset of face `n` is `n * PROBE_CAPTURE_STRIDE`, so a struct
// larger than the stride would have consecutive faces overwriting each other's
// tails -- silently, and only for the faces after the first.
const _: () = assert!(
    std::mem::size_of::<ProbeCaptureUniformData>() as u64 <= PROBE_CAPTURE_STRIDE,
    "ProbeCaptureUniformData must fit within PROBE_CAPTURE_STRIDE"
);

/// A single point light entry for the GPU buffer.
#[derive(Clone, Debug)]
pub struct PointLightEntry {
    /// World-space position of the light.
    pub position: Vec3,
    /// Light color (linear RGB, unclamped so intensity can exceed 1.0 per channel).
    pub color: Vec3,
    /// Brightness multiplier applied to `color`.
    pub intensity: f32,
    /// Distance at which the light's contribution falls off to zero.
    pub range: f32,
    /// The light's rotation: which way its cookie faces.
    pub rotation: glam::Quat,
    /// The registry id of the texture wrapped around the light (see
    /// `crate::cookie`), or `None` for a plain light.
    pub cookie: Option<u64>,
    /// Its direct light is in the lightmaps (`LightBakeMode::Baked`): a
    /// lightmapped draw skips it, everything else is lit by it as usual.
    pub baked: bool,
}

/// A single spot light entry for the GPU buffer.
#[derive(Clone, Debug)]
pub struct SpotLightEntry {
    /// World-space position of the light.
    pub position: Vec3,
    /// World-space direction the cone points toward.
    pub direction: Vec3,
    /// Light color (linear RGB, unclamped so intensity can exceed 1.0 per channel).
    pub color: Vec3,
    /// Brightness multiplier applied to `color`.
    pub intensity: f32,
    /// Distance at which the light's contribution falls off to zero.
    pub range: f32,
    /// Half-angle (radians) of the cone's fully-lit inner core.
    pub inner_angle: f32,
    /// Half-angle (radians) of the cone's outer falloff edge.
    pub outer_angle: f32,
    /// The light's local +X in world space: which way is "right" in its
    /// cookie. Only its component perpendicular to `direction` matters.
    pub right: Vec3,
    /// The registry id of the texture projected through the cone (see
    /// `crate::cookie`), or `None` for a plain cone.
    pub cookie: Option<u64>,
    /// Whether the cookie is an IES profile's panorama, read by direction
    /// round the light rather than projected through the cone
    /// (`crate::cookie::PROFILE_LAYER_OFFSET`).
    pub cookie_is_profile: bool,
    /// Whether it casts a shadow (`SpotLight::shadows`).
    pub shadows: bool,
    /// Its direct light is in the lightmaps (`LightBakeMode::Baked`): a
    /// lightmapped draw skips it, everything else is lit by it as usual.
    pub baked: bool,
}

/// Light parameters passed per frame.
pub struct LightData {
    /// Directional (sun) light's world-space direction.
    pub direction: Vec3,
    /// Directional (sun) light's color.
    pub color: Vec3,
    /// Flat ambient light added to every surface regardless of direction.
    pub ambient: Vec3,
    /// Active point lights this frame (uploaded up to a fixed GPU-side cap).
    pub point_lights: Vec<PointLightEntry>,
    /// Active spot lights this frame (uploaded up to a fixed GPU-side cap).
    pub spot_lights: Vec<SpotLightEntry>,
    /// Active rect lights this frame (the first
    /// [`crate::area_light::MAX_RECT_LIGHTS`] are shaded).
    pub rect_lights: Vec<crate::area_light::RectLightEntry>,
    /// The sun's direct light is in the lightmaps (`LightBakeMode::Baked`):
    /// lightmapped draws skip it.
    pub sun_baked: bool,
}

impl Default for LightData {
    fn default() -> Self {
        Self {
            direction: Vec3::new(-0.4, -0.8, -0.4).normalize(),
            color: Vec3::ONE,
            ambient: Vec3::splat(0.15),
            point_lights: Vec::new(),
            spot_lights: Vec::new(),
            rect_lights: Vec::new(),
            sun_baked: false,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct PointLightGpu {
    position: [f32; 3],
    /// What were this struct's four padding floats carry the cookie, so
    /// `LIGHT_UNIFORM_SIZE` stays 960: the atlas layer (-1 for none), and
    /// the light's rotation as a quaternion whose `w` the shader recovers
    /// as the positive root (`point_cookie_rotation` makes it positive).
    cookie_layer: f32,
    color: [f32; 3],
    intensity: f32,
    range: f32,
    cookie_qx: f32,
    cookie_qy: f32,
    cookie_qz: f32,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct SpotLightGpu {
    position: [f32; 3],
    /// What were two of this struct's padding floats carry the cookie, so
    /// `LIGHT_UNIFORM_SIZE` stays 960: the roll that rebuilds the light's
    /// right axis from `cookie::cookie_basis`, and the atlas layer.
    cookie_roll: f32,
    direction: [f32; 3],
    inner_cos: f32,
    color: [f32; 3],
    outer_cos: f32,
    intensity: f32,
    range: f32,
    /// -1.0 for no cookie: the shader's test, not an index.
    cookie_layer: f32,
    // Layer of the light's shadow map (`spot_shadow`), or -1.0 for none.
    shadow_layer: f32,
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct LightUniformData {
    direction: [f32; 3],
    /// Non-zero when the sun is baked (`LightData::sun_baked`). Took
    /// `_pad0`'s slot; 4 bytes either way, so `LIGHT_UNIFORM_SIZE` holds.
    sun_baked: u32,
    color: [f32; 3],
    /// Bit `i` set when point light `i` is baked. Took `_pad1`'s slot: eight
    /// lights, eight bits.
    point_baked_mask: u32,
    ambient: [f32; 3],
    num_point_lights: u32,
    point_lights: [PointLightGpu; 8],
    num_spot_lights: u32,
    /// Non-zero when `WgpuSurface::ibl` holds maps for the current skybox.
    /// Zero makes the shader fall back to the flat `ambient * albedo` term,
    /// which is why the IBL bindings can be dummies without changing a pixel.
    ///
    /// Took `_pad2`'s slot, and a `u32` is the same 4 bytes that `f32` was, so
    /// `LIGHT_UNIFORM_SIZE` is still 960.
    ibl_enabled: u32,
    /// Highest mip index of the prefiltered specular cube, i.e. the mip the
    /// shader samples at `roughness == 1`. Took `_pad3`'s slot.
    ibl_max_mip: f32,
    /// Bit `j` set when spot light `j` is baked. Took `_pad4`'s slot.
    spot_baked_mask: u32,
    spot_lights: [SpotLightGpu; 8],
}

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
struct SkyUniformData {
    inv_vp: [[f32; 4]; 4],
}

struct SkyboxState {
    pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// The pipeline for a multisampled pass (`None` where the adapter
    /// cannot).
    pipeline_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    uniform_buffer: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
    texture_bg: wgpu::BindGroup,
    _texture: crate::profiler::TrackedTexture,
    _sampler: wgpu::Sampler,
}

/// Maps our windowing-layer key codes to egui's key enum, for the subset
/// egui's TextEdit/DragValue widgets actually need (arrows, editing keys,
/// alphanumerics for shortcuts). Modifier keys (Ctrl/Shift/Alt) are not
/// mapped here — they're carried on `Modifiers` instead, matching egui's
/// convention of not treating them as standalone `Event::Key` presses.
fn map_keycode_to_egui(code: bsengine_input::KeyCode) -> Option<egui::Key> {
    use bsengine_input::KeyCode as K;
    Some(match code {
        K::A => egui::Key::A,
        K::B => egui::Key::B,
        K::C => egui::Key::C,
        K::D => egui::Key::D,
        K::E => egui::Key::E,
        K::F => egui::Key::F,
        K::G => egui::Key::G,
        K::H => egui::Key::H,
        K::I => egui::Key::I,
        K::J => egui::Key::J,
        K::K => egui::Key::K,
        K::L => egui::Key::L,
        K::M => egui::Key::M,
        K::N => egui::Key::N,
        K::O => egui::Key::O,
        K::P => egui::Key::P,
        K::Q => egui::Key::Q,
        K::R => egui::Key::R,
        K::S => egui::Key::S,
        K::T => egui::Key::T,
        K::U => egui::Key::U,
        K::V => egui::Key::V,
        K::W => egui::Key::W,
        K::X => egui::Key::X,
        K::Y => egui::Key::Y,
        K::Z => egui::Key::Z,
        K::Space => egui::Key::Space,
        K::Enter => egui::Key::Enter,
        K::Escape => egui::Key::Escape,
        K::Backspace => egui::Key::Backspace,
        K::Tab => egui::Key::Tab,
        K::Left => egui::Key::ArrowLeft,
        K::Right => egui::Key::ArrowRight,
        K::Up => egui::Key::ArrowUp,
        K::Down => egui::Key::ArrowDown,
        K::Key0 => egui::Key::Num0,
        K::Key1 => egui::Key::Num1,
        K::Key2 => egui::Key::Num2,
        K::Key3 => egui::Key::Num3,
        K::Key4 => egui::Key::Num4,
        K::Key5 => egui::Key::Num5,
        K::Key6 => egui::Key::Num6,
        K::Key7 => egui::Key::Num7,
        K::Key8 => egui::Key::Num8,
        K::Key9 => egui::Key::Num9,
        K::Delete => egui::Key::Delete,
        K::Minus => egui::Key::Minus,
        K::Period => egui::Key::Period,
        K::Comma => egui::Key::Comma,
        K::Home => egui::Key::Home,
        K::End => egui::Key::End,
        K::Equals
        | K::ControlLeft
        | K::ControlRight
        | K::ShiftLeft
        | K::ShiftRight
        | K::AltLeft
        | K::AltRight
        | K::Unknown => return None,
    })
}

/// Applies a TAA sub-pixel jitter to the view-projection used for
/// rasterization, leaving the caller's unjittered matrix alone.
///
/// The offset goes on the **projection's third column** (glam is
/// column-major, so `z_axis.x`/`z_axis.y` are rows 0 and 1 of that column).
/// That is the column the perspective divide scales by `w`, so the resulting
/// NDC shift is the same sub-pixel amount at every depth. Adding the offset to
/// the *combined* view-projection instead would scale it by the world-space z
/// coordinate — a shear, not a sub-pixel nudge.
///
/// `cam_proj` is the projection factor of `view_proj` (every caller builds the
/// latter as `cam_proj * view`), so `cam_proj.inverse() * view_proj` recovers
/// the view matrix to re-compose the jittered projection against.
///
/// A degenerate `cam_proj` returns `view_proj` unchanged rather than a matrix
/// full of NaNs: the editor override hands over an all-zero `editor_proj`
/// until its orbit camera has run once.
fn jittered_view_proj(view_proj: Mat4, cam_proj: Mat4, jitter_clip: (f32, f32)) -> Mat4 {
    if jitter_clip == (0.0, 0.0) || cam_proj.determinant().abs() < f32::EPSILON {
        return view_proj;
    }
    let mut jittered_proj = cam_proj;
    jittered_proj.z_axis.x += jitter_clip.0;
    jittered_proj.z_axis.y += jitter_clip.1;
    jittered_proj * (cam_proj.inverse() * view_proj)
}

/// The camera's near and far clip distances, recovered from its projection.
///
/// The froxel grid slices the range between them, and the apply pass inverts
/// that slicing, so both need the two numbers as scalars. Reading them back out
/// of the same matrix the frame rasterises with -- rather than plumbing
/// `Camera::near`/`far` down as two more parameters -- is what keeps them from
/// ever disagreeing with the depth buffer the apply pass unprojects, including
/// on the editor path where the projection comes from the orbit camera and no
/// `Camera` component is involved at all.
///
/// Unprojecting NDC z of 0 and 1 down the view axis gives them directly: glam's
/// `perspective_rh` writes wgpu's 0..1 depth range, so those are the two clip
/// planes. A degenerate or reversed projection falls back to
/// `Camera::default()`'s planes rather than returning zeros -- the slicing
/// divides by `log(far/near)`, and a zero near would put NaN in every froxel.
fn camera_near_far(cam_proj: Mat4) -> (f32, f32) {
    let fallback = (0.1, 1000.0);
    if cam_proj.determinant().abs() < f32::EPSILON {
        return fallback;
    }
    let inv = cam_proj.inverse();
    let view_depth_at = |ndc_z: f32| {
        let p = inv * glam::Vec4::new(0.0, 0.0, ndc_z, 1.0);
        // View space looks down -Z, so the positive depth is the negated z.
        -(p.z / p.w)
    };
    let near = view_depth_at(0.0);
    let far = view_depth_at(1.0);
    if !near.is_finite() || !far.is_finite() || near <= 0.0 || far <= near {
        return fallback;
    }
    (near, far)
}

/// The `(forward, up)` pair of every cube face, in face order.
///
/// The standard cubemap face orientation convention (+Y/-Y up-vectors on the
/// X/Z faces to avoid a degenerate look-at when looking straight up/down).
///
/// **This is the single authority for the cube-face convention in this file.**
/// [`point_light_face_view_projs`] builds its `look_at_rh` matrices from it,
/// and [`probe_face_texel_direction`] recovers a per-texel direction from it,
/// so the direction a probe attributes a captured texel to cannot drift from
/// the matrix that texel was actually rendered with. Writing a second
/// convention next to this one is how probes end up lit from the wrong side --
/// a bug whose output still looks like plausible lighting.
const CUBE_FACE_DIRS: [(Vec3, Vec3); 6] = [
    (Vec3::X, Vec3::NEG_Y),
    (Vec3::NEG_X, Vec3::NEG_Y),
    (Vec3::Y, Vec3::Z),
    (Vec3::NEG_Y, Vec3::NEG_Z),
    (Vec3::Z, Vec3::NEG_Y),
    (Vec3::NEG_Z, Vec3::NEG_Y),
];

/// The 90-degree square projection every cube face is rendered through.
fn cube_face_projection(range: f32) -> Mat4 {
    Mat4::perspective_rh(std::f32::consts::FRAC_PI_2, 1.0, 0.05, range.max(0.5))
}

/// Computes the 6 face view-projection matrices for a point light's cube shadow
/// map, one per axis-aligned direction, using [`CUBE_FACE_DIRS`].
fn point_light_face_view_projs(position: Vec3, range: f32) -> [Mat4; 6] {
    let proj = cube_face_projection(range);
    CUBE_FACE_DIRS.map(|(dir, up)| proj * Mat4::look_at_rh(position, position + dir, up))
}

/// The rotation-only inverse view-projection of each cube face, which is what
/// an equirectangular skybox lookup needs: dropping the translation leaves a
/// matrix that maps an NDC corner to a *direction*, so the sky stays infinitely
/// far away instead of sliding past the probe.
///
/// Built the same way `bsengine-render`'s `sky_vp_inv` is (strip the
/// translation column, then invert the product), so a probe's captured sky is
/// the same image the camera would see looking that way.
fn probe_face_sky_vp_invs(range: f32) -> [Mat4; 6] {
    let proj = cube_face_projection(range);
    CUBE_FACE_DIRS.map(|(dir, up)| {
        let view = Mat4::look_at_rh(Vec3::ZERO, dir, up);
        let view_rot = Mat4::from_cols(view.x_axis, view.y_axis, view.z_axis, glam::Vec4::W);
        (proj * view_rot).inverse()
    })
}

/// The world-space direction, as seen from the probe, of texel `(x, y)` on
/// cube face `face` of a probe capture.
///
/// Derived from [`CUBE_FACE_DIRS`] and glam's `look_at_rh`, not from a
/// hand-written cube convention. `look_at_rh` builds the basis
/// `f = forward, s = normalize(f x up), u = s x f` and maps a world offset `p`
/// to view space as `(dot(s, p), dot(u, p), dot(-f, p))`. A 90-degree square
/// perspective projects view-space `(vx, vy, vz)` to
/// `ndc = (vx / -vz, vy / -vz)`, so the ray through `ndc` is view-space
/// `(ndc.x, ndc.y, -1)`, which is world-space `f + ndc.x * s + ndc.y * u`.
///
/// `probe_face_texel_direction_matches_the_capture_matrix_ndc` closes that
/// derivation against the real matrices rather than trusting the algebra.
fn probe_face_texel_direction(face: usize, x: u32, y: u32) -> Vec3 {
    let (ndc_x, ndc_y) = probe_face_texel_ndc(x, y);
    let (forward, up) = CUBE_FACE_DIRS[face];
    let s = forward.cross(up).normalize();
    let u = s.cross(forward);
    (forward + s * ndc_x + u * ndc_y).normalize()
}

/// The NDC coordinates of the centre of texel `(x, y)` on a probe capture
/// face. `y` counts down the framebuffer while NDC `y` counts up, hence the
/// flip.
fn probe_face_texel_ndc(x: u32, y: u32) -> (f32, f32) {
    let n = PROBE_FACE_SIZE as f32;
    (
        ((x as f32 + 0.5) / n) * 2.0 - 1.0,
        1.0 - ((y as f32 + 0.5) / n) * 2.0,
    )
}

/// Decodes one IEEE-754 binary16 value, the element type of the `Rgba16Float`
/// probe capture target.
///
/// Hand-rolled because this workspace has no `half` dependency and pulling one
/// in for a dozen lines of bit twiddling is not worth the supply-chain
/// surface. `f16_round_trips_exact_values` and
/// `f16_decodes_subnormals_and_specials` pin the three branches.
fn f16_bits_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0f32 } else { 1.0 };
    let exp = ((bits >> 10) & 0x1f) as i32;
    let frac = (bits & 0x03ff) as f32;
    if exp == 0 {
        // Subnormal (and zero): the value is frac * 2^-24, with no implicit
        // leading 1.
        sign * frac * 2.0f32.powi(-24)
    } else if exp == 0x1f {
        if frac == 0.0 {
            sign * f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        sign * (1.0 + frac / 1024.0) * 2.0f32.powi(exp - 15)
    }
}

/// The solid angle, in steradians, that texel `(x, y)` of a probe capture face
/// subtends at the probe.
///
/// A cube face is a *flat* square held at unit distance, so its texels do not
/// all cover the same slice of the sphere: a corner texel is both further away
/// and seen edge-on. The projected solid angle of the texel at `(u, v)` in
/// `[-1, 1]` is therefore `dA * (1 + u^2 + v^2)^(-3/2)` with `dA = 4 / n^2`.
///
/// The tempting shortcut is a flat `4*PI / (6*n*n)` for every texel. It is
/// wrong in a way that survives eyeballing: it over-weights the face corners
/// (by up to `3^(3/2)`, about 5.2x, at the very corner), which biases every
/// probe's directional terms toward the cube's diagonals.
/// `probe_face_texel_solid_angles_sum_to_the_full_sphere` and
/// `a_corner_texel_covers_less_sky_than_a_centre_texel` pin both properties.
fn probe_face_texel_solid_angle(x: u32, y: u32) -> f32 {
    let n = PROBE_FACE_SIZE as f32;
    let (u, v) = probe_face_texel_ndc(x, y);
    (4.0 / (n * n)) * (1.0 + u * u + v * v).powf(-1.5)
}

/// Everything group 2 ("light") binds, gathered into one struct.
///
/// The group is built twice -- once in the constructor and again every time
/// the skybox changes, since a bind group is immutable and the IBL views it
/// holds are not -- and only the two cube views differ between those calls.
/// Passing nine loose references to a helper twice is exactly how the two
/// call sites would drift apart, so they pass this instead.
struct LightBindings<'a> {
    light_buffer: &'a wgpu::Buffer,
    shadow_sampler: &'a wgpu::Sampler,
    shadow_map_view: &'a wgpu::TextureView,
    point_shadow_sampler: &'a wgpu::Sampler,
    point_shadow_view: &'a wgpu::TextureView,
    ibl_sampler: &'a wgpu::Sampler,
    /// Real irradiance cube, or the 1x1x6 dummy when no skybox is loaded.
    irradiance_view: &'a wgpu::TextureView,
    /// Real prefiltered cube, or that same dummy.
    prefilter_view: &'a wgpu::TextureView,
    brdf_lut_view: &'a wgpu::TextureView,
    /// The baked probe grid. Always present; `enabled` is 0 when no volume
    /// has been baked.
    probe_buffer: &'a wgpu::Buffer,
    /// This frame's decal buffers, colour and normal as one array. Always
    /// present; cleared to "no decals" when the scene has none.
    decal_view: &'a wgpu::TextureView,
    /// This frame's screen-space reflections. Always present; cleared to
    /// "nothing reflected" when the camera has none.
    ssr_view: &'a wgpu::TextureView,
    /// The reflection probes' boxes. Always present; `count` is 0 when none
    /// has been captured.
    reflection_probe_buffer: &'a wgpu::Buffer,
    /// Every reflection probe's prefiltered cube, as one cube array.
    reflection_cubes_view: &'a wgpu::TextureView,
    /// The rect lights (see `crate::area_light`), and the LTC tables and
    /// sampler their shading reads.
    rect_light_buffer: &'a wgpu::Buffer,
    ltc: &'a crate::area_light::LtcTables,
    /// The spot lights' cookie atlas and sampler.
    cookies: &'a crate::cookie::CookieAtlas,
    /// The baked lightmaps' array. Bound only in the group 2 the mesh
    /// pipelines use, not the terrain's (`create_light_bind_group`).
    lightmaps: &'a crate::lightmap::LightmapAtlas,
    /// The spot lights' shadow maps, as an array, and their matrices.
    spot_shadow_view: &'a wgpu::TextureView,
    spot_shadow_buffer: &'a wgpu::Buffer,
}

/// Builds the light bind group. The single place the group-2 binding numbers
/// appear on the Rust side, so a skybox load cannot bind them differently from
/// how construction did.
fn create_light_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    bindings: &LightBindings,
) -> wgpu::BindGroup {
    let mut entries = vec![
        wgpu::BindGroupEntry {
            binding: 0,
            resource: bindings.light_buffer.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 1,
            resource: wgpu::BindingResource::Sampler(bindings.shadow_sampler),
        },
        wgpu::BindGroupEntry {
            binding: 2,
            resource: wgpu::BindingResource::TextureView(bindings.shadow_map_view),
        },
        wgpu::BindGroupEntry {
            binding: 3,
            resource: wgpu::BindingResource::Sampler(bindings.point_shadow_sampler),
        },
        wgpu::BindGroupEntry {
            binding: 4,
            resource: wgpu::BindingResource::TextureView(bindings.point_shadow_view),
        },
        wgpu::BindGroupEntry {
            binding: 5,
            resource: wgpu::BindingResource::TextureView(bindings.irradiance_view),
        },
        wgpu::BindGroupEntry {
            binding: 6,
            resource: wgpu::BindingResource::TextureView(bindings.prefilter_view),
        },
        wgpu::BindGroupEntry {
            binding: 7,
            resource: wgpu::BindingResource::TextureView(bindings.brdf_lut_view),
        },
        wgpu::BindGroupEntry {
            binding: 8,
            resource: wgpu::BindingResource::Sampler(bindings.ibl_sampler),
        },
        wgpu::BindGroupEntry {
            binding: 9,
            resource: bindings.probe_buffer.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 10,
            resource: wgpu::BindingResource::TextureView(bindings.decal_view),
        },
        wgpu::BindGroupEntry {
            binding: 11,
            resource: wgpu::BindingResource::TextureView(bindings.ssr_view),
        },
        wgpu::BindGroupEntry {
            binding: 12,
            resource: bindings.reflection_probe_buffer.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 13,
            resource: wgpu::BindingResource::TextureView(bindings.reflection_cubes_view),
        },
        wgpu::BindGroupEntry {
            binding: 14,
            resource: bindings.rect_light_buffer.as_entire_binding(),
        },
        wgpu::BindGroupEntry {
            binding: 15,
            resource: wgpu::BindingResource::TextureView(&bindings.ltc.view),
        },
        wgpu::BindGroupEntry {
            binding: 17,
            resource: wgpu::BindingResource::Sampler(&bindings.ltc.sampler),
        },
        wgpu::BindGroupEntry {
            binding: 18,
            resource: wgpu::BindingResource::TextureView(&bindings.cookies.array_view),
        },
        wgpu::BindGroupEntry {
            binding: 19,
            resource: wgpu::BindingResource::Sampler(&bindings.cookies.sampler),
        },
        wgpu::BindGroupEntry {
            binding: 20,
            resource: wgpu::BindingResource::TextureView(bindings.spot_shadow_view),
        },
        wgpu::BindGroupEntry {
            binding: 21,
            resource: bindings.spot_shadow_buffer.as_entire_binding(),
        },
    ];
    entries.push(wgpu::BindGroupEntry {
        binding: LIGHTMAP_BINDING,
        resource: wgpu::BindingResource::TextureView(&bindings.lightmaps.array_view),
    });
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("light bg"),
        layout,
        entries: &entries,
    })
}

/// Group 2's layout: everything the lighting shaders read. A function, not
/// an inline array, so `every_pipeline_fits_webgpus_sampled_texture_limit`
/// can count what a pipeline built on it binds. `cube_arrays` is
/// `RenderCaps::cube_arrays`: how binding 13, the reflection probes' faces,
/// is viewed (`reflection_view_dimension`).
fn light_bgl_entries(cube_arrays: bool) -> Vec<wgpu::BindGroupLayoutEntry> {
    vec![
        wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(LIGHT_UNIFORM_SIZE),
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 1,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Comparison),
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Depth,
                // An array since cascades: one layer per cascade. The
                // layout has to say so as well as the shader, or bind
                // time fails with a dimension mismatch.
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::NonFiltering),
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        // 5/6/7/8 are the IBL maps and their sampler. A layout is
        // fixed at creation, so these entries exist even in scenes
        // that never load a skybox; the dummies bound in that case
        // are never sampled, because `ibl_enabled` is 0.
        wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::Cube,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 6,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::Cube,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 7,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 8,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
        // 9 is the baked probe grid. Like the IBL entries above it is
        // present in every scene, including the many with no probe
        // volume; those upload `enabled: 0` and zeroed coefficients.
        // Binding 3 is the only other free slot and is taken by the
        // point shadow sampler, which no shader declares.
        wgpu::BindGroupLayoutEntry {
            binding: 9,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                // The header and one probe: the least a grid can be read as.
                min_binding_size: wgpu::BufferSize::new(PROBE_GRID_HEADER_SIZE + PROBE_COEFFS_SIZE),
            },
            count: None,
        },
        // 10 is the decal buffers -- colour and normal, one texture of two
        // layers -- which the mesh shader folds into its albedo and normal
        // before lighting. It rides in this group rather than its own
        // because the group is already per-pass state, and because the
        // probe-capture pipeline shares this layout while its shader never
        // declares this binding -- which is exactly what keeps decals out of
        // baked probes. (11 was the normal buffer, a texture of its own
        // until the two became one array: the sampled texture it freed is
        // the one screen-space reflections are read through.)
        wgpu::BindGroupLayoutEntry {
            binding: 10,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        // 11 is the screen-space reflections, traced before the opaque pass
        // and read at each fragment's own pixel: the share of its specular
        // environment the screen found, which it takes in place of the
        // probes' and the sky's (`post_process::trace_ssr`).
        wgpu::BindGroupLayoutEntry {
            binding: 11,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        },
        // 12 and 13 are the reflection probes: their boxes, and their
        // prefiltered cubes as one cube array (or, without cube arrays,
        // their faces as one 2D array: `REFLECTION_FACES_WGSL`). In this
        // group, like the light probes at 9, so the capture pipeline --
        // which shares the layout but never declares them -- cannot
        // reflect its own earlier captures back into a new one.
        wgpu::BindGroupLayoutEntry {
            binding: 12,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 13,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: reflection_view_dimension(cube_arrays),
                multisampled: false,
            },
            count: None,
        },
        // 14 to 17 are the rect lights: their uniform, the two LTC
        // tables and the bilinear sampler that reads them. Declared by
        // the mesh and terrain shaders only; the probe capture shares
        // this layout and does not light probes with them.
        wgpu::BindGroupLayoutEntry {
            binding: 14,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        // Both LTC tables, as one two-layer array: see `LtcTables`
        // for why one texture. 16 is free.
        wgpu::BindGroupLayoutEntry {
            binding: 15,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 17,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
        // 18-19: the spot lights' cookie atlas and its sampler (see
        // `crate::cookie`). Declared by every shader that lights with
        // spot lights, the probe capture included: a probe baked
        // under a cookied light must see the cookie's shadow.
        wgpu::BindGroupLayoutEntry {
            binding: 18,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 19,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
        // 20-21: the spot lights' shadow maps and their matrices (see
        // `crate::spot_shadow`), read through binding 1's comparison
        // sampler.
        wgpu::BindGroupLayoutEntry {
            binding: 20,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Depth,
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
        wgpu::BindGroupLayoutEntry {
            binding: 21,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        // 22: the baked lightmaps (see `crate::lightmap`), read through the
        // cookie atlas's sampler at binding 19.
        wgpu::BindGroupLayoutEntry {
            binding: LIGHTMAP_BINDING,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2Array,
                multisampled: false,
            },
            count: None,
        },
    ]
}

/// The binding of the lightmap array in group 2.
const LIGHTMAP_BINDING: u32 = 22;
/// The terrain's group 3: the layers' colours as one array (0), the weight
/// texture (1), the clamping sampler the weights are read through (2), the
/// layers' normal maps as one array (3), which layers have a normal map and
/// which an ORM map (4), the layers' ORM maps as one array (5), and the
/// repeating sampler every layer is read through (6). Arrays
/// rather than a texture per layer for the sixteen-texture limit; see
/// `terrain_layers`. A function for the same test as [`light_bgl_entries`].
fn terrain_texture_bgl_entries() -> Vec<wgpu::BindGroupLayoutEntry> {
    let texture = |binding, view_dimension| wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension,
            multisampled: false,
        },
        count: None,
    };
    vec![
        texture(0, wgpu::TextureViewDimension::D2Array),
        texture(1, wgpu::TextureViewDimension::D2),
        wgpu::BindGroupLayoutEntry {
            binding: 2,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
        texture(3, wgpu::TextureViewDimension::D2Array),
        wgpu::BindGroupLayoutEntry {
            binding: 4,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        },
        texture(5, wgpu::TextureViewDimension::D2Array),
        wgpu::BindGroupLayoutEntry {
            binding: 6,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
            count: None,
        },
    ]
}

/// One terrain chunk to draw. Every texture is a `GpuTextureRegistry` id.
#[derive(Clone, Copy, Debug)]
pub struct TerrainDrawCall {
    /// The chunk's mesh.
    pub mesh_id: u64,
    /// Its model matrix.
    pub model: Mat4,
    /// The four layers' colours.
    pub layers: [u64; 4],
    /// The splat weights, one channel per layer.
    pub weight: u64,
    /// The four layers' normal maps; `None` draws a layer flat.
    pub normals: [Option<u64>; 4],
    /// The four layers' ORM maps (occlusion, roughness, metallic in R, G, B,
    /// as glTF packs them); `None` gives a layer the terrain's own roughness
    /// and metallic, and no occlusion.
    pub orms: [Option<u64>; 4],
    /// The baked lightmap the chunk is lit from, if its terrain has one:
    /// the whole terrain's rectangle, which the chunk's `uv2` (its place on
    /// the terrain) reads its own part of. `None` lights it as before --
    /// probes, IBL and every light, baked or not.
    pub lightmap: Option<crate::lightmap::LightmapParams>,
}

impl TerrainDrawCall {
    /// A chunk with neither normal nor ORM maps.
    pub fn new(mesh_id: u64, model: Mat4, layers: [u64; 4], weight: u64) -> Self {
        Self {
            mesh_id,
            model,
            layers,
            weight,
            normals: [None; 4],
            orms: [None; 4],
            lightmap: None,
        }
    }

    /// The same chunk with these layer normal maps.
    pub fn with_normals(mut self, normals: [Option<u64>; 4]) -> Self {
        self.normals = normals;
        self
    }

    /// The same chunk with these layer ORM maps.
    pub fn with_orms(mut self, orms: [Option<u64>; 4]) -> Self {
        self.orms = orms;
        self
    }

    /// The same chunk lit from this lightmap, or from none.
    pub fn with_lightmap(mut self, lightmap: Option<crate::lightmap::LightmapParams>) -> Self {
        self.lightmap = lightmap;
        self
    }
}

/// `TerrainLayers` in [`TERRAIN_WGSL`]: per layer, 1.0 when it has a normal
/// map and 0.0 when it has none.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct TerrainLayersUniform {
    has_normal: [f32; 4],
    has_orm: [f32; 4],
}

const MESH_VERTEX_BUFFER: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
    array_stride: VERTEX_STRIDE,
    step_mode: wgpu::VertexStepMode::Vertex,
    attributes: &MESH_VERTEX_ATTRIBUTES,
};

/// The vertex buffers of every pipeline on `MESH_WGSL`'s `vs_main`. Slot 1 is
/// the same vertices as they were last frame, of which only the position is
/// read (`prev_pos`, for the velocity). See `PREVIOUS_POSITION_ATTRIBUTE`.
const MESH_VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
    Some(MESH_VERTEX_BUFFER),
    Some(wgpu::VertexBufferLayout {
        array_stride: VERTEX_STRIDE,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &PREVIOUS_POSITION_ATTRIBUTE,
    }),
];

const MESH_PRIMITIVE: wgpu::PrimitiveState = wgpu::PrimitiveState {
    topology: wgpu::PrimitiveTopology::TriangleList,
    strip_index_format: None,
    front_face: wgpu::FrontFace::Ccw,
    cull_mode: Some(wgpu::Face::Back),
    unclipped_depth: false,
    polygon_mode: wgpu::PolygonMode::Fill,
    conservative: false,
};

/// The reflections' prepass, for the standard material and for a lit custom
/// shader's `module`. These descriptions are functions so that the two cannot
/// drift: a lit custom surface is drawn by the pipeline the standard one is,
/// but for the module.
fn ssr_normal_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &MESH_VERTEX_BUFFERS,
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_ssr_normal"),
            targets: &[
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::NORMAL_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::VELOCITY_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
            ],
            compilation_options: Default::default(),
        }),
        primitive: MESH_PRIMITIVE,
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            // On the depth prepass's depth, unwritten: the nearest surface
            // at each pixel is the one whose normal is kept.
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::LessEqual),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// A probe capture's pipeline: the scene drawn from a probe into one face of
/// its capture (`PROBE_CAPTURE_FORMAT`), with the opaque mesh pipeline's
/// culling and depth rules -- a probe should see the scene the camera sees.
/// `front_face` is `Cw` for a reflection capture, whose clip-space Y flip
/// mirrors every triangle (see where `reflection_capture_pipeline` is
/// built). One description for the material's and the terrain's captures,
/// light probe and reflection probe alike, so the four cannot drift.
///
/// Only the first vertex buffer: `vs_capture` reads no last-frame position.
fn capture_pipeline_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
    front_face: wgpu::FrontFace,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_capture"),
            buffers: &MESH_VERTEX_BUFFERS[..1],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_capture"),
            targets: &[Some(wgpu::ColorTargetState {
                format: PROBE_CAPTURE_FORMAT,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: Some(wgpu::Face::Back),
            front_face,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// A lit custom shader's albedo into its mesh's uvs ([`gi_albedo_lit_wgsl`]),
/// from the capture `module` and `layout`, as `gi_albedo` draws a terrain
/// chunk's mix: into a layer of its array (its format), with no depth -- a
/// mesh whose uvs overlap keeps whichever triangle came last -- and no
/// culling, as a triangle laid out by its uvs faces either way.
fn gi_albedo_lit_desc<'a>(
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some("lit custom gi albedo pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_gi_albedo"),
            buffers: &MESH_VERTEX_BUFFERS[..1],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_gi_albedo"),
            targets: &[
                Some(wgpu::ColorTargetState {
                    format: crate::gi_albedo::GI_ALBEDO_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                Some(wgpu::ColorTargetState {
                    format: crate::gi_albedo::GI_EMISSION_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
            ],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// [`opaque_mesh_desc`] for a draw with an `alpha_cutoff` in a multisampled
/// pass: `fs_main_coverage`, with its alpha deciding the samples covered
/// (alpha-to-coverage). A pipeline of its own because an opaque draw with no
/// cutoff must not be thinned by its alpha: a texture's alpha below 1 means
/// nothing there, and would dither the surface away.
fn coverage_mesh_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    let mut desc = crate::msaa::multisampled(&opaque_mesh_desc(label, module, layout));
    desc.multisample.alpha_to_coverage_enabled = true;
    if let Some(fragment) = &mut desc.fragment {
        fragment.entry_point = Some("fs_main_coverage");
    }
    desc
}

/// The depth prepass for a draw with an `alpha_cutoff`: the depth-only
/// prepass's vertex stage (`vs_main`, both vertex buffers) and depth state,
/// plus `fragment` to drop what is clipped -- `fs_depth_clip` for the
/// standard material, `fs_depth_clip_surface` for a lit custom shader's
/// `module`. One description for both, so the two cannot drift from each
/// other; `depth_prepass_desc` is the same but for the fragment stage.
fn depth_clip_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
    fragment: &'a str,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &MESH_VERTEX_BUFFERS,
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            targets: &[],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: Some(wgpu::Face::Back),
            front_face: wgpu::FrontFace::Ccw,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            // No bias, as the depth-only prepass has none: the decals
            // project onto this depth.
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// The directional (and spot) shadow pass for a caster with an
/// `alpha_cutoff`: the depth-only shadow pipeline's state and bias, so a kept
/// texel's depth is the one that pipeline would have written, plus a
/// fragment stage to drop the rest. For the standard material's
/// `shadow_clip_wgsl` and a lit custom shader's capture module
/// (`shadow_clip_lit_wgsl`) alike, so the two cannot drift.
fn shadow_clip_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
    vertex: &'a str,
    fragment: &'a str,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vertex),
            buffers: &MESH_VERTEX_BUFFERS[..1],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            targets: &[],
            compilation_options: Default::default(),
        }),
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: Some(wgpu::Face::Back),
            front_face: wgpu::FrontFace::Ccw,
            ..Default::default()
        },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: SHADOW_DEPTH_BIAS,
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// The directional and spot shadow pipelines' depth bias: the depth-only
/// one's and the clipping ones' (`shadow_clip_desc`), which must agree or a
/// clipped caster's kept texels would self-shadow differently from an
/// opaque caster's.
const SHADOW_DEPTH_BIAS: wgpu::DepthBiasState = wgpu::DepthBiasState {
    constant: 2,
    slope_scale: 2.0,
    clamp: 0.0,
};

/// The point shadow pass's one target: each texel's distance to the light.
const POINT_SHADOW_TARGETS: [Option<wgpu::ColorTargetState>; 1] = [Some(wgpu::ColorTargetState {
    format: wgpu::TextureFormat::R32Float,
    blend: None,
    write_mask: wgpu::ColorWrites::ALL,
})];

/// [`shadow_clip_desc`]'s counterpart for the point lights' cubes: the point
/// shadow pipeline's state (no bias, the distance target).
fn point_shadow_clip_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
    vertex: &'a str,
    fragment: &'a str,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fragment),
            targets: &POINT_SHADOW_TARGETS,
            compilation_options: Default::default(),
        }),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        ..shadow_clip_desc(label, module, layout, vertex, fragment)
    }
}

/// The opaque pass, for the standard material and a lit custom shader's
/// `module` (see [`ssr_normal_desc`]).
fn opaque_mesh_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &MESH_VERTEX_BUFFERS,
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_main"),
            targets: &[
                // `None`, as every other target here: the same pixels as
                // `REPLACE`, and wgpu compares the two as different blend
                // states -- which asks for independent blending, and GLES 3.1
                // has none, so with `REPLACE` this pipeline was invalid there
                // (`gles_gate`).
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::HDR_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                // The screen-space normal SSR traces along.
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::NORMAL_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                // How far each surface moved on screen since last frame,
                // for TAA and motion blur.
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::VELOCITY_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                // The GI albedo and the indirect light this pass applied,
                // for screen-space GI to replace (`post_process::GI_*`).
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::GI_INDIRECT_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
                Some(wgpu::ColorTargetState {
                    format: crate::post_process::GI_ALBEDO_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                }),
            ],
            compilation_options: Default::default(),
        }),
        primitive: MESH_PRIMITIVE,
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// The transparent pass's one target: the scene colour, blended. Its pass
/// has nothing else attached (see the transparent pass in `render_frame`):
/// a pane of glass writes no normal (a reflection traced from it would
/// replace what is *behind* it, the one thing it is there to show), no
/// velocity (as Unity and Unreal leave translucency out of the velocity
/// buffer: the pixel keeps the motion of the opaque surface behind the
/// glass, which is what TAA sees there) and no GI inputs. `fs_main` still
/// writes all five locations; wgpu ignores those without a target.
///
/// One target rather than five with four masked off: a pipeline whose
/// targets differ in blend state or write mask needs independent blending,
/// which OpenGL ES 3.1 does not have -- and the masked four were attached
/// only to be left alone.
const TRANSPARENT_MESH_TARGETS: [Option<wgpu::ColorTargetState>; 1] =
    [Some(wgpu::ColorTargetState {
        format: crate::post_process::HDR_FORMAT,
        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
        write_mask: wgpu::ColorWrites::ALL,
    })];

/// The transparent pass, for the standard material and a lit custom shader's
/// `module` (see [`ssr_normal_desc`]).
///
/// Same shader, same layout, same vertex format as the opaque pipeline.
/// Exactly two things differ, and both are what drawing transparent geometry
/// means:
///
///   - alpha blending, so what is already in the buffer shows through
///   - depth writes off, so one transparent surface does not stop the one
///     behind it from being drawn
///
/// The depth *test* stays on: transparent geometry behind an opaque wall is
/// still hidden by it.
fn transparent_mesh_desc<'a>(
    label: &'a str,
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &MESH_VERTEX_BUFFERS,
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_main"),
            targets: &TRANSPARENT_MESH_TARGETS,
            compilation_options: Default::default(),
        }),
        primitive: MESH_PRIMITIVE,
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(false),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// An unlit custom shader's one target: the scene colour. It is the
/// author's own WGSL with a single output, so it has nothing to give the
/// normal, velocity or GI targets -- a surface drawn with one reflects into
/// nothing, and is reprojected by the camera, which are limitations to know
/// rather than bugs to chase. WebGPU allows a write only where the shader
/// has an output, and masking the other four off needs independent
/// blending, which OpenGL ES 3.1 does not have; so its opaque draws have a
/// pass of their own with only the colour and depth attached, before the
/// main pass (`render_frame`), and its transparent ones are drawn in the
/// transparent pass, which has only those too.
const UNLIT_CUSTOM_TARGETS: [Option<wgpu::ColorTargetState>; 1] = [Some(wgpu::ColorTargetState {
    format: crate::post_process::HDR_FORMAT,
    blend: Some(wgpu::BlendState::REPLACE),
    write_mask: wgpu::ColorWrites::ALL,
})];

// The mesh pipeline's attributes, all of them: a custom shader that
// declares `@location(5) tangent` (or `@location(4) uv2`) needs the
// layout to offer it, and one that does not is unaffected. This used
// to be its own copy listing locations 0-3, written before the
// lightmap UVs and tangents existed and never updated, so a
// hand-written shader could not read a normal map at all -- pipeline
// creation refused the tangent it asked for.
const UNLIT_CUSTOM_VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 1] =
    [Some(MESH_VERTEX_BUFFER)];

/// An unlit custom shader's pipeline: the author's two stages and one colour.
fn unlit_custom_desc<'a>(
    module: &'a wgpu::ShaderModule,
    layout: &'a wgpu::PipelineLayout,
) -> wgpu::RenderPipelineDescriptor<'a> {
    wgpu::RenderPipelineDescriptor {
        label: Some("custom pipeline"),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some("vs_main"),
            buffers: &UNLIT_CUSTOM_VERTEX_BUFFERS,
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some("fs_main"),
            targets: &UNLIT_CUSTOM_TARGETS,
            compilation_options: Default::default(),
        }),
        primitive: MESH_PRIMITIVE,
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Less),
            stencil: wgpu::StencilState::default(),
            bias: wgpu::DepthBiasState::default(),
        }),
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    }
}

/// What a lit custom shader has beyond an unlit one's opaque pipelines: as it
/// is the standard material but for `surface`, it takes part in the passes the
/// standard material does and an unlit one does not.
#[derive(Clone)]
struct LitCustomPipelines {
    /// Its normal and roughness for the reflections' trace. Reads no lights:
    /// its group 2 is empty, so a `surface` that reads the lighting group is
    /// refused here (`compile_and_store_shader`), as the light it would read is
    /// not this prepass's to give.
    ssr_normal: std::sync::Arc<wgpu::RenderPipeline>,
    /// The depth prepass for its draws with an `alpha_cutoff`, clipped by its
    /// `surface`'s alpha (`fs_depth_clip_surface`), on the reflections'
    /// prepass layout as the standard `depth_clip_pipeline` is.
    depth_clip: std::sync::Arc<wgpu::RenderPipeline>,
    /// The opaque draw with an `alpha_cutoff` under MSAA
    /// ([`coverage_mesh_desc`]); `None` without MSAA support.
    coverage: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    /// Its casters with an `alpha_cutoff` in the directional and spot shadow
    /// passes, then in the point lights' (`shadow_clip_lit_wgsl`), clipped by
    /// its `surface`'s alpha. From the capture's module, so `None` exactly
    /// when `capture` is: such a caster is then clipped by its material's
    /// albedo texture, as every caster was before.
    shadow_clip: Option<[std::sync::Arc<wgpu::RenderPipeline>; 2]>,
    /// For `opacity < 1`, blended and masked as the standard material is.
    transparent: std::sync::Arc<wgpu::RenderPipeline>,
    transparent_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    /// Its `surface` lit by a probe capture ([`PROBE_CAPTURE_LIT_WGSL`]):
    /// the light probes' (`Ccw`) and the reflection probes' (`Cw`, the
    /// flipped faces -- see `reflection_capture_pipeline`). `None` when
    /// the surface names something only the opaque pass has (the velocity
    /// output's `fragment_velocity`, say), which a capture then draws as
    /// the standard material, as every capture did before; the shader
    /// itself is not refused for it, since on screen it is fine. (A surface
    /// reading group 2 -- the lights, the decal buffer -- is refused whole
    /// already, by the reflections' prepass.)
    capture: Option<[std::sync::Arc<wgpu::RenderPipeline>; 2]>,
    /// Its `surface`'s albedo drawn into a mesh's uvs, for the realtime
    /// GI's and the bake's layer of it ([`gi_albedo_lit_wgsl`]): from the
    /// capture's module, so `None` exactly when `capture` is, and the
    /// renderer is then traced and baked as its `Material`.
    gi_albedo: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    /// Which compile of the path this is, from the surface's own count
    /// (`store_custom_pipeline`): a layer drawn from an older one is drawn
    /// again, as a texture's is when its registry generation changes -- a
    /// hot reload of the shader must not leave GI bouncing the old colour.
    generation: u64,
    /// Whether every draw with it is a transparent one, whatever its
    /// material's opacity: the source opened with
    /// `bsengine_shadergraph::LIT_TRANSPARENT_DIRECTIVE`. Kept with the
    /// pipelines rather than read from the path's source each frame, so a
    /// hot reload moves the draws to the other pass on the frame its new
    /// pipelines arrive, not before (while the old ones still draw).
    blends: bool,
}

/// What draws a lit custom shader's layer of `gi_albedo`
/// ([`crate::gi_albedo::LitSurfaces`]) for the realtime GI and the bake: the
/// shader's `LitCustomPipelines::gi_albedo`, bound as a probe capture binds
/// its draw -- group 0 a capture uniform (the frame's time), group 1 the
/// renderer's model and material, group 2 the lights, group 3 its maps --
/// with uniforms of its own, so a layer drawn at any point of the frame
/// reads none of the frame's slots. A layer is drawn once and kept, so the
/// two small buffers it makes are made rarely.
struct LitGiAlbedo<'a> {
    pipelines: &'a std::collections::HashMap<String, LitCustomPipelines>,
    /// Prepared for every lit source before the array updates
    /// (`prepare_lit_gi_groups`): otherwise a renderer the camera culled
    /// this frame would bind the default group and keep its layer white.
    material_textures: &'a crate::material_textures::MaterialTextures,
    textures: Option<&'a crate::texture::GpuTextureRegistry>,
    light_bind_group: &'a wgpu::BindGroup,
    time: f32,
}

impl LitGiAlbedo<'_> {
    fn pipelines_of(&self, shader: u64) -> Option<&LitCustomPipelines> {
        // A handful of shaders: found by key rather than kept in a second
        // map that would have to follow every store and removal.
        self.pipelines
            .iter()
            .find(|(path, _)| crate::realtime_gi::lit_shader_key(path) == shader)
            .map(|(_, l)| l)
    }
}

impl crate::gi_albedo::LitSurfaces for LitGiAlbedo<'_> {
    fn generation(&self, shader: u64) -> Option<u64> {
        let lit = self.pipelines_of(shader)?;
        lit.gi_albedo.as_ref()?;
        Some(lit.generation)
    }

    fn draw(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        lit: &crate::realtime_gi::GiLit,
        mesh: &crate::mesh::GpuMesh,
        model: Mat4,
        target: &wgpu::TextureView,
        emission: &wgpu::TextureView,
    ) -> bool {
        use wgpu::util::DeviceExt;
        let Some(pipeline) = self
            .pipelines_of(lit.shader)
            .and_then(|l| l.gi_albedo.as_ref())
        else {
            return false;
        };
        let m = &lit.material;
        // The capture's camera fields are `fs_gi_albedo`'s to set; the
        // time is the one thing the layer takes from the frame.
        let capture = ProbeCaptureUniformData {
            view_proj: Mat4::IDENTITY.to_cols_array_2d(),
            light_view_proj: Mat4::IDENTITY.to_cols_array_2d(),
            inv_view_proj: Mat4::IDENTITY.to_cols_array_2d(),
            probe_pos: [0.0; 3],
            cascade_layer: 0,
            face_forward: [0.0, 0.0, -1.0],
            time: self.time,
            light_pos: [0.0; 3],
            _light_pad: 0.0,
        };
        // As the opaque pass fills it, but with no lightmap: an albedo is
        // what the light is made from, not lit by it.
        let normal_scale = match m.normal_texture {
            Some(id) if self.textures.is_some_and(|r| r.generation(id).is_some()) => m.normal_scale,
            _ => 0.0,
        };
        let model_data = ModelUniformData {
            model: model.to_cols_array_2d(),
            prev_model: model.to_cols_array_2d(),
            metallic: m.metallic,
            roughness: m.roughness,
            alpha_cutoff: m.alpha_cutoff,
            _pad1: 0.0,
            emissive: m.emissive.to_array(),
            _pad2: 0.0,
            base_color: m.base_color.to_array(),
            opacity: m.opacity,
            lightmap_scale_offset: [1.0, 1.0, 0.0, 0.0],
            lightmap_layer: -1.0,
            normal_scale,
            occlusion_strength: m.occlusion_strength,
            lightmap_directional: 0.0,
        };
        let uniform_group = |group: u32, label: &str, contents: &[u8]| {
            let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some(label),
                contents,
                usage: wgpu::BufferUsages::UNIFORM,
            });
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &pipeline.get_bind_group_layout(group),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            })
        };
        let capture_group =
            uniform_group(0, "lit gi albedo capture", bytemuck::cast_slice(&[capture]));
        let model_group = uniform_group(
            1,
            "lit gi albedo model",
            bytemuck::cast_slice(&[model_data]),
        );
        let material_group = self
            .material_textures
            .group(material_texture_ids(lit.texture, m), self.textures);
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("lit gi albedo"),
            color_attachments: &[target, emission].map(|view| {
                Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })
            }),
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &capture_group, &[0]);
        pass.set_bind_group(1, &model_group, &[0]);
        pass.set_bind_group(2, self.light_bind_group, &[]);
        pass.set_bind_group(3, material_group, &[]);
        pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
        pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
        pass.draw_indexed(0..mesh.index_count, 0, 0..1);
        true
    }
}

/// Everything one custom shader draws with, made together from one module.
#[derive(Clone)]
struct CustomShaderPipelines {
    pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    pipeline_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    lit_pipelines: Option<LitCustomPipelines>,
}

/// What the device said of a custom shader: its pipelines when it accepted
/// them, its message when it did not.
type CustomShaderVerdict = Result<CustomShaderPipelines, String>;

/// A custom shader handed to the device, waiting for its verdict
/// (`WgpuSurface::compile_and_store_shader`). Natively the verdict is a
/// worker thread's, in a browser the page's error-scope promise's; either way
/// it is set exactly once, and [`WgpuSurface::settle_custom_shaders`] picks
/// it up at the start of a frame.
struct PendingCustomShader {
    path: String,
    verdict: std::sync::Arc<std::sync::OnceLock<CustomShaderVerdict>>,
}

/// What a custom shader's pipelines are made from: owned, so the making can
/// happen on a thread of its own.
struct CustomShaderJob {
    device: Arc<wgpu::Device>,
    pipeline_layout: std::sync::Arc<wgpu::PipelineLayout>,
    ssr_normal_layout: std::sync::Arc<wgpu::PipelineLayout>,
    msaa_supported: bool,
    /// The whole source -- for a lit shader, the author's half and the
    /// standard lighting after it.
    wgsl: String,
    lit: bool,
    /// A lit shader opening with `LIT_TRANSPARENT_DIRECTIVE`.
    blends: bool,
    /// For a lit shader whose `surface` also compiles under a probe
    /// capture's shading: that source, and the capture's layout.
    capture: Option<(String, std::sync::Arc<wgpu::PipelineLayout>)>,
    /// The layout of a lit shader's clipped casters' pipelines, made from
    /// the capture's module (`WgpuSurface::shadow_clip_lit_layout`).
    shadow_clip_layout: std::sync::Arc<wgpu::PipelineLayout>,
}

impl CustomShaderJob {
    /// The module and every pipeline the shader draws with.
    ///
    /// Made directly on the device, never through `pipeline_cache`: a custom
    /// shader is the project's source, recompiled on every save, and the
    /// error scope around this is how a rejection is seen -- a cached
    /// pipeline would answer a second compile of a bad source with no error
    /// at all. That goes for the MSAA variant too, which used to go through
    /// `msaa::variant` and come out uncached anyway (its module is not one
    /// the cache made) -- but made *inside* the cache's lock, process-wide,
    /// which off the main thread would hold every other renderer's pipeline
    /// creation for as long as the driver takes over this one.
    fn make(&self) -> CustomShaderPipelines {
        let shader = crate::pipeline_cache::create_shader_module(
            &self.device,
            wgpu::ShaderModuleDescriptor {
                label: Some("custom shader"),
                source: wgpu::ShaderSource::Wgsl(self.wgsl.as_str().into()),
            },
        );
        let make = |desc: &wgpu::RenderPipelineDescriptor| {
            std::sync::Arc::new(crate::pipeline_cache::create_render_pipeline(
                &self.device,
                desc,
            ))
        };
        let make_msaa = |desc: &wgpu::RenderPipelineDescriptor| {
            self.msaa_supported
                .then(|| make(&crate::msaa::multisampled(desc)))
        };
        let pipeline_desc = if self.lit {
            opaque_mesh_desc("lit custom pipeline", &shader, &self.pipeline_layout)
        } else {
            unlit_custom_desc(&shader, &self.pipeline_layout)
        };
        let lit_pipelines = self.lit.then(|| {
            let transparent_desc = transparent_mesh_desc(
                "lit custom transparent pipeline",
                &shader,
                &self.pipeline_layout,
            );
            let from_capture = self.capture.as_ref().map(|(wgsl, layout)| {
                let module = crate::pipeline_cache::create_shader_module(
                    &self.device,
                    wgpu::ShaderModuleDescriptor {
                        label: Some("lit custom capture shader"),
                        source: wgpu::ShaderSource::Wgsl(wgsl.as_str().into()),
                    },
                );
                let capture = [wgpu::FrontFace::Ccw, wgpu::FrontFace::Cw].map(|front_face| {
                    make(&capture_pipeline_desc(
                        "lit custom capture pipeline",
                        &module,
                        layout,
                        front_face,
                    ))
                });
                let shadow_clip = [
                    make(&shadow_clip_desc(
                        "lit custom shadow clip pipeline",
                        &module,
                        &self.shadow_clip_layout,
                        "vs_shadow_clip_lit",
                        "fs_shadow_clip_lit",
                    )),
                    make(&point_shadow_clip_desc(
                        "lit custom point shadow clip pipeline",
                        &module,
                        &self.shadow_clip_layout,
                        "vs_shadow_clip_lit",
                        "fs_point_shadow_clip_lit",
                    )),
                ];
                (
                    capture,
                    make(&gi_albedo_lit_desc(&module, layout)),
                    shadow_clip,
                )
            });
            let (capture, gi_albedo, shadow_clip) = match from_capture {
                Some((c, g, s)) => (Some(c), Some(g), Some(s)),
                None => (None, None, None),
            };
            LitCustomPipelines {
                coverage: self.msaa_supported.then(|| {
                    make(&coverage_mesh_desc(
                        "lit custom coverage pipeline",
                        &shader,
                        &self.pipeline_layout,
                    ))
                }),
                ssr_normal: make(&ssr_normal_desc(
                    "lit custom ssr normal pipeline",
                    &shader,
                    &self.ssr_normal_layout,
                )),
                depth_clip: make(&depth_clip_desc(
                    "lit custom depth clip prepass pipeline",
                    &shader,
                    &self.ssr_normal_layout,
                    "fs_depth_clip_surface",
                )),
                shadow_clip,
                transparent: make(&transparent_desc),
                transparent_msaa: make_msaa(&transparent_desc),
                capture,
                gi_albedo,
                // Stamped when stored (`store_custom_pipeline`).
                generation: 0,
                blends: self.blends,
            }
        });
        CustomShaderPipelines {
            pipeline: make(&pipeline_desc),
            pipeline_msaa: make_msaa(&pipeline_desc),
            lit_pipelines,
        }
    }

    /// [`Self::make`] inside a validation error scope, with the device's
    /// verdict. Native only: there `pop_error_scope`'s future is already
    /// resolved (wgpu-core reports validation errors synchronously into the
    /// error sink and hands back a ready future), so this neither blocks on
    /// the GPU nor needs the device polled. Error scopes are per thread
    /// (wgpu keys them by `ThreadId`), so one opened here on a worker sees
    /// only this shader's errors and none of the frame's.
    #[cfg(not(target_arch = "wasm32"))]
    fn run(&self) -> CustomShaderVerdict {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let made = self.make();
        match pollster::block_on(scope.pop()) {
            None => Ok(made),
            Some(err) => Err(err.to_string()),
        }
    }
}

/// Owns the render output target (a window's swapchain or an offscreen
/// texture), all GPU pipelines/buffers for the main scene and shadow passes,
/// the egui renderer, and per-frame render state.
pub struct WgpuSurface {
    output: crate::output::Output,
    pub(crate) device: Arc<wgpu::Device>,
    pub(crate) queue: Arc<wgpu::Queue>,
    pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    transparent_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// [`Self::pipeline`] and [`Self::transparent_pipeline`] for a
    /// multisampled pass (`None` where the adapter cannot).
    pipeline_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    /// [`Self::pipeline_msaa`] for a draw with an `alpha_cutoff`
    /// ([`coverage_mesh_desc`]).
    coverage_pipeline: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    transparent_pipeline_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    particles: crate::particles::ParticleRenderer,
    /// GPU-simulated emitters' buffers and the compute pass that steps them;
    /// drawn by `particles` in the same pass as the CPU ones.
    gpu_particles: crate::gpu_particles::GpuParticles,
    /// The matrix the depth buffer was last drawn with, for the GPU
    /// particles' depth collision; `None` while the depth buffer holds no
    /// frame -- before the first, and after a resize replaces it with a
    /// cleared one, whose zeros would read as a wall at the near plane.
    particle_depth_view_proj: Option<glam::Mat4>,
    depth_texture: crate::profiler::TrackedTexture,
    depth_view: wgpu::TextureView,
    /// The decal buffer, its pipeline and its box geometry.
    decals: crate::decals::DecalResources,
    /// Depth-only pipeline for the prepass the decal projection needs.
    ///
    /// Uses the mesh shader's own `vs_main` with no fragment stage, so the
    /// depth it writes is bit-for-bit what the opaque pass would compute --
    /// a separate vertex shader could drift from it and the decals would then
    /// project onto geometry that is not quite where it gets drawn.
    depth_prepass_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// [`Self::depth_prepass_pipeline`] for a draw with an `alpha_cutoff`:
    /// the same depth, with the clipped pixels left out (`fs_depth_clip`).
    depth_clip_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// The reflections' prepass: on the depth prepass's depth (`LessEqual`,
    /// not written), the opaque meshes' normals and roughness into
    /// `post_process.ssr_normal_view`. The same `vs_main`, so the same depth.
    ssr_normal_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// Its layout, for a lit custom shader's own (`LitCustomPipelines`).
    ssr_normal_layout: std::sync::Arc<wgpu::PipelineLayout>,
    /// The layout of a lit custom shader's clipped casters' pipelines
    /// (`LitCustomPipelines::shadow_clip`), handed to its compile.
    shadow_clip_lit_layout: std::sync::Arc<wgpu::PipelineLayout>,
    /// Their group 0: one capture uniform per shadow view
    /// ([`CLIP_VIEW_SLOTS`]), the light's matrix and the frame's camera,
    /// staged before the shadow passes when a frame has such a caster.
    clip_view_buffer: wgpu::Buffer,
    clip_view_bind_group: wgpu::BindGroup,
    /// Group 2 of [`Self::ssr_normal_pipeline`]: nothing.
    empty_bind_group: wgpu::BindGroup,
    camera_buffer: wgpu::Buffer,
    camera_bind_group: wgpu::BindGroup,
    model_buffer: wgpu::Buffer,
    /// Per-batch lists of model-buffer slots, read by the instanced
    /// shadow shaders through a dynamic offset.
    slot_buffer: wgpu::Buffer,
    /// The shadow passes' storage-array view of `model_buffer`, plus
    /// `slot_buffer`. Bound once per batch instead of once per object.
    model_storage_bind_group: wgpu::BindGroup,
    model_bind_group: wgpu::BindGroup,
    light_buffer: wgpu::Buffer,
    light_bind_group: wgpu::BindGroup,
    /// Kept because `light_bind_group` is rebuilt whenever the skybox changes:
    /// a bind group is immutable, so swapping the dummy IBL maps for real ones
    /// (or back) means building a new one against this same layout.
    light_bgl: std::sync::Arc<wgpu::BindGroupLayout>,
    _white_texture: crate::profiler::TrackedTexture,
    _sampler: wgpu::Sampler,
    default_texture_bind_group: wgpu::BindGroup,
    /// Group 3 of the mesh pipelines: each draw's material textures, built
    /// and cached per frame (`crate::material_textures`).
    material_textures: crate::material_textures::MaterialTextures,
    /// Draws the last frame shaded with each kind of material map, for
    /// tests: what tells "the material named a map" from "a map reached the
    /// shader".
    mapped_draws: MappedDraws,
    shadow_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// [`Self::shadow_pipeline`] for a caster with an `alpha_cutoff`
    /// (`shadow_clip_wgsl`): directional cascades and spot layers.
    shadow_clip_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    _shadow_map_texture: crate::profiler::TrackedTexture,
    shadow_map_view: wgpu::TextureView,
    /// One single-layer view per cascade, to render into. A render pass
    /// attaches exactly one layer and so cannot use the array view above.
    shadow_cascade_views: Vec<wgpu::TextureView>,
    cascade_uniform_buffer: wgpu::Buffer,
    cascade_bind_group: wgpu::BindGroup,
    // No longer underscore-prefixed: the two shadow samplers and the point
    // shadow array view are read back whenever `light_bind_group` is rebuilt.
    shadow_comparison_sampler: wgpu::Sampler,
    point_shadow_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// [`Self::point_shadow_pipeline`] for a caster with an `alpha_cutoff`.
    point_shadow_clip_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    _point_shadow_color_texture: crate::profiler::TrackedTexture,
    _point_shadow_depth_texture: crate::profiler::TrackedTexture,
    point_shadow_color_full_view: wgpu::TextureView,
    point_shadow_depth_view: wgpu::TextureView,
    point_shadow_sampler: wgpu::Sampler,
    point_shadow_uniform_buffer: wgpu::Buffer,
    point_shadow_bind_group: wgpu::BindGroup,
    /// Probe capture target: one cube face per `(probe, face)` as an array
    /// layer, laid out exactly like `_point_shadow_color_texture`
    /// (`probe * 6 + face`). Underscore-prefixed only in the sense that
    /// nothing samples it in a shader -- `project_captures_to_sh` copies out
    /// of it, which is why it is `COPY_SRC`.
    probe_capture_texture: crate::profiler::TrackedTexture,
    /// One shared depth buffer for the capture, cleared per face, exactly as
    /// the point-shadow pass reuses `point_shadow_depth_view`.
    _probe_capture_depth_texture: crate::profiler::TrackedTexture,
    probe_capture_depth_view: wgpu::TextureView,
    /// Draws scene geometry into a capture face with **direct light only** --
    /// see [`PROBE_CAPTURE_WGSL`] for why that restriction is load-bearing.
    probe_capture_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// Its layout, for a lit custom shader's own capture pipelines
    /// (`LitCustomPipelines::capture`).
    probe_capture_layout: std::sync::Arc<wgpu::PipelineLayout>,
    /// The frame's `elapsed_seconds`, set at the start of `render_frame`:
    /// what a capture hands a lit custom shader as `camera.time`, so a
    /// probe captures an animated surface as it is in the frame that
    /// captures it.
    capture_time: f32,
    /// Fills the rest of a capture face with the skybox, when one is loaded.
    probe_capture_sky_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// Per-face camera for the capture, one `PROBE_CAPTURE_STRIDE` slot per
    /// `(probe, face)`. A capture renders every face inside one command
    /// encoder, and `queue.write_buffer` cannot vary between passes of a
    /// single submission -- the same constraint that gave the point-shadow
    /// pass its own per-face uniform buffer.
    probe_capture_uniform_buffer: wgpu::Buffer,
    probe_capture_bind_group: wgpu::BindGroup,
    /// The baked probe grid the scene shader samples, at group 2 binding 9.
    ///
    /// Bound in every frame, not only when a volume exists: a bind group layout
    /// is fixed at creation, so the no-probe case is expressed as `enabled: 0`
    /// with zeroed coefficients rather than as a missing binding -- the same
    /// arrangement [`Self::dummy_ibl_cube_view`] gives the IBL maps.
    probe_buffer: wgpu::Buffer,
    /// The realtime probe volume's update pass, made the first frame one is
    /// asked for.
    realtime_gi: Option<crate::realtime_gi::RealtimeGi>,
    /// This frame's realtime volume ([`Self::set_realtime_gi`]); taken by
    /// `render_frame`, so a frame that does not set it has none.
    realtime_gi_input: Option<crate::realtime_gi::RealtimeGiInput>,
    /// Whether [`Self::probe_buffer`] holds a realtime volume's grid, which
    /// the baked path must then leave alone.
    realtime_gi_active: bool,
    /// Whether the "realtime GI is not available" warning was given: once,
    /// not every frame a volume asks.
    realtime_gi_unavailable_logged: bool,
    /// The volume [`Self::probe_buffer`]'s contents were baked for, or `None`
    /// when nothing has been baked and the buffer is still the zeroed,
    /// `enabled: 0` one construction wrote.
    ///
    /// Comparing this against each frame's volume is the whole of the
    /// bake-once policy: a bake happens when a volume appears or its own
    /// parameters change, and never otherwise.
    baked_probe_volume: Option<ProbeVolumeParams>,
    /// An adaptive volume's baked probes for the next frames
    /// ([`Self::set_baked_probe_bricks`]), and the ones the buffer holds:
    /// uploaded when the two differ, by `Arc`, and in place of the raster bake
    /// while set.
    baked_bricks: Option<std::sync::Arc<bsengine_bake::probe_bake::BakedProbes>>,
    uploaded_bricks: Option<std::sync::Arc<bsengine_bake::probe_bake::BakedProbes>>,
    /// Whether the frame draws the light probes as spheres
    /// ([`Self::set_show_light_probes`]); kept until changed.
    show_light_probes: bool,
    probe_display: crate::probe_display::ProbeDisplay,
    /// The camera's screen-space GI, or `None` for none
    /// ([`Self::set_ssgi`]); kept until changed.
    ssgi: Option<bsengine_core::ScreenSpaceGlobalIllumination>,
    /// The camera's ray-traced reflections, or `None` for none
    /// ([`Self::set_ray_traced_reflections`]); kept until changed.
    ray_traced_reflections: Option<bsengine_core::RayTracedReflections>,
    /// Their pass, made the first frame they are asked for.
    rt_reflections: Option<crate::rt_reflections::RtReflections>,
    /// Whether "ray-traced reflections need a realtime volume" has been said
    /// (once a surface, not every frame).
    warned_rt_without_gi: bool,
    /// How [`Self::probe_buffer`] is laid out: its capacity, which an adaptive
    /// layout grows ([`Self::grow_probe_buffer`]).
    probe_layout: ProbeGridLayout,
    /// The reflection probes' boxes, bound at group 2 binding 12.
    reflection_probe_buffer: wgpu::Buffer,
    /// The rect lights' uniform, written every frame from `LightData`.
    rect_light_buffer: wgpu::Buffer,
    /// The LTC tables the rect lights' shading reads.
    ltc: crate::area_light::LtcTables,
    /// The spot lights' cookies, redrawn every frame (see `crate::cookie`).
    cookies: crate::cookie::CookieAtlas,
    /// The baked lightmaps' array (`crate::lightmap`).
    lightmaps: crate::lightmap::LightmapAtlas,
    /// The spot lights' shadow maps (see `crate::spot_shadow`): kept alive
    /// for the views.
    _spot_shadow_texture: crate::profiler::TrackedTexture,
    /// All layers, as binding 20 reads them.
    spot_shadow_view: wgpu::TextureView,
    /// One view per layer, to draw into.
    spot_shadow_layer_views: Vec<wgpu::TextureView>,
    /// Every spot shadow's view-projection, binding 21.
    spot_shadow_buffer: wgpu::Buffer,
    /// Every captured reflection probe's prefiltered cube, six layers per
    /// slot, bound as a cube array at binding 13.
    reflection_cubes: crate::profiler::TrackedTexture,
    reflection_cubes_view: wgpu::TextureView,
    /// One probe's six capture faces, re-used for each probe in turn.
    reflection_capture_texture: crate::profiler::TrackedTexture,
    _reflection_capture_depth: crate::profiler::TrackedTexture,
    reflection_capture_depth_view: wgpu::TextureView,
    /// See the comment where it is built: the capture pipeline with its
    /// winding reversed for the clip-space flip.
    reflection_capture_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// The probes [`Self::reflection_cubes`] currently holds, in slot order.
    /// Compared against each frame's list exactly as `baked_probe_volume` is.
    captured_reflection_probes: Vec<ReflectionProbeParams>,
    /// The realtime reflection probes' refresh: which one, which face next.
    /// `None` until a realtime probe is captured, and again after every whole
    /// capture (which reuses the capture cube the refresh fills face by face).
    reflection_refresh: Option<ReflectionRefresh>,
    /// Realtime reflection refreshes finished -- six faces captured and
    /// filtered into a slot -- for tests.
    reflection_refreshes: u32,
    /// Cube-face scene passes encoded by `capture_cube_faces`, by any capture,
    /// for tests: what holds the realtime refresh to its one face a frame. A
    /// refresh that captured all six faces every frame would still filter only
    /// on the sixth and look the same in every pixel -- only the cost differs.
    /// Atomic because the capture takes `&self` and the surface is a Bevy resource.
    cube_face_passes: std::sync::atomic::AtomicU32,
    /// See [`Self::set_vignette`].
    vignette: Option<bsengine_core::Vignette>,
    /// See [`Self::last_color_grading`].
    last_color_grading: Option<bsengine_core::ColorGrading>,
    /// See [`Self::last_soft_shadows`].
    last_soft_shadows: bool,
    /// See [`Self::last_ui_texts`].
    last_ui_texts: Vec<String>,
    /// Layout of the skybox's texture+sampler group. Held here rather than
    /// built inside `set_skybox_from_rgba` because `probe_capture_sky_pipeline`
    /// is built once at construction and has to bind `SkyboxState::texture_bg`
    /// against the very same layout object.
    sky_tex_bgl: std::sync::Arc<wgpu::BindGroupLayout>,
    egui_ctx: egui::Context,
    /// Font family names a widget asked for that the UI's fonts lack, each
    /// warned about once: said every frame it would bury the log.
    warned_font_families: std::collections::BTreeSet<String>,
    egui_renderer: egui_wgpu::Renderer,
    /// egui's handle for each GPU texture a UI image has drawn, keyed by the
    /// registry id.
    ///
    /// Cached because `register_native_texture` allocates a fresh binding every
    /// call: registering per frame would leak one per image per frame, which is
    /// invisible until a long-running scene runs the device out of descriptors.
    ui_texture_ids: std::collections::HashMap<u64, egui::TextureId>,
    skybox: Option<SkyboxState>,
    loaded_skybox_path: Option<String>,
    /// The irradiance and prefiltered specular maps convolved from the current
    /// skybox, or `None` when no skybox is loaded.
    ///
    /// Rebuilt by [`Self::set_skybox_from_rgba`] and dropped by
    /// [`Self::clear_skybox`], because both maps are convolutions of one
    /// specific environment and mean nothing once that environment is gone.
    ibl: Option<crate::ibl::IblMaps>,
    /// The BRDF integration LUT, sampled by `(n_dot_v, roughness)` for the
    /// split-sum approximation's second term.
    ///
    /// Unlike [`Self::ibl`] this is **not** optional and is never rebuilt: it is
    /// a pure function of the BRDF, so one table generated at construction
    /// serves every skybox, and every frame without one. That is also why it
    /// needs no dummy counterpart -- it is bound at group 2 binding 7 in every
    /// frame, skybox or not.
    brdf_lut_view: wgpu::TextureView,
    /// Held only to keep the texture [`Self::brdf_lut_view`] looks at alive --
    /// and counted in the profiler -- for the lifetime of the surface.
    _brdf_lut_texture: crate::profiler::TrackedTexture,
    /// Trilinear clamped sampler for all three IBL bindings.
    ibl_sampler: wgpu::Sampler,
    /// A 1x1x6 black cubemap bound at bindings 5 and 6 whenever [`Self::ibl`]
    /// is `None`.
    ///
    /// A bind group layout is fixed at creation, so the IBL bindings exist in
    /// every scene -- including the many that never load a skybox. Rather than
    /// branch the layout (two layouts means two pipelines and two code paths
    /// that can disagree), those scenes bind this and set `ibl_enabled` to 0,
    /// which stops the shader reading it at all.
    dummy_ibl_cube_view: wgpu::TextureView,
    /// Held only to keep [`Self::dummy_ibl_cube_view`]'s texture alive.
    _dummy_ibl_cube_texture: crate::profiler::TrackedTexture,
    pipeline_layout: std::sync::Arc<wgpu::PipelineLayout>,
    terrain_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    terrain_pipeline_msaa: Option<std::sync::Arc<wgpu::RenderPipeline>>,
    /// The terrain's [`Self::ssr_normal_pipeline`]: its own group 3.
    terrain_ssr_normal_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    /// The terrain's `probe_capture_pipeline` and
    /// `reflection_capture_pipeline` (`TERRAIN_CAPTURE_WGSL`).
    terrain_probe_capture_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    terrain_reflection_capture_pipeline: std::sync::Arc<wgpu::RenderPipeline>,
    terrain_bgl: std::sync::Arc<wgpu::BindGroupLayout>,
    /// What the terrain's layers are read through (`s_layers`): repeating
    /// and trilinear, the way a material texture imported with the default
    /// settings is read (`TextureImportSettings`: linear, repeat, mips).
    terrain_layer_sampler: wgpu::Sampler,
    /// The terrain's layers, each kind as one array (`crate::terrain_layers`).
    terrain_layers: crate::terrain_layers::TerrainLayerArrays,
    /// `TerrainLayersUniform` for each combination of layers with a normal
    /// map and layers with an ORM map, keyed by the two masks
    /// `TerrainLayerArrays::get` returns (normals in the low four bits):
    /// 256 at most, each made the first time it is drawn and kept.
    terrain_layer_flags: std::collections::HashMap<u32, wgpu::Buffer>,
    custom_pipelines: std::collections::HashMap<String, std::sync::Arc<wgpu::RenderPipeline>>,
    /// Each custom shader's multisampled pipeline, alongside.
    custom_pipelines_msaa: std::collections::HashMap<String, std::sync::Arc<wgpu::RenderPipeline>>,
    /// The custom shaders that are lit, by the same path.
    lit_custom_pipelines: std::collections::HashMap<String, LitCustomPipelines>,
    /// Lit shaders stored so far, each stamping its `LitCustomPipelines::generation`.
    lit_shader_compiles: u64,
    /// Custom shaders whose device verdict has not arrived: see
    /// [`Self::compile_and_store_shader`] and
    /// [`Self::settle_custom_shaders`].
    pending_custom_shaders: Vec<PendingCustomShader>,
    post_process: crate::post_process::PostProcessState,
    start_time: bsengine_core::clock::Instant,
    dock_state: Option<egui_dock::DockState<String>>,
    last_saved_layout_json: Option<String>,
    /// When true, `render_frame` and `PostProcessState::apply` still clear
    /// the shadow map / bloom / SSAO render targets to their neutral values
    /// every frame, but skip the expensive shading work that writes anything
    /// else into them — CI's headless E2E replays are the one caller that
    /// needs this; see the design doc for why it must be clear-only, not a
    /// bare skip.
    fast_render: bool,
    /// What the adapter this renderer's device came from offers, set where the
    /// renderer made its own device (empty on the tests' shared one). On D3D12
    /// it is where the shader compiler shows: shader model 6's features exist
    /// only under DXC (see [`Self::adapter_features`]).
    adapter_features: wgpu::Features,
    /// That adapter's backend, likewise (`None` on the shared device).
    adapter_backend: Option<wgpu::Backend>,
    /// Whether the adapter this device came from supports
    /// `wgpu::Features::TIMESTAMP_QUERY`. Set once at construction; every
    /// other `timestamp_*` field is `Some` iff this is `true`.
    timestamp_supported: bool,
    /// Whether this adapter can read storage buffers in the vertex
    /// stage, and therefore whether the shadow passes batch their draws
    /// instead of issuing one per object.
    instancing_supported: bool,
    /// What the adapter can do that this renderer adapts to; decided once,
    /// when the device was made. See [`RenderCaps`].
    caps: RenderCaps,
    /// GPU timestamp query set `render_frame` writes begin/end pass
    /// boundaries into, when `timestamp_supported`.
    timestamp_query_set: Option<wgpu::QuerySet>,
    /// Resolve target for `timestamp_query_set` -- a query set's raw results
    /// can only be resolved into a buffer with `QUERY_RESOLVE` usage, which
    /// cannot be combined with `MAP_READ` on this adapter (no
    /// `MAPPABLE_PRIMARY_BUFFERS`), so resolving and CPU-reading are two
    /// buffers, not one.
    timestamp_resolve_buffer: Option<wgpu::Buffer>,
    /// `MAP_READ`-capable copies of `timestamp_resolve_buffer`, a ring of
    /// [`TIMESTAMP_READBACK_RING`], read back on the CPU a few frames after
    /// they were written; see [`TimestampReadback`]. Empty without
    /// timestamp support.
    timestamp_readbacks: Vec<TimestampReadback>,
    /// The ring slot the next frame's timestamps are copied into.
    timestamp_next_slot: usize,
    /// The newest pass timings read back so far -- what each frame's
    /// `FrameStats::gpu_pass_times_ms` reports, from a frame
    /// `TIMESTAMP_READBACK_RING - 1` or so frames ago.
    latest_gpu_pass_times: Vec<crate::profiler::PassTiming>,
    /// The frame number [`Self::latest_gpu_pass_times`] came from.
    latest_gpu_pass_frame: Option<u64>,
    /// Frames rendered, to tell which ready readback is the newest.
    timestamp_frame: u64,
    /// Rolling history of completed frames' stats, shared with
    /// `ProfilerPanel` and headless/MCP queries via
    /// [`Self::frame_stats_history`].
    frame_stats_history:
        std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<crate::profiler::FrameStats>>>,
    /// The previous frame's **unjittered** view-projection, which the TAA
    /// resolve reprojects through to find where this frame's pixel sat in the
    /// image it is blending against.
    ///
    /// Deliberately unjittered: the jitter exists only to move the
    /// rasterization sample point inside a pixel, so reprojecting with it
    /// would chase the jitter instead of the camera and the accumulation
    /// would never converge.
    ///
    /// Updated at the end of every `render_frame`, whether or not TAA is
    /// enabled, so enabling it mid-run reprojects against the frame that
    /// actually preceded it rather than an arbitrarily old one.
    prev_unjittered_view_proj: Mat4,
    /// The previous frame's camera position, stored alongside
    /// [`Self::prev_unjittered_view_proj`] and updated with it.
    ///
    /// The froxel fog's temporal accumulation needs it: reprojecting a world
    /// position into the previous frame's volume means measuring its depth along
    /// a ray from where the camera *was*, and a matrix alone does not hand that
    /// back without an extra inverse-transform.
    prev_camera_pos: Vec3,
    /// Whether this adapter can multisample every geometry-pass target 4x
    /// (see `request_device`). Without it MSAA stays off, whatever is asked.
    msaa_supported: bool,
    /// HDR display output, when the output is a float target and it was asked
    /// for (`Self::new_with_hdr`); `None` is SDR.
    hdr_output: Option<bsengine_core::HdrOutputSettings>,
    /// Under HDR output, the layer the UI is drawn into and laid over the
    /// frame at paper white (`crate::hdr_output`).
    ui_layer: Option<crate::hdr_output::UiLayer>,
    /// Under HDR10 output, the scRGB frame the post-process chain writes and
    /// the pass that encodes it into the PQ swapchain (`crate::hdr_output`);
    /// `None` under scRGB output, whose swapchain is that frame, and in SDR.
    pq_output: Option<crate::hdr_output::PqOutput>,
    /// For an output that cannot encode sRGB (`Output::needs_srgb_encode`):
    /// the sRGB frame every pass draws into and the pass that encodes it into
    /// the output (`crate::srgb_encode`). `None` for every other output.
    srgb_encode: Option<crate::srgb_encode::SrgbEncode>,
    /// Under HDR output, where SDR white and the peak are -- the project's
    /// settings filled in from the display (`crate::hdr_output::resolve_hdr_levels`).
    hdr_levels: Option<crate::hdr_output::HdrLevels>,
    /// The adapter a windowed HDR renderer asks the display's levels through
    /// on a resize (`Self::refresh_hdr_levels`); `None` otherwise.
    display_adapter: Option<wgpu::Adapter>,
    /// The sample count the geometry passes draw with: 1 (off) or
    /// [`crate::msaa::MSAA_SAMPLES`]. Set by [`Self::set_msaa`].
    msaa_samples: u32,
    /// The multisampled targets, made on first use at the current size and
    /// dropped on resize.
    msaa_targets: Option<crate::msaa::MsaaTargets>,
    /// The depth resolve: the multisampled depth to `depth_view`, which every
    /// post pass reads.
    depth_resolve: crate::msaa::DepthResolve,
}

/// The UI renderer's options: no MSAA, no depth, no dithering -- what
/// `egui_wgpu::Renderer::new` was given positionally before it took options.
fn egui_renderer_options() -> egui_wgpu::RendererOptions {
    egui_wgpu::RendererOptions {
        msaa_samples: 1,
        depth_stencil_format: None,
        dithering: false,
        ..Default::default()
    }
}

/// Every instance this renderer makes, from
/// [`bsengine_bake::shader_compiler::instance_descriptor`]: every backend, and
/// D3D12 shaders through DXC where its libraries are found (FXC otherwise).
/// Which compiler that came to is logged, once a process -- a player's machine
/// on FXC is waiting far longer for its GI pipelines than it needs to, and
/// this line is how a report would show it.
///
/// Public, with [`pick_adapter`], for the other crates' tests that need a
/// device of their own: one they made with a bare instance and the first
/// adapter ignored `WGPU_BACKEND` and `WGPU_ADAPTER_NAME`, so a run pinned to
/// a GPU ran those tests on another one and said nothing about it.
pub fn new_instance() -> wgpu::Instance {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    let descriptor = bsengine_bake::shader_compiler::instance_descriptor();
    if cfg!(windows) {
        LOGGED.call_once(|| match &descriptor.backend_options.dx12.shader_compiler {
            wgpu::Dx12Compiler::StaticDxc => {
                tracing::info!("D3D12 shaders compile with DXC, linked into this executable")
            }
            wgpu::Dx12Compiler::DynamicDxc { dxc_path } => {
                tracing::info!(
                    "D3D12 shaders compile with DXC from {dxc_path} (WGPU_DX12_COMPILER)"
                )
            }
            wgpu::Dx12Compiler::Auto => {
                tracing::info!("D3D12 shaders compile with whichever compiler wgpu finds")
            }
            wgpu::Dx12Compiler::Fxc => tracing::warn!(
                "D3D12 shaders compile with FXC: {} -- pipelines take several times longer \
                 to build",
                if bsengine_bake::shader_compiler::STATIC_DXC {
                    "WGPU_DX12_COMPILER asked for it"
                } else {
                    "this build has no DXC linked in (Windows on ARM64, or not MSVC)"
                }
            ),
        });
    }
    wgpu::Instance::new(descriptor)
}

/// [`new_instance`] limited to `backends` (and to `WGPU_BACKEND`'s, if set:
/// an instance with neither has no adapter, which is the honest answer).
#[cfg(target_os = "android")]
fn new_instance_for(backends: wgpu::Backends) -> wgpu::Instance {
    let mut descriptor = bsengine_bake::shader_compiler::instance_descriptor();
    descriptor.backends &= backends;
    wgpu::Instance::new(descriptor)
}

/// The wgpu backends an Android window tries, in `apis`' order: one each,
/// never together (see `WgpuSurface::android_device` for why).
#[cfg_attr(not(any(test, target_os = "android")), allow(dead_code))]
fn backends_for(apis: &bsengine_core::GraphicsApis) -> Vec<wgpu::Backends> {
    apis.0
        .iter()
        .map(|api| match api {
            bsengine_core::GraphicsApi::Vulkan => wgpu::Backends::VULKAN,
            bsengine_core::GraphicsApi::Gles => wgpu::Backends::GL,
        })
        .collect()
}

/// The adapter the renderer draws on: the one `WGPU_ADAPTER_NAME` names (by
/// part of its name, any case, as wgpu's examples read it), else what wgpu
/// prefers -- with a surface, one that can present on it. "Microsoft Basic
/// Render Driver" is D3D12's WARP, the software adapter Windows CI has and
/// nothing else: what its timings and its failures can only be reproduced on.
///
/// A name no adapter has is an error naming the ones there are, not a fall
/// back to another GPU: a run pinned to one would otherwise pass on a
/// different one.
pub async fn pick_adapter(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    let name = std::env::var("WGPU_ADAPTER_NAME").ok();
    adapter_named(instance, compatible_surface, name.as_deref()).await
}

async fn adapter_named(
    instance: &wgpu::Instance,
    compatible_surface: Option<&wgpu::Surface<'_>>,
    name: Option<&str>,
) -> Result<wgpu::Adapter, String> {
    let adapter = match name {
        Some(name) => {
            let wanted = name.to_lowercase();
            let adapters = instance.enumerate_adapters(wgpu::Backends::all()).await;
            let names: Vec<String> = adapters.iter().map(|a| a.get_info().name).collect();
            adapters
                .into_iter()
                .filter(|a| compatible_surface.is_none_or(|s| a.is_surface_supported(s)))
                .find(|a| a.get_info().name.to_lowercase().contains(&wanted))
                .ok_or_else(|| {
                    format!(
                        "WGPU_ADAPTER_NAME={name} names none of this machine's adapters: {names:?}"
                    )
                })?
        }
        None => instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::None,
                compatible_surface,
                force_fallback_adapter: false,
                apply_limit_buckets: false,
            })
            .await
            .map_err(|e| format!("No adapter found: {e}"))?,
    };

    // Which GPU, which API, which driver: on a machine with two GPUs (a
    // laptop's integrated and discrete, or a desktop's) nothing else says
    // which one a run drew on, and a fault that one driver has and the other
    // does not is reported against the wrong device. Unity's Player.log and
    // Unreal's startup log both open with this line.
    let info = adapter.get_info();
    tracing::info!(
        "GPU: {} ({:?}, {:?}), driver {} {}",
        info.name,
        info.device_type,
        info.backend,
        info.driver,
        info.driver_info
    );
    // And which block formats it takes, which decides what a compressed
    // texture costs here: BC on a desktop GPU, ASTC on a phone's, neither
    // (RGBA8, four to eight times the memory) on a few.
    let features = adapter.features();
    tracing::info!(
        "GPU block compression: BC {}, ASTC {}",
        features.contains(wgpu::Features::TEXTURE_COMPRESSION_BC),
        features.contains(wgpu::Features::TEXTURE_COMPRESSION_ASTC)
    );
    Ok(adapter)
}

impl WgpuSurface {
    /// Initializes the wgpu adapter/device/swapchain for `window` and builds
    /// every pipeline, buffer, and bind group the main render loop needs.
    pub async fn new(window: Arc<winit::window::Window>) -> Result<Self, String> {
        Self::new_with_hdr(
            window,
            bsengine_core::HdrOutputSettings::default(),
            &bsengine_core::GraphicsApis::default(),
        )
        .await
    }

    /// [`Self::new`], with HDR display output when `hdr` asks for it and the
    /// surface offers a signal for it (`choose_hdr_swapchain`: HDR10 or
    /// scRGB). Otherwise SDR, as `new` -- logged when HDR was asked for.
    ///
    /// On Android, `apis` are the graphics APIs tried, first to last
    /// (`[android] graphics_apis`); elsewhere `WGPU_BACKEND` chooses and `apis`
    /// is not read.
    pub async fn new_with_hdr(
        window: Arc<winit::window::Window>,
        hdr: bsengine_core::HdrOutputSettings,
        apis: &bsengine_core::GraphicsApis,
    ) -> Result<Self, String> {
        #[cfg(not(target_os = "android"))]
        let _ = apis;
        // The instance and the adapter go into the output with the surface:
        // a window whose app went into the background makes its surface
        // again from them when it comes back (`Output::recreate_surface`).
        #[cfg(not(target_os = "android"))]
        let (instance, surface, parts) = {
            let instance = new_instance();
            let surface = instance
                .create_surface(window.clone())
                .map_err(|e| e.to_string())?;
            let parts = Self::request_device(&instance, Some(&surface)).await?;
            (instance, surface, parts)
        };
        #[cfg(target_os = "android")]
        let (instance, surface, parts) = Self::android_device(&window, apis).await?;
        let (adapter, device, queue, render_caps) = parts;

        let size = crate::output::surface_size(&window);
        let caps = surface.get_capabilities(&adapter);
        // Here, on the thread that runs `Startup`'s exclusive systems -- the
        // main one, which Metal needs for this (see `refresh_hdr_levels`).
        let display = surface.display_hdr_info(&adapter);
        let hdr_swapchain = choose_hdr_swapchain(&caps.format_capabilities, hdr, &display);
        let (format, color_space) = hdr_swapchain.unwrap_or_else(|| {
            let sdr = caps
                .formats
                .iter()
                .copied()
                .find(|f| f.is_srgb())
                .unwrap_or(caps.formats[0]);
            // As before wgpu had the choice: sRGB for an SDR format.
            (sdr, wgpu::SurfaceColorSpace::Auto)
        });
        // A view in another format than the surface's is a downlevel feature:
        // a WebGPU canvas has it, Android's GLES surfaces do not -- and they
        // offer no sRGB format either. There the frame is drawn into an sRGB
        // texture of the renderer's own and encoded into the surface by a
        // pass at the end (`crate::srgb_encode`; `Output::needs_srgb_encode`
        // says when). Surface::configure with a view format the device lacks
        // is a fatal validation error, so it is not asked for.
        let views_allowed = adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS);
        let view_formats = match srgb_view_of(format) {
            _ if hdr_swapchain.is_some() => Vec::new(),
            Some(view) if views_allowed => vec![view],
            Some(view) => {
                tracing::info!(
                    "the surface has no sRGB format and cannot be viewed as {view:?}: \
                     the frame is sRGB-encoded by a pass of its own"
                );
                Vec::new()
            }
            None => Vec::new(),
        };

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::Fifo,
            alpha_mode: caps.alpha_modes[0],
            view_formats,
            color_space,
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&device, &config);

        let mut this = Self::build(
            device,
            queue,
            crate::output::Output::Window {
                surface: Some(surface),
                config,
                instance,
                adapter: adapter.clone(),
                window,
                surfaces_made: 1,
                presented: 0,
            },
            false,
            render_caps,
        )?;
        if hdr_swapchain.is_some() {
            this.apply_hdr_output(hdr, &display);
            this.display_adapter = Some(adapter);
        }
        Ok(this)
    }

    /// Switches this renderer, whose output carries an HDR signal, to HDR
    /// output: the composite writes scRGB, FXAA and SMAA normalise luma by
    /// paper white, and the UI is drawn into a layer of its own and laid over
    /// the frame at paper white (`crate::hdr_output`). Under HDR10 the frame
    /// is a texture of its own, encoded into the swapchain last. Paper white
    /// and the peak are `hdr`'s where it sets them and `display`'s where it
    /// does not (`crate::hdr_output::resolve_hdr_levels`).
    fn apply_hdr_output(
        &mut self,
        hdr: bsengine_core::HdrOutputSettings,
        display: &wgpu::DisplayHdrInfo,
    ) {
        let signal = if self.output.is_pq() {
            HdrSignal::Hdr10
        } else {
            HdrSignal::Scrgb
        };
        let levels = crate::hdr_output::resolve_hdr_levels(&hdr, display, signal);
        // Not `display` in the macro: tracing's macros bring a `display`
        // function into scope, and it wins over this one.
        let reported = display;
        tracing::info!(
            "[render] HDR output: {signal:?}, SDR white at scRGB {:.3}, peak {:.2}x white \
             (display reports {reported:?})",
            levels.white,
            levels.peak
        );
        let gpu = crate::post_process::HdrOutputGpu::from_levels(Some(levels));
        self.post_process.set_hdr_output(&self.queue, gpu);
        self.egui_renderer = egui_wgpu::Renderer::new(
            &self.device,
            crate::hdr_output::UI_LAYER_FORMAT,
            egui_renderer_options(),
        );
        let ui_layer = crate::hdr_output::UiLayer::new(
            &self.device,
            &self.queue,
            self.output.width(),
            self.output.height(),
            self.output.frame_format(),
            gpu.scale,
        );
        self.pq_output = self.output.is_pq().then(|| {
            crate::hdr_output::PqOutput::new(
                &self.device,
                &self.queue,
                self.output.width(),
                self.output.height(),
                ui_layer.view(),
                gpu.scale,
            )
        });
        self.ui_layer = Some(ui_layer);
        self.hdr_output = Some(hdr);
        self.hdr_levels = Some(levels);
    }

    /// Re-reads the display's HDR levels and applies them where they changed:
    /// a window dragged to another display, or the OS's SDR brightness moved.
    /// Called on every resize, which is when wgpu says to re-query.
    ///
    /// A query that comes back knowing nothing is ignored, not applied: Metal
    /// answers only on the main thread, and a resize is handled by an ordinary
    /// system, which may run on any; an empty answer there would put a Mac
    /// back on the defaults mid-game. Platforms that report nothing at all
    /// had the defaults from the start, so they lose nothing by it.
    fn refresh_hdr_levels(&mut self) {
        let Some(adapter) = &self.display_adapter else {
            return;
        };
        // No surface in the background: there is no display to ask.
        let crate::output::Output::Window {
            surface: Some(surface),
            ..
        } = &self.output
        else {
            return;
        };
        let display = surface.display_hdr_info(adapter);
        self.apply_display(&display);
    }

    /// The levels `display` gives this renderer's settings and signal, applied
    /// where they differ from the current ones; nothing for an empty
    /// `display` (see [`Self::refresh_hdr_levels`]) or an SDR renderer.
    fn apply_display(&mut self, display: &wgpu::DisplayHdrInfo) {
        let (Some(hdr), Some(signal)) = (self.hdr_output, self.hdr_signal()) else {
            return;
        };
        if display == &wgpu::DisplayHdrInfo::default() {
            return;
        }
        let levels = crate::hdr_output::resolve_hdr_levels(&hdr, display, signal);
        if Some(levels) != self.hdr_levels {
            self.set_hdr_levels(levels);
        }
    }

    /// Puts SDR white and the peak at `levels` from the next frame: the
    /// composite's tonemap, and the UI's white in the UI layer's pass or the
    /// HDR10 output pass.
    fn set_hdr_levels(&mut self, levels: crate::hdr_output::HdrLevels) {
        tracing::info!(
            "[render] HDR output levels now: SDR white at scRGB {:.3}, peak {:.2}x white",
            levels.white,
            levels.peak
        );
        self.post_process.set_hdr_output(
            &self.queue,
            crate::post_process::HdrOutputGpu::from_levels(Some(levels)),
        );
        if let Some(layer) = &self.ui_layer {
            layer.set_white(&self.queue, levels.white);
        }
        if let Some(pq) = &self.pq_output {
            pq.set_white(&self.queue, levels.white);
        }
        self.hdr_levels = Some(levels);
    }

    /// For tests: what [`Self::refresh_hdr_levels`] does with the display it
    /// read, done with `display` -- a stand-in for a window moved to another
    /// screen, which a test has none of.
    #[doc(hidden)]
    pub fn apply_display_for_testing(&mut self, display: &wgpu::DisplayHdrInfo) {
        self.apply_display(display);
    }

    /// Whether this renderer outputs HDR, and with what settings.
    pub fn hdr_output(&self) -> Option<bsengine_core::HdrOutputSettings> {
        self.hdr_output
    }

    /// Where this renderer puts SDR white and the peak under HDR output;
    /// `None` in SDR.
    pub fn hdr_levels(&self) -> Option<crate::hdr_output::HdrLevels> {
        self.hdr_levels
    }

    /// The HDR signal this renderer's output carries; `None` in SDR.
    pub fn hdr_signal(&self) -> Option<HdrSignal> {
        self.hdr_output.map(|_| {
            if self.output.is_pq() {
                HdrSignal::Hdr10
            } else {
                HdrSignal::Scrgb
            }
        })
    }

    /// Creates a renderer with no window at all.
    ///
    /// The frame goes to a texture this renderer owns and can be read back with
    /// [`Self::read_pixels`]. Pipelines come from the same [`Self::build`] the
    /// windowed path uses, so pixels observed here are the output of the
    /// pipelines that draw to a window.
    pub async fn new_offscreen(width: u32, height: u32, fast_render: bool) -> Result<Self, String> {
        let instance = new_instance();
        let (adapter, device, queue, caps) = Self::request_device(&instance, None).await?;
        let texture = crate::output::create_offscreen_texture(&device, width, height);
        let mut surface = Self::build(
            device,
            queue,
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format: crate::output::OFFSCREEN_FORMAT,
            },
            fast_render,
            caps,
        )?;
        surface.adapter_features = adapter.features();
        surface.adapter_backend = Some(adapter.get_info().backend);
        Ok(surface)
    }

    /// What the adapter under this renderer offers: empty for one on the
    /// tests' shared device, which made no adapter of its own. A renderer's
    /// device requests none of these beyond what it needs; this is what was
    /// on offer, which on D3D12 shows the compiler -- `SUBGROUP` and
    /// `SHADER_INT64` come with shader model 6, which wgpu offers only when
    /// DXC loaded.
    pub fn adapter_features(&self) -> wgpu::Features {
        self.adapter_features
    }

    /// The backend of the adapter under this renderer; `None` on the tests'
    /// shared device, as [`Self::adapter_features`] is empty there.
    pub fn adapter_backend(&self) -> Option<wgpu::Backend> {
        self.adapter_backend
    }

    /// The pixels of the frame most recently rendered, tightly packed RGBA8,
    /// top row first.
    ///
    /// `Err` in windowed mode: a swapchain texture is not created with
    /// `COPY_SRC` and cannot be copied out of.
    ///
    /// The values are **sRGB-encoded**. Comparing them for brightness is fine;
    /// comparing them against linear colour values is not.
    pub fn read_pixels(&self) -> Result<Vec<u8>, String> {
        match &self.output {
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                ..
            } => {
                if let Some(levels) = self.hdr_levels {
                    // An HDR frame as an SDR screen would show it: SDR white
                    // at paper white, everything brighter clipped, encoded.
                    let scale = levels.white;
                    return Ok(self
                        .read_pixels_hdr()?
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .flat_map(|p| {
                            let enc = |v: f32| {
                                let c = (v / scale).clamp(0.0, 1.0);
                                let s = if c <= 0.003_130_8 {
                                    c * 12.92
                                } else {
                                    1.055 * c.powf(1.0 / 2.4) - 0.055
                                };
                                (s * 255.0).round() as u8
                            };
                            [
                                enc(p[0]),
                                enc(p[1]),
                                enc(p[2]),
                                (p[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                            ]
                        })
                        .collect());
                }
                Ok(crate::output::read_pixels(
                    &self.device,
                    &self.queue,
                    texture,
                    *width,
                    *height,
                ))
            }
            crate::output::Output::Window { .. } => Err(
                "read_pixels needs an offscreen renderer; a swapchain texture is not COPY_SRC"
                    .to_string(),
            ),
        }
    }

    /// The last frame of an HDR-output renderer as it went to the display, as
    /// linear scRGB (1.0 = 80 nits), four floats a pixel, top row first --
    /// under HDR10 decoded from the PQ signal back into scRGB, so the same
    /// checks read either signal. `Err` for an SDR renderer or a window.
    pub fn read_pixels_hdr(&self) -> Result<Vec<f32>, String> {
        if self.hdr_signal() == Some(HdrSignal::Hdr10) {
            return Ok(self
                .read_pixels_hdr10()?
                .into_iter()
                .flat_map(|[r, g, b, a]| {
                    let rgb = hdr10_to_scrgb([r, g, b]);
                    [rgb[0], rgb[1], rgb[2], a as f32 / 3.0]
                })
                .collect());
        }
        match &self.output {
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format: wgpu::TextureFormat::Rgba16Float,
            } => Ok(crate::output::read_texels(
                &self.device,
                &self.queue,
                texture,
                *width,
                *height,
                8,
            )
            .as_chunks::<2>()
            .0
            .iter()
            .map(|h| f16_to_f32(u16::from_le_bytes([h[0], h[1]])))
            .collect()),
            _ => Err("read_pixels_hdr needs an offscreen HDR-output renderer".to_string()),
        }
    }

    /// The last frame of an HDR10-output renderer as the signal itself: each
    /// pixel's ten-bit PQ code values for red, green and blue (0..=1023, over
    /// BT.2020 primaries) and its two-bit alpha, top row first. `Err` for any
    /// other renderer.
    pub fn read_pixels_hdr10(&self) -> Result<Vec<[u16; 4]>, String> {
        match &self.output {
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format: crate::hdr_output::PQ_SWAPCHAIN_FORMAT,
            } => Ok(crate::output::read_texels(
                &self.device,
                &self.queue,
                texture,
                *width,
                *height,
                4,
            )
            .as_chunks::<4>()
            .0
            .iter()
            .map(|t| {
                // Red in the low ten bits, then green, blue and alpha.
                let v = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
                [
                    (v & 0x3ff) as u16,
                    ((v >> 10) & 0x3ff) as u16,
                    ((v >> 20) & 0x3ff) as u16,
                    (v >> 30) as u16,
                ]
            })
            .collect()),
            _ => Err("read_pixels_hdr10 needs an offscreen HDR10-output renderer".to_string()),
        }
    }

    /// The last frame's velocity buffer: each pixel's screen motion since
    /// the frame before, in uv units (x right, y down), row by row from the
    /// top. 65504 -- the largest half float -- means nothing wrote one there
    /// (see `post_process::VELOCITY_NONE`). For tests: the post passes are
    /// its only readers, so there is no other way to see it.
    pub fn read_velocity(&self) -> Vec<[f32; 2]> {
        let texture = self.post_process.velocity_texture();
        // Two half floats a texel is four bytes, as RGBA8 is, so the colour
        // readback copies it as it stands.
        let bytes = crate::output::read_pixels(
            &self.device,
            &self.queue,
            texture,
            texture.width(),
            texture.height(),
        );
        let half = |lo: u8, hi: u8| f16_to_f32(u16::from_le_bytes([lo, hi]));
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|t| [half(t[0], t[1]), half(t[2], t[3])])
            .collect()
    }

    /// The last frame's GI reflectance and indirect light
    /// (`post_process::GI_*`), row by row from the top: per pixel the
    /// reflectance its indirect diffuse light was multiplied by, and that
    /// light, each as rgb -- unpacked from the two targets they share. Zero
    /// where no opaque mesh drew. For tests: screen-space GI is their only
    /// reader.
    pub fn read_gi(&self) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
        let (gb, indirect) = self.post_process.gi_textures();
        let (w, h) = (gb.width(), gb.height());
        let half = |t: &[u8], i: usize| f16_to_f32(u16::from_le_bytes([t[2 * i], t[2 * i + 1]]));
        let gb: Vec<[f32; 2]> = crate::output::read_texels(&self.device, &self.queue, gb, w, h, 4)
            .as_chunks::<4>()
            .0
            .iter()
            .map(|t| [half(t, 0), half(t, 1)])
            .collect();
        let rgba: Vec<[f32; 4]> =
            crate::output::read_texels(&self.device, &self.queue, indirect, w, h, 8)
                .as_chunks::<8>()
                .0
                .iter()
                .map(|t| [half(t, 0), half(t, 1), half(t, 2), half(t, 3)])
                .collect();
        let reflectance = rgba
            .iter()
            .zip(&gb)
            .map(|(a, b)| [a[3], b[0], b[1]])
            .collect();
        let light = rgba.iter().map(|a| [a[0], a[1], a[2]]).collect();
        (reflectance, light)
    }

    /// The width of the render target, in pixels.
    pub fn width(&self) -> u32 {
        self.output.width()
    }

    /// The height of the render target, in pixels.
    pub fn height(&self) -> u32 {
        self.output.height()
    }

    /// Whether this renderer skips the shadow/bloom/SSAO shading work in
    /// favour of clearing those targets to their neutral values. Only ever
    /// true for `bsengine-runtime`'s CI replay path.
    pub fn is_fast_render(&self) -> bool {
        self.fast_render
    }

    /// The reflection probes the cube array currently holds, in slot order:
    /// what the scene shader is sampling. Empty until a frame with probes
    /// has run, and always empty under `fast_render`, which never captures.
    pub fn reflection_probes_captured(&self) -> &[ReflectionProbeParams] {
        &self.captured_reflection_probes
    }

    /// How many lightmap layers have been drawn since this surface was made:
    /// a diagnostic, for checking that a steady scene redraws none. A layer is
    /// drawn when its texture first arrives and again only when the texture
    /// behind it is rebuilt.
    pub fn lightmap_layers_drawn(&self) -> u64 {
        self.lightmaps.blit_count()
    }

    /// How many draws the last frame shaded with each kind of material map:
    /// draws whose material names one that is on the GPU.
    #[doc(hidden)]
    pub fn mapped_draws(&self) -> MappedDraws {
        self.mapped_draws
    }

    /// The `ColorGrading` the last frame was rendered with, as
    /// [`Self::render_frame`] received it. What the post pass did with it is
    /// the pixel tests' business; this is how a caller checks that the
    /// camera's component reached the renderer at all.
    pub fn last_color_grading(&self) -> Option<bsengine_core::ColorGrading> {
        self.last_color_grading.clone()
    }

    /// Whether the last frame filtered its shadow edges, as
    /// [`Self::render_frame`] received it in the cascades. What the filter
    /// does to pixels is `pixels_soft_shadows`' business; this is how a
    /// caller checks the project's setting reached the renderer at all.
    pub fn last_soft_shadows(&self) -> bool {
        self.last_soft_shadows
    }

    /// Every piece of text the last frame's UI drew -- HUD lines, labels,
    /// buttons, panel titles, input hints -- as egui laid it out, in draw
    /// order. The text actually on screen, after anything that rewrote it on
    /// the way (automatic translation, say), which is what a caller checking
    /// what the player sees needs rather than what a script set.
    pub fn last_ui_texts(&self) -> &[String] {
        &self.last_ui_texts
    }

    /// Steps the GPU-simulated particle emitters (see
    /// [`crate::gpu_particles`]) ahead of the next frame, which draws them.
    /// Every GPU emitter is named each frame; one not named has its buffers
    /// dropped.
    ///
    /// Colliding emitters bounce off the depth buffer the last frame drew.
    pub fn step_gpu_particles(&mut self, frames: &[crate::gpu_particles::GpuEmitterFrame]) {
        let depth =
            self.particle_depth_view_proj
                .map(|view_proj| crate::gpu_particles::SceneDepth {
                    view: &self.depth_view,
                    view_proj,
                    size: (self.output.width(), self.output.height()),
                });
        self.gpu_particles
            .step(&self.device, &self.queue, frames, depth);
    }

    /// One GPU emitter's particles, read back from the GPU: each slot's
    /// instance (size 0 when dead) and velocity. Blocks; for tests and tools.
    pub fn read_gpu_particles(
        &self,
        id: u64,
    ) -> Option<Vec<(crate::particles::ParticleInstance, glam::Vec3)>> {
        self.gpu_particles.read_back(&self.device, &self.queue, id)
    }

    /// The vignette of the frames drawn from now on, `None` for none. State
    /// on the surface, as the colour-grading LUT is, rather than one more
    /// argument of `render_frame`.
    pub fn set_vignette(&mut self, vignette: Option<bsengine_core::Vignette>) {
        self.vignette = vignette;
    }

    /// The vignette last set.
    pub fn vignette(&self) -> Option<bsengine_core::Vignette> {
        self.vignette
    }

    /// Binds `source` as the colour-grading LUT, or unbinds it with `None`.
    /// See `PostProcessState::set_lut` for what is refused and why; on a
    /// refusal the previous LUT stays bound.
    pub fn set_color_lut_from_texture(
        &mut self,
        source: Option<&wgpu::Texture>,
    ) -> Result<(), String> {
        self.post_process
            .set_lut(&self.device, &self.queue, source, self.caps.view_formats)
    }

    /// Binds a LUT strip given as RGBA8 pixels, sRGB-encoded as an image file
    /// stores them -- the path tests and tools take, which skips the texture
    /// registry but lands in the same `set_lut`.
    pub fn set_color_lut_from_rgba(
        &mut self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), String> {
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("colour lut upload"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            texture.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.set_color_lut_from_texture(Some(&texture))
    }

    /// Whether the last frame asked for depth of field (see
    /// `PostProcessState::update_dof` for what counts as asking).
    pub fn depth_of_field_active(&self) -> bool {
        self.post_process.dof_active()
    }

    /// Whether the last frame asked for motion blur (see
    /// `PostProcessState::update_motion_blur` for what counts as asking).
    pub fn motion_blur_active(&self) -> bool {
        self.post_process.motion_blur_active()
    }

    /// Whether the last frame ran FXAA: a present, enabled `Fxaa`, and no
    /// SMAA replacing it.
    pub fn fxaa_active(&self) -> bool {
        self.post_process.fxaa_active()
    }

    /// Whether the last frame asked for SMAA (a present, enabled `Smaa`).
    pub fn smaa_active(&self) -> bool {
        self.post_process.smaa_active()
    }

    /// Slices in the bound colour LUT, or 0 for none.
    pub fn color_lut_size(&self) -> u32 {
        self.post_process.lut_size()
    }

    /// Whether the shadow passes batch objects sharing a mesh into one
    /// instanced draw, rather than issuing one draw call each.
    ///
    /// False only on an adapter without `DownlevelFlags::VERTEX_STORAGE`,
    /// where the instanced pipelines cannot be created at all.
    pub fn is_instancing_supported(&self) -> bool {
        self.instancing_supported
    }

    /// This renderer's GPU device, for callers that must put resources on the
    /// same device -- a `GpuMeshRegistry`, for one.
    pub fn device_arc(&self) -> Arc<wgpu::Device> {
        self.device.clone()
    }

    /// For `gles_gate`: makes the pipelines this renderer otherwise makes
    /// only when first drawn, so the gate sees their shaders.
    #[cfg(test)]
    pub(crate) fn make_lazy_pipelines_for_gles_gate(&mut self) {
        let device = self.device.clone();
        self.probe_display.make_pipelines(&device);
    }

    /// This renderer's GPU queue, needed alongside [`Self::device_arc`] to build
    /// a `GpuTextureRegistry`.
    pub fn queue_arc(&self) -> Arc<wgpu::Queue> {
        self.queue.clone()
    }

    /// Requests an adapter and a device. The windowed path wants an adapter the
    /// surface can present on; offscreen takes whatever is available.
    ///
    /// Also decides, once, whether this adapter supports GPU timestamp
    /// queries (`wgpu::Features::TIMESTAMP_QUERY`) and requests the feature
    /// only when it does -- some adapters (notably CI's software/WARP
    /// adapters) do not support it, and requesting an unsupported feature
    /// fails the whole device request rather than being ignored.
    /// An Android window's instance, surface and device, one graphics API at
    /// a time: Vulkan, else OpenGL ES.
    ///
    /// An Android window takes one producer API at a time, and wgpu makes a
    /// surface for every backend the instance has. With both, the emulator's
    /// Vulkan surface connected the window first, the adapter chosen was its
    /// GLES one, and EGL could not connect ("native_window_api_connect ...
    /// already connected to another API", `EGL_BAD_ALLOC`) -- the frame was
    /// never drawn. So each API gets an instance of its own, and is dropped,
    /// window disconnected, before the next is tried; Bevy and Unity's
    /// Android players likewise pick one graphics API.
    #[cfg(target_os = "android")]
    #[allow(clippy::type_complexity)]
    async fn android_device(
        window: &Arc<winit::window::Window>,
        apis: &bsengine_core::GraphicsApis,
    ) -> Result<
        (
            wgpu::Instance,
            wgpu::Surface<'static>,
            (
                wgpu::Adapter,
                Arc<wgpu::Device>,
                Arc<wgpu::Queue>,
                RenderCaps,
            ),
        ),
        String,
    > {
        let mut failures = Vec::new();
        for backends in backends_for(apis) {
            let instance = new_instance_for(backends);
            let surface = match instance.create_surface(window.clone()) {
                Ok(surface) => surface,
                Err(e) => {
                    failures.push(format!("{backends:?}: {e}"));
                    continue;
                }
            };
            match Self::request_device(&instance, Some(&surface)).await {
                Ok(parts) => {
                    if !failures.is_empty() {
                        // Which API was passed over, and why: a device that
                        // draws with GLES where it has Vulkan is otherwise
                        // indistinguishable from one that has only GLES.
                        tracing::warn!("passed over: {}", failures.join("; "));
                    }
                    return Ok((instance, surface, parts));
                }
                Err(e) => failures.push(format!("{backends:?}: {e}")),
            }
        }
        Err(failures.join("; "))
    }

    async fn request_device(
        instance: &wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'static>>,
    ) -> Result<
        (
            wgpu::Adapter,
            Arc<wgpu::Device>,
            Arc<wgpu::Queue>,
            RenderCaps,
        ),
        String,
    > {
        let adapter = pick_adapter(instance, compatible_surface).await?;
        // 4x MSAA is a per-format capability: every target the geometry
        // passes draw into -- the HDR colour, the normal, the depth -- has to
        // support it, or one of their multisampled textures fails to create.
        let caps = RenderCaps::of(
            &adapter,
            &[
                crate::post_process::HDR_FORMAT,
                crate::post_process::NORMAL_FORMAT,
                crate::post_process::VELOCITY_FORMAT,
                crate::post_process::GI_INDIRECT_FORMAT,
                crate::post_process::GI_ALBEDO_FORMAT,
                DEPTH_FORMAT,
            ],
        );
        let mut required_features = if caps.timestamps {
            wgpu::Features::TIMESTAMP_QUERY
        } else {
            wgpu::Features::empty()
        };
        // Block-compressed textures (`TextureImportSettings::compression`).
        // Every desktop adapter has it, the software ones CI runs on
        // included, but as with timestamps it is asked for only where it
        // exists: an unsupported feature fails the whole device request.
        // The registry checks `device.features()` and uploads such a
        // texture uncompressed where the feature is missing.
        if adapter
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
        {
            required_features |= wgpu::Features::TEXTURE_COMPRESSION_BC;
        }
        // ASTC, the block family of every phone GPU (no phone has BC), asked
        // for on the same terms. The registry takes it first in a phone's
        // build and where BC is missing in a desktop one (texture.rs
        // `family_for`). A Vulkan Android device has it
        // by the Android baseline profile, so a phone without it is a GLES
        // one, which this renderer does not run on anyway.
        if adapter
            .features()
            .contains(wgpu::Features::TEXTURE_COMPRESSION_ASTC)
        {
            required_features |= wgpu::Features::TEXTURE_COMPRESSION_ASTC;
        }

        let mut required_limits = wgpu::Limits {
            max_color_attachments: 8,
            ..wgpu::Limits::downlevel_defaults()
        };
        // A window's surface is a texture the window's size, and a phone held
        // upright is 2280 or more pixels tall -- past the baseline's 2048. So
        // a device for a window takes the texture size its adapter has
        // (wgpu's `using_resolution`, as its examples ask for it). Only for a
        // window: an offscreen device is sized by its caller, and keeps the
        // limits every test of this engine has always run under.
        if compatible_surface.is_some() {
            required_limits = required_limits.using_resolution(adapter.limits());
        }

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("BSEngine surface device"),
                required_features,
                // The downlevel baseline, but with WebGPU's eight colour
                // attachments: the opaque pass writes five (colour, normal,
                // velocity and the two GI targets). wgpu 22's downlevel
                // baseline allowed eight; from wgpu 30 it is WebGL2's four,
                // and every mesh pipeline failed validation. Every WebGPU
                // adapter guarantees eight; only WebGL2 has fewer, and this
                // engine has no WebGL target.
                required_limits,
                memory_hints: wgpu::MemoryHints::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                trace: wgpu::Trace::Off,
            })
            .await
            .map_err(|e| format!("Device request failed: {e}"))?;

        Ok((adapter, Arc::new(device), Arc::new(queue), caps))
    }

    /// A bare device/queue pair with no surface, texture, or pipeline setup
    /// at all -- for unit tests elsewhere in this crate (`mesh.rs`,
    /// `texture.rs`, and this file's own tests) that need a real device to
    /// construct a registry against, without paying for `new_offscreen`'s
    /// full pipeline build.
    ///
    /// **One device for the whole test binary**, handed out as clones. Each
    /// `request_device` costs real adapter memory and the tests in this
    /// binary run in parallel, so a device per call is a device per test
    /// thread; Windows CI's WARP adapter ran out at around forty of them
    /// ("Not enough memory left to request device"), in whichever test
    /// asked last -- three new texture tests were enough to tip it, and the
    /// failures landed on two old ones. Registries built on the shared
    /// device are still independent objects; nothing here is per-device
    /// state a test could see another's through.
    #[cfg(test)]
    pub(crate) async fn headless_device_for_testing() -> (Arc<wgpu::Device>, Arc<wgpu::Queue>) {
        let shared = Self::shared_test_device();
        (shared.0.clone(), shared.1.clone())
    }

    /// The one device tests share, with what `request_device` found out about
    /// it.
    fn shared_test_device() -> &'static (Arc<wgpu::Device>, Arc<wgpu::Queue>, RenderCaps) {
        static SHARED: std::sync::OnceLock<(Arc<wgpu::Device>, Arc<wgpu::Queue>, RenderCaps)> =
            std::sync::OnceLock::new();
        SHARED.get_or_init(|| {
            let instance = new_instance();
            let (_adapter, device, queue, caps) =
                pollster::block_on(Self::request_device(&instance, None))
                    .expect("headless device for test");
            // Every renderer the tests make lands on this device, and this
            // device lives as long as the process: the case
            // `pipeline_cache` exists for. A renderer after the first
            // compiles nothing (2 s each on Windows CI's software D3D12, 70%
            // of a pixel test).
            crate::pipeline_cache::share_across_renderers(&device);
            (device, queue, caps)
        })
    }

    /// [`Self::new_offscreen`] on the device every test in this process
    /// shares, for a test that needs a *surface* -- pipelines, a skybox, a
    /// frame to read back -- and not only a device to build registries on.
    /// Goes through the same [`Self::build`] as both real constructors, so
    /// what such a test exercises is the pipelines a real frame uses; what
    /// it does not do is ask the adapter for another device, which is the
    /// budget [`Self::headless_device_for_testing`] exists to protect.
    ///
    /// Not `#[cfg(test)]`: the render crate's tests need it too, and a
    /// `cfg(test)` item is compiled only for this crate's own test binary.
    #[doc(hidden)]
    pub fn offscreen_for_testing(width: u32, height: u32) -> Result<Self, String> {
        Self::offscreen_for_testing_with(width, height, false)
    }

    /// [`Self::offscreen_for_testing`] with `fast_render` as given -- what the
    /// pixel tests' harness builds every renderer with, on the one device.
    #[doc(hidden)]
    pub fn offscreen_for_testing_with(
        width: u32,
        height: u32,
        fast_render: bool,
    ) -> Result<Self, String> {
        let (device, queue, caps) = Self::shared_test_device().clone();
        let texture = crate::output::create_offscreen_texture(&device, width, height);
        Self::build(
            device,
            queue,
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format: crate::output::OFFSCREEN_FORMAT,
            },
            fast_render,
            caps,
        )
    }

    /// [`Self::offscreen_for_testing`] with the shared device's capabilities
    /// changed by `adjust` first: how a test runs a fallback that only an
    /// adapter lacking a capability takes (an OpenGL ES one, mostly) on the
    /// adapter it has. Only turning a capability *off* is meaningful -- every
    /// fallback is valid on every adapter, the normal paths are not.
    #[doc(hidden)]
    pub fn offscreen_for_testing_with_caps(
        width: u32,
        height: u32,
        adjust: impl FnOnce(&mut RenderCaps),
    ) -> Result<Self, String> {
        let (device, queue, mut caps) = Self::shared_test_device().clone();
        adjust(&mut caps);
        let texture = crate::output::create_offscreen_texture(&device, width, height);
        Self::build(
            device,
            queue,
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format: crate::output::OFFSCREEN_FORMAT,
            },
            false,
            caps,
        )
    }

    /// [`Self::offscreen_for_testing`] into a target of `format` rather than
    /// the usual `Rgba8UnormSrgb`. `Rgba8Unorm` is what an Android GLES
    /// surface gives -- a target that stores what it is given and cannot
    /// encode sRGB -- so a test can run the frame that surface gets
    /// (`crate::srgb_encode`) on any adapter, and compare it with the usual
    /// one. [`Self::read_pixels`] reads the target as it is.
    #[doc(hidden)]
    pub fn offscreen_for_testing_in_format(
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> Result<Self, String> {
        let (device, queue, caps) = Self::shared_test_device().clone();
        let texture =
            crate::output::create_offscreen_texture_with_format(&device, width, height, format);
        Self::build(
            device,
            queue,
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format,
            },
            false,
            caps,
        )
    }

    /// Whether this renderer encodes sRGB with a pass of its own
    /// (`crate::srgb_encode`): what a test of that pass checks first, so it
    /// cannot pass on a renderer that never took the path.
    #[doc(hidden)]
    pub fn encodes_srgb_itself(&self) -> bool {
        self.srgb_encode.is_some()
    }

    /// What this renderer's adapter could do, as it was built for it.
    pub fn render_caps(&self) -> RenderCaps {
        self.caps
    }

    /// [`Self::offscreen_for_testing`] with HDR display output, in the signal
    /// `hdr.format` prefers: scRGB in an `Rgba16Float` target, or HDR10 in an
    /// `Rgb10a2Unorm` one (`Auto` too, as a display offering both gets).
    /// Either reads with [`Self::read_pixels_hdr`]; HDR10's raw code values
    /// with [`Self::read_pixels_hdr10`]. The display reports nothing, as a
    /// Linux one does: levels `hdr` leaves out are the defaults.
    #[doc(hidden)]
    pub fn offscreen_hdr_for_testing(
        width: u32,
        height: u32,
        hdr: bsengine_core::HdrOutputSettings,
    ) -> Result<Self, String> {
        Self::offscreen_hdr_for_testing_on(width, height, hdr, &wgpu::DisplayHdrInfo::default())
    }

    /// [`Self::offscreen_hdr_for_testing`] on a display that reports
    /// `display`: what a window's renderer reads from its screen when it is
    /// made.
    #[doc(hidden)]
    pub fn offscreen_hdr_for_testing_on(
        width: u32,
        height: u32,
        hdr: bsengine_core::HdrOutputSettings,
        display: &wgpu::DisplayHdrInfo,
    ) -> Result<Self, String> {
        let (device, queue, caps) = Self::shared_test_device().clone();
        // The target the swapchain `hdr.format` prefers would be: a float
        // scRGB one, or HDR10's ten-bit PQ one (`Output::is_pq`).
        let format = match hdr.format {
            bsengine_core::HdrOutputFormat::Scrgb => wgpu::TextureFormat::Rgba16Float,
            bsengine_core::HdrOutputFormat::Auto | bsengine_core::HdrOutputFormat::Hdr10 => {
                crate::hdr_output::PQ_SWAPCHAIN_FORMAT
            }
        };
        let texture =
            crate::output::create_offscreen_texture_with_format(&device, width, height, format);
        let mut this = Self::build(
            device,
            queue,
            crate::output::Output::Offscreen {
                texture,
                width,
                height,
                format,
            },
            false,
            caps,
        )?;
        this.apply_hdr_output(hdr, display);
        Ok(this)
    }

    /// Everything after the output target is settled: pipelines, buffers, bind
    /// groups, shadow maps, post-processing.
    ///
    /// **Both constructors go through here.** What makes a pixel test worth
    /// anything is that it exercises the pipelines a real frame uses; a second
    /// construction path would quietly take that away.
    fn build(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        output: crate::output::Output,
        fast_render: bool,
        caps: RenderCaps,
    ) -> Result<Self, String> {
        let RenderCaps {
            timestamps: timestamp_supported,
            instancing: instancing_supported,
            msaa: msaa_supported,
            ..
        } = caps;
        // What every pipeline that writes the frame targets: under HDR10 the
        // scRGB frame, not the PQ swapchain (`Output::frame_format`).
        let format = output.frame_format();
        let width = output.width();
        let height = output.height();

        // GPU timestamp queries: only allocated when the adapter actually
        // supports them. `timestamp_resolve_buffer` is the resolve target
        // (`QUERY_RESOLVE | COPY_SRC`); `timestamp_readbacks` is a ring of
        // `MAP_READ`-capable buffers the resolve result is copied
        // into for CPU reads -- the two usages cannot live on one buffer
        // without `Features::MAPPABLE_PRIMARY_BUFFERS`, which is not
        // requested here.
        let (timestamp_query_set, timestamp_resolve_buffer, timestamp_readbacks) =
            if timestamp_supported {
                let query_set = device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("frame profiler timestamps"),
                    ty: wgpu::QueryType::Timestamp,
                    count: TIMESTAMP_QUERY_COUNT,
                });
                let buffer_size = TIMESTAMP_QUERY_COUNT as u64 * wgpu::QUERY_SIZE as u64;
                let resolve_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("frame profiler timestamp resolve"),
                    size: buffer_size,
                    usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                    mapped_at_creation: false,
                });
                let readbacks = (0..TIMESTAMP_READBACK_RING)
                    .map(|_| TimestampReadback {
                        buffer: device.create_buffer(&wgpu::BufferDescriptor {
                            label: Some("frame profiler timestamp readback"),
                            size: buffer_size,
                            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                            mapped_at_creation: false,
                        }),
                        state: std::sync::Arc::new(std::sync::Mutex::new(ReadbackState::Free)),
                        pass_names: Vec::new(),
                        frame: 0,
                    })
                    .collect();
                (Some(query_set), Some(resolve_buffer), readbacks)
            } else {
                (None, None, Vec::new())
            };

        let (depth_texture, depth_view) = Self::create_depth_texture(&device, width, height);

        let camera_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("camera uniform"),
            size: CAMERA_UNIFORM_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let camera_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("camera bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(CAMERA_UNIFORM_SIZE),
                },
                count: None,
            }],
        });
        let camera_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("camera bg"),
            layout: &camera_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: camera_buffer.as_entire_binding(),
            }],
        });

        let model_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("model uniform"),
            size: MODEL_STRIDE * MAX_OBJECTS as u64,
            // STORAGE as well as UNIFORM. The main, transparent, terrain
            // and probe passes read this through a dynamic-offset uniform
            // binding; the instanced shadow passes read the whole thing as
            // an array. Same bytes, same 256-byte stride, two views -- so
            // nothing about how the buffer is filled has to change.
            usage: wgpu::BufferUsages::UNIFORM
                | wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let model_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("model bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(
                        std::mem::size_of::<ModelUniformData>() as u64,
                    ),
                },
                count: None,
            }],
        });
        let model_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("model bg"),
            layout: &model_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &model_buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(std::mem::size_of::<ModelUniformData>() as u64),
                }),
            }],
        });

        // Slot array: for each instanced batch, the model-buffer slot of
        // every object in it. One frame-wide array holds every pass's
        // lists back to back, so a frame costs one upload; each batch
        // reaches its own list through a dynamic offset.
        let slot_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instance slots"),
            size: SLOT_BUFFER_BYTES,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        // The shadow passes' view of the same model buffer: an array
        // indexed by this instance's slot, rather than one dynamically
        // offset struct. Vertex stage only -- the shadow shaders have no
        // fragment-stage use for model data, which is precisely why they
        // can move to storage while MESH_WGSL cannot.
        let model_storage_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("model storage bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(MODEL_STRIDE),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(SLOT_WINDOW_BYTES),
                    },
                    count: None,
                },
            ],
        });
        let model_storage_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("model storage bg"),
            layout: &model_storage_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: model_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &slot_buffer,
                        offset: 0,
                        // An explicit window, not `None`. `None` binds
                        // the whole buffer, and wgpu then rejects every
                        // non-zero dynamic offset as an overrun. Too small
                        // a window is worse: `slots[1]` becomes an
                        // out-of-bounds read, WGSL clamps it to index 0,
                        // and every instance silently gets the batch's
                        // first transform -- no validation error, no
                        // warning, just every shadow stacked in one place.
                        size: wgpu::BufferSize::new(SLOT_WINDOW_BYTES),
                    }),
                },
            ],
        });

        let light_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("light uniform"),
            size: LIGHT_UNIFORM_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let light_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("light bgl"),
            entries: &light_bgl_entries(caps.cube_arrays),
        });

        // Bound at 5 and 6 whenever no skybox is loaded. 1x1x6 and cleared to
        // black: the shader never samples it (`ibl_enabled` is 0 in that case),
        // so its only job is to satisfy the layout, and the smallest possible
        // texture is the one least likely to be mistaken for real lighting if
        // that flag ever went wrong.
        //
        // The BRDF LUT needs no equivalent: it is a pure function of the BRDF,
        // exists unconditionally on the surface, and so is bound at 7 in both
        // cases.
        let dummy_ibl_cube_texture = crate::ibl::create_cubemap(
            &device,
            "ibl dummy cube",
            1,
            1,
            crate::ibl::ENV_CUBE_FORMAT,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        );
        // Explicitly zeroed rather than left to wgpu's lazy zero-init, so the
        // contents are a property of this code and not of a backend detail.
        // 8 bytes per Rgba16Float texel, one texel per face, six faces.
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &dummy_ibl_cube_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[0u8; 48],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 6,
            },
        );
        let dummy_ibl_cube_view = crate::ibl::cube_view(&dummy_ibl_cube_texture);

        // Trilinear and clamped: the prefiltered cube's roughness lookup lands
        // between mips, and a nearest sampler would turn that continuous
        // roughness response into five visible steps.
        let ibl_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("ibl sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        let (white_texture, sampler, _texture_bgl, default_texture_bind_group) =
            Self::create_default_texture(&device, &queue);
        let material_textures = crate::material_textures::MaterialTextures::new(&device, &queue);

        // --- shadow map ---
        let shadow_map_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("shadow map"),
                size: wgpu::Extent3d {
                    width: SHADOW_MAP_SIZE,
                    height: SHADOW_MAP_SIZE,
                    // Always the maximum, not the configured count: the
                    // texture is built once here, while the count comes from
                    // project settings that can differ per run. At 2048 square
                    // this is 4 x 16 MiB of Depth32Float.
                    depth_or_array_layers: crate::shadow::MAX_CASCADES as u32,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        // Two kinds of view: one array view the lighting shaders sample, and
        // one single-layer view per cascade to render into. A render pass
        // attaches exactly one layer, so it cannot use the array view.
        let shadow_map_view = shadow_map_texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("shadow map array view"),
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let shadow_cascade_views: Vec<wgpu::TextureView> = (0..crate::shadow::MAX_CASCADES)
            .map(|i| {
                shadow_map_texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("shadow cascade view"),
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: i as u32,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();

        let shadow_comparison_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("shadow comparison sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            // Linear: each comparison lookup is the bilinear blend of four
            // texels' results (hardware 2x2 PCF), the tap `shadow_filtered`
            // builds its soft filter from. Hard snaps to a texel centre,
            // where linear and nearest agree.
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            compare: Some(wgpu::CompareFunction::LessEqual),
            ..Default::default()
        });

        // --- point light shadow maps (linear-distance cube arrays) ---
        let point_shadow_color_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("point shadow color array"),
                size: wgpu::Extent3d {
                    width: POINT_SHADOW_MAP_SIZE,
                    height: POINT_SHADOW_MAP_SIZE,
                    // Read as a 2D array, the face picked in the shader
                    // (`point_shadow_factor`); on OpenGL a multiple of six
                    // would make it a cube-map array that view cannot bind.
                    depth_or_array_layers: crate::render_caps::plain_array_layers(
                        (MAX_POINT_LIGHTS * 6) as u32,
                    ),
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Float,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let point_shadow_color_full_view =
            point_shadow_color_texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("point shadow color array view (full)"),
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });

        let point_shadow_depth_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("point shadow depth"),
                size: wgpu::Extent3d {
                    width: POINT_SHADOW_MAP_SIZE,
                    height: POINT_SHADOW_MAP_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        );
        let point_shadow_depth_view =
            point_shadow_depth_texture.create_view(&wgpu::TextureViewDescriptor::default());

        // R32Float is not natively filterable without the FLOAT32_FILTERABLE
        // device feature (not requested — required_features is empty()), so
        // this must be a non-filtering sampler with Nearest filter modes,
        // matching the directional shadow's own shadow_comparison_sampler
        // (also Nearest) for consistency.
        let point_shadow_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("point shadow sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let cascade_uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cascade uniform"),
            // The cascades, then one slot per spot shadow: the spot passes
            // draw with the same pipeline and bind group.
            size: CASCADE_STRIDE
                * (crate::shadow::MAX_CASCADES + crate::spot_shadow::SHADOW_LAYERS) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let cascade_uniform_bgl =
            device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("cascade uniform bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<
                            CascadeUniformData,
                        >() as u64),
                    },
                    count: None,
                }],
            });
        let cascade_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("cascade uniform bg"),
            layout: &cascade_uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &cascade_uniform_buffer,
                    offset: 0,
                    // A window, not the whole buffer. `size: None` binds
                    // everything and makes wgpu reject every non-zero dynamic
                    // offset; too small silently reads the wrong cascade.
                    size: wgpu::BufferSize::new(std::mem::size_of::<CascadeUniformData>() as u64),
                }),
            }],
        });

        let point_shadow_uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("point shadow uniform"),
            size: POINT_SHADOW_STRIDE * (MAX_POINT_LIGHTS * 6) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let point_shadow_uniform_bgl =
            device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("point shadow uniform bgl"),
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<
                            PointShadowUniformData,
                        >() as u64),
                    },
                    count: None,
                }],
            });
        let point_shadow_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("point shadow uniform bg"),
            layout: &point_shadow_uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &point_shadow_uniform_buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(
                        std::mem::size_of::<PointShadowUniformData>() as u64
                    ),
                }),
            }],
        });

        // Generated here, with the other one-time GPU resources, because the
        // split-sum BRDF table depends on nothing but the BRDF: no environment,
        // no scene, no camera. One integration at construction serves every
        // skybox this surface ever loads -- and every frame it loads none.
        // Both constructors reach this point, so an offscreen surface has the
        // LUT on exactly the same terms a windowed one does.
        let (brdf_lut_texture, brdf_lut_view) = crate::ibl::generate_brdf_lut(&device, &queue);

        let probe_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe grid"),
            // COPY_SRC so a test can read back what the bake actually uploaded.
            // A bake's result is otherwise entirely invisible to the CPU -- it
            // goes straight from a texture readback into a buffer only the
            // shader ever sees -- and "the probes were baked" would then only
            // be assertable indirectly, through pixels.
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            size: ProbeGridLayout::DEFAULT.size(),
            mapped_at_creation: false,
        });
        // Explicitly zeroed rather than left to wgpu's lazy zero-init, for the
        // same reason the dummy IBL cube is: `enabled: 0` is exactly what keeps
        // every scene without a probe volume rendering as it did before probes
        // existed, and that should be a property of this code rather than of a
        // backend detail.
        queue.write_buffer(
            &probe_buffer,
            0,
            &vec![0u8; ProbeGridLayout::DEFAULT.size() as usize],
        );

        // Reflection probes: the uniform (zeroed to `count: 0`, for the same
        // reason `probe_buffer` is), the cube array every probe's prefiltered
        // capture is copied into, and the one-probe capture target the copies
        // come from. Fixed size, so the bind group never has to follow them.
        let reflection_probe_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("reflection probe uniform"),
            usage: wgpu::BufferUsages::UNIFORM
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            size: std::mem::size_of::<ReflectionProbeUniformData>() as u64,
            mapped_at_creation: false,
        });
        queue.write_buffer(
            &reflection_probe_buffer,
            0,
            bytemuck::bytes_of(&<ReflectionProbeUniformData as bytemuck::Zeroable>::zeroed()),
        );
        let reflection_cubes = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("reflection probe cubes"),
                size: wgpu::Extent3d {
                    width: REFLECTION_FACE_SIZE,
                    height: REFLECTION_FACE_SIZE,
                    depth_or_array_layers: reflection_layers(caps.cube_arrays),
                },
                mip_level_count: crate::ibl::PREFILTER_MIP_LEVELS,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: crate::ibl::ENV_CUBE_FORMAT,
                // COPY_SRC so a test can read a probe's slot back and check
                // what the scene shader is about to sample.
                usage: wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
        );
        let reflection_cubes_view = reflection_cubes.create_view(&wgpu::TextureViewDescriptor {
            label: Some("reflection probe cube array view"),
            dimension: Some(reflection_view_dimension(caps.cube_arrays)),
            // The faces only: without cube arrays the texture has a layer
            // more than them (`reflection_layers`), which nothing reads.
            array_layer_count: Some((bsengine_core::MAX_REFLECTION_PROBES * 6) as u32),
            ..Default::default()
        });
        let reflection_capture_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("reflection probe capture"),
                size: wgpu::Extent3d {
                    width: REFLECTION_FACE_SIZE,
                    height: REFLECTION_FACE_SIZE,
                    depth_or_array_layers: 6,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: PROBE_CAPTURE_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let reflection_capture_depth = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("reflection probe capture depth"),
                size: wgpu::Extent3d {
                    width: REFLECTION_FACE_SIZE,
                    height: REFLECTION_FACE_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        );
        let reflection_capture_depth_view =
            reflection_capture_depth.create_view(&wgpu::TextureViewDescriptor::default());

        // Before the light bind group, which binds its view. A resize
        // rebuilds both, in this order, for the same reason.
        let decals = crate::decals::DecalResources::new(
            &device,
            &queue,
            width,
            height,
            &depth_view,
            &camera_bgl,
            bsengine_core::MAX_DECALS,
            caps.view_formats,
        );

        // The rect lights' uniform (rewritten every frame) and the LTC tables
        // their shading reads, made once.
        let rect_light_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rect light buffer"),
            size: std::mem::size_of::<crate::area_light::RectLightUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let ltc = crate::area_light::LtcTables::new(&device, &queue);
        let cookies = crate::cookie::CookieAtlas::new(&device);
        let spot_shadow_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("spot shadow maps"),
                size: wgpu::Extent3d {
                    width: crate::spot_shadow::SPOT_SHADOW_MAP_SIZE,
                    height: crate::spot_shadow::SPOT_SHADOW_MAP_SIZE,
                    // Twelve shadows, a multiple of six: on OpenGL that would
                    // make it a cube-map array its 2D-array view cannot bind
                    // (`plain_array_layers`), not that it is one.
                    depth_or_array_layers: crate::render_caps::plain_array_layers(
                        crate::spot_shadow::SHADOW_LAYERS as u32,
                    ),
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let spot_shadow_view = spot_shadow_texture.create_view(&wgpu::TextureViewDescriptor {
            label: Some("spot shadow array view"),
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        let spot_shadow_layer_views: Vec<wgpu::TextureView> = (0
            ..crate::spot_shadow::SHADOW_LAYERS)
            .map(|i| {
                spot_shadow_texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("spot shadow layer view"),
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: i as u32,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        // Cleared once to the far plane -- "nothing occludes" -- before
        // anything reads it. A fresh texture is zeros, which reads as an
        // occluder at the light, and a probe bake that runs before the first
        // frame's spot passes would bake every spot light as fully shadowed.
        {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("spot shadow clear"),
            });
            for view in &spot_shadow_layer_views {
                encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("spot shadow clear"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            queue.submit(Some(encoder.finish()));
        }
        let spot_shadow_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("spot shadow matrices"),
            size: std::mem::size_of::<crate::spot_shadow::SpotShadowUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        // No skybox at construction, so the cube bindings get the dummy. Every
        // later rebuild goes through `rebuild_light_bind_group`, which binds
        // the same way from the same struct.
        let lightmaps = crate::lightmap::LightmapAtlas::new(&device);
        let light_bindings = LightBindings {
            light_buffer: &light_buffer,
            shadow_sampler: &shadow_comparison_sampler,
            shadow_map_view: &shadow_map_view,
            point_shadow_sampler: &point_shadow_sampler,
            point_shadow_view: &point_shadow_color_full_view,
            ibl_sampler: &ibl_sampler,
            irradiance_view: &dummy_ibl_cube_view,
            prefilter_view: &dummy_ibl_cube_view,
            brdf_lut_view: &brdf_lut_view,
            probe_buffer: &probe_buffer,
            decal_view: &decals.array_view,
            // A stand-in until the post pass that owns the reflections exists:
            // the group is built again, with them, the moment it does.
            ssr_view: &brdf_lut_view,
            reflection_probe_buffer: &reflection_probe_buffer,
            reflection_cubes_view: &reflection_cubes_view,
            rect_light_buffer: &rect_light_buffer,
            ltc: &ltc,
            cookies: &cookies,
            lightmaps: &lightmaps,
            spot_shadow_view: &spot_shadow_view,
            spot_shadow_buffer: &spot_shadow_buffer,
        };
        let light_bind_group = create_light_bind_group(&device, &light_bgl, &light_bindings);

        let vertex_buffer_layout = wgpu::VertexBufferLayout {
            array_stride: VERTEX_STRIDE,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &MESH_VERTEX_ATTRIBUTES,
        };
        // Slot 1 of the pipelines built on `MESH_WGSL`'s `vs_main`: the same
        // vertices as they were last frame, of which only the position is
        // read (`prev_pos`, for the velocity). See `PREVIOUS_POSITION_ATTRIBUTE`.
        let previous_position_layout = wgpu::VertexBufferLayout {
            array_stride: VERTEX_STRIDE,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &PREVIOUS_POSITION_ATTRIBUTE,
        };

        let shadow_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shadow shader"),
            source: wgpu::ShaderSource::Wgsl(shadow_wgsl(instancing_supported).into()),
        });
        let shadow_pipeline_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("shadow pipeline layout"),
                // The ONLY two pipeline layouts that change. The main,
                // transparent, terrain and probe pipelines keep model_bgl,
                // which is what keeps MESH_WGSL's @group(1) contract -- and
                // every custom shader that copies it -- untouched.
                bind_group_layouts: &[
                    Some(
                        // Not `camera_bgl`: the shadow pass is encoded once per
                        // cascade and each needs its own matrix), Some(which a dynamic
                        // offset supplies and a shared camera uniform cannot.
                        &cascade_uniform_bgl,
                    ),
                    Some(if instancing_supported {
                        &model_storage_bgl
                    } else {
                        &model_bgl
                    }),
                ],
                immediate_size: 0,
            });
        let shadow_desc = wgpu::RenderPipelineDescriptor {
            label: Some("shadow pipeline"),
            layout: Some(&shadow_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shadow_shader,
                entry_point: Some("vs_shadow"),
                buffers: &[Some(vertex_buffer_layout.clone())],
                compilation_options: Default::default(),
            },
            fragment: None,
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                front_face: wgpu::FrontFace::Ccw,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: SHADOW_DEPTH_BIAS,
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        };
        let shadow_pipeline = device.cached_render_pipeline(&shadow_desc);
        // The same pass for a caster with an `alpha_cutoff` (`shadow_clip_wgsl`):
        // the same depth state and bias, so a kept texel's depth is the one
        // the depth-only pipeline would have written, plus a fragment stage
        // and the material group to drop the rest. A second pipeline rather
        // than a fragment stage on the first, for the reason the prepass
        // keeps two (`depth_clip_pipeline`): every other caster keeps the
        // fragment-less path. Unity's ShadowCaster pass, Unreal's masked
        // shadow depth and Godot's alpha-scissor shadow all clip by the same
        // threshold as the colour pass.
        let shadow_clip_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("shadow clip shader"),
            source: wgpu::ShaderSource::Wgsl(shadow_clip_wgsl().into()),
        });
        let shadow_clip_layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shadow clip pipeline layout"),
            bind_group_layouts: &[
                Some(&cascade_uniform_bgl),
                Some(&model_bgl),
                Some(material_textures.layout()),
            ],
            immediate_size: 0,
        });
        let shadow_clip_pipeline = device.cached_render_pipeline(&shadow_clip_desc(
            "shadow clip pipeline",
            &shadow_clip_shader,
            &shadow_clip_layout,
            "vs_shadow_clip",
            "fs_shadow_clip",
        ));

        let point_shadow_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("point shadow shader"),
            source: wgpu::ShaderSource::Wgsl(point_shadow_wgsl(instancing_supported).into()),
        });
        let point_shadow_pipeline_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("point shadow pipeline layout"),
                bind_group_layouts: &[
                    Some(&point_shadow_uniform_bgl),
                    Some(if instancing_supported {
                        &model_storage_bgl
                    } else {
                        &model_bgl
                    }),
                ],
                immediate_size: 0,
            });
        let point_shadow_desc = wgpu::RenderPipelineDescriptor {
            label: Some("point shadow pipeline"),
            layout: Some(&point_shadow_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &point_shadow_shader,
                entry_point: Some("vs_point_shadow"),
                buffers: &[Some(vertex_buffer_layout.clone())],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &point_shadow_shader,
                entry_point: Some("fs_point_shadow"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::R32Float,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                front_face: wgpu::FrontFace::Ccw,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        };
        let point_shadow_pipeline = device.cached_render_pipeline(&point_shadow_desc);
        // `shadow_clip_pipeline`'s counterpart for the point lights' cubes.
        let point_shadow_clip_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("point shadow clip shader"),
            source: wgpu::ShaderSource::Wgsl(point_shadow_clip_wgsl().into()),
        });
        let point_shadow_clip_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("point shadow clip pipeline layout"),
                bind_group_layouts: &[
                    Some(&point_shadow_uniform_bgl),
                    Some(&model_bgl),
                    Some(material_textures.layout()),
                ],
                immediate_size: 0,
            });
        let point_shadow_clip_pipeline = device.cached_render_pipeline(&point_shadow_clip_desc(
            "point shadow clip pipeline",
            &point_shadow_clip_shader,
            &point_shadow_clip_layout,
            "vs_point_shadow_clip",
            "fs_point_shadow_clip",
        ));

        // --- light probe capture (one cube per probe, MAX_BAKED_PROBES of them) ---
        let probe_capture_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("probe capture array"),
                size: wgpu::Extent3d {
                    width: PROBE_FACE_SIZE,
                    height: PROBE_FACE_SIZE,
                    // Six faces a probe, plus the spare layer that keeps it
                    // a 2D array on OpenGL (`plain_array_layers`).
                    depth_or_array_layers: crate::render_caps::plain_array_layers(
                        (bsengine_core::MAX_BAKED_PROBES * 6) as u32,
                    ),
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: PROBE_CAPTURE_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
        );
        let probe_capture_depth_texture = crate::profiler::create_tracked_texture(
            &device,
            &wgpu::TextureDescriptor {
                label: Some("probe capture depth"),
                size: wgpu::Extent3d {
                    width: PROBE_FACE_SIZE,
                    height: PROBE_FACE_SIZE,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            },
        );
        let probe_capture_depth_view =
            probe_capture_depth_texture.create_view(&wgpu::TextureViewDescriptor::default());

        let probe_capture_uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe capture uniform"),
            size: PROBE_CAPTURE_STRIDE * (bsengine_core::MAX_BAKED_PROBES * 6) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let probe_capture_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("probe capture bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<
                        ProbeCaptureUniformData,
                    >() as u64),
                },
                count: None,
            }],
        });
        let probe_capture_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("probe capture bg"),
            layout: &probe_capture_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &probe_capture_uniform_buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(
                        std::mem::size_of::<ProbeCaptureUniformData>() as u64
                    ),
                }),
            }],
        });

        let probe_capture_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("probe capture shader"),
            source: wgpu::ShaderSource::Wgsl(PROBE_CAPTURE_WGSL.into()),
        });
        // Groups 1..3 are the scene's own model / light / texture groups, so a
        // capture draw is the main pass's draw with a different camera. Group 2
        // carries the IBL bindings the capture shader deliberately never
        // declares; a bind group layout may expose more than an entry point
        // uses.
        let probe_capture_pipeline_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("probe capture pipeline layout"),
                bind_group_layouts: &[
                    Some(&probe_capture_bgl),
                    Some(&model_bgl),
                    Some(&light_bgl),
                    Some(material_textures.layout()),
                ],
                immediate_size: 0,
            });
        let probe_capture_pipeline = device.cached_render_pipeline(&capture_pipeline_desc(
            "probe capture pipeline",
            &probe_capture_shader,
            &probe_capture_pipeline_layout,
            wgpu::FrontFace::Ccw,
        ));

        // The probe capture pipeline with the winding reversed. A reflection
        // capture is *sampled as a cubemap*, so its faces must be laid out in
        // the hardware cube convention (`ibl.rs`'s `cube_face_direction`),
        // and `CUBE_FACE_DIRS`'s faces come out of a top-left-origin
        // framebuffer vertically flipped against it -- on all six faces,
        // checked face by face. The capture fixes that by flipping clip-space
        // Y (`REFLECTION_CAPTURE_FLIP`), which mirrors every triangle; this
        // pipeline's `Cw` front face is what keeps back-face culling culling
        // the backs rather than the fronts. Light probes need neither: their
        // captures are read back texel by texel through
        // `probe_face_texel_direction`, never sampled as a cube.
        let reflection_capture_pipeline = device.cached_render_pipeline(&capture_pipeline_desc(
            "reflection capture pipeline",
            &probe_capture_shader,
            &probe_capture_pipeline_layout,
            wgpu::FrontFace::Cw,
        ));

        let sky_tex_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sky tex bgl"),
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
        let probe_capture_sky_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("probe capture sky shader"),
            source: wgpu::ShaderSource::Wgsl(PROBE_CAPTURE_SKY_WGSL.into()),
        });
        let probe_capture_sky_pipeline_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("probe capture sky pipeline layout"),
                bind_group_layouts: &[Some(&probe_capture_bgl), Some(&sky_tex_bgl)],
                immediate_size: 0,
            });
        let probe_capture_sky_pipeline =
            device.cached_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("probe capture sky pipeline"),
                layout: Some(&probe_capture_sky_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &probe_capture_sky_shader,
                    entry_point: Some("vs_capture_sky"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &probe_capture_sky_shader,
                    entry_point: Some("fs_capture_sky"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: PROBE_CAPTURE_FORMAT,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                // Depth-test only, at NDC depth 1.0: the sky fills exactly the
                // texels no geometry claimed, and never overwrites one that did.
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: DEPTH_FORMAT,
                    depth_write_enabled: Some(false),
                    depth_compare: Some(wgpu::CompareFunction::LessEqual),
                    stencil: wgpu::StencilState::default(),
                    bias: wgpu::DepthBiasState::default(),
                }),
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        let shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("mesh shader"),
            source: wgpu::ShaderSource::Wgsl(
                with_reflection_layout(MESH_WGSL, caps.cube_arrays)
                    .into_owned()
                    .into(),
            ),
        });

        let pipeline_layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("mesh pipeline layout"),
            bind_group_layouts: &[
                Some(&camera_bgl),
                Some(&model_bgl),
                Some(&light_bgl),
                Some(material_textures.layout()),
            ],
            immediate_size: 0,
        });

        // Depth-only, and deliberately the *same* `vs_main` the opaque pass
        // uses: the decal buffer is projected onto this depth, so any drift
        // between the two would land decals slightly off the geometry they were
        // meant for. `vs_main` reads only groups 0 and 1, which is why a layout
        // with just those two validates.
        let depth_prepass_layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("depth prepass pipeline layout"),
            bind_group_layouts: &[Some(&camera_bgl), Some(&model_bgl)],
            immediate_size: 0,
        });
        let depth_prepass_desc = wgpu::RenderPipelineDescriptor {
            label: Some("depth prepass pipeline"),
            layout: Some(&depth_prepass_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[
                    Some(vertex_buffer_layout.clone()),
                    Some(previous_position_layout.clone()),
                ],
                compilation_options: Default::default(),
            },
            fragment: None,
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: Some(wgpu::Face::Back),
                front_face: wgpu::FrontFace::Ccw,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                // No bias, unlike the shadow pipeline: a bias here would move
                // the depth the decals project onto away from the depth the
                // opaque pass draws at.
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        };
        let depth_prepass_pipeline = device.cached_render_pipeline(&depth_prepass_desc);

        // The reflections' prepass. Groups 0, 1 and 3 as the mesh pipeline
        // has them -- `fs_ssr_normal` reads the model's factors and the
        // material's normal and ORM maps -- and an empty group 2: it lights
        // nothing, and the lighting group holds the very reflections this
        // prepass is the first step of.
        let empty_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("empty bgl"),
            entries: &[],
        });
        let ssr_normal_layout = device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("ssr normal pipeline layout"),
            bind_group_layouts: &[
                Some(&camera_bgl),
                Some(&model_bgl),
                Some(&empty_bgl),
                Some(material_textures.layout()),
            ],
            immediate_size: 0,
        });
        let ssr_normal_pipeline = device.cached_render_pipeline(&ssr_normal_desc(
            "ssr normal pipeline",
            &shader,
            &ssr_normal_layout,
        ));
        // The depth prepass for a draw with an `alpha_cutoff`: the same
        // vertex stage and depth state, plus `fs_depth_clip`, which reads the
        // albedo texture (group 3) and so needs the reflections' prepass
        // layout rather than the two-group one. A second pipeline rather
        // than a fragment stage on the first: an opaque draw keeps the
        // depth-only path, whose depth the GPU can test before any shading
        // -- why Unreal draws its Masked materials apart from its opaque
        // ones in its own prepass.
        let depth_clip_pipeline = device.cached_render_pipeline(&depth_clip_desc(
            "depth clip prepass pipeline",
            &shader,
            &ssr_normal_layout,
            "fs_depth_clip",
        ));
        // A lit custom shader's clipped casters (`shadow_clip_lit_wgsl`): its
        // capture module's groups 0, 1 and 3 -- a view in `clip_view_buffer`,
        // the model, the material's maps -- and an empty group 2 where the
        // capture has the lights, as a shadow pass cannot bind the shadow
        // maps it is drawing into.
        let shadow_clip_lit_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("lit custom shadow clip pipeline layout"),
                bind_group_layouts: &[
                    Some(&probe_capture_bgl),
                    Some(&model_bgl),
                    Some(&empty_bgl),
                    Some(material_textures.layout()),
                ],
                immediate_size: 0,
            });
        let clip_view_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lit custom shadow clip views"),
            size: PROBE_CAPTURE_STRIDE * CLIP_VIEW_SLOTS as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let clip_view_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lit custom shadow clip views bg"),
            layout: &probe_capture_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &clip_view_buffer,
                    offset: 0,
                    size: wgpu::BufferSize::new(
                        std::mem::size_of::<ProbeCaptureUniformData>() as u64
                    ),
                }),
            }],
        });
        let empty_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("empty bg"),
            layout: &empty_bgl,
            entries: &[],
        });

        let pipeline_desc = opaque_mesh_desc("mesh pipeline", &shader, &pipeline_layout);
        let pipeline = device.cached_render_pipeline(&pipeline_desc);
        let pipeline_msaa = crate::msaa::variant(&device, &pipeline_desc, msaa_supported);
        let coverage_pipeline = msaa_supported.then(|| {
            device.cached_render_pipeline(&coverage_mesh_desc(
                "mesh coverage pipeline",
                &shader,
                &pipeline_layout,
            ))
        });

        let transparent_desc =
            transparent_mesh_desc("transparent mesh pipeline", &shader, &pipeline_layout);
        let transparent_pipeline = device.cached_render_pipeline(&transparent_desc);
        let transparent_pipeline_msaa =
            crate::msaa::variant(&device, &transparent_desc, msaa_supported);

        let terrain_bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("terrain texture bgl"),
            entries: &terrain_texture_bgl_entries(),
        });
        let terrain_layers = crate::terrain_layers::TerrainLayerArrays::new(&device);
        let terrain_layer_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("terrain layer sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });

        // Built as the mesh shader is, reflection layout included: the
        // terrain is shaded by the mesh shader's own lighting (`TERRAIN_WGSL`),
        // so it binds the whole lighting group and draws through the opaque
        // mesh pipeline's description -- the same targets, culling and depth
        // test the terrain's own copy of it had.
        let terrain_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terrain shader"),
            source: wgpu::ShaderSource::Wgsl(
                with_reflection_layout(TERRAIN_WGSL, caps.cube_arrays)
                    .into_owned()
                    .into(),
            ),
        });
        let terrain_pipeline_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("terrain pipeline layout"),
                bind_group_layouts: &[
                    Some(&camera_bgl),
                    Some(&model_bgl),
                    Some(&light_bgl),
                    Some(&terrain_bgl),
                ],
                immediate_size: 0,
            });
        let terrain_desc = opaque_mesh_desc(
            "terrain pipeline",
            &terrain_shader,
            &terrain_pipeline_layout,
        );
        let terrain_pipeline = device.cached_render_pipeline(&terrain_desc);
        // The terrain's part of the reflections' prepass: its blended layer
        // normal and roughness, from the same `surface` its opaque pass
        // shades with, and an empty group 2 as the mesh's prepass has.
        // Without it the trace found no surface at a terrain pixel and the
        // ground of a terrain level reflected nothing on screen, however
        // smooth its layers were.
        let terrain_ssr_normal_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("terrain ssr normal pipeline layout"),
                bind_group_layouts: &[
                    Some(&camera_bgl),
                    Some(&model_bgl),
                    Some(&empty_bgl),
                    Some(&terrain_bgl),
                ],
                immediate_size: 0,
            });
        let terrain_ssr_normal_pipeline = device.cached_render_pipeline(&ssr_normal_desc(
            "terrain ssr normal pipeline",
            &terrain_shader,
            &terrain_ssr_normal_layout,
        ));
        // The terrain in the probes' captures: its layers, by the capture
        // shader's lighting (`TERRAIN_CAPTURE_WGSL`), with the capture's own
        // group 0 and the terrain's group 3. Without it a light probe over a
        // terrain level saw no ground at all in a scene of `TerrainDrawCall`s,
        // and in the engine -- where every chunk is also a plain mesh in the
        // draw list -- saw that copy: untextured, white.
        let terrain_capture_shader = device.cached_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("terrain capture shader"),
            source: wgpu::ShaderSource::Wgsl(TERRAIN_CAPTURE_WGSL.into()),
        });
        let terrain_capture_layout =
            device.cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("terrain capture pipeline layout"),
                bind_group_layouts: &[
                    Some(&probe_capture_bgl),
                    Some(&model_bgl),
                    Some(&light_bgl),
                    Some(&terrain_bgl),
                ],
                immediate_size: 0,
            });
        let terrain_probe_capture_pipeline = device.cached_render_pipeline(&capture_pipeline_desc(
            "terrain probe capture pipeline",
            &terrain_capture_shader,
            &terrain_capture_layout,
            wgpu::FrontFace::Ccw,
        ));
        let terrain_reflection_capture_pipeline =
            device.cached_render_pipeline(&capture_pipeline_desc(
                "terrain reflection capture pipeline",
                &terrain_capture_shader,
                &terrain_capture_layout,
                wgpu::FrontFace::Cw,
            ));
        let terrain_pipeline_msaa = crate::msaa::variant(&device, &terrain_desc, msaa_supported);

        let particles =
            crate::particles::ParticleRenderer::new(&device, &camera_bgl, msaa_supported);
        let probe_display =
            crate::probe_display::ProbeDisplay::new(camera_bgl.clone(), msaa_supported);
        let gpu_particles = crate::gpu_particles::GpuParticles::new(&device);
        let depth_resolve = crate::msaa::DepthResolve::new(&device);

        let egui_ctx = egui::Context::default();
        crate::theme::apply(&egui_ctx);
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, egui_renderer_options());

        // The froxel injection pass shares the scene's shadow maps and light
        // uniform rather than owning copies -- see `FroxelShadowBindings`. All
        // four outlive the post-process state and none is recreated, so the
        // bind group it builds from them holds for the surface's whole life.
        let post_process = crate::post_process::PostProcessState::new(
            &device,
            width,
            height,
            &depth_view,
            format,
            &crate::post_process::FroxelShadowBindings {
                shadow_map_view: &shadow_map_view,
                shadow_sampler: &shadow_comparison_sampler,
                point_shadow_view: &point_shadow_color_full_view,
                light_buffer: &light_buffer,
                cookie_view: &cookies.array_view,
                cookie_sampler: &cookies.sampler,
                spot_shadow_view: &spot_shadow_view,
                spot_shadow_buffer: &spot_shadow_buffer,
                rect_light_buffer: &rect_light_buffer,
            },
        );

        let srgb_encode = output
            .needs_srgb_encode()
            .then(|| crate::srgb_encode::SrgbEncode::new(&device, width, height, output.format()));
        let mut surface = Self {
            output,
            device,
            queue,
            pipeline,
            transparent_pipeline,
            pipeline_msaa,
            coverage_pipeline,
            transparent_pipeline_msaa,
            particles,
            gpu_particles,
            particle_depth_view_proj: None,
            depth_texture,
            depth_view,
            decals,
            depth_prepass_pipeline,
            depth_clip_pipeline,
            ssr_normal_pipeline,
            ssr_normal_layout,
            shadow_clip_lit_layout,
            clip_view_buffer,
            clip_view_bind_group,
            empty_bind_group,
            camera_buffer,
            camera_bind_group,
            model_buffer,
            slot_buffer,
            model_storage_bind_group,
            model_bind_group,
            light_buffer,
            light_bind_group,
            light_bgl,
            _white_texture: white_texture,
            _sampler: sampler,
            default_texture_bind_group,
            material_textures,
            mapped_draws: MappedDraws::default(),
            shadow_pipeline,
            shadow_clip_pipeline,
            _shadow_map_texture: shadow_map_texture,
            shadow_map_view,
            shadow_cascade_views,
            cascade_uniform_buffer,
            cascade_bind_group,
            shadow_comparison_sampler,
            point_shadow_pipeline,
            point_shadow_clip_pipeline,
            _point_shadow_color_texture: point_shadow_color_texture,
            _point_shadow_depth_texture: point_shadow_depth_texture,
            point_shadow_color_full_view,
            point_shadow_depth_view,
            point_shadow_sampler,
            point_shadow_uniform_buffer,
            point_shadow_bind_group,
            probe_capture_texture,
            _probe_capture_depth_texture: probe_capture_depth_texture,
            probe_capture_depth_view,
            probe_capture_pipeline,
            probe_capture_layout: probe_capture_pipeline_layout.clone(),
            capture_time: 0.0,
            probe_capture_sky_pipeline,
            probe_capture_uniform_buffer,
            probe_capture_bind_group,
            probe_buffer,
            realtime_gi: None,
            realtime_gi_input: None,
            realtime_gi_active: false,
            realtime_gi_unavailable_logged: false,
            // Nothing baked yet, and `probe_buffer` was just zeroed to match.
            baked_probe_volume: None,
            baked_bricks: None,
            uploaded_bricks: None,
            show_light_probes: false,
            probe_display,
            ssgi: None,
            ray_traced_reflections: None,
            rt_reflections: None,
            warned_rt_without_gi: false,
            probe_layout: ProbeGridLayout::DEFAULT,
            reflection_probe_buffer,
            rect_light_buffer,
            ltc,
            cookies,
            lightmaps,
            _spot_shadow_texture: spot_shadow_texture,
            spot_shadow_view,
            spot_shadow_layer_views,
            spot_shadow_buffer,
            reflection_cubes,
            reflection_cubes_view,
            reflection_capture_texture,
            _reflection_capture_depth: reflection_capture_depth,
            reflection_capture_depth_view,
            reflection_capture_pipeline,
            captured_reflection_probes: Vec::new(),
            reflection_refresh: None,
            reflection_refreshes: 0,
            cube_face_passes: std::sync::atomic::AtomicU32::new(0),
            vignette: None,
            last_color_grading: None,
            last_soft_shadows: bsengine_core::shadow_config::DEFAULT_SOFT_SHADOWS,
            last_ui_texts: Vec::new(),
            sky_tex_bgl,
            egui_ctx,
            warned_font_families: std::collections::BTreeSet::new(),
            egui_renderer,
            ui_texture_ids: std::collections::HashMap::new(),
            skybox: None,
            loaded_skybox_path: None,
            // No skybox yet, so there is no environment to have convolved.
            ibl: None,
            brdf_lut_view,
            _brdf_lut_texture: brdf_lut_texture,
            ibl_sampler,
            dummy_ibl_cube_view,
            _dummy_ibl_cube_texture: dummy_ibl_cube_texture,
            pipeline_layout,
            terrain_pipeline,
            terrain_pipeline_msaa,
            terrain_ssr_normal_pipeline,
            terrain_probe_capture_pipeline,
            terrain_reflection_capture_pipeline,
            terrain_bgl,
            terrain_layers,
            terrain_layer_sampler,
            terrain_layer_flags: std::collections::HashMap::new(),
            custom_pipelines: std::collections::HashMap::new(),
            custom_pipelines_msaa: std::collections::HashMap::new(),
            lit_custom_pipelines: std::collections::HashMap::new(),
            lit_shader_compiles: 0,
            pending_custom_shaders: Vec::new(),
            post_process,
            // No frame has been rendered yet, so there is no previous
            // view-projection. It is never read before the first frame
            // stores one: `PostProcessState` starts with `history_valid`
            // false, and the resolve does not reproject without history.
            prev_unjittered_view_proj: Mat4::IDENTITY,
            prev_camera_pos: Vec3::ZERO,
            msaa_supported,
            hdr_output: None,
            ui_layer: None,
            pq_output: None,
            srgb_encode,
            hdr_levels: None,
            display_adapter: None,
            msaa_samples: 1,
            msaa_targets: None,
            depth_resolve,
            start_time: bsengine_core::clock::Instant::now(),
            dock_state: None,
            last_saved_layout_json: None,
            fast_render,
            adapter_features: wgpu::Features::empty(),
            adapter_backend: None,
            caps,
            timestamp_supported,
            instancing_supported,
            timestamp_query_set,
            timestamp_resolve_buffer,
            timestamp_readbacks,
            timestamp_next_slot: 0,
            latest_gpu_pass_times: Vec::new(),
            latest_gpu_pass_frame: None,
            timestamp_frame: 0,
            frame_stats_history: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::VecDeque::with_capacity(
                    crate::profiler::FRAME_STATS_HISTORY_CAPACITY,
                ),
            )),
        };
        // With the reflections bound in place of the stand-in above.
        surface.rebuild_light_bind_group();
        Ok(surface)
    }

    fn create_depth_texture(
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> (crate::profiler::TrackedTexture, wgpu::TextureView) {
        let texture = crate::profiler::create_tracked_texture(
            device,
            &wgpu::TextureDescriptor {
                label: Some("depth texture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: DEPTH_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        (texture, view)
    }

    fn create_default_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> (
        crate::profiler::TrackedTexture,
        wgpu::Sampler,
        std::sync::Arc<wgpu::BindGroupLayout>,
        wgpu::BindGroup,
    ) {
        let texture = crate::profiler::create_tracked_texture(
            device,
            &wgpu::TextureDescriptor {
                label: Some("white texture"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
        );
        queue.write_texture(
            texture.as_image_copy(),
            &[255u8, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: None,
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("default sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let bgl = device.cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("texture bgl"),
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
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("default texture bg"),
            layout: &bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        (texture, sampler, bgl, bind_group)
    }

    /// The skybox's own texture object, empty: `width` x `height`, one level,
    /// of `format`. Filled by whichever `set_skybox_from_*` asked for it.
    fn new_skybox_texture(
        &self,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> crate::profiler::TrackedTexture {
        crate::profiler::create_tracked_texture(
            &self.device,
            &wgpu::TextureDescriptor {
                label: Some("skybox texture"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
        )
    }

    /// Uploads already-decoded RGBA8 pixel data as the active skybox
    /// texture, rebuilding the sampler/bind groups/pipeline around it. The
    /// bytes are taken as sRGB, as a colour image's are.
    ///
    /// The pixel-test harness's way in. The engine's own skybox goes through
    /// [`Self::set_skybox_from_texture`], out of the texture registry.
    pub fn set_skybox_from_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        let texture = self.new_skybox_texture(width, height, wgpu::TextureFormat::Rgba8UnormSrgb);
        self.queue.write_texture(
            texture.as_image_copy(),
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4 * width),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.install_skybox_texture(texture);
    }

    /// Makes level 0 of `source` -- a texture the registry owns -- the active
    /// skybox, by GPU-to-GPU copy into a texture of this skybox's own.
    ///
    /// A copy rather than a bind group over the registry's view, because the
    /// registry replaces its object under the same id -- a hot reload, a
    /// streamed level arriving -- and a bind group is immutable: it would keep
    /// the old object alive and on screen while every material moved on. The
    /// copy also gives the skybox the sampler (`Repeat` across, clamped at the
    /// poles) its pass and the IBL convolution were written for, whatever the
    /// image's own import settings say.
    ///
    /// Why from the registry at all: it is the one GPU copy of an image, and
    /// reading the pixels out of `Assets` instead is what a material's upload
    /// may already have released (`TextureImportSettings::release_pixels`).
    ///
    /// `source` must have been created with `COPY_SRC`; the registry's are.
    /// The copy is made in `source`'s own format -- an image whose sidecar
    /// says `srgb: false` stays linear on the sky, as it does on a material.
    /// Deliberately not a copy *across* the sRGB/linear pair: WebGPU calls
    /// the two copy-compatible and Vulkan and D3D12 agree, but on Metal
    /// (macOS CI) such a copy produced a black sky with no validation error,
    /// and a pixel test is what caught it.
    pub fn set_skybox_from_texture(&mut self, source: &wgpu::Texture) {
        let (width, height) = (source.width(), source.height());
        let texture = self.new_skybox_texture(width, height, source.format());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("skybox copy"),
            });
        encoder.copy_texture_to_texture(
            source.as_image_copy(),
            texture.as_image_copy(),
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(std::iter::once(encoder.finish()));
        self.install_skybox_texture(texture);
    }

    /// Everything a skybox needs around its texture: sampler, bind groups,
    /// pipeline, the IBL maps convolved from it, and the light bind group
    /// that samples those.
    fn install_skybox_texture(&mut self, texture: crate::profiler::TrackedTexture) {
        let tex_view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("skybox sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let uniform_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("skybox uniform"),
            size: SKY_UNIFORM_SIZE,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let sky_uniform_bgl =
            self.device
                .cached_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("sky uniform bgl"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: wgpu::BufferSize::new(SKY_UNIFORM_SIZE),
                        },
                        count: None,
                    }],
                });
        let uniform_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("sky uniform bg"),
            layout: &sky_uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        // `self.sky_tex_bgl`, not a fresh layout: `probe_capture_sky_pipeline`
        // was built against that object at construction and binds the very
        // `texture_bg` created here.
        let sky_tex_bgl = &self.sky_tex_bgl;
        let texture_bg = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("sky tex bg"),
            layout: sky_tex_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&tex_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = self
            .device
            .cached_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("skybox shader"),
                source: wgpu::ShaderSource::Wgsl(SKYBOX_WGSL.into()),
            });
        let pipeline_layout = self
            .device
            .cached_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("skybox pipeline layout"),
                bind_group_layouts: &[Some(&sky_uniform_bgl), Some(sky_tex_bgl)],
                immediate_size: 0,
            });
        let pipeline_desc = wgpu::RenderPipelineDescriptor {
            label: Some("skybox pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_sky"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_sky"),
                targets: &[Some(wgpu::ColorTargetState {
                    // The skybox pass draws into the HDR buffer, not the
                    // final output. Building this pipeline for the output
                    // format made set_pipeline fail validation the moment
                    // any project actually set a skybox.
                    format: crate::post_process::HDR_FORMAT,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(false),
                depth_compare: Some(wgpu::CompareFunction::LessEqual),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        };
        let pipeline = self.device.cached_render_pipeline(&pipeline_desc);
        let pipeline_msaa = crate::msaa::variant(&self.device, &pipeline_desc, self.msaa_supported);

        // The environment changed, so everything convolved from the old one is
        // stale: rebuild the irradiance and prefiltered maps from the texture
        // and sampler this very skybox is about to be drawn with, so what
        // materials reflect and what the camera sees are the same image.
        //
        // Here rather than lazily at first use because it is a heavy one-off
        // (42 render passes) that belongs to the load, not to a frame.
        self.ibl = Some(crate::ibl::IblMaps::generate(
            &self.device,
            &self.queue,
            &tex_view,
            &sampler,
        ));
        // The group-2 bind group still points at the dummy cube (or the
        // previous skybox's maps); a bind group cannot be edited in place.
        self.rebuild_light_bind_group();

        self.skybox = Some(SkyboxState {
            pipeline,
            pipeline_msaa,
            uniform_buffer,
            uniform_bg,
            texture_bg,
            _texture: texture,
            _sampler: sampler,
        });
    }

    /// Unloads the current skybox, if any, reverting to no skybox rendering.
    pub fn clear_skybox(&mut self) {
        self.skybox = None;
        self.loaded_skybox_path = None;
        // The IBL maps are convolutions of the skybox that just went away;
        // keeping them would light the scene with an environment no longer
        // being rendered.
        self.ibl = None;
        // Back to the dummy cube. Dropping the maps without this would leave
        // the bind group holding views into freed textures.
        self.rebuild_light_bind_group();
    }

    /// Rebuilds the group-2 bind group so bindings 5 and 6 point at whatever
    /// [`Self::ibl`] currently is: the real maps, or the dummy cube when there
    /// is no skybox.
    ///
    /// Must be called after *every* assignment to `self.ibl`. The uniform's
    /// `ibl_enabled` flag is written from `self.ibl` each frame, so a stale
    /// bind group here would mean the shader sampling one skybox's maps while
    /// the flag describes another's.
    fn rebuild_light_bind_group(&mut self) {
        let (irradiance_view, prefilter_view) = match &self.ibl {
            Some(maps) => (&maps.irradiance_view, &maps.prefilter_view),
            None => (&self.dummy_ibl_cube_view, &self.dummy_ibl_cube_view),
        };
        let bindings = LightBindings {
            light_buffer: &self.light_buffer,
            shadow_sampler: &self.shadow_comparison_sampler,
            shadow_map_view: &self.shadow_map_view,
            point_shadow_sampler: &self.point_shadow_sampler,
            point_shadow_view: &self.point_shadow_color_full_view,
            ibl_sampler: &self.ibl_sampler,
            irradiance_view,
            prefilter_view,
            brdf_lut_view: &self.brdf_lut_view,
            probe_buffer: &self.probe_buffer,
            decal_view: &self.decals.array_view,
            ssr_view: &self.post_process.ssr_view,
            reflection_probe_buffer: &self.reflection_probe_buffer,
            reflection_cubes_view: &self.reflection_cubes_view,
            rect_light_buffer: &self.rect_light_buffer,
            ltc: &self.ltc,
            cookies: &self.cookies,
            lightmaps: &self.lightmaps,
            spot_shadow_view: &self.spot_shadow_view,
            spot_shadow_buffer: &self.spot_shadow_buffer,
        };
        self.light_bind_group = create_light_bind_group(&self.device, &self.light_bgl, &bindings);
    }

    /// Whether a skybox is currently loaded and will be rendered.
    pub fn has_skybox(&self) -> bool {
        self.skybox.is_some()
    }

    /// Whether image-based lighting maps are currently available -- true
    /// exactly when a skybox is loaded, since they are generated from it.
    pub fn has_ibl(&self) -> bool {
        self.ibl.is_some()
    }

    /// Path of the currently loaded skybox texture, if any.
    pub fn loaded_skybox_path(&self) -> Option<&str> {
        self.loaded_skybox_path.as_deref()
    }

    /// Records which path the currently-uploaded skybox came from, for callers
    /// that upload via [`WgpuSurface::set_skybox_from_rgba`] and do their own
    /// file loading.
    pub fn set_loaded_skybox_path(&mut self, path: &str) {
        self.loaded_skybox_path = Some(path.to_string());
    }

    /// Shared handle to the rolling frame-stats history, for `ProfilerPanel`
    /// and headless/MCP queries.
    pub fn frame_stats_history(
        &self,
    ) -> std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<crate::profiler::FrameStats>>>
    {
        self.frame_stats_history.clone()
    }

    /// The most recently completed frame's stats, if any frame has rendered yet.
    pub fn latest_frame_stats(&self) -> Option<crate::profiler::FrameStats> {
        self.frame_stats_history.lock().unwrap().back().cloned()
    }

    /// Whether this device requests GPU timestamp queries for pass timing --
    /// i.e. whether the adapter reported `wgpu::Features::TIMESTAMP_QUERY`
    /// support. Exposed mainly so tests can branch on the machine's actual
    /// capability rather than assume one outcome.
    pub fn gpu_timestamps_supported(&self) -> bool {
        self.timestamp_supported
    }

    /// Builds the `timestamp_writes` for a single self-contained named pass
    /// (one `begin_render_pass` call whose full duration is what's being
    /// measured), and records its index/name for [`Self::start_timestamp_readback`]
    /// to consume after the frame is submitted. Returns `None` -- meaning
    /// "don't time this pass" -- whenever GPU timestamps aren't supported, or
    /// whenever a frame has already used every slot in the query set (an
    /// extremely defensive bound; today's frame uses at most 6 of 16).
    fn next_timed_pass(
        &self,
        name: &'static str,
        pass_index: &mut u32,
        pass_names: &mut Vec<&'static str>,
    ) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        if !self.timestamp_supported || *pass_index >= MAX_TIMED_PASSES {
            return None;
        }
        let idx = *pass_index;
        *pass_index += 1;
        pass_names.push(name);
        Some(wgpu::RenderPassTimestampWrites {
            query_set: self.timestamp_query_set.as_ref().unwrap(),
            beginning_of_pass_write_index: Some(idx * 2),
            end_of_pass_write_index: Some(idx * 2 + 1),
        })
    }

    /// Same idea as [`Self::next_timed_pass`], but for the point-light shadow
    /// loop, which issues a *variable* number of `begin_render_pass` calls
    /// per frame (one per cube face per active point light -- up to 48 with
    /// 8 lights). Rather than spend a query-set slot per face, this brackets
    /// the whole loop as a single `"point_shadow"` pass: the caller reserves
    /// one `pass_index` up front (see the call site in `render_frame`) and
    /// passes it back in on the loop's first and last iteration so the
    /// begin/end timestamps land on the actual first/last GPU work.
    fn point_shadow_timestamp_writes(
        &self,
        pass_index: Option<u32>,
        is_first: bool,
        is_last: bool,
    ) -> Option<wgpu::RenderPassTimestampWrites<'_>> {
        let idx = pass_index?;
        if !is_first && !is_last {
            return None;
        }
        Some(wgpu::RenderPassTimestampWrites {
            query_set: self.timestamp_query_set.as_ref().unwrap(),
            beginning_of_pass_write_index: is_first.then_some(idx * 2),
            end_of_pass_write_index: is_last.then_some(idx * 2 + 1),
        })
    }

    /// Starts reading ring slot `slot` back -- the frame just submitted
    /// copied its timestamps there -- without waiting for it. The mapping
    /// completes whenever the GPU reaches that copy; [`Self::collect_gpu_pass_times`]
    /// picks it up on a later frame.
    ///
    /// This used to be a blocking read: `map_async` then `poll(Wait)` right
    /// after every submit, so on any adapter with timestamp queries the CPU
    /// sat idle until the GPU had finished the whole frame, and the next
    /// frame's simulation could never overlap this frame's rendering. The
    /// reference engines' GPU profilers read their queries a few frames late
    /// for the same reason (Unreal's `FRHIGPUProfiler`, Unity's
    /// `FrameTimingManager` both report frame N-2 or so).
    fn start_timestamp_readback(&mut self, slot: usize, pass_names: &[&'static str]) {
        let frame = self.timestamp_frame;
        let readback = &mut self.timestamp_readbacks[slot];
        readback.pass_names = pass_names.to_vec();
        readback.frame = frame;
        *readback.state.lock().unwrap() = ReadbackState::Pending;
        let state = std::sync::Arc::clone(&readback.state);
        let bytes_len = (pass_names.len() * 2 * wgpu::QUERY_SIZE as usize) as u64;
        readback
            .buffer
            .slice(0..bytes_len)
            .map_async(wgpu::MapMode::Read, move |r| {
                *state.lock().unwrap() = if r.is_ok() {
                    ReadbackState::Ready
                } else {
                    ReadbackState::Failed
                };
            });
    }

    /// Takes every readback the GPU has finished, without waiting for any:
    /// the newest becomes [`Self::latest_gpu_pass_times`], and each slot is
    /// unmapped and freed for reuse. A failed mapping frees its slot and
    /// reports nothing -- a profiling path must never be why a frame errors.
    /// Puts every free timestamp readback slot in the state a failed
    /// `map_async` leaves it in -- `Failed`, and not mapped -- after waiting
    /// for the GPU so none is mid-mapping. Returns how many it marked (0 on an
    /// adapter without timestamps, which has no ring).
    ///
    /// For the one test that needs a mapping to fail: nothing short of losing
    /// the device makes one fail for real.
    #[doc(hidden)]
    pub fn fail_gpu_pass_readbacks_for_testing(&mut self) -> usize {
        wait_for_gpu(&self.device);
        self.collect_gpu_pass_times();
        let mut marked = 0;
        for readback in &self.timestamp_readbacks {
            let mut state = readback.state.lock().unwrap();
            if *state == ReadbackState::Free {
                *state = ReadbackState::Failed;
                marked += 1;
            }
        }
        marked
    }

    fn collect_gpu_pass_times(&mut self) {
        if self.timestamp_readbacks.is_empty() {
            return;
        }
        // Runs completed `map_async` callbacks; never blocks.
        let _ = self.device.poll(wgpu::PollType::Poll);
        let period = self.queue.get_timestamp_period();
        let mut newest: Option<(u64, Vec<crate::profiler::PassTiming>)> = None;
        for readback in &mut self.timestamp_readbacks {
            let state = *readback.state.lock().unwrap();
            match state {
                ReadbackState::Ready => {
                    let bytes_len =
                        (readback.pass_names.len() * 2 * wgpu::QUERY_SIZE as usize) as u64;
                    let timings: Vec<crate::profiler::PassTiming> = {
                        let mapped = readback
                            .buffer
                            .slice(0..bytes_len)
                            .get_mapped_range()
                            .expect("a mapped buffer");
                        let ticks: &[u64] = bytemuck::cast_slice(&mapped);
                        readback
                            .pass_names
                            .iter()
                            .enumerate()
                            .map(|(i, name)| crate::profiler::PassTiming {
                                name: (*name).to_string(),
                                duration_ms: ticks[i * 2 + 1].saturating_sub(ticks[i * 2]) as f32
                                    * period
                                    / 1_000_000.0,
                            })
                            .collect()
                    };
                    readback.buffer.unmap();
                    *readback.state.lock().unwrap() = ReadbackState::Free;
                    if newest.as_ref().is_none_or(|(f, _)| readback.frame > *f) {
                        newest = Some((readback.frame, timings));
                    }
                }
                ReadbackState::Failed => {
                    // Natively not unmapped: a mapping that failed never
                    // mapped the buffer, and unmapping one that is not mapped
                    // is a validation error -- uncaptured, a panic, on the
                    // very occasion (a device going away) a mapping fails.
                    //
                    // In the browser the opposite holds: wgpu's WebGPU
                    // backend records the requested range as mapped before
                    // the browser answers, and keeps it after a refusal, so
                    // the next `map_async` on the slot panics "already
                    // mapped" unless this unmap clears it. The browser
                    // smoke test is what showed it.
                    #[cfg(target_arch = "wasm32")]
                    readback.buffer.unmap();
                    *readback.state.lock().unwrap() = ReadbackState::Free;
                }
                ReadbackState::Free | ReadbackState::Pending => {}
            }
        }
        if let Some((frame, timings)) = newest {
            self.latest_gpu_pass_times = timings;
            self.latest_gpu_pass_frame = Some(frame);
        }
    }

    /// Renders the scene once per probe per cube face into
    /// `probe_capture_texture`, ready for [`Self::project_captures_to_sh`].
    ///
    /// Structurally the point-light shadow loop with a different target: one
    /// single-layer `TextureView` per `(probe, face)` at layer
    /// `probe * 6 + face`, a render pass into it, the capture pipeline, the
    /// per-face uniform by dynamic offset, then the same `draw_calls` walk with
    /// the model bind group's own dynamic offset.
    ///
    /// **The caller must already have uploaded this frame's `light_buffer` and
    /// `model_buffer`** -- `render_frame` writes both before it reaches any
    /// pass, and a capture reuses them rather than duplicating that work.
    ///
    /// Terrain chunks are captured through their own pipeline
    /// (`TERRAIN_CAPTURE_WGSL`, the terrain's group 3), `terrain` being what
    /// `render_frame` planned for its passes.
    ///
    /// Probes past [`bsengine_core::MAX_BAKED_PROBES`] are ignored, matching
    /// the capture array's fixed size.
    #[allow(clippy::too_many_arguments)]
    fn capture_probes(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        cascades: &crate::shadow::DirectionalCascades,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        terrain: &[TerrainCapture<'_>],
        positions: &[Vec3],
    ) {
        let positions = &positions[..positions.len().min(bsengine_core::MAX_BAKED_PROBES)];
        self.capture_cube_faces(
            encoder,
            cascades,
            draw_calls,
            registry,
            tex_registry,
            terrain,
            positions,
            0..6,
            CubeCaptureTarget {
                texture: &self.probe_capture_texture,
                depth_view: &self.probe_capture_depth_view,
                pipeline: &self.probe_capture_pipeline,
                terrain_pipeline: &self.terrain_probe_capture_pipeline,
                flip_y: false,
            },
        );
    }

    /// Renders the scene into six faces per position of `target.texture`,
    /// at layer `position * 6 + face`: the shared body of the light-probe
    /// and reflection-probe captures. See [`Self::capture_probes`] for the
    /// contract on the light and model buffers.
    ///
    /// With `target.flip_y` the faces are laid out in the hardware cube
    /// convention (see where `reflection_capture_pipeline` is built), for a
    /// capture that will be sampled as a cubemap.
    #[allow(clippy::too_many_arguments)]
    fn capture_cube_faces(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        cascades: &crate::shadow::DirectionalCascades,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        terrain: &[TerrainCapture<'_>],
        positions: &[Vec3],
        faces: std::ops::Range<usize>,
        target: CubeCaptureTarget,
    ) {
        let (light_view_proj, cascade_layer) = cascades.widest();
        let probe_count = positions.len();
        if probe_count == 0 {
            return;
        }
        // Clip-space Y flip. Its own inverse, so the sky's inverse matrix
        // takes it on the right: `(F * M)^-1 = M^-1 * F`.
        let flip = if target.flip_y {
            Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0))
        } else {
            Mat4::IDENTITY
        };

        // Every face's uniform is written up front, before a single pass is
        // encoded, because `queue.write_buffer` is ordered against *submits*,
        // not against passes: rewriting one slot between passes of this
        // encoder would give every face the last value written. The
        // point-shadow loop stages its faces the same way and for the same
        // reason.
        let sky_vp_invs = probe_face_sky_vp_invs(PROBE_CAPTURE_RANGE);
        for (probe_idx, position) in positions.iter().take(probe_count).enumerate() {
            let view_projs = point_light_face_view_projs(*position, PROBE_CAPTURE_RANGE);
            for (face, vp) in view_projs.iter().enumerate() {
                let slot = probe_idx * 6 + face;
                let data = ProbeCaptureUniformData {
                    view_proj: (flip * *vp).to_cols_array_2d(),
                    light_view_proj: light_view_proj.to_cols_array_2d(),
                    inv_view_proj: (sky_vp_invs[face] * flip).to_cols_array_2d(),
                    probe_pos: position.to_array(),
                    cascade_layer,
                    face_forward: CUBE_FACE_DIRS[face].0.to_array(),
                    time: self.capture_time,
                    light_pos: [0.0; 3],
                    _light_pad: 0.0,
                };
                self.queue.write_buffer(
                    &self.probe_capture_uniform_buffer,
                    slot as u64 * PROBE_CAPTURE_STRIDE,
                    bytemuck::cast_slice(&[data]),
                );
            }
        }

        for probe_idx in 0..probe_count {
            for face in faces.clone() {
                self.cube_face_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let slot = probe_idx * 6 + face;
                let layer_view = target.texture.create_view(&wgpu::TextureViewDescriptor {
                    label: Some("probe capture layer view"),
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: slot as u32,
                    array_layer_count: Some(1),
                    ..Default::default()
                });
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("probe capture pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &layer_view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            // The same background the main pass clears to, so a
                            // probe in an empty scene records the scene's own
                            // backdrop rather than black. Overwritten by the sky
                            // pipeline below wherever a skybox is loaded.
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.08,
                                g: 0.08,
                                b: 0.08,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: target.depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    // A bake is `probes * 6` passes -- up to 192 -- which no
                    // query set can hold a slot pair for, and it happens once
                    // rather than every frame, so it is deliberately untimed.
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                let uniform_offset = (slot as u64 * PROBE_CAPTURE_STRIDE) as u32;
                pass.set_bind_group(0, &self.probe_capture_bind_group, &[uniform_offset]);
                pass.set_bind_group(2, &self.light_bind_group, &[]);
                // The terrain first, as in the opaque pass: in the engine each
                // chunk is also a plain mesh in `draw_calls` (its entity has a
                // `MeshRenderer`), drawn untextured and white, and drawn after
                // the chunk it fails the depth test on the very depth the
                // chunk wrote (`Less`). Drawn the other way round, the white
                // copy would be what the probe saw.
                pass.set_pipeline(target.terrain_pipeline);
                for chunk in terrain {
                    let Some(mesh) = registry.get(chunk.mesh_id) else {
                        continue;
                    };
                    pass.set_bind_group(
                        1,
                        &self.model_bind_group,
                        &[(chunk.slot as u64 * MODEL_STRIDE) as u32],
                    );
                    pass.set_bind_group(3, chunk.group, &[]);
                    pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                }
                for (i, (mesh_id, _, tex_id, mat, custom)) in draw_calls.iter().enumerate() {
                    if i >= MAX_OBJECTS {
                        break;
                    }
                    let Some(mesh) = registry.get(*mesh_id) else {
                        continue;
                    };
                    // A lit custom shader is captured through its own
                    // `surface` (`LitCustomPipelines::capture`), lit by the
                    // capture as the standard material is. An unlit one is
                    // captured as the standard material: it writes its final
                    // colour, with nothing to tell its albedo from its light
                    // -- what Unity's and Godot's bakers likewise cannot
                    // separate -- and its pipeline binds the screen camera's
                    // group 0, which this pass does not have.
                    let pipeline = custom
                        .as_ref()
                        .and_then(|path| self.lit_custom_pipelines.get(path))
                        .and_then(|lit| lit.capture.as_ref())
                        .map_or(target.pipeline, |capture| {
                            &*capture[usize::from(target.flip_y)]
                        });
                    pass.set_pipeline(pipeline);
                    let tex_bg = self
                        .material_textures
                        .group(material_texture_ids(*tex_id, mat), tex_registry);
                    let offset = (i as u64 * MODEL_STRIDE) as u32;
                    pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                    pass.set_bind_group(3, tex_bg, &[]);
                    pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                }
                if let Some(sky) = &self.skybox {
                    pass.set_pipeline(&self.probe_capture_sky_pipeline);
                    pass.set_bind_group(0, &self.probe_capture_bind_group, &[uniform_offset]);
                    pass.set_bind_group(1, &sky.texture_bg, &[]);
                    pass.draw(0..3, 0..1);
                }
            }
        }
    }

    /// Reads `probe_capture_texture` back and projects each probe's six faces
    /// onto L2 spherical harmonics.
    ///
    /// Must run after the encoder [`Self::capture_probes`] wrote into has been
    /// submitted: this copies the texture on its own encoder and blocks on the
    /// map, so anything still sitting in an unsubmitted encoder would be
    /// missed.
    ///
    /// Every texel contributes `radiance * basis(dir) * solid_angle`, with
    /// `dir` from [`probe_face_texel_direction`] (the same cube convention the
    /// capture matrices were built from) and `solid_angle` from
    /// [`probe_face_texel_solid_angle`] (the real projected solid angle, not a
    /// flat share of the sphere).
    fn project_captures_to_sh(&self, probe_count: usize) -> Vec<crate::sh::ShL2> {
        let probes = probe_count.min(bsengine_core::MAX_BAKED_PROBES);
        if probes == 0 {
            return Vec::new();
        }
        // Rgba16Float.
        const BYTES_PER_TEXEL: u32 = 8;
        let layers = (probes * 6) as u32;
        let unpadded_bytes_per_row = PROBE_FACE_SIZE * BYTES_PER_TEXEL;
        // `copy_texture_to_buffer` requires every row to start on a 256-byte
        // boundary. A 16-texel row is 128 bytes, so each row really is padded
        // here -- reading the buffer as if it were tightly packed would
        // interleave two rows per face and silently scramble every direction.
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bytes_per_row = unpadded_bytes_per_row.div_ceil(align) * align;
        let layer_stride = (padded_bytes_per_row * PROBE_FACE_SIZE) as u64;

        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe capture readback"),
            size: layer_stride * layers as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("probe capture readback encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.probe_capture_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(PROBE_FACE_SIZE),
                },
            },
            wgpu::Extent3d {
                width: PROBE_FACE_SIZE,
                height: PROBE_FACE_SIZE,
                depth_or_array_layers: layers,
            },
        );
        self.queue.submit(std::iter::once(encoder.finish()));

        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        wait_for_gpu(&self.device);
        rx.recv()
            .expect("map_async never reported a result")
            .expect("mapping the probe capture readback buffer failed");

        let mapped = slice.get_mapped_range().expect("a mapped buffer");
        let mut out = vec![crate::sh::ShL2::default(); probes];
        for (probe_idx, sh) in out.iter_mut().enumerate() {
            for face in 0..6usize {
                let layer_start = (probe_idx * 6 + face) as u64 * layer_stride;
                for y in 0..PROBE_FACE_SIZE {
                    let row_start = (layer_start + (y * padded_bytes_per_row) as u64) as usize;
                    for x in 0..PROBE_FACE_SIZE {
                        let t = &mapped[row_start + (x * BYTES_PER_TEXEL) as usize..];
                        let radiance = Vec3::new(
                            f16_bits_to_f32(u16::from_le_bytes([t[0], t[1]])),
                            f16_bits_to_f32(u16::from_le_bytes([t[2], t[3]])),
                            f16_bits_to_f32(u16::from_le_bytes([t[4], t[5]])),
                        );
                        sh.accumulate(
                            probe_face_texel_direction(face, x, y),
                            radiance,
                            probe_face_texel_solid_angle(x, y),
                        );
                    }
                }
            }
        }
        drop(mapped);
        buffer.unmap();
        out
    }

    /// Bakes `volume`'s probe grid into [`Self::probe_buffer`], or uploads a
    /// disabled grid when `volume` is `None`.
    ///
    /// Runs on its own command encoder, submitted before returning, because
    /// [`Self::project_captures_to_sh`] blocks on a buffer map and so cannot
    /// see anything still sitting in the frame's unsubmitted encoder.
    ///
    /// Expensive by design -- up to `MAX_BAKED_PROBES * 6` render passes plus a
    /// synchronous readback -- which is why the caller runs it once rather than
    /// per frame.
    fn bake_probes(
        &self,
        cascades: &crate::shadow::DirectionalCascades,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        terrain: &[TerrainCapture<'_>],
        volume: Option<ProbeVolumeParams>,
    ) {
        let mut header = <ProbeGridHeader as bytemuck::Zeroable>::zeroed();
        let mut coeffs: Vec<[f32; 4]> = Vec::new();
        if let Some(params) = volume {
            let positions = probe_positions(&params);
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("probe bake encoder"),
                });
            self.capture_probes(
                &mut encoder,
                cascades,
                draw_calls,
                registry,
                tex_registry,
                terrain,
                &positions,
            );
            self.queue.submit(std::iter::once(encoder.finish()));

            for sh in self.project_captures_to_sh(positions.len()) {
                coeffs.extend(sh.coeffs.iter().map(|c| [c.x, c.y, c.z, 0.0]));
            }
            header.origin = params.origin.to_array();
            header.enabled = 1;
            header.extent = params.extent.to_array();
            header.resolution = params.resolution;
            header.capacity = self.probe_layout.capacity as u32;
        } else {
            // No volume: zero every coefficient as well as `enabled`, so the
            // buffer is exactly what a fresh surface starts with, and nothing
            // of the last bake survives to be read by a later bug.
            coeffs = vec![[0.0; 4]; bsengine_core::MAX_PROBES * crate::sh::SH_COEFF_COUNT];
            header.capacity = self.probe_layout.capacity as u32;
        }
        // Written even in the `None` case: the binding exists in every frame,
        // so "no probes" has to be expressed as `enabled: 0` rather than as a
        // skipped upload -- otherwise removing a volume would leave the
        // previous bake lighting the scene forever.
        self.queue
            .write_buffer(&self.probe_buffer, 0, bytemuck::bytes_of(&header));
        if !coeffs.is_empty() {
            self.queue.write_buffer(
                &self.probe_buffer,
                PROBE_GRID_HEADER_SIZE,
                bytemuck::cast_slice(&coeffs),
            );
        }
    }

    /// Captures each reflection probe and fills its slot of
    /// [`Self::reflection_cubes`], then uploads the boxes; with an empty list,
    /// uploads `count: 0`.
    ///
    /// Per probe: six faces rendered from its centre (the light-probe
    /// capture, flipped into the cube convention), submitted; the sky's own
    /// [`crate::ibl::prefilter_from_cubemap`] over them, so a probe's
    /// roughness mips mean exactly what the sky's do; then each mip copied
    /// into the probe's six layers. Probes are captured one at a time into
    /// one target, each submitted before the next rewrites the capture
    /// uniforms -- `queue.write_buffer` is ordered against submits, not
    /// passes.
    ///
    /// A probe does not see other probes' reflections: the capture shader
    /// never declares bindings 12 and 13. Unity and Godot capture a probe
    /// with reflections of previous bounces only on request; one bounce is
    /// their default too.
    ///
    /// Expensive -- per probe 6 scene passes plus the prefilter's 30 -- and so
    /// run only when the probe list changes, like [`Self::bake_probes`].
    fn bake_reflection_probes(
        &self,
        cascades: &crate::shadow::DirectionalCascades,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        terrain: &[TerrainCapture<'_>],
        probes: &[ReflectionProbeParams],
    ) {
        let probes = &probes[..probes.len().min(bsengine_core::MAX_REFLECTION_PROBES)];
        let mut data = <ReflectionProbeUniformData as bytemuck::Zeroable>::zeroed();
        let capture_cube_view =
            self.reflection_capture_texture
                .create_view(&wgpu::TextureViewDescriptor {
                    label: Some("reflection capture cube view"),
                    dimension: Some(wgpu::TextureViewDimension::Cube),
                    ..Default::default()
                });
        for (slot, probe) in probes.iter().enumerate() {
            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("reflection probe capture encoder"),
                });
            self.capture_cube_faces(
                &mut encoder,
                cascades,
                draw_calls,
                registry,
                tex_registry,
                terrain,
                &[probe.center],
                0..6,
                CubeCaptureTarget {
                    texture: &self.reflection_capture_texture,
                    depth_view: &self.reflection_capture_depth_view,
                    pipeline: &self.reflection_capture_pipeline,
                    terrain_pipeline: &self.terrain_reflection_capture_pipeline,
                    flip_y: true,
                },
            );
            self.queue.submit(std::iter::once(encoder.finish()));
            self.filter_capture_into_slot(&capture_cube_view, slot);

            data.entries[slot] = ReflectionProbeEntryData {
                center: probe.center.to_array(),
                intensity: probe.intensity,
                half_extents: probe.half_extents.to_array(),
                box_projection: u32::from(probe.box_projection),
                blend: [probe.blend_distance, 0.0, 0.0, 0.0],
            };
        }
        data.count = probes.len() as u32;
        data.max_mip = (crate::ibl::PREFILTER_MIP_LEVELS - 1) as f32;
        // Written even for an empty list, for the reason `bake_probes` gives:
        // removing the last probe must stop its reflection, not freeze it.
        self.queue
            .write_buffer(&self.reflection_probe_buffer, 0, bytemuck::bytes_of(&data));
    }

    /// Filters the reflection capture cube -- six faces, all in -- through the
    /// sky's own prefilter and copies every mip into probe `slot`'s layers of
    /// [`Self::reflection_cubes`]. Shared by the whole capture and the
    /// realtime refresh, so a refreshed probe's mips mean what a baked one's
    /// do.
    fn filter_capture_into_slot(&self, capture_cube_view: &wgpu::TextureView, slot: usize) {
        let (prefiltered, _view) = crate::ibl::prefilter_from_cubemap(
            &self.device,
            &self.queue,
            capture_cube_view,
            &self.ibl_sampler,
        );
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("reflection probe copy encoder"),
            });
        for mip in 0..crate::ibl::PREFILTER_MIP_LEVELS {
            let size = (REFLECTION_FACE_SIZE >> mip).max(1);
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &prefiltered,
                    mip_level: mip,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &self.reflection_cubes,
                    mip_level: mip,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: (slot * 6) as u32,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: size,
                    height: size,
                    depth_or_array_layers: 6,
                },
            );
        }
        self.queue.submit(std::iter::once(encoder.finish()));
    }

    /// One step of the realtime reflection refresh: one face of one realtime
    /// probe captured again; on the sixth, the cube filtered into the probe's
    /// slot, and the turn passed to the next realtime probe. Unity's
    /// "Individual faces" time slicing: a probe costs one scene pass a frame,
    /// not six plus the filter's thirty, and is never shown half refreshed --
    /// the slot changes only once all six faces are new. With no realtime
    /// probe, nothing.
    fn refresh_realtime_reflection(
        &mut self,
        cascades: &crate::shadow::DirectionalCascades,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        terrain: &[TerrainCapture<'_>],
    ) {
        let realtime: Vec<usize> = self
            .captured_reflection_probes
            .iter()
            .enumerate()
            .filter(|(_, p)| p.realtime)
            .map(|(i, _)| i)
            .collect();
        let Some(&first) = realtime.first() else {
            self.reflection_refresh = None;
            return;
        };
        let step = match self.reflection_refresh {
            Some(r) if realtime.contains(&r.slot) => r,
            _ => ReflectionRefresh {
                slot: first,
                face: 0,
            },
        };
        let center = self.captured_reflection_probes[step.slot].center;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("reflection refresh encoder"),
            });
        self.capture_cube_faces(
            &mut encoder,
            cascades,
            draw_calls,
            registry,
            tex_registry,
            terrain,
            &[center],
            step.face..step.face + 1,
            CubeCaptureTarget {
                texture: &self.reflection_capture_texture,
                depth_view: &self.reflection_capture_depth_view,
                pipeline: &self.reflection_capture_pipeline,
                terrain_pipeline: &self.terrain_reflection_capture_pipeline,
                flip_y: true,
            },
        );
        self.queue.submit(std::iter::once(encoder.finish()));
        self.reflection_refresh = Some(if step.face < 5 {
            ReflectionRefresh {
                face: step.face + 1,
                ..step
            }
        } else {
            let view = self
                .reflection_capture_texture
                .create_view(&wgpu::TextureViewDescriptor {
                    label: Some("reflection capture cube view"),
                    dimension: Some(wgpu::TextureViewDimension::Cube),
                    ..Default::default()
                });
            self.filter_capture_into_slot(&view, step.slot);
            self.reflection_refreshes += 1;
            let next = realtime
                .iter()
                .copied()
                .find(|&s| s > step.slot)
                .unwrap_or(first);
            ReflectionRefresh {
                slot: next,
                face: 0,
            }
        });
    }

    /// Realtime reflection refreshes finished so far -- a probe's six faces
    /// captured again and filtered into its slot -- for tests.
    #[doc(hidden)]
    pub fn reflection_refreshes(&self) -> u32 {
        self.reflection_refreshes
    }

    /// Cube-face scene passes encoded by every probe capture so far, for tests.
    #[doc(hidden)]
    pub fn cube_face_passes(&self) -> u32 {
        self.cube_face_passes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The camera's screen-space GI (`ScreenSpaceGlobalIllumination`), or
    /// `None` for none. Kept until changed, as the component is.
    pub fn set_ssgi(&mut self, ssgi: Option<bsengine_core::ScreenSpaceGlobalIllumination>) {
        self.ssgi = ssgi;
        if let Some(s) = ssgi {
            self.post_process
                .set_ssgi_full_resolution(&self.device, s.full_resolution);
        }
    }

    /// The camera's ray-traced reflections ([`bsengine_core::RayTracedReflections`]),
    /// or `None` for none: kept until changed, as [`Self::set_ssgi`] is.
    pub fn set_ray_traced_reflections(
        &mut self,
        reflections: Option<bsengine_core::RayTracedReflections>,
    ) {
        self.ray_traced_reflections = reflections;
    }

    /// Switches the ray-traced reflections' temporal blend, for the test that
    /// measures what it takes away. Takes effect once the reflections have
    /// run a frame (they are made then).
    #[doc(hidden)]
    pub fn set_rt_reflection_history_for_testing(&mut self, on: bool) {
        if let Some(rt) = &mut self.rt_reflections {
            rt.history_enabled = on;
        }
    }

    /// Switches the ray-traced reflections' spatial filter, for the test that
    /// measures what it takes away. Takes effect once the reflections have
    /// run a frame (they are made then).
    #[doc(hidden)]
    pub fn set_rt_reflection_spatial_for_testing(&mut self, on: bool) {
        if let Some(rt) = &mut self.rt_reflections {
            rt.spatial_enabled = on;
        }
    }

    /// The size the ray-traced reflections last traced at, in trace pixels,
    /// for the tests that check the resolution.
    #[doc(hidden)]
    pub fn rt_reflection_trace_size(&self) -> Option<(u32, u32)> {
        self.rt_reflections.as_ref().and_then(|r| r.trace_size())
    }

    /// Frames the ray-traced reflections' pass has run: what a test waits
    /// for, since the pass needs the realtime GI's scene and its own
    /// pipeline (built on a thread), and draws nothing before both.
    #[doc(hidden)]
    pub fn rt_reflection_frames(&self) -> u32 {
        self.rt_reflections.as_ref().map_or(0, |r| r.frames_traced)
    }

    /// Whether this frame runs the ray-traced reflections' passes, and their
    /// pipelines and parameters if so: when the camera asks for them, a
    /// realtime volume has given them a scene to trace, and the pipelines
    /// are built. `None` otherwise, and the frame reflects as if they were
    /// off -- with their history forgotten, since this frame is not in it.
    fn rt_reflections_frame(
        &mut self,
        view_proj: Mat4,
        cam_pos: Vec3,
    ) -> Option<(
        Arc<crate::rt_reflections::Pipelines>,
        crate::rt_reflections::RtParams,
    )> {
        let frame = self.rt_reflections_frame_inner(view_proj, cam_pos);
        if frame.is_none() {
            if let Some(rt) = &mut self.rt_reflections {
                rt.skip_frame();
            }
        }
        frame
    }

    fn rt_reflections_frame_inner(
        &mut self,
        view_proj: Mat4,
        cam_pos: Vec3,
    ) -> Option<(
        Arc<crate::rt_reflections::Pipelines>,
        crate::rt_reflections::RtParams,
    )> {
        let settings = self.ray_traced_reflections?.clamped();
        let intensity = self.ray_traced_reflections?.effective_intensity();
        if intensity <= 0.0 || self.fast_render {
            return None;
        }
        let has_scene = self.realtime_gi_active
            && self
                .realtime_gi
                .as_ref()
                .is_some_and(|gi| gi.trace_scene().is_some());
        if !has_scene {
            if !self.warned_rt_without_gi && !self.realtime_gi_active {
                self.warned_rt_without_gi = true;
                tracing::warn!(
                    "the camera has RayTracedReflections, but there is no realtime light-probe \
                     volume (LightProbeVolume with update: Realtime) for them to trace; \
                     reflections stay screen-space"
                );
            }
            return None;
        }
        let rt = self.rt_reflections.get_or_insert_with(|| {
            let (depth, normals) = self.post_process.rt_reflection_layouts();
            crate::rt_reflections::RtReflections::new(&self.device, depth, normals)
        });
        let pipelines = rt.pipelines()?;
        Some((
            pipelines,
            crate::rt_reflections::RtParams {
                inv_view_proj: view_proj.inverse().to_cols_array_2d(),
                view_proj: view_proj.to_cols_array_2d(),
                prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
                cam_pos: [cam_pos.x, cam_pos.y, cam_pos.z, intensity],
                max_roughness: settings.max_roughness,
                max_distance: settings.max_distance,
                instance_count: 0,
                frame: 0,
                history_valid: 0,
                // Half resolution unless the camera asks for every pixel.
                scale: if settings.full_resolution { 1 } else { 2 },
                spatial: 1,
                _pad: 0,
            },
        ))
    }

    /// Switches screen-space GI's spatial filter, for the test that
    /// measures it.
    #[doc(hidden)]
    pub fn set_ssgi_spatial_for_testing(&mut self, on: bool) {
        self.post_process.set_ssgi_spatial_for_testing(on);
    }

    /// The size screen-space GI traces at, for the tests that measure it.
    #[doc(hidden)]
    pub fn ssgi_trace_size(&self) -> (u32, u32) {
        self.post_process.ssgi_trace_size()
    }

    /// Switches screen-space GI's further bounces, for the tests that compare
    /// against a renderer with no last frame.
    #[doc(hidden)]
    pub fn set_ssgi_multibounce_for_testing(&mut self, on: bool) {
        self.post_process.set_ssgi_multibounce_for_testing(on);
    }

    /// What [`Self::set_ssgi`] last set, for the plugin's tests.
    #[doc(hidden)]
    pub fn ssgi(&self) -> Option<bsengine_core::ScreenSpaceGlobalIllumination> {
        self.ssgi
    }

    /// An adaptive volume's baked probes (`bsengine-runtime --bake`), or
    /// `None`. Kept until changed: while set, and no realtime volume runs, the
    /// grid holds these and the raster bake does not run; cleared, the grid
    /// is emptied and the baked path takes over again.
    pub fn set_baked_probe_bricks(
        &mut self,
        bricks: Option<std::sync::Arc<bsengine_bake::probe_bake::BakedProbes>>,
    ) {
        self.baked_bricks = bricks;
    }

    /// Draws every light probe the scene shades from as a sphere lit by its
    /// own SH, from the next frame until turned off (`crate::probe_display`)
    /// -- the editor's "Toggle Light Probes", which the render plugin turns
    /// on only while editing and stopped. Nothing is drawn without a volume.
    pub fn set_show_light_probes(&mut self, on: bool) {
        self.show_light_probes = on;
    }

    /// See [`Self::set_show_light_probes`].
    pub fn shows_light_probes(&self) -> bool {
        self.show_light_probes
    }

    /// How many probes [`Self::probe_buffer`] holds for shading: the
    /// realtime volume's while it updates, else the baked bricks' while they
    /// are uploaded, else the raster-baked grid's -- the same precedence
    /// `render_frame` fills the buffer by. 0 with no volume.
    fn probes_in_buffer(&self) -> u32 {
        let count = if self.realtime_gi_active {
            self.realtime_gi.as_ref().map_or(0, |gi| gi.probe_count())
        } else if let Some(b) = &self.uploaded_bricks {
            b.layout.probes.len() as u32
        } else if let Some(v) = &self.baked_probe_volume {
            v.resolution.iter().product()
        } else {
            0
        };
        count.min(self.probe_layout.capacity as u32)
    }

    /// Grows [`Self::probe_buffer`] to hold `probes` probes a half, when it
    /// does not: a new buffer, zeroed, bound in place of the old (the scene
    /// bind groups are rebuilt), and everything that was in the old one
    /// forgotten -- the bake, the baked bricks and the realtime history start
    /// again on the new one. Returns whether it grew.
    fn grow_probe_buffer(&mut self, probes: usize) -> bool {
        let want = ProbeGridLayout::for_probes(probes);
        if want.capacity <= self.probe_layout.capacity {
            return false;
        }
        tracing::info!(
            "light probes: the probe buffer grows to {} probes ({:.1} MiB) for an adaptive volume",
            want.capacity,
            want.size() as f64 / (1024.0 * 1024.0)
        );
        self.probe_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe grid"),
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            size: want.size(),
            mapped_at_creation: false,
        });
        self.queue
            .write_buffer(&self.probe_buffer, 0, &vec![0u8; want.size() as usize]);
        self.probe_layout = want;
        self.rebuild_light_bind_group();
        self.baked_probe_volume = None;
        self.uploaded_bricks = None;
        if let Some(gi) = &mut self.realtime_gi {
            gi.reset();
        }
        true
    }

    /// Probes a half the probe buffer holds now, for the tests of its growth.
    #[doc(hidden)]
    pub fn probe_capacity(&self) -> u64 {
        self.probe_layout.capacity
    }

    /// Whether the grid holds baked adaptive probes, for the tests of the
    /// hand-over.
    #[doc(hidden)]
    pub fn has_baked_probe_bricks(&self) -> bool {
        self.uploaded_bricks.is_some()
    }

    /// The realtime probe volume for the next frame, or `None` for none. Set
    /// every frame a realtime volume should update: `render_frame` takes it,
    /// and a frame without one hands the grid back to the baked path.
    pub fn set_realtime_gi(&mut self, input: Option<crate::realtime_gi::RealtimeGiInput>) {
        self.realtime_gi_input = input;
    }

    /// Whether a realtime volume has started its GI (pipelines building or
    /// built): from the first frame one is set, where the adapter has it.
    #[doc(hidden)]
    pub fn realtime_gi_started(&self) -> bool {
        self.realtime_gi.is_some()
    }

    /// Realtime probe updates run so far: what a test outside this crate
    /// observes to know a realtime volume reached the surface.
    #[doc(hidden)]
    pub fn realtime_gi_updates(&self) -> u32 {
        self.realtime_gi.as_ref().map_or(0, |g| g.updates)
    }

    /// The realtime GI's albedo array ([`crate::gi_albedo`]): its layers and
    /// how many it has drawn, for tests.
    #[doc(hidden)]
    pub fn gi_albedo_stats(&self) -> crate::gi_albedo::GiAlbedoStats {
        self.realtime_gi
            .as_ref()
            .map(|g| g.albedo.stats())
            .unwrap_or_default()
    }

    /// Whether the custom shader at `path` is lit and its albedo can be
    /// drawn into a GI layer ([`crate::realtime_gi::GiAlbedoSource::Lit`]):
    /// compiled, and its `surface` one the capture's module compiles. Until
    /// then -- and for an unlit shader -- GI reads the renderer as its
    /// `Material`, the texture layer included, as it did before; a source
    /// that named the shader would instead have no layer at all while it
    /// compiled.
    pub fn lit_shader_has_gi_albedo(&self, path: &str) -> bool {
        self.lit_custom_pipelines
            .get(path)
            .is_some_and(|l| l.gi_albedo.is_some())
    }

    /// Builds, for each lit custom shader's source in `input`, the material
    /// group its layer binds: the opaque pass prepares the groups of the
    /// renderers it draws, and a renderer out of view would otherwise be
    /// drawn into its layer with the default group -- white -- and kept so.
    fn prepare_lit_gi_groups(
        &mut self,
        input: &crate::realtime_gi::RealtimeGiInput,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
    ) {
        let lits = input
            .statics
            .iter()
            .map(|s| s.texture)
            .chain(input.dynamics.iter().map(|d| d.texture))
            .filter_map(|t| match t?.source {
                crate::realtime_gi::GiAlbedoSource::Lit(lit) => Some(lit),
                _ => None,
            });
        for lit in lits {
            self.material_textures.prepare(
                &self.device,
                material_texture_ids(lit.texture, &lit.material),
                tex_registry,
            );
        }
    }

    /// [`crate::gi_albedo::read_back_layers`] for the offline bake, with a
    /// lit custom shader's layer drawn as the realtime GI draws it -- through
    /// the shader's own `surface` -- so a lightmap and the realtime probes
    /// beside it bounce the same colour off it, and its emission read back
    /// ([`crate::gi_albedo::ReadBackLayers::emission`]) so they glow alike.
    pub fn read_back_gi_layers(
        &mut self,
        textures: &crate::texture::GpuTextureRegistry,
        meshes: &GpuMeshRegistry,
        sources: &[crate::gi_albedo::LayerSource],
    ) -> crate::gi_albedo::ReadBackLayers {
        for source in sources {
            if let crate::realtime_gi::GiAlbedoSource::Lit(lit) = source.source {
                self.material_textures.prepare(
                    &self.device,
                    material_texture_ids(lit.texture, &lit.material),
                    Some(textures),
                );
            }
        }
        let lit_surfaces = LitGiAlbedo {
            pipelines: &self.lit_custom_pipelines,
            material_textures: &self.material_textures,
            textures: Some(textures),
            light_bind_group: &self.light_bind_group,
            time: self.capture_time,
        };
        crate::gi_albedo::read_back_layers_with(
            &self.device,
            &self.queue,
            textures,
            meshes,
            &lit_surfaces,
            sources,
        )
    }

    /// Whether the probe grid holds a baked volume, for the same reason.
    #[doc(hidden)]
    pub fn has_baked_probe_volume(&self) -> bool {
        self.baked_probe_volume.is_some()
    }

    /// Readbacks of the static meshes the realtime volume has started: one
    /// per change of the static set. For `tests/realtime_gi.rs`.
    #[doc(hidden)]
    pub fn realtime_gi_readbacks(&self) -> u32 {
        self.realtime_gi.as_ref().map_or(0, |g| g.readbacks_started)
    }

    /// Moving instances the last realtime update traced, for the tests that
    /// hold the plugin's dynamic set and the cap.
    #[doc(hidden)]
    pub fn realtime_gi_instances(&self) -> u32 {
        self.realtime_gi.as_ref().map_or(0, |g| g.instances_traced)
    }

    /// How many depths of skinned trees the realtime update refits, deepest
    /// to root: the premise of the tests that a refit reaches past a tree's
    /// leaves.
    #[doc(hidden)]
    pub fn realtime_gi_refit_depths(&self) -> usize {
        self.realtime_gi.as_ref().map_or(0, |g| g.refit_depths())
    }

    /// The realtime volume's brick layout, when it is adaptive, for the tests
    /// that hold the shader's lookup and the update to it.
    #[doc(hidden)]
    pub fn realtime_gi_bricks_for_testing(
        &self,
    ) -> Option<bsengine_bake::probe_bricks::BrickLayout> {
        self.realtime_gi.as_ref().and_then(|g| g.bricks.clone())
    }

    /// The shader's own lookup (`probe_grid_wgsl`'s `probe_cell` and
    /// `probe_cell_index`) at each of `points`, against the grid as it is now:
    /// the eight corner probes, in the corner order shading uses (bit 0 x,
    /// bit 1 y, bit 2 z), and how far into the cell the point is. Blocks.
    #[doc(hidden)]
    pub fn probe_cells_for_testing(&self, points: &[Vec3]) -> Vec<([u32; 8], Vec3)> {
        crate::realtime_gi::probe_cells(&self.device, &self.queue, &self.probe_buffer, points)
    }

    /// [`Self::read_probe_grid`] for the realtime tests, which run in a
    /// process of their own (`tests/realtime_gi.rs`): a minute of FXC on CI's
    /// software D3D12 must not overlap the other GPU tests.
    #[doc(hidden)]
    pub fn read_probe_grid_for_testing(&self) -> ProbeGridReadback {
        self.read_probe_grid()
    }

    /// Switches the realtime volume's visibility weighting, which is always
    /// on, for the test that measures the leak it prevents. The volume must
    /// have updated once (so it exists).
    #[doc(hidden)]
    pub fn set_realtime_gi_visibility_for_testing(&mut self, on: bool) {
        if let Some(gi) = &mut self.realtime_gi {
            gi.visibility = on;
        }
    }

    /// Switches the realtime volume's probe relocation and classification,
    /// which are always on, for tests that look at visibility alone or at
    /// what relocation adds. The volume must have updated once.
    #[doc(hidden)]
    pub fn set_realtime_gi_relocation_for_testing(&mut self, on: bool) {
        if let Some(gi) = &mut self.realtime_gi {
            gi.relocation = on;
        }
    }

    /// Reads [`Self::probe_buffer`] back -- the header and the half it names
    /// for shading -- so a test can assert on
    /// what the shader is actually about to sample rather than on a CPU-side
    /// mirror of it. Blocks on a buffer map; not for use in a frame.
    fn read_probe_grid(&self) -> ProbeGridReadback {
        let size = self.probe_layout.size();
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("probe grid readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("probe grid readback encoder"),
            });
        encoder.copy_buffer_to_buffer(&self.probe_buffer, 0, &staging, 0, size);
        self.queue.submit(std::iter::once(encoder.finish()));

        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        wait_for_gpu(&self.device);
        rx.recv()
            .expect("map_async never reported a result")
            .expect("mapping the probe grid readback buffer failed");
        let bytes = slice.get_mapped_range().expect("a mapped buffer");
        let header =
            *bytemuck::from_bytes::<ProbeGridHeader>(&bytes[..PROBE_GRID_HEADER_SIZE as usize]);
        // The half the header names, `capacity` probes of it.
        let capacity = self.probe_layout.capacity as usize;
        let half = PROBE_GRID_HEADER_SIZE as usize
            + header.coeff_offset as usize * PROBE_COEFFS_SIZE as usize;
        let coeffs = bytemuck::cast_slice::<u8, [[f32; 4]; crate::sh::SH_COEFF_COUNT]>(
            &bytes[half..half + PROBE_COEFFS_SIZE as usize * capacity],
        )
        .to_vec();
        let offsets_at = PROBE_GRID_HEADER_SIZE as usize
            + (self.probe_layout.offsets_base() as usize + header.coeff_offset as usize) * 16;
        let offsets =
            bytemuck::cast_slice::<u8, [f32; 4]>(&bytes[offsets_at..offsets_at + 16 * capacity])
                .to_vec();
        let per_probe = PROBE_MOMENTS_SIZE as usize;
        let moments_at = PROBE_GRID_HEADER_SIZE as usize
            + self.probe_layout.moments_base() as usize * 16
            + header.coeff_offset as usize * per_probe;
        let moments = bytes[moments_at..moments_at + per_probe * capacity]
            .chunks_exact(per_probe)
            .map(|p| bytemuck::cast_slice::<u8, u32>(p).to_vec())
            .collect();
        drop(bytes);
        staging.unmap();
        ProbeGridReadback {
            moments,
            enabled: header.enabled,
            origin: header.origin,
            extent: header.extent,
            resolution: header.resolution,
            coeffs,
            offsets,
        }
    }

    /// Draws the shadow casters with an `alpha_cutoff` into `pass`, through
    /// `pipeline` (`shadow_clip_pipeline` or `point_shadow_clip_pipeline`),
    /// one at a time: each binds its own model uniform and its own albedo
    /// texture, which no instanced batch can. `group0` is the pass's light
    /// uniform and its dynamic offset, set again because the casters before
    /// these were drawn through another pipeline. Returns the draw calls
    /// made and the triangles they drew, for the frame's counters.
    ///
    /// A caster drawn with a lit custom shader is clipped by that shader's
    /// `surface` instead (`LitCustomPipelines::shadow_clip`, `kind` 0 for the
    /// directional and spot passes, 1 for the point lights'), through the
    /// view `clip_view` of `clip_view_buffer` -- staged by `render_frame`
    /// when a frame has such a caster -- with the maps at group 3.
    #[allow(clippy::too_many_arguments)] // the pass's own state, not a frame's
    fn draw_clipped_casters(
        &self,
        pass: &mut wgpu::RenderPass<'_>,
        pipeline: &wgpu::RenderPipeline,
        group0: (&wgpu::BindGroup, u32),
        (kind, clip_view): (usize, usize),
        casters: &[usize],
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        registry: &GpuMeshRegistry,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
    ) -> (u32, u64) {
        if casters.is_empty() {
            return (0, 0);
        }
        // The pipeline the pass has now, so a run of casters with one shader
        // sets it (and its group 0) once.
        let mut bound: Option<&wgpu::RenderPipeline> = None;
        let (mut draws, mut triangles) = (0u32, 0u64);
        for &i in casters {
            let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
            let Some(mesh) = registry.get(*mesh_id) else {
                continue;
            };
            let lit = custom_path
                .as_deref()
                .and_then(|p| self.lit_custom_pipelines.get(p))
                .and_then(|l| l.shadow_clip.as_ref())
                .map(|s| &*s[kind]);
            let wanted = lit.unwrap_or(pipeline);
            if !bound.is_some_and(|b| std::ptr::eq(b, wanted)) {
                pass.set_pipeline(wanted);
                if lit.is_some() {
                    pass.set_bind_group(
                        0,
                        &self.clip_view_bind_group,
                        &[(clip_view as u64 * PROBE_CAPTURE_STRIDE) as u32],
                    );
                    pass.set_bind_group(2, &self.empty_bind_group, &[]);
                } else {
                    pass.set_bind_group(0, group0.0, &[group0.1]);
                }
                bound = Some(wanted);
            }
            // `i` is the draw's index in `draw_calls`, which is its model
            // uniform's dynamic offset -- as in every other per-object loop.
            pass.set_bind_group(
                1,
                &self.model_bind_group,
                &[(i as u64 * MODEL_STRIDE) as u32],
            );
            let tex_bg = self
                .material_textures
                .group(material_texture_ids(*tex_id, mat), tex_registry);
            // The standard pipelines have the maps at group 2, a lit
            // shader's at 3, where its capture module has them.
            pass.set_bind_group(if lit.is_some() { 3 } else { 2 }, tex_bg, &[]);
            pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
            pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            pass.draw_indexed(0..mesh.index_count, 0, 0..1);
            draws += 1;
            triangles += (mesh.index_count / 3) as u64;
        }
        (draws, triangles)
    }

    /// Renders one full frame: shadow map, main scene pass, post-processing,
    /// skybox, and the game/editor UI overlay, then presents the swapchain.
    /// Returns the ids of any `UiWidget::Button`s clicked this frame.
    #[allow(clippy::too_many_arguments)] // one frame's worth of render inputs; splitting into a struct is a larger refactor
    pub fn render_frame(
        &mut self,
        view_proj: Mat4,
        cam_pos: Vec3,
        cascades: &crate::shadow::DirectionalCascades,
        sky_vp_inv: Option<Mat4>,
        draw_calls: &[(u64, Mat4, Option<u64>, MaterialParams, Option<String>)],
        terrain_draw_calls: &[TerrainDrawCall],
        // Decals to project onto this frame's opaque meshes. Empty is the
        // ordinary case and costs nothing: the depth prepass the projection
        // needs is skipped entirely, so a scene with no decals renders exactly
        // as it did before they existed.
        decals: &[crate::decals::DecalDraw],
        occluded_count: u32,
        registry: &GpuMeshRegistry,
        light: LightData,
        tex_registry: Option<&crate::texture::GpuTextureRegistry>,
        hud_texts: &std::collections::HashMap<String, String>,
        ui_state: &bsengine_core::UiState,
        ui_textures: &std::collections::HashMap<String, u64>,
        cursor_x: f32,
        cursor_y: f32,
        left_just_pressed: bool,
        left_just_released: bool,
        cam_proj: Mat4,
        bloom: Option<bsengine_core::Bloom>,
        tone_map: Option<bsengine_core::ToneMap>,
        ambient_occlusion: Option<bsengine_core::AmbientOcclusion>,
        // Absent means no reflections, which is what every scene authored
        // before they existed says.
        ssr: Option<bsengine_core::ScreenSpaceReflections>,
        mut inspector: Option<&mut bsengine_core::InspectorState>,
        key_events: &[bsengine_input::KeyInput],
        ctrl_held: bool,
        shift_held: bool,
        alt_held: bool,
        editor_panels: Option<&bsengine_core::EditorPanelRegistry>,
        type_registry: Option<&bevy_ecs::reflect::AppTypeRegistry>,
        elapsed_seconds: f32,
        particles: &[crate::particles::ParticleBatch],
        taa: Option<bsengine_core::Taa>,
        jitter_clip: (f32, f32),
        // The caller's frame counter -- the same one `jitter_clip` above was
        // derived from. Passed alongside that offset rather than instead of it
        // because the fog needs it on the frames the offset is `(0.0, 0.0)`:
        // the froxel depth dither runs whether or not TAA does, and a frozen
        // index would make every frame pick the same offset, which is a fixed
        // pattern rather than a dither.
        frame_index: u32,
        unjittered_view_proj: Mat4,
        light_probes: Option<ProbeVolumeParams>,
        reflection_probes: &[ReflectionProbeParams],
        fog: Option<bsengine_core::VolumetricFog>,
        color_grading: Option<bsengine_core::ColorGrading>,
        depth_of_field: Option<bsengine_core::DepthOfField>,
        motion_blur: Option<bsengine_core::MotionBlur>,
        fxaa: Option<bsengine_core::Fxaa>,
        smaa: Option<bsengine_core::Smaa>,
        // Each draw's model matrix last frame, parallel to `draw_calls`, for
        // the velocity output. Empty, or shorter than `draw_calls`, means
        // the draws past its end did not move.
        prev_models: &[Mat4],
    ) -> Result<std::collections::HashSet<String>, String> {
        // Wall-clock CPU time for this call, for `FrameStats::cpu_frame_time_ms`.
        let frame_start = bsengine_core::clock::Instant::now();
        // Custom shaders whose device verdict arrived since the last frame
        // start drawing from this one.
        self.settle_custom_shaders();
        self.capture_time = elapsed_seconds;

        // The sub-pixel TAA jitter belongs to *rasterization only*, so it is
        // applied here rather than by the caller, and only to the matrix the
        // vertex shader uses. `unjittered_view_proj` stays untouched and is
        // what the reprojection matrices uploaded below are built from --
        // reprojecting through a jittered matrix would chase the jitter
        // instead of the camera and never converge. See `jittered_view_proj`
        // for why the offset goes where it does.
        let raster_view_proj = jittered_view_proj(view_proj, cam_proj, jitter_clip);

        let cascade_count = cascades
            .view_projs
            .len()
            .clamp(1, crate::shadow::MAX_CASCADES);
        let mut cascade_view_proj =
            [Mat4::IDENTITY.to_cols_array_2d(); crate::shadow::MAX_CASCADES];
        // Unused entries sit past any depth the shader can compute, so its
        // comparison chain falls through to the last live cascade without
        // having to branch on the count.
        let mut cascade_splits = [f32::MAX; 4];
        for i in 0..cascade_count {
            cascade_view_proj[i] = cascades.view_projs[i].to_cols_array_2d();
            cascade_splits[i] = cascades.splits.get(i).copied().unwrap_or(f32::MAX);
        }
        // The camera's forward axis, recovered from the view-projection: the
        // third row of the inverse rotation. Cascades are sliced along this
        // axis, so the fragment stage has to measure along it too.
        let cam_forward = {
            let inv = raster_view_proj.inverse();
            let near = inv * glam::Vec4::new(0.0, 0.0, 0.0, 1.0);
            let far = inv * glam::Vec4::new(0.0, 0.0, 1.0, 1.0);
            (far.truncate() / far.w - near.truncate() / near.w).normalize_or(Vec3::NEG_Z)
        };
        let camera_data = CameraUniformData {
            view_proj: raster_view_proj.to_cols_array_2d(),
            cascade_view_proj,
            cam_pos: cam_pos.to_array(),
            time: elapsed_seconds,
            cam_forward: cam_forward.to_array(),
            cascade_blend: cascades.blend,
            cascade_splits,
            cascade_count: cascade_count as u32,
            shadow_filter: u32::from(cascades.soft),
            _pad: [0; 2],
            unjittered_view_proj: unjittered_view_proj.to_cols_array_2d(),
            prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
        };
        self.last_soft_shadows = cascades.soft;
        // Every cascade's matrix staged before a single pass is encoded.
        // `queue.write_buffer` is ordered against submits, not passes, so
        // rewriting one slot between passes of this encoder would hand every
        // cascade the last value written -- the same trap the point-shadow
        // loop documents.
        for (i, vp) in cascades.view_projs.iter().take(cascade_count).enumerate() {
            self.queue.write_buffer(
                &self.cascade_uniform_buffer,
                i as u64 * CASCADE_STRIDE,
                bytemuck::cast_slice(&[CascadeUniformData {
                    light_view_proj: vp.to_cols_array_2d(),
                }]),
            );
        }
        self.queue
            .write_buffer(&self.camera_buffer, 0, bytemuck::cast_slice(&[camera_data]));

        // Every shaded light's cookie, spot lights' then point lights', drawn
        // into the atlas together: they share its layers. Before the probe
        // bakes below, which light with these same cookies.
        let shaded_spot_count = light.spot_lights.len().min(MAX_SPOT_LIGHTS);
        let shaded_point_count = light.point_lights.len().min(MAX_POINT_LIGHTS);
        let all_cookie_layers = self.cookies.update(
            &self.device,
            &self.queue,
            tex_registry,
            &light.spot_lights[..shaded_spot_count]
                .iter()
                .map(|sl| sl.cookie)
                .chain(
                    light.point_lights[..shaded_point_count]
                        .iter()
                        .map(|pl| pl.cookie),
                )
                .collect::<Vec<_>>(),
        );
        let (spot_cookie_layers, point_cookie_layers) =
            all_cookie_layers.split_at(shaded_spot_count);
        let mut point_lights_gpu = [PointLightGpu {
            position: [0.0; 3],
            cookie_layer: -1.0,
            color: [0.0; 3],
            intensity: 0.0,
            range: 0.0,
            cookie_qx: 0.0,
            cookie_qy: 0.0,
            cookie_qz: 0.0,
        }; 8];
        let num_point_lights = shaded_point_count as u32;
        for (i, pl) in light.point_lights.iter().enumerate().take(MAX_POINT_LIGHTS) {
            let q = crate::cookie::point_cookie_rotation(pl.rotation);
            point_lights_gpu[i] = PointLightGpu {
                position: pl.position.to_array(),
                cookie_layer: point_cookie_layers[i],
                color: pl.color.to_array(),
                intensity: pl.intensity,
                range: pl.range,
                cookie_qx: q.x,
                cookie_qy: q.y,
                cookie_qz: q.z,
            };
        }
        let mut spot_lights_gpu = [SpotLightGpu {
            position: [0.0; 3],
            cookie_roll: 0.0,
            direction: [0.0, -1.0, 0.0],
            inner_cos: 0.0,
            color: [0.0; 3],
            outer_cos: 0.0,
            intensity: 0.0,
            range: 0.0,
            cookie_layer: -1.0,
            shadow_layer: -1.0,
        }; 8];
        let num_spot_lights = light.spot_lights.len().min(MAX_SPOT_LIGHTS) as u32;
        let shaded_spots = &light.spot_lights[..num_spot_lights as usize];
        let cookie_layers = spot_cookie_layers;
        for (i, sl) in shaded_spots.iter().enumerate() {
            let direction = sl.direction.normalize();
            spot_lights_gpu[i] = SpotLightGpu {
                position: sl.position.to_array(),
                cookie_roll: crate::cookie::cookie_roll(direction, sl.right),
                direction: direction.to_array(),
                inner_cos: sl.inner_angle.cos(),
                color: sl.color.to_array(),
                outer_cos: sl.outer_angle.cos(),
                intensity: sl.intensity,
                range: sl.range,
                // A profile's layer is moved past `PROFILE_LAYER_OFFSET`, which
                // is how the shader knows to read it by direction.
                cookie_layer: if sl.cookie_is_profile && cookie_layers[i] >= 0.0 {
                    cookie_layers[i] + crate::cookie::PROFILE_LAYER_OFFSET
                } else {
                    cookie_layers[i]
                },
                // -1 for none: a light without shadows has no map read, and
                // none drawn either (`shadow_casters`).
                shadow_layer: if sl.shadows { i as f32 } else { -1.0 },
            };
        }
        // Each shaded spot light's shadow view: into the lighting shaders'
        // uniform, and into the cascade uniform past the cascades, where the
        // shadow pipeline the spot passes share reads its matrix. Staged here,
        // before any pass is encoded, for the write_buffer ordering reason the
        // cascades give.
        // The rect lights' maps follow, from `RECT_SHADOW_BASE`, in the order
        // `RectLightUniform::new` gives them their layers.
        let shadow_casters: Vec<(usize, Mat4)> = shaded_spots
            .iter()
            .enumerate()
            .filter(|(_, sl)| sl.shadows)
            .map(|(i, sl)| {
                (
                    i,
                    crate::spot_shadow::spot_shadow_view_proj(
                        sl.position,
                        sl.direction,
                        sl.outer_angle,
                        sl.range,
                    ),
                )
            })
            .chain(
                light
                    .rect_lights
                    .iter()
                    .take(crate::area_light::MAX_RECT_LIGHTS)
                    .enumerate()
                    // Layers by slot, so they match `RectLightUniform::new`;
                    // a panel without shadows leaves its layer undrawn.
                    .filter(|(_, rl)| rl.shadows)
                    .map(|(i, rl)| {
                        (
                            crate::spot_shadow::RECT_SHADOW_BASE + i,
                            crate::spot_shadow::rect_shadow_view_proj(
                                rl.position,
                                rl.half_width,
                                rl.half_height,
                                rl.range,
                            ),
                        )
                    }),
            )
            .collect();
        let mut spot_shadow_data = crate::spot_shadow::SpotShadowUniform {
            view_proj: [Mat4::IDENTITY.to_cols_array_2d(); crate::spot_shadow::SHADOW_LAYERS],
        };
        for &(layer, vp) in &shadow_casters {
            spot_shadow_data.view_proj[layer] = vp.to_cols_array_2d();
            self.queue.write_buffer(
                &self.cascade_uniform_buffer,
                (crate::shadow::MAX_CASCADES + layer) as u64 * CASCADE_STRIDE,
                bytemuck::cast_slice(&[CascadeUniformData {
                    light_view_proj: vp.to_cols_array_2d(),
                }]),
            );
        }
        self.queue.write_buffer(
            &self.spot_shadow_buffer,
            0,
            bytemuck::bytes_of(&spot_shadow_data),
        );
        // One bit per shaded light, in the slot order the shader loops in.
        let mask = |baked: &mut dyn Iterator<Item = bool>| {
            baked
                .enumerate()
                .fold(0u32, |m, (i, b)| m | (u32::from(b) << i))
        };
        let light_data = LightUniformData {
            direction: light.direction.normalize().to_array(),
            sun_baked: u32::from(light.sun_baked),
            color: light.color.to_array(),
            point_baked_mask: mask(
                &mut light
                    .point_lights
                    .iter()
                    .take(MAX_POINT_LIGHTS)
                    .map(|p| p.baked),
            ),
            ambient: light.ambient.to_array(),
            num_point_lights,
            point_lights: point_lights_gpu,
            num_spot_lights,
            // The maps and the flag come from the same place, so the shader
            // can never sample dummy cubemaps as if they were an environment.
            ibl_enabled: u32::from(self.ibl.is_some()),
            ibl_max_mip: (crate::ibl::PREFILTER_MIP_LEVELS - 1) as f32,
            spot_baked_mask: mask(
                &mut light
                    .spot_lights
                    .iter()
                    .take(MAX_SPOT_LIGHTS)
                    .map(|l| l.baked),
            ),
            spot_lights: spot_lights_gpu,
        };
        self.queue
            .write_buffer(&self.light_buffer, 0, bytemuck::cast_slice(&[light_data]));
        self.queue.write_buffer(
            &self.rect_light_buffer,
            0,
            bytemuck::bytes_of(&crate::area_light::RectLightUniform::new(
                &light.rect_lights,
            )),
        );

        // Staged into one buffer and written once, rather than a `write_buffer`
        // per object. PR #1833's sweep measured that call pattern at 6.2µs per
        // object -- 31ms of a 70ms frame at 5,000 objects, 44% of it. Batching
        // recovers all of it: the bulk version measured 39.0ms against 39.2ms
        // for disabling the writes entirely, so the cost was per-call overhead
        // rather than moving the data.
        //
        // Sized to the actual object count, not `MAX_OBJECTS`, so a small scene
        // does not allocate for a large one.
        let staged_count = draw_calls.len().min(MAX_OBJECTS);
        // Each draw's lightmap layer, drawn into the array first: the layer is
        // written into the model entry below. A draw whose lightmap texture is
        // not on the GPU yet gets -1, i.e. shades without one.
        //
        // The terrain chunks' after the meshes', in the same call: `update`
        // hands layers out afresh on every call, so a second call for the
        // terrain would give its atlas layer 0 -- the one the meshes' first
        // atlas had just been given -- and redraw the array under them.
        // `terrain_lightmap_layers` is the terrain's part of the answer.
        let mut lightmap_layers = self.lightmaps.update(
            &self.device,
            &self.queue,
            tex_registry,
            &draw_calls[..staged_count]
                .iter()
                .map(|(_, _, _, mat, _)| mat.lightmap.map(|l| (l.texture_id, l.direction_id)))
                .chain(
                    terrain_draw_calls
                        .iter()
                        .map(|c| c.lightmap.map(|l| (l.texture_id, l.direction_id))),
                )
                .collect::<Vec<_>>(),
        );
        let terrain_lightmap_layers = lightmap_layers.split_off(staged_count);
        // Each draw's material textures as one group 3 (`material_textures`),
        // built before any pass binds one: the passes borrow `self` shared.
        self.material_textures.begin_frame();
        for (_, _, tex_id, mat, _) in draw_calls.iter() {
            self.material_textures.prepare(
                &self.device,
                material_texture_ids(*tex_id, mat),
                tex_registry,
            );
        }
        let mut staging = vec![0u8; staged_count * MODEL_STRIDE as usize];
        self.mapped_draws = MappedDraws::default();
        let on_gpu = |id: Option<u64>| {
            id.is_some_and(|id| tex_registry.is_some_and(|r| r.generation(id).is_some()))
        };
        for (i, (_, model, _, mat, _)) in draw_calls.iter().enumerate() {
            if i >= MAX_OBJECTS {
                break;
            }
            // 0 means "no normal map", which the shader skips outright: a map
            // not on the GPU yet is no map, and the default flat texture would
            // not read back as exactly flat (`material_textures`).
            let normal_scale = match mat.normal_texture {
                Some(id) if tex_registry.is_some_and(|r| r.generation(id).is_some()) => {
                    mat.normal_scale
                }
                _ => 0.0,
            };
            if normal_scale != 0.0 {
                self.mapped_draws.normal += 1;
            }
            self.mapped_draws.orm += u32::from(on_gpu(mat.orm_texture));
            self.mapped_draws.emissive += u32::from(on_gpu(mat.emissive_texture));
            // Absent (an empty slice, or a draw past its end) means it did
            // not move: the velocity is then the camera's alone.
            let prev_model = prev_models.get(i).unwrap_or(model);
            let data = ModelUniformData {
                model: model.to_cols_array_2d(),
                prev_model: prev_model.to_cols_array_2d(),
                metallic: mat.metallic,
                roughness: mat.roughness,
                alpha_cutoff: mat.alpha_cutoff,
                _pad1: 0.0,
                emissive: mat.emissive.to_array(),
                _pad2: 0.0,
                base_color: mat.base_color.to_array(),
                opacity: mat.opacity,
                lightmap_scale_offset: mat
                    .lightmap
                    .map_or([1.0, 1.0, 0.0, 0.0], |l| l.scale_offset),
                lightmap_layer: lightmap_layers[i].0,
                normal_scale,
                occlusion_strength: mat.occlusion_strength,
                lightmap_directional: f32::from(u8::from(lightmap_layers[i].1)),
            };
            let base = i * MODEL_STRIDE as usize;
            staging[base..base + std::mem::size_of::<ModelUniformData>()]
                .copy_from_slice(bytemuck::cast_slice(&[data]));
        }
        if !staging.is_empty() {
            self.queue.write_buffer(&self.model_buffer, 0, &staging);
        }
        warn_if_truncated("draw calls", draw_calls.len());

        // --- light probe bake ---
        // Here, after the light and model uniforms are written and before the
        // frame's own encoder exists: `capture_probes` reuses both of those
        // buffers, and `bake_probes` submits its own encoder and blocks on a
        // readback, which is cleaner to do outside the frame's encoder than
        // interleaved with it.
        //
        // `fast_render` never bakes. 192 render passes plus a synchronous map
        // is precisely the expensive work that mode exists to skip, and the
        // neutral result -- an `enabled: 0` grid -- is what the shadow pass's
        // "clear to nothing occludes anything" is for shadows. Folding it into
        // the comparison rather than guarding the call keeps a fast_render
        // surface at zero bakes rather than one per frame.
        // Before the probe captures below, which draw the terrain too: they
        // need its slots written and its layer groups made, as the passes do.
        // Terrain chunks that will actually draw, each with the model-buffer
        // slot it uses.
        //
        // Computed once because the numbering *skips* chunks whose mesh or
        // textures have not loaded. Deriving it separately in the prepass and
        // the main pass would be the same rule implemented twice, and the two
        // would disagree the moment one of those lookups failed -- which is not
        // an error anywhere, just a chunk drawn with another chunk's matrix.
        //
        // Slots start after the ones `draw_calls` used, and stop at
        // `MAX_OBJECTS` the same way those do.
        let terrain_plan: Vec<(usize, usize)> = {
            let mut plan = Vec::new();
            let mut slot = draw_calls.len().min(MAX_OBJECTS);
            for (i, call) in terrain_draw_calls.iter().enumerate() {
                let (mesh_id, layer_ids, weight_id) = (&call.mesh_id, &call.layers, &call.weight);
                if slot >= MAX_OBJECTS {
                    break;
                }
                if registry.get(*mesh_id).is_none() {
                    continue;
                }
                let Some(tex_reg) = tex_registry else {
                    continue;
                };
                if layer_ids.iter().any(|id| tex_reg.get_view(*id).is_none())
                    || tex_reg.get_view(*weight_id).is_none()
                {
                    continue;
                }
                plan.push((i, slot));
                slot += 1;
            }
            plan
        };
        // Each planned chunk's group 3, made here rather than in the main
        // pass: filling a layer array submits its own copies or draws, which
        // have to be on the queue before the frame's encoder is, and the pass
        // holds `self` borrowed. A chunk the plan let through has its layer
        // and weight textures on the GPU, which is all the colour array
        // needs; a normal map that is not (none named, or still loading) is
        // an empty layer the flags shade flat.
        // One per entry of `terrain_plan`, in its order: the plan already
        // decided which chunks draw, and found the registry and each chunk's
        // weight texture to be there.
        let terrain_bind_groups: Vec<wgpu::BindGroup> = terrain_plan
            .iter()
            .map(|&(i, _)| {
                use crate::terrain_layers::LayerKind;
                use wgpu::util::DeviceExt;
                let tex_reg = tex_registry.expect("the plan holds chunks only with a registry");
                let call = &terrain_draw_calls[i];
                let (colours, _) = self.terrain_layers.get(
                    &self.device,
                    &self.queue,
                    tex_reg,
                    LayerKind::Colour,
                    call.layers.map(Some),
                );
                let (normals, has_normal) = self.terrain_layers.get(
                    &self.device,
                    &self.queue,
                    tex_reg,
                    LayerKind::Data,
                    call.normals,
                );
                let (orms, has_orm) = self.terrain_layers.get(
                    &self.device,
                    &self.queue,
                    tex_reg,
                    LayerKind::Data,
                    call.orms,
                );
                let flags = self
                    .terrain_layer_flags
                    .entry(has_normal | has_orm << 4)
                    .or_insert_with(|| {
                        let bits = |mask: u32| std::array::from_fn(|l| (mask >> l & 1) as f32);
                        let uniform = TerrainLayersUniform {
                            has_normal: bits(has_normal),
                            has_orm: bits(has_orm),
                        };
                        self.device
                            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                                label: Some("terrain layer flags"),
                                contents: bytemuck::cast_slice(&[uniform]),
                                usage: wgpu::BufferUsages::UNIFORM,
                            })
                    });
                let weight = tex_reg
                    .get_view(call.weight)
                    .expect("the plan checked the weight texture");
                self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("terrain bg"),
                    layout: &self.terrain_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&colours),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(weight),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&self._sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::TextureView(&normals),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: flags.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: wgpu::BindingResource::TextureView(&orms),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: wgpu::BindingResource::Sampler(&self.terrain_layer_sampler),
                        },
                    ],
                })
            })
            .collect();
        // Arrays no chunk asked for this frame -- a terrain removed, or given
        // other textures -- are dropped now rather than held for good.
        self.terrain_layers.sweep();
        // Written before any pass rather than inside the main one, so the depth
        // prepass reads the same matrices the main pass will draw with.
        for &(i, slot) in &terrain_plan {
            let model_data = ModelUniformData {
                model: terrain_draw_calls[i].model.to_cols_array_2d(),
                // Terrain does not move: last frame's matrix is this one, so
                // its velocity (`fragment_velocity`) is the camera's alone.
                prev_model: terrain_draw_calls[i].model.to_cols_array_2d(),
                metallic: 0.0,
                roughness: 0.9,
                // The terrain's layers have no cutout.
                alpha_cutoff: 0.0,
                _pad1: 0.0,
                emissive: [0.0; 3],
                _pad2: 0.0,
                base_color: [1.0, 1.0, 1.0],
                opacity: 1.0,
                // A terrain's lightmap, as a mesh's: its rectangle, and the
                // layer it was drawn into above. Without one the layer is -1,
                // which `shade` reads as none -- every light, baked or not.
                lightmap_scale_offset: terrain_draw_calls[i]
                    .lightmap
                    .map_or([1.0, 1.0, 0.0, 0.0], |l| l.scale_offset),
                lightmap_layer: terrain_lightmap_layers[i].0,
                // Nor a material normal map: its layers' maps are laid on by
                // world axes in its own `surface`, which reads none of these.
                normal_scale: 0.0,
                occlusion_strength: 0.0,
                lightmap_directional: f32::from(u8::from(terrain_lightmap_layers[i].1)),
            };
            self.queue.write_buffer(
                &self.model_buffer,
                slot as u64 * MODEL_STRIDE,
                bytemuck::cast_slice(&[model_data]),
            );
        }

        // The planned chunks as the captures draw them: mesh, slot, layers.
        let terrain_captures: Vec<TerrainCapture<'_>> = terrain_plan
            .iter()
            .zip(&terrain_bind_groups)
            .map(|(&(i, slot), group)| TerrainCapture {
                mesh_id: terrain_draw_calls[i].mesh_id,
                slot,
                group,
            })
            .collect();

        // --- realtime probe volume ---
        // Here for the reason the bake below is: the light and model
        // uniforms are written, the frame's encoder does not exist yet, and
        // the update submits on its own, ahead of the frame in queue order.
        // While it owns the grid the bake leaves it alone; the frame it ends,
        // the grid is cleared and the bake's cache forgotten, so a baked
        // volume (if any) is baked afresh rather than shadowed by a stale
        // realtime header.
        // GPU pass-timing bookkeeping for the profiler (see `next_timed_pass`
        // / `point_shadow_timestamp_writes`). `gpu_pass_index` is a running
        // count of timed passes issued so far this frame -- also the number
        // of query-set slot *pairs* used, since each pass writes a begin and
        // an end timestamp. `gpu_pass_names` is parallel: `gpu_pass_names[i]`
        // names the pass whose timestamps live at slots `2*i`/`2*i+1`. Both
        // stay empty when `!self.timestamp_supported`, since `next_timed_pass`
        // and `point_shadow_timestamp_writes` never advance them in that case.
        //
        // Declared before the realtime probe update, which is the first timed
        // pass of a frame that has one: it is submitted on its own, ahead of
        // the frame, into the same query set the frame resolves at its end.
        let mut gpu_pass_index: u32 = 0;
        let mut gpu_pass_names: Vec<&'static str> = Vec::new();

        let realtime = if self.fast_render {
            None
        } else if !self.caps.realtime_gi {
            // See `RenderCaps::realtime_gi`: the baked volume stands. Said
            // once, not per frame.
            if self.realtime_gi_input.take().is_some() && !self.realtime_gi_unavailable_logged {
                self.realtime_gi_unavailable_logged = true;
                tracing::warn!(
                    "realtime GI is not available on this graphics API (OpenGL ES); \
                     the probe volume keeps its baked lighting"
                );
            }
            None
        } else {
            self.realtime_gi_input.take()
        };
        if let Some(input) = realtime {
            // A slot for the update's compute pass, so the profiler shows what
            // the probes cost on the GPU -- the frame's most expensive work
            // when the volume is realtime, and the one pass that had no
            // timing at all. Taken back if the update dispatched nothing
            // (geometry still on its way back, or a layout the buffer could
            // not hold): a slot that was never written is not a measurement.
            let timed =
                (self.timestamp_supported && gpu_pass_index < MAX_TIMED_PASSES).then(|| {
                    let idx = gpu_pass_index;
                    gpu_pass_index += 1;
                    gpu_pass_names.push("realtime_gi");
                    idx
                });
            fn timestamps(
                idx: Option<u32>,
                set: Option<&wgpu::QuerySet>,
            ) -> Option<wgpu::ComputePassTimestampWrites<'_>> {
                idx.zip(set)
                    .map(|(idx, query_set)| wgpu::ComputePassTimestampWrites {
                        query_set,
                        beginning_of_pass_write_index: Some(idx * 2),
                        end_of_pass_write_index: Some(idx * 2 + 1),
                    })
            }
            self.prepare_lit_gi_groups(&input, tex_registry);
            let lit_surfaces = LitGiAlbedo {
                pipelines: &self.lit_custom_pipelines,
                material_textures: &self.material_textures,
                textures: tex_registry,
                light_bind_group: &self.light_bind_group,
                time: self.capture_time,
            };
            let device = &self.device;
            let gi = self
                .realtime_gi
                .get_or_insert_with(|| crate::realtime_gi::RealtimeGi::new(device));
            let grid = self.probe_layout;
            let dispatched = match gi.update(
                device,
                &self.queue,
                registry,
                tex_registry,
                &self.probe_buffer,
                grid,
                &input,
                &lit_surfaces,
                timestamps(timed, self.timestamp_query_set.as_ref()),
            ) {
                Ok(dispatched) => dispatched,
                // An adaptive layout larger than the buffer: grown, and the
                // update run again on it this frame.
                Err(needed) => {
                    if self.grow_probe_buffer(needed) {
                        let grid = self.probe_layout;
                        let gi = self.realtime_gi.as_mut().expect("made above");
                        matches!(
                            gi.update(
                                &self.device,
                                &self.queue,
                                registry,
                                tex_registry,
                                &self.probe_buffer,
                                grid,
                                &input,
                                // Again: growing the buffer took the surface
                                // whole, which the first one borrowed.
                                &LitGiAlbedo {
                                    pipelines: &self.lit_custom_pipelines,
                                    material_textures: &self.material_textures,
                                    textures: tex_registry,
                                    light_bind_group: &self.light_bind_group,
                                    time: self.capture_time,
                                },
                                timestamps(timed, self.timestamp_query_set.as_ref()),
                            ),
                            Ok(true)
                        )
                    } else {
                        false
                    }
                }
            };
            if timed.is_some() && !dispatched {
                gpu_pass_index -= 1;
                gpu_pass_names.pop();
            }
            self.realtime_gi_active = true;
            // The update writes the whole grid: baked bricks it held are gone,
            // and are uploaded again when the update stops.
            self.uploaded_bricks = None;
        } else if self.realtime_gi_active {
            self.realtime_gi_active = false;
            if let Some(gi) = &mut self.realtime_gi {
                gi.reset();
            }
            self.bake_probes(
                cascades,
                draw_calls,
                registry,
                tex_registry,
                &terrain_captures,
                None,
            );
            self.baked_probe_volume = None;
        }

        // --- baked adaptive probes ---
        // An adaptive volume's bricks, baked offline: uploaded once, when they
        // appear or change, and standing in for the raster bake (which could
        // not hold them) until they go -- then the grid is emptied and the
        // bake below runs as it would have.
        let bricks = if self.fast_render || self.realtime_gi_active {
            None
        } else {
            self.baked_bricks.clone()
        };
        match (&bricks, &self.uploaded_bricks) {
            (Some(b), uploaded) if !uploaded.as_ref().is_some_and(|u| Arc::ptr_eq(u, b)) => {
                let b = Arc::clone(b);
                self.grow_probe_buffer(crate::realtime_gi::probes_needed(&b.layout));
                crate::realtime_gi::upload_baked(
                    &self.queue,
                    &self.probe_buffer,
                    self.probe_layout,
                    &b,
                );
                self.uploaded_bricks = Some(b);
                self.baked_probe_volume = None;
            }
            (None, Some(_)) if !self.realtime_gi_active => {
                self.uploaded_bricks = None;
                self.bake_probes(
                    cascades,
                    draw_calls,
                    registry,
                    tex_registry,
                    &terrain_captures,
                    None,
                );
                self.baked_probe_volume = None;
            }
            _ => {}
        }

        let volume_to_bake =
            if self.fast_render || self.realtime_gi_active || self.uploaded_bricks.is_some() {
                None
            } else {
                light_probes
            };
        // A bake happens only when the volume appears or its own parameters
        // change. Note this tracks the *volume*, not the scene inside it:
        // moving a wall after load does not re-bake, and the floor keeps the
        // colour that wall used to bleed onto it. That is the accepted cost of
        // baking once, which is what item 48 asked for.
        if self.baked_probe_volume != volume_to_bake {
            self.bake_probes(
                cascades,
                draw_calls,
                registry,
                tex_registry,
                &terrain_captures,
                volume_to_bake,
            );
            self.baked_probe_volume = volume_to_bake;
        }

        // --- reflection probe capture ---
        // Same place and same rules as the light-probe bake above: after the
        // uniforms it reuses are written, never under `fast_render`, and only
        // when the list of probes differs from the one last captured.
        let reflections_to_capture: &[ReflectionProbeParams] = if self.fast_render {
            &[]
        } else {
            &reflection_probes[..reflection_probes
                .len()
                .min(bsengine_core::MAX_REFLECTION_PROBES)]
        };
        if self.captured_reflection_probes != reflections_to_capture {
            self.bake_reflection_probes(
                cascades,
                draw_calls,
                registry,
                tex_registry,
                &terrain_captures,
                reflections_to_capture,
            );
            self.captured_reflection_probes = reflections_to_capture.to_vec();
            self.reflection_refresh = None;
        }
        if !self.fast_render {
            self.refresh_realtime_reflection(
                cascades,
                draw_calls,
                registry,
                tex_registry,
                &terrain_captures,
            );
        }

        // Per-frame draw-call/triangle counters for the profiler. Local to
        // this call (not a shared atomic like texture memory), since
        // `mesh_thumbnail.rs`'s `render_thumbnail` can run mid-frame and
        // must never inflate this frame's `FrameStats`.
        let mut frame_draw_calls: u32 = 0;
        // Objects, as distinct from draw calls: an instanced pass submits
        // many objects per call, so these two diverge once batching is on.
        let mut frame_objects_drawn: u32 = 0;
        let mut frame_triangles: u64 = 0;

        // `presentable` is the swapchain frame to hand back at the end of the
        // function, and is `None` when rendering offscreen.
        let (output_view, presentable) = self.output.acquire()?;
        // Where the frame is drawn: the output itself, or, for an output that
        // cannot encode sRGB (an Android GLES surface), the sRGB texture
        // `SrgbEncode` encodes into it at the end of the frame. Every pass
        // below draws into `view` and never sees the difference.
        let view = match &self.srgb_encode {
            Some(encode) => encode.frame_view().clone(),
            None => output_view.clone(),
        };
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("render encoder"),
            });

        // --- post-process config upload ---
        {
            let b = bloom.unwrap_or_default();
            let tm = tone_map.unwrap_or_default();
            let ao = ambient_occlusion.unwrap_or_default();
            let grade = color_grading.as_ref();
            let grade_filter = grade.map(|g| *g.color_filter).unwrap_or(Vec3::ONE);
            let vignette = self.vignette.filter(|v| v.enabled);
            let vignette_color = vignette.map(|v| *v.color).unwrap_or(Vec3::ZERO);
            let tonemap_mode = match tm.mode {
                bsengine_core::ToneMappingMode::None => 0u32,
                bsengine_core::ToneMappingMode::Reinhard => 1,
                bsengine_core::ToneMappingMode::ReinhardLuminance => 2,
                bsengine_core::ToneMappingMode::Aces => 3,
                bsengine_core::ToneMappingMode::Filmic => 4,
            };
            let pp_config = crate::post_process::PostProcessConfigGpu {
                bloom_threshold: b.threshold,
                bloom_softness: b.softness,
                bloom_intensity: b.intensity,
                bloom_radius: b.radius,
                bloom_enabled: b.enabled as u32,
                tonemap_mode,
                tonemap_exposure: tm.exposure,
                tonemap_enabled: tm.enabled as u32,
                ssao_radius: ao.radius,
                ssao_bias: ao.bias,
                ssao_intensity: ao.intensity,
                ssao_sample_count: ao.sample_count,
                ssao_enabled: ao.enabled as u32,
                // Not `taa.unwrap_or_default()` like the three effects above:
                // `Taa::default()` is enabled, and for TAA an absent component
                // has to mean *off* -- that is what leaves every pre-existing
                // pixel test rendering exactly as it did before.
                taa_enabled: taa.map(|t| t.enabled).unwrap_or(false) as u32,
                taa_history_blend: taa.map(|t| t.history_blend).unwrap_or(0.0),
                taa_clamp_strength: taa.map(|t| t.clamp_strength).unwrap_or(0.0),
                // Absent means off, like TAA and unlike bloom: a camera with
                // no `ColorGrading` must keep its tonemapped colour exactly.
                grade_enabled: grade.map(|g| g.enabled).unwrap_or(false) as u32,
                grade_contrast: grade.map(|g| g.contrast).unwrap_or(1.0),
                grade_saturation: grade.map(|g| g.saturation).unwrap_or(1.0),
                grade_lut_contribution: grade.map(|g| g.lut_contribution).unwrap_or(0.0),
                grade_filter_r: grade_filter.x,
                grade_filter_g: grade_filter.y,
                grade_filter_b: grade_filter.z,
                // What the post pass holds, not what the component names:
                // a LUT still loading, or refused, has size 0 and is skipped.
                grade_lut_size: self.post_process.lut_size(),
                vignette_r: vignette_color.x,
                vignette_g: vignette_color.y,
                vignette_b: vignette_color.z,
                vignette_intensity: vignette.map(|v| v.intensity).unwrap_or(0.0),
                vignette_smoothness: vignette.map(|v| v.smoothness).unwrap_or(0.0),
                _vignette_pad: [0; 3],
            };
            self.last_color_grading = color_grading;
            self.post_process.update_config(&self.queue, pp_config);
            self.post_process.update_dof(&self.queue, depth_of_field);
            // Every frame, on or off: it also advances the "previous camera
            // is one this frame moved from" flag, which the camera pair
            // uploaded below needs to be trusted.
            self.post_process
                .update_motion_blur(&self.queue, motion_blur);
            self.post_process.update_fxaa(&self.queue, fxaa);
            self.post_process
                .update_smaa(&self.device, &self.queue, smaa);
            let inv_proj = cam_proj.inverse();
            self.post_process.update_ssao_camera(
                &self.queue,
                crate::post_process::SsaoCameraGpu {
                    proj: cam_proj.to_cols_array_2d(),
                    inv_proj: inv_proj.to_cols_array_2d(),
                },
            );
            // Unjittered, like TAA's: a trace through jittered matrices would
            // chase the jitter and the reflection would swim against the
            // surface carrying it.
            let ssr_settings =
                ssr.map(|s| s.clamped())
                    .unwrap_or_else(|| bsengine_core::ScreenSpaceReflections {
                        enabled: false,
                        ..Default::default()
                    });
            let ssr_intensity = ssr.map(|s| s.effective_intensity()).unwrap_or(0.0);
            self.post_process.update_ssr_camera(
                &self.queue,
                crate::post_process::SsrCameraGpu {
                    view: (cam_proj.inverse() * unjittered_view_proj).to_cols_array_2d(),
                    proj: cam_proj.to_cols_array_2d(),
                    inv_view_proj: unjittered_view_proj.inverse().to_cols_array_2d(),
                    cam_pos: [cam_pos.x, cam_pos.y, cam_pos.z, ssr_settings.max_roughness],
                    params: [
                        ssr_settings.steps as f32,
                        ssr_settings.stride,
                        ssr_settings.thickness,
                        ssr_intensity,
                    ],
                    prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
                    misc: [0.0; 4],
                },
            );
            // Screen-space GI's trace, through the same unjittered matrices
            // as the reflection's, for the same reason; turned every frame.
            let ssgi = self.ssgi.map(|s| s.clamped());
            self.post_process.update_ssgi_camera(
                &self.queue,
                crate::post_process::SsgiCameraGpu {
                    view: (cam_proj.inverse() * unjittered_view_proj).to_cols_array_2d(),
                    proj: cam_proj.to_cols_array_2d(),
                    inv_view_proj: unjittered_view_proj.inverse().to_cols_array_2d(),
                    cam_pos: [cam_pos.x, cam_pos.y, cam_pos.z, frame_index as f32],
                    params: ssgi.map_or([0.0; 4], |s| {
                        [s.rays as f32, s.steps as f32, s.stride, s.thickness]
                    }),
                    params2: [
                        self.ssgi.map_or(0.0, |s| s.effective_intensity()),
                        0.0,
                        0.0,
                        0.0,
                    ],
                    prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
                    misc: [0.0; 4],
                },
            );
            // Both matrices are the unjittered ones on purpose -- see
            // `TaaCameraGpu` and the jitter comment at the top of this
            // function.
            self.post_process.update_taa_camera(
                &self.queue,
                crate::post_process::TaaCameraGpu {
                    inv_view_proj: unjittered_view_proj.inverse().to_cols_array_2d(),
                    prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
                },
            );

            // Volumetric fog. An absent component -- and a present but
            // disabled one -- uploads `enabled: 0`, which makes the apply
            // pass an exact passthrough. That is what leaves every scene
            // that never asks for fog rendering as it did before the froxel
            // volumes existed.
            let active_fog = fog.filter(|f| f.enabled);
            let (fog_near, fog_far) = camera_near_far(cam_proj);
            self.post_process.update_fog(
                &self.queue,
                crate::post_process::FogUniform {
                    // The *jittered* matrix, matching what actually
                    // rasterised the depth buffer the apply pass unprojects.
                    // With TAA off the two are identical; with it on, the
                    // unjittered one would read depth a fraction of a pixel
                    // off its own reconstruction.
                    inv_view_proj: raster_view_proj.inverse().to_cols_array_2d(),
                    // The same matrices the shadow passes below rasterise
                    // with and the scene shader tests surfaces against, plus
                    // the splits and forward axis it selects between them by.
                    // Sharing all of it is what lets a froxel and a surface at
                    // one world position agree about whether they are in
                    // shadow -- with cascades that means agreeing on *which*
                    // map to ask, not merely on one matrix.
                    cascade_view_proj,
                    cascade_splits,
                    cascade_count: cascade_count as u32,
                    cascade_blend: cascades.blend,
                    cam_forward: cam_forward.to_array(),
                    // The *unjittered* pair, unlike `inv_view_proj` above and
                    // for the same reason `TaaCameraGpu` uses unjittered
                    // matrices: reprojection has to follow the camera, and
                    // chasing a sub-pixel offset would stop the accumulation
                    // ever settling. Inverted here rather than stored inverted
                    // because the froxel reprojection needs both directions and
                    // the TAA resolve needs only one.
                    prev_view_proj: self.prev_unjittered_view_proj.to_cols_array_2d(),
                    prev_inv_view_proj: self.prev_unjittered_view_proj.inverse().to_cols_array_2d(),
                    camera_pos: cam_pos.to_array(),
                    near: fog_near,
                    // Toward the light, which is the convention the scene
                    // shader's `let l = normalize(-light.direction)` uses.
                    // Handing over the travel direction instead would flip
                    // the phase function and darken exactly the view that
                    // should be brightest.
                    light_dir: (-light.direction.normalize_or_zero()).to_array(),
                    far: fog_far,
                    light_color: light.color.to_array(),
                    density: active_fog.map(|f| f.density).unwrap_or(0.0),
                    fog_color: active_fog.map(|f| *f.color).unwrap_or(Vec3::ONE).to_array(),
                    anisotropy: active_fog.map(|f| f.anisotropy).unwrap_or(0.0),
                    prev_camera_pos: self.prev_camera_pos.to_array(),
                    enabled: u32::from(active_fog.is_some()),
                    // Unconditional, unlike `jitter_clip`: the depth dither is
                    // not part of TAA and runs on every foggy frame.
                    frame_index,
                    // Stamped by `update_fog` from the ping-pong's own state;
                    // see `FogUniform::history_valid`.
                    history_valid: 0,
                    _pad0: 0.0,
                },
            );
        }

        // --- instanced batch building ---
        //
        // Every pass's slot lists live in one array, built before any pass
        // is encoded so the whole frame costs a single upload. The
        // directional pass's list goes first, then one per active point
        // light. Each batch reaches its own list through a dynamic offset.
        let active_lights: Vec<_> = light.point_lights.iter().take(MAX_POINT_LIGHTS).collect();
        let mut frame_slots: Vec<u32> = Vec::new();
        // Gated on `fast_render` because that mode clears the directional
        // shadow map without drawing into it. The point-shadow passes are
        // not gated, and neither is their batching below.
        // A caster with an `alpha_cutoff` is in no batch: it is drawn after
        // them, alone, through the clip pipelines (`draw_clipped_casters`),
        // and on every adapter -- instanced or not -- since its texture is
        // its own. `clips` says which; every shadow pass below skips those in
        // its usual loop and draws them at its end.
        let clips = |i: usize| draw_calls[i].3.alpha_cutoff > 0.0;
        let clipped_casters: Vec<usize> = (0..draw_calls.len().min(MAX_OBJECTS))
            .filter(|&i| clips(i))
            .collect();
        // A lit custom shader's clipped casters draw through views of their
        // own (`clip_view_buffer`): every shadow view staged here, before
        // any pass is encoded, for the `write_buffer` ordering reason the
        // cascades' staging gives. Only on a frame with such a caster.
        let lit_clipped = clipped_casters.iter().any(|&i| {
            draw_calls[i]
                .4
                .as_deref()
                .and_then(|p| self.lit_custom_pipelines.get(p))
                .is_some_and(|l| l.shadow_clip.is_some())
        });
        if lit_clipped {
            let clip_view = |view_proj: Mat4, light_pos: Vec3| ProbeCaptureUniformData {
                view_proj: view_proj.to_cols_array_2d(),
                light_view_proj: Mat4::IDENTITY.to_cols_array_2d(),
                inv_view_proj: Mat4::IDENTITY.to_cols_array_2d(),
                // The frame's camera, not the light: see
                // `shadow_clip_lit_wgsl`.
                probe_pos: cam_pos.to_array(),
                cascade_layer: 0,
                face_forward: cam_forward.to_array(),
                time: elapsed_seconds,
                light_pos: light_pos.to_array(),
                _light_pad: 0.0,
            };
            let mut views: Vec<(usize, ProbeCaptureUniformData)> = Vec::new();
            for (i, vp) in cascades.view_projs.iter().take(cascade_count).enumerate() {
                views.push((i, clip_view(*vp, Vec3::ZERO)));
            }
            for &(layer, vp) in &shadow_casters {
                views.push((
                    crate::shadow::MAX_CASCADES + layer,
                    clip_view(vp, Vec3::ZERO),
                ));
            }
            for (light_idx, pl) in active_lights.iter().enumerate() {
                let face_view_projs = point_light_face_view_projs(pl.position, pl.range);
                for (face, vp) in face_view_projs.iter().enumerate() {
                    views.push((
                        CLIP_VIEW_POINT_BASE + light_idx * 6 + face,
                        clip_view(*vp, pl.position),
                    ));
                }
            }
            for (slot, data) in views {
                self.queue.write_buffer(
                    &self.clip_view_buffer,
                    slot as u64 * PROBE_CAPTURE_STRIDE,
                    bytemuck::cast_slice(&[data]),
                );
            }
        }
        let directional_batches = if self.instancing_supported && !self.fast_render {
            let indices: Vec<usize> = (0..draw_calls.len().min(MAX_OBJECTS))
                .filter(|&i| !clips(i))
                .collect();
            crate::instancing::build_batches(&indices, draw_calls, &mut frame_slots)
        } else {
            Vec::new()
        };

        // Which objects can possibly cast into each light, decided once per
        // light rather than once per face -- the answer is the same for all
        // six, since the test is a distance to the light's centre and not to
        // any one face.
        //
        // Before this, every camera-visible object was drawn into all six
        // faces of every light with no light-side test at all. A
        // 1,231-entity level with one `range: 45` point light issued 6,333
        // draw calls, most of them geometry that could not reach the light;
        // `games/scale-level` measured that at ~18ms per point light, and
        // filling MAX_POINT_LIGHTS took the frame to 165ms.
        //
        // Conservative in the same direction item 46's occlusion culling is:
        // the sphere radius is *added* to the range, so a borderline object
        // is kept. Culling a caster that should have cast is a visible bug
        // (a missing shadow); keeping one that could not is only wasted work.
        let point_castable: Vec<Vec<usize>> = active_lights
            .iter()
            .map(|pl| {
                let light_pos = pl.position;
                draw_calls
                    .iter()
                    .enumerate()
                    .take(MAX_OBJECTS)
                    .filter_map(|(i, (mesh_id, model, _, _, _))| {
                        let (local_center, local_radius) = registry.get_bounds(*mesh_id)?;
                        let center = (*model * local_center.extend(1.0)).truncate();
                        let max_scale = model
                            .x_axis
                            .truncate()
                            .length()
                            .max(model.y_axis.truncate().length())
                            .max(model.z_axis.truncate().length());
                        let world_radius = local_radius * max_scale.max(1.0);
                        (center.distance(light_pos) <= pl.range + world_radius).then_some(i)
                    })
                    .collect()
            })
            .collect();
        // One batch list per light, shared by all six of its cube faces.
        let mut point_batches: Vec<Vec<crate::instancing::Batch>> = Vec::new();
        if self.instancing_supported {
            for castable in &point_castable {
                let unclipped: Vec<usize> =
                    castable.iter().copied().filter(|&i| !clips(i)).collect();
                point_batches.push(crate::instancing::build_batches(
                    &unclipped,
                    draw_calls,
                    &mut frame_slots,
                ));
            }
        }
        if !frame_slots.is_empty() {
            let staged = frame_slots.len().min(MAX_SLOTS);
            self.queue.write_buffer(
                &self.slot_buffer,
                0,
                bytemuck::cast_slice(&frame_slots[..staged]),
            );
            warn_if_slots_truncated(frame_slots.len());
        }

        // --- shadow pass ---
        // In fast_render mode this still clears the shadow map to depth=1.0
        // (max distance -- "nothing occludes anything"), which reads as
        // fully lit, but skips redrawing every object into it. See the
        // design doc for why clearing (not skipping the pass outright) is
        // required for correctness.
        // One pass per cascade. Every cascade's uniform was staged above,
        // before this loop, for the write_buffer ordering reason noted there.
        for (cascade, pass_name) in CASCADE_PASS_NAMES.iter().enumerate().take(cascade_count) {
            let mut shadow_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("shadow pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.shadow_cascade_views[cascade],
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: self.next_timed_pass(
                    pass_name,
                    &mut gpu_pass_index,
                    &mut gpu_pass_names,
                ),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if !self.fast_render {
                shadow_pass.set_pipeline(&self.shadow_pipeline);
                shadow_pass.set_bind_group(
                    0,
                    &self.cascade_bind_group,
                    &[(cascade as u64 * CASCADE_STRIDE) as u32],
                );
                if self.instancing_supported {
                    for batch in &directional_batches {
                        // One registry lookup per batch, where the
                        // per-object path needed one per object.
                        let Some(mesh) = registry.get(batch.mesh_id) else {
                            continue;
                        };
                        shadow_pass.set_bind_group(
                            1,
                            &self.model_storage_bind_group,
                            &[batch.slot_base * std::mem::size_of::<u32>() as u32],
                        );
                        shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                        shadow_pass.set_index_buffer(
                            mesh.index_buffer.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..batch.count);
                        frame_draw_calls += 1;
                        frame_objects_drawn += batch.count;
                        // Triangles are per instance, so batching must not
                        // deflate this the way it deflates draw calls.
                        frame_triangles += (mesh.index_count / 3) as u64 * batch.count as u64;
                    }
                } else {
                    for (i, (mesh_id, _, _, _, _)) in draw_calls.iter().enumerate() {
                        if i >= MAX_OBJECTS {
                            break;
                        }
                        if clips(i) {
                            continue;
                        }
                        let Some(mesh) = registry.get(*mesh_id) else {
                            continue;
                        };
                        let offset = (i as u64 * MODEL_STRIDE) as u32;
                        shadow_pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                        shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                        shadow_pass.set_index_buffer(
                            mesh.index_buffer.slice(..),
                            wgpu::IndexFormat::Uint32,
                        );
                        shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                        frame_draw_calls += 1;
                        frame_objects_drawn += 1;
                        frame_triangles += (mesh.index_count / 3) as u64;
                    }
                }
                let (draws, triangles) = self.draw_clipped_casters(
                    &mut shadow_pass,
                    &self.shadow_clip_pipeline,
                    (
                        &self.cascade_bind_group,
                        (cascade as u64 * CASCADE_STRIDE) as u32,
                    ),
                    (0, cascade),
                    &clipped_casters,
                    draw_calls,
                    registry,
                    tex_registry,
                );
                frame_draw_calls += draws;
                frame_objects_drawn += draws;
                frame_triangles += triangles;
            }
        }

        // --- spot light shadow passes (see `crate::spot_shadow`) ---
        // The directional passes' pipeline and casters, one pass per shaded
        // spot light into its own layer, through the matrix staged above.
        // Cleared and left empty under `fast_render`, as the cascades are.
        // Rect lights' layers too: the same pass for each.
        for &(layer, _) in &shadow_casters {
            let layer_view = &self.spot_shadow_layer_views[layer];
            let mut shadow_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("spot shadow pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: layer_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if self.fast_render {
                continue;
            }
            shadow_pass.set_pipeline(&self.shadow_pipeline);
            shadow_pass.set_bind_group(
                0,
                &self.cascade_bind_group,
                &[((crate::shadow::MAX_CASCADES + layer) as u64 * CASCADE_STRIDE) as u32],
            );
            if self.instancing_supported {
                for batch in &directional_batches {
                    let Some(mesh) = registry.get(batch.mesh_id) else {
                        continue;
                    };
                    shadow_pass.set_bind_group(
                        1,
                        &self.model_storage_bind_group,
                        &[batch.slot_base * std::mem::size_of::<u32>() as u32],
                    );
                    shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    shadow_pass
                        .set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..batch.count);
                    frame_draw_calls += 1;
                    frame_objects_drawn += batch.count;
                    frame_triangles += (mesh.index_count / 3) as u64 * batch.count as u64;
                }
            } else {
                for (i, (mesh_id, _, _, _, _)) in draw_calls.iter().enumerate() {
                    if i >= MAX_OBJECTS {
                        break;
                    }
                    if clips(i) {
                        continue;
                    }
                    let Some(mesh) = registry.get(*mesh_id) else {
                        continue;
                    };
                    let offset = (i as u64 * MODEL_STRIDE) as u32;
                    shadow_pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                    shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    shadow_pass
                        .set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                    frame_draw_calls += 1;
                    frame_objects_drawn += 1;
                    frame_triangles += (mesh.index_count / 3) as u64;
                }
            }
            let (draws, triangles) = self.draw_clipped_casters(
                &mut shadow_pass,
                &self.shadow_clip_pipeline,
                (
                    &self.cascade_bind_group,
                    ((crate::shadow::MAX_CASCADES + layer) as u64 * CASCADE_STRIDE) as u32,
                ),
                (0, crate::shadow::MAX_CASCADES + layer),
                &clipped_casters,
                draw_calls,
                registry,
                tex_registry,
            );
            frame_draw_calls += draws;
            frame_objects_drawn += draws;
            frame_triangles += triangles;
        }

        // --- point light shadow passes (linear-distance cube arrays) ---
        {
            for (light_idx, pl) in active_lights.iter().enumerate() {
                let view_projs = point_light_face_view_projs(pl.position, pl.range);
                for (face, vp) in view_projs.iter().enumerate() {
                    let slot = light_idx * 6 + face;
                    let data = PointShadowUniformData {
                        view_proj: vp.to_cols_array_2d(),
                        light_pos: pl.position.to_array(),
                        _pad: 0.0,
                    };
                    self.queue.write_buffer(
                        &self.point_shadow_uniform_buffer,
                        slot as u64 * POINT_SHADOW_STRIDE,
                        bytemuck::cast_slice(&[data]),
                    );
                }
            }
            // A frame with N active point lights issues N*6 of these passes
            // (one per cube face). That's up to 48 with MAX_POINT_LIGHTS --
            // too many to give each its own query-set slot pair without the
            // set growing unboundedly. Instead this reserves a single
            // "point_shadow" slot up front and brackets the whole loop:
            // the very first face's pass writes the begin timestamp, the
            // very last face's pass writes the end timestamp, and everything
            // in between is untimed. The result is one aggregate GPU
            // duration covering every point-light shadow face this frame.
            let point_shadow_pass_index = if active_lights.is_empty()
                || !self.timestamp_supported
                || gpu_pass_index >= MAX_TIMED_PASSES
            {
                None
            } else {
                let idx = gpu_pass_index;
                gpu_pass_index += 1;
                gpu_pass_names.push("point_shadow");
                Some(idx)
            };
            let total_point_shadow_passes = active_lights.len() * 6;
            let mut point_shadow_pass_counter = 0usize;
            for (light_idx, _pl) in active_lights.iter().enumerate() {
                // Both computed once per light, above, and shared by all six
                // of this light's cube faces: the range cull is a distance to
                // the light's centre, so it gives the same answer per face.
                let castable = &point_castable[light_idx];
                for face in 0..6usize {
                    let is_first_point_shadow_pass = point_shadow_pass_counter == 0;
                    let is_last_point_shadow_pass =
                        point_shadow_pass_counter + 1 == total_point_shadow_passes;
                    let slot = light_idx * 6 + face;
                    let layer_view = self._point_shadow_color_texture.create_view(
                        &wgpu::TextureViewDescriptor {
                            label: Some("point shadow layer view"),
                            dimension: Some(wgpu::TextureViewDimension::D2),
                            base_array_layer: slot as u32,
                            array_layer_count: Some(1),
                            ..Default::default()
                        },
                    );
                    let mut point_shadow_pass =
                        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("point shadow pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &layer_view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: 1.0e6,
                                        g: 0.0,
                                        b: 0.0,
                                        a: 1.0,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: Some(
                                wgpu::RenderPassDepthStencilAttachment {
                                    view: &self.point_shadow_depth_view,
                                    depth_ops: Some(wgpu::Operations {
                                        load: wgpu::LoadOp::Clear(1.0),
                                        store: wgpu::StoreOp::Store,
                                    }),
                                    stencil_ops: None,
                                },
                            ),
                            timestamp_writes: self.point_shadow_timestamp_writes(
                                point_shadow_pass_index,
                                is_first_point_shadow_pass,
                                is_last_point_shadow_pass,
                            ),
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                    point_shadow_pass.set_pipeline(&self.point_shadow_pipeline);
                    let uniform_offset = (slot as u64 * POINT_SHADOW_STRIDE) as u32;
                    point_shadow_pass.set_bind_group(
                        0,
                        &self.point_shadow_bind_group,
                        &[uniform_offset],
                    );
                    if self.instancing_supported {
                        for batch in &point_batches[light_idx] {
                            let Some(mesh) = registry.get(batch.mesh_id) else {
                                continue;
                            };
                            point_shadow_pass.set_bind_group(
                                1,
                                &self.model_storage_bind_group,
                                &[batch.slot_base * std::mem::size_of::<u32>() as u32],
                            );
                            point_shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                            point_shadow_pass.set_index_buffer(
                                mesh.index_buffer.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            point_shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..batch.count);
                            frame_draw_calls += 1;
                            frame_objects_drawn += batch.count;
                            frame_triangles += (mesh.index_count / 3) as u64 * batch.count as u64;
                        }
                    } else {
                        for &i in castable {
                            if clips(i) {
                                continue;
                            }
                            let Some(mesh) = registry.get(draw_calls[i].0) else {
                                continue;
                            };
                            // `i` is the index into `draw_calls`, not a position
                            // within `castable` -- that index *is* the model
                            // uniform's dynamic offset, and using a filtered
                            // position would hand every object someone else's
                            // transform. `build_batches` carries the same
                            // invariant for the instanced path above.
                            let offset = (i as u64 * MODEL_STRIDE) as u32;
                            point_shadow_pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                            point_shadow_pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                            point_shadow_pass.set_index_buffer(
                                mesh.index_buffer.slice(..),
                                wgpu::IndexFormat::Uint32,
                            );
                            point_shadow_pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                            frame_draw_calls += 1;
                            frame_objects_drawn += 1;
                            frame_triangles += (mesh.index_count / 3) as u64;
                        }
                    }
                    // The light's range-culled casters with a cutoff: the same
                    // `castable` list, so a clipped caster out of range is no
                    // more drawn than an opaque one.
                    let clipped: Vec<usize> =
                        castable.iter().copied().filter(|&i| clips(i)).collect();
                    let (draws, triangles) = self.draw_clipped_casters(
                        &mut point_shadow_pass,
                        &self.point_shadow_clip_pipeline,
                        (&self.point_shadow_bind_group, uniform_offset),
                        (1, CLIP_VIEW_POINT_BASE + slot),
                        &clipped,
                        draw_calls,
                        registry,
                        tex_registry,
                    );
                    frame_draw_calls += draws;
                    frame_objects_drawn += draws;
                    frame_triangles += triangles;
                    point_shadow_pass_counter += 1;
                }
            }
        }

        // Opaque and transparent draws are separated here, and each keeps its
        // ORIGINAL index. That index is the model uniform's dynamic offset --
        // using a position within a filtered list would hand every object
        // someone else's transform, colour and opacity.
        let mut opaque: Vec<usize> = Vec::new();
        let mut transparent: Vec<usize> = Vec::new();
        for (i, (_, _, _, params, custom_path)) in draw_calls.iter().enumerate().take(MAX_OBJECTS) {
            // A transparent lit shader's draws blend whatever the material's
            // opacity: its `surface` says how see-through each pixel is.
            // Until its pipelines arrive the draw is the standard material,
            // and goes where its opacity sends it.
            let blends = custom_path
                .as_deref()
                .and_then(|p| self.lit_custom_pipelines.get(p))
                .is_some_and(|lit| lit.blends);
            if params.opacity < 1.0 || blends {
                transparent.push(i);
            } else {
                opaque.push(i);
            }
        }
        // Back to front, so nearer surfaces blend over farther ones. Sorting by
        // the distance to each model's origin is the usual approximation: it is
        // wrong for interpenetrating or very large transparent meshes, which is
        // a limitation to know rather than a bug to chase here.
        // Custom-shaded draws ahead of the rest, keeping each group's order
        // (the unlit ones are then taken out to a pass of their own: see the
        // unlit custom pass before the main pass).
        opaque.sort_by_key(|&i| draw_calls[i].4.is_none());
        transparent.sort_by(|&a, &b| {
            let d = |i: usize| (draw_calls[i].1.w_axis.truncate() - cam_pos).length_squared();
            d(b).partial_cmp(&d(a)).unwrap_or(std::cmp::Ordering::Equal)
        });

        // --- depth prepass + decals ---
        //
        // The decal buffer is projected onto the depth the opaque geometry will
        // have, so that depth has to exist before the opaque pass runs. Both
        // passes are skipped when there are no decals: the prepass is a whole
        // extra pass over the geometry, and a scene without decals should not
        // pay for one.
        //
        // The main pass still clears depth and writes it again rather than
        // loading what the prepass left. Its pipeline compares `Less`, and
        // against depth that is already exact every fragment would fail and
        // nothing would draw at all. Reusing it would need a second pipeline
        // comparing `LessEqual`; the prepass cost is already accepted here and
        // correctness is not worth trading for it.
        let decal_count = if decals.is_empty() {
            0
        } else {
            self.decals.upload(
                &self.device,
                &self.queue,
                decals,
                view_proj,
                bsengine_core::MAX_DECALS,
                tex_registry,
            )
        };
        // The reflections trace from this frame's depth and normals before
        // the opaque pass reads them, so they need the prepass too.
        // Ray-traced reflections trace from the same prepass, under what the
        // screen-space trace finds (or under nothing, with SSR off).
        let rt_pass = self.rt_reflections_frame(unjittered_view_proj, cam_pos);
        let ssr_on = (self.post_process.ssr_enabled() || rt_pass.is_some()) && !self.fast_render;
        if decal_count > 0 || ssr_on {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("depth prepass"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &self.depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: self.next_timed_pass(
                        "depth prepass",
                        &mut gpu_pass_index,
                        &mut gpu_pass_names,
                    ),
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_bind_group(0, &self.camera_bind_group, &[]);
                // Group 2 only for the clip pipeline, whose layout has it
                // (empty); the depth-only one ignores a group past its own.
                pass.set_bind_group(2, &self.empty_bind_group, &[]);
                // The same `opaque` list and the same model-buffer slots the
                // main pass uses below.
                for &i in &opaque {
                    let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
                    let Some(mesh) = registry.get(*mesh_id) else {
                        continue;
                    };
                    // Every pixel is kept at a cutoff of 0, so only a draw
                    // with one pays for the fragment stage. A lit custom
                    // shader's clips by its own `surface`, on the same
                    // layout; until its pipelines arrive the draw is the
                    // standard material, here as in the opaque pass.
                    if mat.alpha_cutoff > 0.0 {
                        let lit = custom_path
                            .as_deref()
                            .and_then(|p| self.lit_custom_pipelines.get(p));
                        pass.set_pipeline(
                            lit.map_or(&*self.depth_clip_pipeline, |l| &*l.depth_clip),
                        );
                        let tex_bg = self
                            .material_textures
                            .group(material_texture_ids(*tex_id, mat), tex_registry);
                        pass.set_bind_group(3, tex_bg, &[]);
                    } else {
                        pass.set_pipeline(&self.depth_prepass_pipeline);
                    }
                    let offset = (i as u64 * MODEL_STRIDE) as u32;
                    pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                    pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                    pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                }
                // Terrain too, through the same depth-only pipeline: a terrain
                // chunk is a mesh with a model matrix as far as depth is
                // concerned, and leaving it out would mean a decal on the
                // ground of a terrain level projects onto the far plane and
                // vanishes -- which is most of what decals are for.
                pass.set_pipeline(&self.depth_prepass_pipeline);
                for &(i, slot) in &terrain_plan {
                    let Some(mesh) = registry.get(terrain_draw_calls[i].mesh_id) else {
                        continue;
                    };
                    pass.set_bind_group(
                        1,
                        &self.model_bind_group,
                        &[(slot as u64 * MODEL_STRIDE) as u32],
                    );
                    pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                    pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                    pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                    pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                }
            }
        }
        if ssr_on {
            // The opaque meshes' and the terrain's normals and roughness on
            // that depth, for the trace. Unlit custom-shaded draws are left at
            // the clear -- no surface, no reflection -- as the trace treats a
            // pixel with no normal. A lit custom shader says what its surface
            // is, through its own pipeline, as it does in the opaque pass.
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("ssr normal prepass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.post_process.ssr_normal_view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    // "No velocity" where nothing is drawn: the trace then
                    // reprojects a hit there by last frame's camera.
                    Some(wgpu::RenderPassColorAttachment {
                        view: &self.post_process.ssr_velocity_view,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(crate::post_process::VELOCITY_NONE),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.camera_bind_group, &[]);
            pass.set_bind_group(2, &self.empty_bind_group, &[]);
            for &i in &opaque {
                let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
                let pipeline = match custom_path.as_deref() {
                    None => &self.ssr_normal_pipeline,
                    Some(path) => match self.lit_custom_pipelines.get(path) {
                        Some(lit) => &lit.ssr_normal,
                        None => continue,
                    },
                };
                pass.set_pipeline(pipeline);
                let Some(mesh) = registry.get(*mesh_id) else {
                    continue;
                };
                let tex_bg = self
                    .material_textures
                    .group(material_texture_ids(*tex_id, mat), tex_registry);
                let offset = (i as u64 * MODEL_STRIDE) as u32;
                pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                pass.set_bind_group(3, tex_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
            }
            // The terrain, with the slots and layer groups its opaque pass
            // uses (`terrain_plan`, `terrain_bind_groups`), on the depth the
            // depth prepass gave it.
            pass.set_pipeline(&self.terrain_ssr_normal_pipeline);
            for (&(i, slot), terrain_bg) in terrain_plan.iter().zip(&terrain_bind_groups) {
                let Some(mesh) = registry.get(terrain_draw_calls[i].mesh_id) else {
                    continue;
                };
                pass.set_bind_group(
                    1,
                    &self.model_bind_group,
                    &[(slot as u64 * MODEL_STRIDE) as u32],
                );
                pass.set_bind_group(3, terrain_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
            }
        }
        {
            // ⚠️ Runs every frame, decals or not. The mesh shader reads this
            // buffer unconditionally, so a frame that skipped the pass would
            // have it read whatever was left in the texture -- which on the
            // very first frame is zeroes, alpha included, and alpha 0 wipes
            // every surface's albedo to black. Skipping it after a frame *with*
            // decals would be worse still: the decals would stay on screen for
            // the rest of the run.
            //
            // Only the depth prepass above is conditional. That one is a whole
            // extra pass over the geometry; this one is a clear.
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("decal pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.decals.view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                // Nothing projected yet means all of the base
                                // albedo survives, which is alpha 1.
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 0.0,
                                    g: 0.0,
                                    b: 0.0,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &self.decals.normal_view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                // Same reading: alpha 1 means the surface keeps
                                // all of the normal it already had.
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 0.0,
                                    g: 0.0,
                                    b: 0.0,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    // None: the pass reads the depth texture *as a texture*,
                    // and a depth buffer cannot be an attachment and a sampled
                    // texture in the same pass.
                    depth_stencil_attachment: None,
                    timestamp_writes: self.next_timed_pass(
                        "decals",
                        &mut gpu_pass_index,
                        &mut gpu_pass_names,
                    ),
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                self.decals
                    .draw(&mut pass, &self.camera_bind_group, decal_count);
            }
        }
        // This frame's reflections, for the opaque pass to read -- or cleared
        // to none, which it reads just the same.
        frame_draw_calls += self.post_process.trace_ssr(&mut encoder, self.fast_render);
        if let Some((pipelines, params)) = rt_pass {
            let scene = self
                .realtime_gi
                .as_ref()
                .and_then(|gi| gi.trace_scene())
                .expect("checked by rt_reflections_frame");
            let size = (self.width(), self.height());
            self.rt_reflections
                .as_mut()
                .expect("made by rt_reflections_frame")
                .encode(
                    &self.device,
                    &self.queue,
                    &mut encoder,
                    &pipelines,
                    &scene,
                    &self.probe_buffer,
                    self.post_process.rt_reflection_inputs(size),
                    params,
                );
            frame_draw_calls += 4;
        }

        // --- MSAA: the targets and pipelines the geometry passes use ---
        //
        // With MSAA on, the four geometry passes below -- opaque, sky,
        // transparent, particles -- draw into multisampled targets, and each
        // one both keeps its samples (for the next pass to load) and
        // resolves them into the single-sample targets the post passes read.
        // Resolving in every pass rather than only the last is what lets any
        // of them be skipped this frame without the resolve going missing.
        // The depth has no resolve in WebGPU; its own pass follows them.
        let msaa_on = self.msaa_samples > 1;
        if msaa_on {
            let size = (self.output.width(), self.output.height());
            if self.msaa_targets.as_ref().map(|t| t.size) != Some(size) {
                self.msaa_targets = Some(crate::msaa::MsaaTargets::new(
                    &self.device,
                    &self.depth_resolve,
                    size.0,
                    size.1,
                ));
            }
        }
        let msaa_targets = if msaa_on {
            self.msaa_targets.as_ref()
        } else {
            None
        };
        let (scene_color, scene_resolve) = match msaa_targets {
            Some(t) => (&t.hdr_view, Some(&self.post_process.hdr_view)),
            None => (&self.post_process.hdr_view, None),
        };
        let (scene_normal, normal_resolve) = match msaa_targets {
            Some(t) => (&t.normal_view, Some(&self.post_process.normal_view)),
            None => (&self.post_process.normal_view, None),
        };
        let (scene_velocity, velocity_resolve) = match msaa_targets {
            Some(t) => (&t.velocity_view, Some(&self.post_process.velocity_view)),
            None => (&self.post_process.velocity_view, None),
        };
        let (scene_gi_indirect, gi_indirect_resolve) = match msaa_targets {
            Some(t) => (
                &t.gi_indirect_view,
                Some(&self.post_process.gi_indirect_view),
            ),
            None => (&self.post_process.gi_indirect_view, None),
        };
        let (scene_gi_albedo, gi_albedo_resolve) = match msaa_targets {
            Some(t) => (&t.gi_albedo_view, Some(&self.post_process.gi_albedo_view)),
            None => (&self.post_process.gi_albedo_view, None),
        };
        let scene_depth = msaa_targets.map_or(&self.depth_view, |t| &t.depth_view);
        let mesh_pipeline = self
            .pipeline_msaa
            .as_ref()
            .filter(|_| msaa_on)
            .unwrap_or(&self.pipeline);
        let transparent_pipeline = self
            .transparent_pipeline_msaa
            .as_ref()
            .filter(|_| msaa_on)
            .unwrap_or(&self.transparent_pipeline);
        let terrain_pipeline = self
            .terrain_pipeline_msaa
            .as_ref()
            .filter(|_| msaa_on)
            .unwrap_or(&self.terrain_pipeline);
        let custom_pipelines = if msaa_on {
            &self.custom_pipelines_msaa
        } else {
            &self.custom_pipelines
        };

        // The opaque draws of unlit custom shaders, which have only a colour
        // to write (`UNLIT_CUSTOM_TARGETS`): in a pass of their own with only
        // the colour and depth attached, ahead of the main pass. Ahead, so a
        // mesh behind one fails the depth test in the main pass and leaves
        // the clear values -- "no velocity", no normal, no GI inputs -- under
        // it, as drawing them first in the main pass with the other targets
        // masked off used to; that masking needs independent blending, which
        // OpenGL ES 3.1 does not have. A shader still compiling draws with
        // the standard material in the main pass, as before.
        let unlit_opaque: Vec<usize> = opaque
            .iter()
            .copied()
            .filter(|&i| {
                draw_calls[i].4.as_deref().is_some_and(|p| {
                    custom_pipelines.contains_key(p) && !self.lit_custom_pipelines.contains_key(p)
                })
            })
            .collect();
        // By draw index, for the main pass to skip them in O(1).
        let mut in_unlit_pass = vec![false; draw_calls.len()];
        for &i in &unlit_opaque {
            in_unlit_pass[i] = true;
        }
        let scene_clear = wgpu::Color {
            r: 0.08,
            g: 0.08,
            b: 0.08,
            a: 1.0,
        };
        if !unlit_opaque.is_empty() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("unlit custom pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_color,
                    // Resolved here as well as by the main pass, which loads
                    // these samples and resolves them again with its own
                    // draws on top. Without it, a frame whose only opaque
                    // draws were unlit custom shaders -- a main pass with
                    // nothing to draw -- came out on macOS CI (Metal) under
                    // MSAA identical to the same frame without it, edges
                    // and all (`pixels_msaa::every_geometry_pass_draws_under_msaa`),
                    // while Vulkan resolved it. The cost is one resolve,
                    // only in frames with such a draw.
                    resolve_target: scene_resolve,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(scene_clear),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: scene_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.camera_bind_group, &[]);
            pass.set_bind_group(2, &self.light_bind_group, &[]);
            for &i in &unlit_opaque {
                let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
                let (Some(mesh), Some(pipeline)) = (
                    registry.get(*mesh_id),
                    custom_path.as_deref().and_then(|p| custom_pipelines.get(p)),
                ) else {
                    continue;
                };
                pass.set_pipeline(pipeline);
                let tex_bg = self
                    .material_textures
                    .group(material_texture_ids(*tex_id, mat), tex_registry);
                let offset = (i as u64 * MODEL_STRIDE) as u32;
                pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                pass.set_bind_group(3, tex_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                frame_draw_calls += 1;
                frame_objects_drawn += 1;
                frame_triangles += (mesh.index_count / 3) as u64;
            }
        }
        // What the main pass starts the colour and depth from: the unlit
        // pass's, when it ran.
        let (scene_load, depth_load) = if unlit_opaque.is_empty() {
            (wgpu::LoadOp::Clear(scene_clear), wgpu::LoadOp::Clear(1.0))
        } else {
            (wgpu::LoadOp::Load, wgpu::LoadOp::Load)
        };

        // --- main pass (into HDR buffer) ---
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("render pass"),
                color_attachments: &[
                    Some(wgpu::RenderPassColorAttachment {
                        view: scene_color,
                        resolve_target: scene_resolve,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: scene_load,
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    // Cleared to zero, which is not a unit vector -- so a pixel
                    // no opaque surface covered has no normal, and the
                    // reflection pass can tell that apart from one that does.
                    Some(wgpu::RenderPassColorAttachment {
                        view: scene_normal,
                        resolve_target: normal_resolve,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    // Cleared to "no velocity": what no opaque mesh covers -- the
                    // sky, terrain, custom shaders -- is reprojected by the
                    // camera, as every pixel was before velocities existed.
                    // Under MSAA an edge pixel that mixes the two resolves to
                    // somewhere in between, still far over the threshold.
                    Some(wgpu::RenderPassColorAttachment {
                        view: scene_velocity,
                        resolve_target: velocity_resolve,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(crate::post_process::VELOCITY_NONE),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    // Cleared to zero: no albedo and no indirect light, so a
                    // pixel no opaque mesh covered -- the sky, terrain, custom
                    // shaders -- is one screen-space GI leaves as it is.
                    Some(wgpu::RenderPassColorAttachment {
                        view: scene_gi_indirect,
                        resolve_target: gi_indirect_resolve,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    Some(wgpu::RenderPassColorAttachment {
                        view: scene_gi_albedo,
                        resolve_target: gi_albedo_resolve,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: scene_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: depth_load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: self.next_timed_pass(
                    "main",
                    &mut gpu_pass_index,
                    &mut gpu_pass_names,
                ),
                occlusion_query_set: None,
                multiview_mask: None,
            });

            pass.set_bind_group(0, &self.camera_bind_group, &[]);
            pass.set_bind_group(2, &self.light_bind_group, &[]);

            // Terrain first, then the rest (unlit custom shaders were drawn
            // before this pass). The order decides nothing any more: the
            // terrain writes every target a mesh writes, by the mesh shader's
            // own `shade` (`TERRAIN_WGSL`), so the depth test alone decides
            // what is seen. It was what kept the terrain's old "no velocity"
            // and "no GI" writes from landing on a mesh behind it.
            // Terrain chunks get their own model-buffer slots, starting right
            // after the ones `draw_calls` used above (`opaque`/`transparent`
            // only ever index `0..draw_calls.len().min(MAX_OBJECTS)`), so a
            // dedicated running counter can't collide with them. `terrain_slot`
            // is capped the same way `draw_calls` is: once it reaches
            // `MAX_OBJECTS` further terrain chunks are skipped rather than
            // overrunning `model_buffer`.
            for (&(i, terrain_slot), terrain_bg) in terrain_plan.iter().zip(&terrain_bind_groups) {
                // Looked up again only to get the borrow, never to decide
                // whether this chunk draws -- that decision is the slot
                // numbering's, and it was made once.
                let Some(mesh) = registry.get(terrain_draw_calls[i].mesh_id) else {
                    continue;
                };
                pass.set_pipeline(terrain_pipeline);
                pass.set_bind_group(
                    1,
                    &self.model_bind_group,
                    &[(terrain_slot as u64 * MODEL_STRIDE) as u32],
                );
                pass.set_bind_group(3, terrain_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                // `vs_main`'s last-frame positions, as every pipeline on it
                // takes them (`MESH_VERTEX_BUFFERS`).
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                frame_draw_calls += 1;
                frame_objects_drawn += 1;
                frame_triangles += (mesh.index_count / 3) as u64;
            }

            for &i in opaque.iter().filter(|&&i| !in_unlit_pass[i]) {
                let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
                let Some(mesh) = registry.get(*mesh_id) else {
                    continue;
                };
                let mut pipeline = custom_path
                    .as_deref()
                    .and_then(|p| custom_pipelines.get(p))
                    .unwrap_or(mesh_pipeline);
                // Holes smoothed by the samples: a lit custom shader's by its
                // own `surface`, anything else drawn here -- one still
                // compiling too -- by the standard material's.
                if msaa_on && mat.alpha_cutoff > 0.0 {
                    let lit = custom_path
                        .as_deref()
                        .and_then(|p| self.lit_custom_pipelines.get(p));
                    pipeline = lit
                        .map_or(self.coverage_pipeline.as_ref(), |l| l.coverage.as_ref())
                        .unwrap_or(pipeline);
                }
                pass.set_pipeline(pipeline);
                let tex_bg = self
                    .material_textures
                    .group(material_texture_ids(*tex_id, mat), tex_registry);
                let offset = (i as u64 * MODEL_STRIDE) as u32;
                pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                pass.set_bind_group(3, tex_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                frame_draw_calls += 1;
                frame_objects_drawn += 1;
                frame_triangles += (mesh.index_count / 3) as u64;
            }
        }

        // --- skybox pass (after geometry so depth=1.0 pixels get the sky) ---
        if let (Some(sky), Some(inv)) = (&self.skybox, sky_vp_inv) {
            let sky_data = SkyUniformData {
                inv_vp: inv.to_cols_array_2d(),
            };
            self.queue
                .write_buffer(&sky.uniform_buffer, 0, bytemuck::cast_slice(&[sky_data]));
            let mut sky_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("skybox pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_color,
                    resolve_target: scene_resolve,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: scene_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: self.next_timed_pass(
                    "sky",
                    &mut gpu_pass_index,
                    &mut gpu_pass_names,
                ),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            sky_pass.set_pipeline(
                sky.pipeline_msaa
                    .as_ref()
                    .filter(|_| msaa_on)
                    .unwrap_or(&sky.pipeline),
            );
            sky_pass.set_bind_group(0, &sky.uniform_bg, &[]);
            sky_pass.set_bind_group(1, &sky.texture_bg, &[]);
            sky_pass.draw(0..3, 0..1);
            frame_draw_calls += 1;
            frame_objects_drawn += 1;
            frame_triangles += 1;
        }

        // --- transparent pass (after the skybox, so glass shows sky through it) ---
        if !transparent.is_empty() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("transparent pass"),
                // The colour and the depth, and nothing else: the
                // transparent pipelines have one target
                // (`TRANSPARENT_MESH_TARGETS`, `UNLIT_CUSTOM_TARGETS`). The
                // normal, velocity and GI targets used to be attached with
                // their writes masked off, which needs independent blending
                // (OpenGL ES 3.1 has none) and only kept the opaque pass's
                // values where they were -- as leaving them out does.
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: scene_color,
                    resolve_target: scene_resolve,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        // Load, not Clear, on every attachment. Clearing
                        // colour would wipe the scene this pass is meant to
                        // blend into; clearing depth would let glass float
                        // in front of walls it is behind.
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: scene_depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: self.next_timed_pass(
                    "transparent",
                    &mut gpu_pass_index,
                    &mut gpu_pass_names,
                ),
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_bind_group(0, &self.camera_bind_group, &[]);
            pass.set_bind_group(2, &self.light_bind_group, &[]);
            for &i in &transparent {
                let (mesh_id, _, tex_id, mat, custom_path) = &draw_calls[i];
                let Some(mesh) = registry.get(*mesh_id) else {
                    continue;
                };
                // An unlit custom shader keeps its own pipeline, which is
                // opaque. That is a documented limitation rather than an
                // oversight: it decides its own output, alpha included. A lit
                // one's alpha is the material's, and it blends as the standard
                // material does.
                let pipeline = custom_path
                    .as_deref()
                    .and_then(|p| {
                        self.lit_custom_pipelines
                            .get(p)
                            .map(|lit| match &lit.transparent_msaa {
                                Some(msaa) if msaa_on => msaa,
                                _ => &lit.transparent,
                            })
                            .or_else(|| custom_pipelines.get(p))
                    })
                    .unwrap_or(transparent_pipeline);
                pass.set_pipeline(pipeline);
                let tex_bg = self
                    .material_textures
                    .group(material_texture_ids(*tex_id, mat), tex_registry);
                let offset = (i as u64 * MODEL_STRIDE) as u32;
                pass.set_bind_group(1, &self.model_bind_group, &[offset]);
                pass.set_bind_group(3, tex_bg, &[]);
                pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
                pass.set_vertex_buffer(1, mesh.previous_vertex_buffer().slice(..));
                pass.set_index_buffer(mesh.index_buffer.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..mesh.index_count, 0, 0..1);
                frame_draw_calls += 1;
                frame_objects_drawn += 1;
                frame_triangles += (mesh.index_count / 3) as u64;
            }
        }

        // --- particle pass (after transparency, so sparks read over glass) ---
        let gpu_particle_draws = self.gpu_particles.draws();
        if !particles.is_empty() || !gpu_particle_draws.is_empty() {
            let (particle_draw_calls, particle_triangles) = self.particles.draw(
                &mut encoder,
                &self.queue,
                scene_color,
                scene_resolve,
                scene_depth,
                msaa_on,
                &self.camera_bind_group,
                particles,
                &gpu_particle_draws,
                tex_registry,
                &self.default_texture_bind_group,
            );
            frame_draw_calls += particle_draw_calls;
            frame_objects_drawn += particle_draw_calls;
            frame_triangles += particle_triangles;
        }

        // --- light probe display (the editor's, see `crate::probe_display`) ---
        // After everything the scene draws, so the spheres sit in its depth;
        // before post-processing, so they are tonemapped as the scene is. Not
        // under `fast_render` (a thumbnail or a probe capture): only the
        // viewport shows them.
        let shown_probes = if self.show_light_probes && !self.fast_render {
            self.probes_in_buffer()
        } else {
            0
        };
        if shown_probes > 0 {
            frame_triangles += self.probe_display.draw(
                &self.device,
                &mut encoder,
                scene_color,
                scene_resolve,
                scene_depth,
                msaa_on,
                &self.camera_bind_group,
                &self.probe_buffer,
                shown_probes,
            );
            frame_draw_calls += 1;
            frame_objects_drawn += shown_probes;
        }

        // --- MSAA depth resolve: each pixel's sample 0 into `depth_view`,
        // which every post pass reads (see `crate::msaa::DepthResolve`) ---
        if let Some(t) = msaa_targets {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("msaa depth resolve pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(1.0),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.depth_resolve.pipeline);
            pass.set_bind_group(0, &t.depth_resolve_bg, &[]);
            pass.draw(0..3, 0..1);
            frame_draw_calls += 1;
        }

        // --- post-process passes: bloom → SSAO → composite → swapchain ---
        let is_editor = inspector.as_ref().map(|i| i.editor_mode).unwrap_or(false);
        // In editor mode the rendered game view is a sub-panel within the
        // dock layout, not the whole window — anchor the HUD to that
        // panel's top-left instead of the window's, or "Fell! Retry" etc.
        // paint under the toolbar/other panels instead of over the game.
        // Outside the editor, inside the safe area -- always, whatever
        // `[ui] safe_area` says: a script cannot place HUD lines, so the
        // engine must, and on a phone the window's top-left is under the
        // status bar (zero insets on desktop leave this at (8, 8)).
        //
        // In UI units, like everything egui draws below: the insets are
        // pixels, the 8 is a unit, and the frame is drawn at `ui_scale`
        // pixels per unit (`[ui] scale`). The editor's own egui runs at 1.
        let ui_scale = ui_state.scale.get();
        let hud_offset = inspector
            .as_ref()
            .filter(|i| i.editor_mode)
            .map(|i| (i.viewport_pos[0] + 8.0, i.viewport_pos[1] + 8.0))
            .unwrap_or((
                ui_state.safe_area.left / ui_scale + 8.0,
                ui_state.safe_area.top / ui_scale + 8.0,
            ));
        // Under HDR10 the chain writes the scRGB frame, which `PqOutput`
        // encodes into `view` once the UI is drawn (below).
        let frame_view = self.pq_output.as_ref().map_or(&view, |pq| pq.frame_view());
        let (pp_draw_calls, pp_triangles) =
            self.post_process
                .apply(&mut encoder, frame_view, self.fast_render);
        frame_draw_calls += pp_draw_calls;
        frame_objects_drawn += pp_draw_calls;
        frame_triangles += pp_triangles;

        // Every UI image's texture, as an egui handle, resolved before the UI
        // closure runs.
        //
        // Two reasons it happens here rather than at the draw site: the closure
        // borrows `self` immutably while registering needs `&mut self`, and
        // registration has to be cached anyway -- doing it per frame allocates
        // a fresh binding each time, which is a slow leak rather than an error.
        let ui_image_textures: std::collections::HashMap<&str, egui::TextureId> = ui_state
            .widgets
            .iter()
            .filter_map(|w| match w {
                bsengine_core::UiWidget::Image { texture_path, .. } => {
                    let gpu_id = ui_textures.get(texture_path.as_str()).copied()?;
                    let registry = tex_registry?;
                    let egui_id = match self.ui_texture_ids.get(&gpu_id) {
                        Some(id) => *id,
                        None => {
                            let view = registry.get_view(gpu_id)?;
                            let id = self.egui_renderer.register_native_texture(
                                &self.device,
                                view,
                                wgpu::FilterMode::Linear,
                            );
                            self.ui_texture_ids.insert(gpu_id, id);
                            id
                        }
                    };
                    Some((texture_path.as_str(), egui_id))
                }
                _ => None,
            })
            .collect();

        // UI + HUD overlay via egui (always on in editor mode)
        let has_ui = is_editor
            || !hud_texts.is_empty()
            || !ui_state.widgets.is_empty()
            || inspector.is_some();
        let mut clicked = std::collections::HashSet::<String>::new();
        if has_ui {
            // In UI units: egui is told its scale below, and takes the screen
            // and every pointer position in the units it draws in.
            let screen_rect = egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(
                    self.output.width() as f32 / ui_scale,
                    self.output.height() as f32 / ui_scale,
                ),
            );
            let modifiers = egui::Modifiers {
                alt: alt_held,
                ctrl: ctrl_held,
                shift: shift_held,
                mac_cmd: false,
                command: ctrl_held,
            };
            let cursor_pos = egui::Pos2::new(cursor_x / ui_scale, cursor_y / ui_scale);
            let mut egui_events = vec![egui::Event::PointerMoved(cursor_pos)];
            if left_just_pressed {
                egui_events.push(egui::Event::PointerButton {
                    pos: cursor_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                });
            }
            if left_just_released {
                egui_events.push(egui::Event::PointerButton {
                    pos: cursor_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                });
            }
            for ev in key_events {
                let pressed = ev.state == bsengine_input::ElementState::Pressed;
                if pressed {
                    if let Some(text) = &ev.text {
                        if !text.is_empty() && !text.chars().any(|c| c.is_control()) {
                            egui_events.push(egui::Event::Text(text.clone()));
                        }
                    }
                }
                if let Some(key) = map_keycode_to_egui(ev.key_code) {
                    egui_events.push(egui::Event::Key {
                        key,
                        physical_key: Some(key),
                        pressed,
                        repeat: false,
                        modifiers,
                    });
                }
            }
            // egui reads the modifiers from its events now, not a field.
            egui_events.insert(0, egui::Event::ModifiersChanged(modifiers));
            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                events: egui_events,
                time: Some(self.start_time.elapsed().as_secs_f64()),
                ..Default::default()
            };

            let mut new_text_values = ui_state.text_values.clone();
            let mut missing_font_families = std::collections::BTreeSet::new();
            // egui lays out and rasterises text at this many pixels per unit.
            // A no-op while it is unchanged, so a steady window costs nothing.
            self.egui_ctx.set_pixels_per_point(ui_scale);
            let mut full_output = self.egui_ctx.run_ui(raw_input, |root_ui| {
                // Panels and the dock take the frame's root `Ui` now; what
                // else draws (HUD, windows, areas) still goes through the
                // context, as before.
                let ctx_handle = root_ui.ctx().clone();
                let ctx = &ctx_handle;
                // HUD texts — text-only overlay anchored to the game
                // viewport's top-left (the whole window's top-left in
                // non-editor mode, since hud_offset falls back to (8, 8)
                // there — see hud_offset's computation above).
                if !hud_texts.is_empty() {
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Foreground,
                        egui::Id::new("hud"),
                    ));
                    let mut sorted_keys: Vec<&String> = hud_texts.keys().collect();
                    sorted_keys.sort();
                    for (i, key) in sorted_keys.iter().enumerate() {
                        let text = &hud_texts[*key];
                        painter.text(
                            egui::pos2(hud_offset.0, hud_offset.1 + i as f32 * 24.0),
                            egui::Align2::LEFT_TOP,
                            text,
                            egui::FontId::proportional(20.0),
                            egui::Color32::WHITE,
                        );
                    }
                }

                // Interactive UI widgets.
                //
                // Every widget's rectangle is resolved in one pass before any
                // of them is drawn, so the positions below are already pixels.
                // The resolution lives in `bsengine_core::UiState::layout` —
                // pure arithmetic with no GPU, window or egui, which is what
                // lets every anchoring and layout rule be tested headlessly.
                //
                // One pass rather than a per-widget anchor call at each draw
                // site, because a child's rectangle comes from its container
                // and cannot be derived from the child alone. It also keeps
                // the placement rule in one place instead of once per widget
                // kind down here.
                let screen_w = self.output.width() as f32;
                let screen_h = self.output.height() as f32;
                let ui_rects = ui_state.layout(screen_w, screen_h);
                // Borrowed, not moved: this closure is `FnMut` and may run
                // more than once. An image whose texture has not finished
                // loading has no entry and draws nothing this frame, which is
                // what it did every frame before.
                let image_textures = &ui_image_textures;
                // A widget's font family (`UiState::font_of`), when egui has
                // it: egui panics on a `FontFamily::Name` it was never given,
                // so a name `[ui.font_families]` lacks -- a typo, or any name
                // in the editor, which keeps its own fonts -- draws in the
                // UI's fonts instead, and is said once below. Asked of this
                // pass's fonts, which are the ones the widgets draw with.
                let families = ctx.fonts(|f| f.families());
                let mut family_of = |id: &str| -> Option<egui::FontFamily> {
                    let name = ui_state.font_of(id)?;
                    let family = egui::FontFamily::Name(name.into());
                    if families.contains(&family) {
                        Some(family)
                    } else {
                        missing_font_families.insert(name.to_string());
                        None
                    }
                };
                // Every text style in the family, at its own size, so a
                // button's or an input's text is drawn in it as a label's is.
                let use_family = |ui: &mut egui::Ui, family: &Option<egui::FontFamily>| {
                    if let Some(family) = family {
                        for font_id in ui.style_mut().text_styles.values_mut() {
                            font_id.family = family.clone();
                        }
                    }
                };
                for widget in &ui_state.widgets {
                    use bsengine_core::UiWidget;
                    let Some(placement) = ui_rects.placements.get(widget.id()) else {
                        continue;
                    };
                    let family = family_of(widget.id());
                    let rect = placement.rect;
                    let (px, py, pw, ph) = (rect.x, rect.y, rect.width, rect.height);
                    // A widget inside a scroll container must not paint outside
                    // it. Computed in the layout pass -- the clip is the
                    // intersection of every scroll container above this widget,
                    // so a nested list cannot escape its outer one.
                    let clip_rect = placement.clip.map(|c| {
                        egui::Rect::from_min_size(
                            egui::pos2(c.x, c.y),
                            egui::vec2(c.width, c.height),
                        )
                    });
                    match widget {
                        // Containers position their children and draw nothing
                        // of their own, the same as Unreal's boxes and Godot's
                        // containers.
                        UiWidget::Container { .. } => {}
                        UiWidget::Label {
                            id,
                            text,
                            font_size,
                            ..
                        } => {
                            // A label has no authored size, so only its
                            // position is anchored; egui sizes it to its text.
                            egui::Area::new(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .show(ctx, |ui| {
                                    if let Some(c) = clip_rect {
                                        ui.set_clip_rect(c);
                                    }
                                    use_family(ui, &family);
                                    ui.label(egui::RichText::new(text.as_str()).size(*font_size));
                                });
                        }
                        UiWidget::Button { id, label, .. } => {
                            egui::Area::new(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .show(ctx, |ui| {
                                    if let Some(c) = clip_rect {
                                        ui.set_clip_rect(c);
                                    }
                                    use_family(ui, &family);
                                    if ui
                                        .add_sized(
                                            egui::vec2(pw, ph),
                                            egui::Button::new(label.as_str()),
                                        )
                                        .clicked()
                                    {
                                        clicked.insert(id.clone());
                                    }
                                });
                        }
                        UiWidget::Panel { id, title, .. } => {
                            egui::Window::new({
                                // The title bar is the window's, drawn with
                                // the context's style, not a `Ui` of ours.
                                let title = egui::RichText::new(title.as_str());
                                match &family {
                                    Some(family) => title.family(family.clone()),
                                    None => title,
                                }
                            })
                                .id(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .fixed_size(egui::vec2(pw, ph))
                                .collapsible(false)
                                .resizable(false)
                                .show(ctx, |_ui| {});
                        }
                        UiWidget::TextInput { id, hint, .. } => {
                            // Height 0: a single-line field sizes itself
                            // vertically, so only its width is anchored.
                            let text_val = new_text_values.entry(id.clone()).or_default();
                            egui::Area::new(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .show(ctx, |ui| {
                                    if let Some(c) = clip_rect {
                                        ui.set_clip_rect(c);
                                    }
                                    use_family(ui, &family);
                                    ui.add(
                                        egui::TextEdit::singleline(text_val)
                                            .hint_text(hint.as_str())
                                            .desired_width(pw),
                                    );
                                });
                        }
                        UiWidget::Image {
                            id, texture_path, ..
                        } => {
                            // This used to call `allocate_exact_size` and
                            // nothing else: it reserved a rectangle and drew no
                            // pixels, so `texture_path` was stored and ignored.
                            // Combined with there being no `setImage` op, the
                            // variant was unreachable *and* inert.
                            let tex = image_textures.get(texture_path.as_str()).copied();
                            egui::Area::new(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .show(ctx, |ui| {
                                    if let Some(c) = clip_rect {
                                        ui.set_clip_rect(c);
                                    }
                                    use_family(ui, &family);
                                    match tex {
                                        Some(tex_id) => {
                                            ui.add(
                                                egui::Image::new(egui::load::SizedTexture::new(
                                                    tex_id,
                                                    egui::vec2(pw, ph),
                                                ))
                                                .fit_to_exact_size(egui::vec2(pw, ph)),
                                            );
                                        }
                                        // Still loading, or the path failed. The
                                        // space is held so a later frame does not
                                        // reflow everything around it.
                                        None => {
                                            ui.allocate_exact_size(
                                                egui::vec2(pw, ph),
                                                egui::Sense::hover(),
                                            );
                                        }
                                    }
                                });
                        }
                        UiWidget::ProgressBar { id, fraction, .. } => {
                            egui::Area::new(egui::Id::new(id.as_str()))
                                .fixed_pos(egui::pos2(px, py))
                                .show(ctx, |ui| {
                                    if let Some(c) = clip_rect {
                                        ui.set_clip_rect(c);
                                    }
                                    use_family(ui, &family);
                                    ui.add_sized(
                                        egui::vec2(pw, ph),
                                        egui::ProgressBar::new(*fraction),
                                    );
                                });
                        }
                    }
                }

                // Runtime inspector panels / full editor layout
                if let Some(insp) = inspector.as_deref_mut() {
                    if insp.editor_mode {
                        // Keyboard shortcuts. Ignored while an egui widget (e.g. a
                        // DragValue or text field) has focus, so Ctrl+Z etc. don't
                        // get stolen from in-progress text editing.
                        let mut despawn_entity = false;
                        let mut duplicate_selected = false;
                        if ctx.memory(|m| m.focused()).is_none() {
                            let (del, dup, undo, redo, save, move_mode, rotate_mode, scale_mode) =
                                ctx.input(|i| {
                                    (
                                        i.key_pressed(egui::Key::Delete),
                                        i.modifiers.ctrl && i.key_pressed(egui::Key::D),
                                        i.modifiers.ctrl
                                            && !i.modifiers.shift
                                            && i.key_pressed(egui::Key::Z),
                                        (i.modifiers.ctrl
                                            && i.modifiers.shift
                                            && i.key_pressed(egui::Key::Z))
                                            || (i.modifiers.ctrl && i.key_pressed(egui::Key::Y)),
                                        i.modifiers.ctrl && i.key_pressed(egui::Key::S),
                                        i.key_pressed(egui::Key::W),
                                        i.key_pressed(egui::Key::E),
                                        i.key_pressed(egui::Key::R),
                                    )
                                });
                            if del {
                                despawn_entity = true;
                            }
                            if dup {
                                duplicate_selected = true;
                            }
                            if undo {
                                insp.request_undo = true;
                            }
                            if redo {
                                insp.request_redo = true;
                            }
                            if save {
                                insp.cmd_queue.push(bsengine_core::InspectorCmd::SaveScene);
                            }
                            if move_mode {
                                insp.gizmo_mode = bsengine_core::GizmoMode::Translate;
                            }
                            if rotate_mode {
                                insp.gizmo_mode = bsengine_core::GizmoMode::Rotate;
                            }
                            if scale_mode {
                                insp.gizmo_mode = bsengine_core::GizmoMode::Scale;
                            }
                        }
                        if despawn_entity {
                            if let Some(id) = insp.selected_id {
                                insp.cmd_queue
                                    .push(bsengine_core::InspectorCmd::Despawn { id });
                                insp.selected_id = None;
                            }
                        }
                        if duplicate_selected {
                            if let Some(id) = insp.selected_id {
                                insp.cmd_queue
                                    .push(bsengine_core::InspectorCmd::Duplicate { id });
                            }
                        }

                        if let Some(registry) = editor_panels {
                            crate::panels::ensure_builtin_panels(
                                registry,
                                self.device.clone(),
                                self.queue.clone(),
                                self.frame_stats_history.clone(),
                            );
                            let mut dock_state = self.dock_state.take().unwrap_or_else(|| {
                                crate::panels::load_dock_state(&crate::panels::layout_path())
                                    .unwrap_or_else(crate::panels::default_dock_state)
                            });

                            egui::Panel::top("bse_editor_toolbar").show(root_ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .button(format!(
                                                "{} Play",
                                                egui_phosphor::regular::PLAY
                                            ))
                                            .on_hover_text("Play (toggles editor/play mode)")
                                            .clicked()
                                        {
                                            let starting_play = insp.play_state
                                                != bsengine_core::EditorPlayState::Playing;
                                            insp.play_state = if starting_play {
                                                bsengine_core::EditorPlayState::Playing
                                            } else {
                                                bsengine_core::EditorPlayState::Stopped
                                            };
                                            if starting_play {
                                                // Unity/Unreal-style "Play resets the
                                                // scene": every Play press respawns
                                                // from the scene file's authored
                                                // state, discarding whatever the
                                                // previous session's physics/scripts
                                                // did to it (e.g. a fallen ball).
                                                insp.cmd_queue
                                                    .push(bsengine_core::InspectorCmd::ReloadScene);
                                            }
                                        }
                                        let mode_label = if insp.play_state
                                            == bsengine_core::EditorPlayState::Playing
                                        {
                                            "● Playing"
                                        } else {
                                            "◆ Editor"
                                        };
                                        ui.label(mode_label);
                                    });
                                    ui.separator();
                                    ui.horizontal(|ui| {
                                        if ui
                                            .button(egui_phosphor::regular::ARROW_COUNTER_CLOCKWISE)
                                            .on_hover_text("Undo (Ctrl+Z)")
                                            .clicked()
                                        {
                                            insp.request_undo = true;
                                        }
                                        if ui
                                            .button(egui_phosphor::regular::ARROW_CLOCKWISE)
                                            .on_hover_text("Redo (Ctrl+Y)")
                                            .clicked()
                                        {
                                            insp.request_redo = true;
                                        }
                                        let save_enabled = insp.current_scene_path.is_some();
                                        if ui
                                            .add_enabled(
                                                save_enabled,
                                                egui::Button::new(
                                                    egui_phosphor::regular::FLOPPY_DISK,
                                                ),
                                            )
                                            .on_hover_text("Save Scene (Ctrl+S)")
                                            .on_disabled_hover_text("No scene file loaded")
                                            .clicked()
                                        {
                                            insp.cmd_queue
                                                .push(bsengine_core::InspectorCmd::SaveScene);
                                        }
                                        // Bakes the saved file: what is on disk
                                        // is what the bake loads.
                                        let bake_enabled = insp.current_scene_path.is_some()
                                            && !insp.lightmap_bake_running;
                                        let bake_hover =
                                            insp.lightmap_bake_status.clone().unwrap_or_else(
                                                || "Bake Lightmaps (bakes the saved scene)".into(),
                                            );
                                        let bake_disabled_hover = if insp.lightmap_bake_running {
                                            "Baking..."
                                        } else {
                                            "No scene file loaded"
                                        };
                                        if ui
                                            .add_enabled(
                                                bake_enabled,
                                                egui::Button::new(
                                                    egui_phosphor::regular::LIGHTBULB,
                                                ),
                                            )
                                            .on_hover_text(bake_hover)
                                            .on_disabled_hover_text(bake_disabled_hover)
                                            .clicked()
                                        {
                                            insp.cmd_queue
                                                .push(bsengine_core::InspectorCmd::BakeLightmaps);
                                        }
                                    });
                                    ui.separator();
                                    ui.horizontal(|ui| {
                                        if ui
                                            .selectable_label(
                                                insp.gizmo_mode
                                                    == bsengine_core::GizmoMode::Translate,
                                                format!(
                                                    "{} Move",
                                                    egui_phosphor::regular::ARROWS_OUT_CARDINAL
                                                ),
                                            )
                                            .on_hover_text("Move (W)")
                                            .clicked()
                                        {
                                            insp.gizmo_mode = bsengine_core::GizmoMode::Translate;
                                        }
                                        if ui
                                            .selectable_label(
                                                insp.gizmo_mode == bsengine_core::GizmoMode::Rotate,
                                                format!(
                                                    "{} Rotate",
                                                    egui_phosphor::regular::ARROWS_CLOCKWISE
                                                ),
                                            )
                                            .on_hover_text("Rotate (E)")
                                            .clicked()
                                        {
                                            insp.gizmo_mode = bsengine_core::GizmoMode::Rotate;
                                        }
                                        if ui
                                            .selectable_label(
                                                insp.gizmo_mode == bsengine_core::GizmoMode::Scale,
                                                format!(
                                                    "{} Scale",
                                                    egui_phosphor::regular::CORNERS_OUT
                                                ),
                                            )
                                            .on_hover_text("Scale (R)")
                                            .clicked()
                                        {
                                            insp.gizmo_mode = bsengine_core::GizmoMode::Scale;
                                        }
                                    });
                                    ui.separator();
                                    crate::panels::window_menu_ui(ui, &mut dock_state, registry);
                                });
                            });

                            let entities_snapshot = insp.entities.clone();
                            // Before the dock draws: a graph double-clicked
                            // in the Asset Browser last frame needs its
                            // panel docked and in front for this frame's
                            // `ui()` to take the request.
                            crate::panels::focus_panel_for_open_request(&mut dock_state, insp);
                            let mut panels_guard = registry.0.lock().unwrap();
                            let type_registry_guard = type_registry.map(|r| r.read());
                            let mut tab_viewer = crate::panels::BseTabViewer {
                                insp,
                                entities_snapshot: &entities_snapshot,
                                cursor_pos: (cursor_x, cursor_y),
                                panels: &mut panels_guard,
                                type_registry: type_registry_guard.as_deref(),
                            };
                            let mut dock_style =
                                egui_dock::Style::from_egui(ctx.global_style().as_ref());
                            // `Style::from_egui` derives the tab-bar's "focused"/"hovered"/
                            // "*_with_kb_focus" text colors from `Visuals::strong_text_color()`,
                            // which resolves to `widgets.active.fg_stroke` — this theme
                            // deliberately makes that near-black (dark text on the bright
                            // accent-colored Play/active-button background), which egui_dock's
                            // reuse of the same field turns into near-invisible dark-on-dark
                            // text for whichever tab is currently focused or hovered. Override
                            // just those tab-text colors back to the theme's normal bright text.
                            dock_style.tab.focused.text_color = crate::theme::TEXT;
                            dock_style.tab.focused_with_kb_focus.text_color = crate::theme::TEXT;
                            dock_style.tab.hovered.text_color = crate::theme::TEXT;
                            dock_style.tab.active_with_kb_focus.text_color = crate::theme::TEXT;
                            dock_style.tab.inactive_with_kb_focus.text_color = crate::theme::TEXT;
                            egui_dock::DockArea::new(&mut dock_state)
                                .style(dock_style)
                                .show_inside(root_ui, &mut tab_viewer);
                            drop(panels_guard);

                            let layout_json =
                                serde_json::to_string(&dock_state).unwrap_or_default();
                            if self.last_saved_layout_json.as_deref() != Some(layout_json.as_str())
                            {
                                crate::panels::save_dock_state(
                                    &crate::panels::layout_path(),
                                    &dock_state,
                                );
                                self.last_saved_layout_json = Some(layout_json);
                            }
                            self.dock_state = Some(dock_state);
                        }
                    } else {
                        // Overlay mode: side panels rendered over the running game
                        let entities_snapshot = insp.entities.clone();
                        let current_sel = insp.selected_id;
                        let mut new_sel = insp.selected_id;

                        egui::Panel::left("bse_insp_entities")
                            .default_size(200.0)
                            .show(root_ui, |ui| {
                                ui.heading("Entities");
                                ui.separator();
                                egui::ScrollArea::vertical().show(ui, |ui| {
                                    for info in &entities_snapshot {
                                        let label = info.name.as_deref().unwrap_or("(unnamed)");
                                        let text = format!("[{}] {}", info.id, label);
                                        if ui
                                            .selectable_label(current_sel == Some(info.id), text)
                                            .clicked()
                                        {
                                            new_sel = Some(info.id);
                                        }
                                    }
                                });
                            });

                        if new_sel != insp.selected_id {
                            insp.selected_id = new_sel;
                            insp.sync_selection();
                        }

                        if let Some(sel_id) = insp.selected_id {
                            let entity_name = insp
                                .entities
                                .iter()
                                .find(|e| e.id == sel_id)
                                .and_then(|e| e.name.as_deref().map(String::from))
                                .unwrap_or_else(|| format!("Entity {sel_id}"));

                            let type_registry_guard = type_registry.map(|r| r.read());
                            let reflect_ctx = crate::panels::reflect_ui::ReflectUiCtx {
                                entities: &entities_snapshot,
                                type_registry: type_registry_guard.as_deref(),
                            };
                            let mut to_apply: Vec<(String, Box<dyn bevy_reflect::PartialReflect>)> =
                                Vec::new();

                            egui::Panel::right("bse_insp_props")
                                .default_size(220.0)
                                .show(root_ui, |ui| {
                                    ui.heading(&entity_name);
                                    ui.separator();
                                    for (type_path, value) in
                                        insp.reflected_components.iter_mut().filter(|(p, _)| {
                                            !crate::panels::reflect_ui::is_hidden_reflected_type(p)
                                        })
                                    {
                                        ui.colored_label(crate::theme::TEXT, type_path.as_str());
                                        if crate::panels::reflect_ui::draw_reflect_ui(
                                            ui,
                                            value.as_mut(),
                                            &reflect_ctx,
                                        ) {
                                            crate::panels::reflect_ui::validate_after_edit(
                                                type_path,
                                                value.as_mut(),
                                                type_registry_guard.as_deref(),
                                            );
                                            // Since Bevy 0.20 a value that holds an opaque type which
                                            // cannot be cloned fails here instead of panicking; the edit
                                            // is dropped, with a warning, rather than half-applied.
                                            match value.to_dynamic() {
                                                Ok(edited) => to_apply.push((type_path.clone(), edited)),
                                                Err(e) => tracing::warn!("inspector: cannot apply the edit to {type_path}: {e}"),
                                            }
                                        }
                                        ui.separator();
                                    }
                                });

                            for (type_path, value) in to_apply {
                                insp.cmd_queue.push(
                                    bsengine_core::InspectorCmd::ApplyReflectedComponent {
                                        id: sel_id,
                                        type_path,
                                        value,
                                    },
                                );
                            }
                        }
                    }
                }
            });
            for family in missing_font_families {
                if !self.warned_font_families.contains(&family) {
                    tracing::warn!(
                        "[ui] font family {family:?} is not in [ui.font_families] \
                         (the editor has none); drawn in the UI's fonts"
                    );
                    self.warned_font_families.insert(family);
                }
            }

            self.last_ui_texts.clear();
            collect_texts(
                full_output.shapes.iter().map(|c| &c.shape),
                &mut self.last_ui_texts,
            );
            let clipped_primitives = self
                .egui_ctx
                .tessellate(full_output.shapes, full_output.pixels_per_point);
            let screen_descriptor = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [self.output.width(), self.output.height()],
                pixels_per_point: full_output.pixels_per_point,
            };

            // A texture can get several deltas in one frame now, in order.
            for (id, image_deltas) in &full_output.textures_delta.set {
                for image_delta in image_deltas {
                    self.egui_renderer
                        .update_texture(&self.device, &self.queue, *id, image_delta);
                }
            }
            self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                &clipped_primitives,
                &screen_descriptor,
            );
            {
                let mut egui_pass = encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("egui ui pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            // Under HDR output, a layer of its own, cleared:
                            // see `crate::hdr_output`.
                            view: self.ui_layer.as_ref().map_or(&view, |l| l.view()),
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: if self.ui_layer.is_some() {
                                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                                } else {
                                    wgpu::LoadOp::Load
                                },
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        timestamp_writes: self.next_timed_pass(
                            "egui",
                            &mut gpu_pass_index,
                            &mut gpu_pass_names,
                        ),
                        ..Default::default()
                    })
                    .forget_lifetime();
                self.egui_renderer
                    .render(&mut egui_pass, &clipped_primitives, &screen_descriptor);
            }
            // Under scRGB output the layer is blended onto the swapchain
            // here; under HDR10 the output pass below lays it over the frame.
            if let (Some(layer), None) = (&self.ui_layer, &self.pq_output) {
                layer.composite(&mut encoder, &view);
            }
            for id in &full_output.textures_delta.free {
                self.egui_renderer.free_texture(id);
            }
            // Applied, so emptied: egui 0.36 asserts (in debug builds) that a
            // frame's texture changes were handled before they are dropped.
            full_output.textures_delta.clear();
            let _ = new_text_values;
        }

        // HDR10: the frame, with this frame's UI over it when one was drawn,
        // encoded into the swapchain. Every frame, UI or not -- the swapchain
        // holds nothing until this writes it.
        if let Some(pq) = &self.pq_output {
            pq.encode(&mut encoder, &view, has_ui);
        }
        // An output that cannot encode sRGB: the finished frame, UI and all,
        // encoded into it. Last, as the HDR10 encode above is for its signal.
        if let Some(encode) = &self.srgb_encode {
            encode.encode(&mut encoder, &output_view);
        }

        // Resolve this frame's GPU timestamps into a buffer the CPU can map.
        // `gpu_pass_index` is the number of timed passes issued above (0
        // when `!self.timestamp_supported`, since `next_timed_pass` and
        // `point_shadow_timestamp_writes` never advance it in that case).
        // Into the next ring slot, if the CPU has finished reading what that
        // slot held; when it has not (the GPU is more than the ring's length
        // behind), this frame's timings are skipped rather than waited for.
        let mut timestamp_slot = None;
        if gpu_pass_index > 0 {
            let slot = self.timestamp_next_slot;
            if let (Some(query_set), Some(resolve_buffer), Some(readback)) = (
                &self.timestamp_query_set,
                &self.timestamp_resolve_buffer,
                self.timestamp_readbacks.get(slot),
            ) {
                if *readback.state.lock().unwrap() == ReadbackState::Free {
                    let ticks = gpu_pass_index * 2;
                    encoder.resolve_query_set(query_set, 0..ticks, resolve_buffer, 0);
                    encoder.copy_buffer_to_buffer(
                        resolve_buffer,
                        0,
                        &readback.buffer,
                        0,
                        ticks as u64 * wgpu::QUERY_SIZE as u64,
                    );
                    timestamp_slot = Some(slot);
                }
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));

        self.timestamp_frame += 1;
        if let Some(slot) = timestamp_slot {
            self.start_timestamp_readback(slot, &gpu_pass_names);
            self.timestamp_next_slot = (slot + 1) % self.timestamp_readbacks.len();
        }
        self.collect_gpu_pass_times();
        let gpu_pass_times_ms = self.latest_gpu_pass_times.clone();

        if let Some(frame) = presentable {
            self.queue.present(frame);
            self.output.note_presented();
        } else {
            // Offscreen mode (headless E2E replays, MCP test sessions) has no
            // swapchain to present to, so nothing else provides the
            // backpressure `present()` gives the windowed path above --
            // every `submit()` here would otherwise queue GPU work with zero
            // synchronization between frames. Submitting faster than the GPU
            // retires work can wrap wgpu-hal's D3D12 command-allocator ring
            // before the GPU has finished an allocator's previous use,
            // producing a hard D3D12 validation error (COMMAND_ALLOCATOR_SYNC
            // / OBJECT_DELETED_WHILE_STILL_IN_USE) -- reproduced by every one
            // of this workspace's E2E replays on Windows CI once offscreen
            // rendering was turned on for the headless test runtime.
            //
            // Has to be inline here, not in `WgpuSurface`'s `Drop` impl: both
            // teardown paths that hit this bug skip Rust destructors
            // entirely -- an E2E replay's process exits via
            // `std::process::exit` (`bsengine-runtime/src/main.rs`), and an
            // MCP session's child is torn down via `Child::kill`
            // (`bsengine-mcp/src/session.rs`) -- so a `Drop`-based wait alone
            // (tried first; still present below, for the paths that *do*
            // drop normally, e.g. this crate's own tests) never runs on
            // either failing path.
            //
            // Polled rather than `Maintain::Wait`: a frame whose GPU work
            // runs past a minute (WARP's first dispatch of the realtime GI
            // update) would otherwise be freed under the GPU -- see
            // `wait_for_gpu`.
            wait_for_gpu(&self.device);
        }

        let frame_stats = crate::profiler::FrameStats {
            cpu_frame_time_ms: frame_start.elapsed().as_secs_f32() * 1000.0,
            gpu_pass_times_ms,
            gpu_pass_times_frames_ago: self
                .latest_gpu_pass_frame
                .map(|f| (self.timestamp_frame - f) as u32),
            gpu_timestamps_supported: self.timestamp_supported,
            draw_calls: frame_draw_calls,
            objects_drawn: frame_objects_drawn,
            triangles: frame_triangles,
            occluded_count,
            texture_memory_bytes: crate::profiler::texture_memory_bytes(),
            texture_count: crate::profiler::texture_count(),
            streamed_texture_bytes: crate::profiler::streaming_snapshot().0,
            streaming_budget_bytes: crate::profiler::streaming_snapshot().1,
            textures_below_wanted: crate::profiler::streaming_snapshot().2,
        };
        {
            let mut history = self.frame_stats_history.lock().unwrap();
            history.push_back(frame_stats);
            while history.len() > crate::profiler::FRAME_STATS_HISTORY_CAPACITY {
                history.pop_front();
            }
        }

        // This frame's camera becomes next frame's reprojection source. Stored
        // last, after the resolve above has consumed the previous value, and as
        // a pair because the froxel fog reprojects from the position as well as
        // the matrix.
        self.prev_unjittered_view_proj = unjittered_view_proj;
        self.prev_camera_pos = cam_pos;
        // And the depth buffer this frame left behind is what the next GPU
        // particle step collides with, seen through the matrix it was
        // rasterised with -- jitter included, or every hit is a sub-pixel off.
        self.particle_depth_view_proj = Some(raster_view_proj);

        Ok(clicked)
    }

    /// Lets go of the window's surface: the app is going into the background
    /// (winit's `suspended`; on Android, the activity's native window is
    /// about to be destroyed). Everything else -- the device, every pipeline,
    /// every mesh and texture -- stays, so coming back costs one surface,
    /// not a reload. Returns whether there was a surface to let go of.
    ///
    /// Android keeps the GPU device across a trip to the background (only
    /// the window goes), which is why Unity, Unreal and Godot all keep their
    /// device and remake only the surface; a lost device is a different
    /// event and is not handled here.
    pub fn suspend_window(&mut self) -> bool {
        self.output.release_surface()
    }

    /// Makes the window's surface again after [`Self::suspend_window`], and
    /// resizes every screen-sized target if the window came back at another
    /// size (rotated while away). `Ok(false)` if there was nothing to do.
    pub fn resume_window(&mut self) -> Result<bool, String> {
        let (old_w, old_h) = (self.output.width(), self.output.height());
        if !self.output.recreate_surface(&self.device)? {
            return Ok(false);
        }
        let (w, h) = (self.output.width(), self.output.height());
        if (w, h) != (old_w, old_h) {
            // The swapchain already has the new size; this is for the
            // depth, post-process, UI and decal targets sized beside it.
            self.resize(w, h);
        }
        Ok(true)
    }

    /// `(surfaces made, frames presented)` for a windowed renderer, `None`
    /// offscreen. The first is 1 from the start and one more per return
    /// from the background: what tells a test of that path that it ran, and
    /// the second that frames were drawn into the new surface.
    pub fn window_surface_counts(&self) -> Option<(u32, u64)> {
        self.output.window_counts()
    }

    /// Reconfigures the swapchain and depth/post-process targets for a new
    /// window size; a no-op if either dimension is zero (e.g. minimized).
    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.output.resize(&self.device, width, height);
        if let Some(encode) = &mut self.srgb_encode {
            encode.resize(&self.device, width, height);
        }
        let (depth_texture, depth_view) = Self::create_depth_texture(&self.device, width, height);
        self.depth_texture = depth_texture;
        self.depth_view = depth_view;
        self.particle_depth_view_proj = None;
        self.post_process
            .resize_targets(&self.device, &self.depth_view, width, height);
        if let Some(layer) = &mut self.ui_layer {
            layer.resize(&self.device, width, height);
            // After the layer: its output pass binds the layer's new view.
            if let Some(pq) = &mut self.pq_output {
                pq.resize(&self.device, width, height, layer.view());
            }
        }
        // A resize is when wgpu says to ask the display again: the window may
        // be on another one now, at other levels.
        self.refresh_hdr_levels();
        // Screen-sized, and its view is bound in group 2 -- so the light bind
        // group has to be rebuilt after it, or the mesh shader reads a view
        // into the texture that just went away.
        self.decals
            .resize(&self.device, width, height, &self.depth_view);
        self.rebuild_light_bind_group();
        // `msaa_targets` is not touched: the next multisampled frame sees
        // its size no longer matches and remakes it.
    }

    /// Puts a project's UI fonts ahead of egui's built-in ones, the first
    /// first: text is drawn in it, a character it lacks comes from the next,
    /// and what none of them has from the built-in fonts, as before. A line's
    /// height and baseline are the first font's, so a character that falls
    /// back sits on that baseline, not its own font's. Only the proportional
    /// family: no game widget draws in monospace (a text input is
    /// proportional too; monospace is egui's code editor). An empty list is
    /// the built-in fonts alone. Takes effect from the next frame.
    ///
    /// A file that is not a font is left out with an error rather than
    /// handed on: egui panics on one it cannot parse, and a corrupt font
    /// should cost its glyphs, not the game. Checked with egui's own parser
    /// at egui's version, so what passes here is what egui accepts.
    ///
    /// Returns the paths installed, in order.
    pub fn set_ui_fonts<'a>(
        &mut self,
        fonts: impl IntoIterator<Item = &'a bsengine_core::UiFont>,
    ) -> Vec<String> {
        self.set_ui_fonts_and_families(fonts, Vec::<(&str, Vec<&bsengine_core::UiFont>)>::new())
    }

    /// [`Self::set_ui_fonts`], and named font families beside them
    /// (`[ui.font_families]`, each already followed by its fallbacks --
    /// `UiFonts::family`): egui's `FontFamily::Name`, each its own fonts
    /// and then the built-in ones, which a widget whose `UiState::font_of`
    /// names it is drawn in. A family whose fonts all fail to parse is
    /// still installed, as the built-in fonts alone, so a widget naming it
    /// draws rather than falling back silently to another family.
    pub fn set_ui_fonts_and_families<'a, 'f>(
        &mut self,
        fonts: impl IntoIterator<Item = &'a bsengine_core::UiFont>,
        families: impl IntoIterator<Item = (&'f str, Vec<&'a bsengine_core::UiFont>)>,
    ) -> Vec<String> {
        let mut definitions = crate::theme::font_definitions();
        let built_in = definitions
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        // Each file once in `font_data`, however many families list it; the
        // name of a file that does not parse is `None`, and logged once.
        let mut load = |font: &bsengine_core::UiFont| -> Option<String> {
            // Prefixed so a project font named like a built-in one (a
            // project shipping its own "Hack") replaces nothing.
            let name = format!("project:{}", font.path);
            if definitions.font_data.contains_key(&name) {
                return Some(name);
            }
            if let Err(e) = skrifa::FontRef::from_index(&font.bytes, 0) {
                tracing::error!(
                    "[ui] {} is not a font egui can read ({e}); left out",
                    font.path
                );
                return None;
            }
            definitions.font_data.insert(
                name.clone(),
                std::sync::Arc::new(egui::FontData::from_owned(font.bytes.clone())),
            );
            Some(name)
        };
        let mut installed = Vec::new();
        let mut proportional = Vec::new();
        for font in fonts {
            if let Some(name) = load(font) {
                proportional.push(name);
                installed.push(font.path.clone());
            }
        }
        let mut named = Vec::new();
        for (family, fonts) in families {
            let mut list: Vec<String> = fonts.into_iter().filter_map(&mut load).collect();
            list.extend(built_in.iter().cloned());
            named.push((egui::FontFamily::Name(family.into()), list));
        }
        let mut list = proportional;
        list.extend(built_in);
        definitions
            .families
            .insert(egui::FontFamily::Proportional, list);
        definitions.families.extend(named);
        self.egui_ctx.set_fonts(definitions);
        installed
    }

    /// How the terrain's layer arrays have been filled so far, and how many
    /// are alive: what tells a test that a stale array was refilled, a fresh
    /// one was not, and an unused one was dropped.
    pub fn terrain_layer_array_stats(&self) -> crate::terrain_layers::TerrainLayerArrayStats {
        self.terrain_layers.stats()
    }

    /// Whether UI text can draw `c` rather than a replacement box, as egui's
    /// fonts stand now -- what [`Self::set_ui_fonts`] changes, a frame after
    /// it is called. Panics before the first frame that drew any UI: egui
    /// has no fonts at all until then.
    pub fn ui_has_glyph_for_testing(&self, c: char) -> bool {
        self.egui_ctx
            .fonts_mut(|f| f.has_glyph(&egui::FontId::proportional(16.0), c))
    }

    /// [`Self::ui_has_glyph_for_testing`] for the named font family a widget
    /// picks (`[ui.font_families]`); `None` when egui has no such family,
    /// which a widget naming it then does not draw in.
    pub fn ui_family_has_glyph_for_testing(&self, family: &str, c: char) -> Option<bool> {
        let family = egui::FontFamily::Name(family.into());
        if !self.egui_ctx.fonts(|f| f.families()).contains(&family) {
            return None;
        }
        Some(
            self.egui_ctx
                .fonts_mut(|f| f.has_glyph(&egui::FontId::new(16.0, family), c)),
        )
    }

    /// Sets the geometry passes' sample count: anything above 1 asks for
    /// MSAA at [`crate::msaa::MSAA_SAMPLES`] samples, 1 turns it off. On an
    /// adapter that cannot multisample every target, MSAA stays off (logged
    /// once). Cheap to call every frame with the same value.
    pub fn set_msaa(&mut self, samples: u32) {
        let wanted = samples > 1;
        if wanted && !self.msaa_supported {
            if self.msaa_samples != 0 {
                tracing::warn!(
                    "[render] MSAA asked for, but this adapter cannot multisample \
                     the scene's targets {}x; rendering without it",
                    crate::msaa::MSAA_SAMPLES
                );
            }
            // 0: asked for and refused, so the warning is not repeated.
            self.msaa_samples = 0;
            return;
        }
        self.msaa_samples = if wanted { crate::msaa::MSAA_SAMPLES } else { 1 };
    }

    /// The sample count the geometry passes draw with (1 when MSAA is off).
    pub fn msaa_samples(&self) -> u32 {
        self.msaa_samples.max(1)
    }

    /// Throws away the accumulated TAA history, so the next
    /// [`Self::render_frame`] starts a fresh temporal accumulation instead of
    /// blending against whatever was rendered before.
    ///
    /// A surface is long-lived and its history survives across frames by
    /// design -- that accumulation *is* the effect. Anything that wants a
    /// frame to depend only on the scene it was handed, rather than on the
    /// scene rendered before it, has to say so explicitly; the pixel-test
    /// harness calls this before every one-shot `render` for exactly that
    /// reason.
    pub fn invalidate_taa_history(&mut self) {
        self.post_process.invalidate_history();
    }

    /// Checks that `wgsl` is a shader `wgpu` will accept, without touching the
    /// GPU. `path` only labels the message.
    ///
    /// Both halves of `wgpu`'s own front end are run, in its order: naga's WGSL
    /// parser (syntax and name resolution), then `naga::valid::Validator`
    /// (everything the parser lets through). The second half is not optional --
    /// `parse_str` alone accepts a vertex entry point with no
    /// `@builtin(position)` output, a `return` whose type does not match the
    /// declared one, and two globals sharing a `@binding`; all three are
    /// rejected by the validator, which is exactly what
    /// `wgpu::Device::create_shader_module` runs internally. Pre-checking only
    /// the parse would leave those three cases reaching the device.
    ///
    /// Capabilities are `naga::valid::Capabilities::all` rather than the ones
    /// this device actually reports, so this pass can never reject a shader the
    /// device would have accepted. Capability-gated features (`f16`, push
    /// constants, ...) are left to the device, whose verdict
    /// [`Self::compile_and_store_shader`] captures with an error scope rather
    /// than letting it panic.
    pub fn validate_wgsl(path: &str, wgsl: &str) -> Result<(), String> {
        let module = wgpu::naga::front::wgsl::parse_str(wgsl)
            .map_err(|e| e.emit_to_string_with_path(wgsl, path))?;
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .map(|_| ())
        .map_err(|e| e.emit_to_string_with_path(wgsl, path))
    }

    /// Compiles a WGSL custom shader into the render pipelines keyed by
    /// `path`, replacing any previously compiled ones for that path -- from
    /// the first frame after the device has finished with it, not before.
    ///
    /// Only the device-independent half happens here: naga's parse and
    /// validation ([`Self::validate_wgsl`], about 4 ms for a lit shader in a
    /// release build). An `Err` is its message, and `custom_pipelines` is
    /// left untouched -- so a shader edited into a broken intermediate state
    /// keeps drawing with its last working pipeline instead of vanishing.
    /// Callers use that to avoid re-attempting a compile that cannot succeed
    /// until the file changes again.
    ///
    /// The device half -- the driver compiling the module and every pipeline
    /// made from it, five for a lit shader with MSAA -- is handed over, and
    /// `Ok` means only that. Natively it runs on a thread of its own: on the
    /// main thread it held a Radeon iGPU's frame for ~0.8 s (D3D12) / ~0.65 s
    /// (Vulkan) per lit shader, at a level's start and again on every save.
    /// In a browser it cannot be waited for at all (the verdict is a promise
    /// the page resolves later, and `pollster` panics on a wasm build without
    /// threads -- every game with a custom shader once stopped on its first
    /// frame there). Either way the verdict is picked up by
    /// [`Self::settle_custom_shaders`] at the start of a frame: accepted, the
    /// pipelines replace the old ones; rejected, the old ones stay and the
    /// device's message is logged. Until then a path that never compiled
    /// draws with the standard material (as Unreal draws its default material
    /// while a shader compiles), and one that did keeps its old pipelines. A
    /// newer source for the same path supersedes one still waiting.
    /// [`Self::finish_custom_shaders`] waits, for whoever needs the verdict
    /// now.
    ///
    /// Nothing here may panic on bad *content*: hot reload recompiles at
    /// runtime from whatever the file currently says, and a half-typed shader
    /// must not take the running game down with it. `wgpu`'s default uncaptured
    /// error handler panics, so the device calls are wrapped in a validation
    /// error scope. The naga pre-pass is what produces a readable message
    /// (line, column, offending token); the error scope is the backstop for
    /// what a device-independent pre-pass cannot know -- capability gaps, a
    /// renamed `vs_main`/`fs_main`, bindings that do not match
    /// `pipeline_layout`.
    ///
    /// A source that opens with [`bsengine_shadergraph::LIT_DIRECTIVE`] is half
    /// a shader: a `surface` for the standard mesh shader's lighting, which is
    /// put after it here. After, so a mistake in the author's half is reported
    /// at the line the author sees in their file.
    pub fn compile_and_store_shader(&mut self, path: &str, wgsl: &str) -> Result<(), String> {
        let lit = bsengine_shadergraph::is_lit_shader(wgsl);
        // The author's `surface` again, under a probe capture's shading.
        // Checked here, on its own: a surface that reads something only the
        // opaque pass declares is still a good shader on screen, and is
        // only captured as the standard material (warned once per compile).
        let capture = lit
            .then(|| format!("{wgsl}\n{PROBE_CAPTURE_LIT_WGSL}"))
            .and_then(
                |capture_wgsl| match Self::validate_wgsl(path, &capture_wgsl) {
                    Ok(()) => Some((capture_wgsl, self.probe_capture_layout.clone())),
                    Err(e) => {
                        tracing::warn!(
                            "[custom_shader] '{path}' cannot be drawn by a probe capture, \
                         which captures it as the standard material:\n{e}"
                        );
                        None
                    }
                },
            );
        let blends = bsengine_shadergraph::is_transparent_lit_shader(wgsl);
        let wgsl = if lit {
            lit_shader_source(wgsl, self.caps.cube_arrays)
        } else {
            wgsl.to_string()
        };
        if let Err(e) = Self::validate_wgsl(path, &wgsl) {
            tracing::warn!(
                "[custom_shader] '{path}' is not valid WGSL; keeping the previously compiled pipeline:\n{e}"
            );
            return Err(e);
        }
        let job = CustomShaderJob {
            device: self.device.clone(),
            pipeline_layout: self.pipeline_layout.clone(),
            ssr_normal_layout: self.ssr_normal_layout.clone(),
            msaa_supported: self.msaa_supported,
            wgsl,
            lit,
            blends,
            capture,
            shadow_clip_layout: self.shadow_clip_lit_layout.clone(),
        };
        let verdict = std::sync::Arc::new(std::sync::OnceLock::new());
        let sink = verdict.clone();
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::Builder::new()
            .name("custom shader compile".into())
            .spawn(move || {
                let _ = sink.set(job.run());
            })
            .map_err(|e| format!("cannot start compiling '{path}': {e}"))?;
        #[cfg(target_arch = "wasm32")]
        {
            let scope = job.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let made = job.make();
            let scope = scope.pop();
            wasm_bindgen_futures::spawn_local(async move {
                let _ = sink.set(match scope.await {
                    None => Ok(made),
                    Some(e) => Err(e.to_string()),
                });
            });
        }
        self.pending_custom_shaders.retain(|p| p.path != path);
        self.pending_custom_shaders.push(PendingCustomShader {
            path: path.to_string(),
            verdict,
        });
        Ok(())
    }

    /// Puts a compiled custom shader's pipelines where the frame draws from.
    fn store_custom_pipeline(&mut self, path: &str, made: CustomShaderPipelines) {
        let CustomShaderPipelines {
            pipeline,
            pipeline_msaa,
            lit_pipelines,
        } = made;
        // Replaced or removed with the rest: a shader edited from lit to unlit
        // must not keep drawing its reflections' prepass from the old source.
        match lit_pipelines {
            Some(mut l) => {
                self.lit_shader_compiles += 1;
                l.generation = self.lit_shader_compiles;
                self.lit_custom_pipelines.insert(path.to_string(), l);
            }
            None => {
                self.lit_custom_pipelines.remove(path);
            }
        }
        self.custom_pipelines.insert(path.to_string(), pipeline);
        match pipeline_msaa {
            Some(p) => {
                self.custom_pipelines_msaa.insert(path.to_string(), p);
            }
            None => {
                self.custom_pipelines_msaa.remove(path);
            }
        }
    }

    /// Stores every waiting custom shader the device accepted, and drops
    /// (with a warning) every one it rejected. Those still waiting keep
    /// waiting. Called at the start of each frame. Returns each settled
    /// path with the device's message for a rejection.
    fn settle_custom_shaders(&mut self) -> Vec<(String, Result<(), String>)> {
        let (settled, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending_custom_shaders)
            .into_iter()
            .partition(|p| p.verdict.get().is_some());
        self.pending_custom_shaders = waiting;
        let mut verdicts = Vec::with_capacity(settled.len());
        for p in settled {
            let verdict = p.verdict.get().cloned().expect("partitioned on being set");
            let outcome = match verdict {
                Ok(made) => {
                    self.store_custom_pipeline(&p.path, made);
                    Ok(())
                }
                Err(msg) => {
                    tracing::warn!(
                        "[custom_shader] the GPU device rejected '{}'; keeping the previously compiled pipeline: {msg}",
                        p.path
                    );
                    Err(msg)
                }
            };
            verdicts.push((p.path, outcome));
        }
        verdicts
    }

    /// Waits for the device's verdict on every custom shader handed to it,
    /// and settles them as the next frame would: the accepted ones are drawn
    /// with from now on. Returns each path with the device's message for a
    /// rejection, in the order they were handed over.
    ///
    /// For callers that need the verdict before the next frame -- a test
    /// asserting on it, a tool reporting it. A game never needs to: the
    /// frame picks the verdict up by itself. Native only; a browser cannot
    /// wait (see [`Self::compile_and_store_shader`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn finish_custom_shaders(&mut self) -> Vec<(String, Result<(), String>)> {
        for p in &self.pending_custom_shaders {
            p.verdict.wait();
        }
        self.settle_custom_shaders()
    }

    /// Whether a custom shader has already been compiled and stored for `path`.
    /// In a browser, not until the device's verdict on it has arrived.
    pub fn has_custom_shader(&self, path: &str) -> bool {
        self.custom_pipelines.contains_key(path)
    }

    /// Whether a source for `path` was handed to the device and its verdict
    /// has not been settled yet: a frame (or [`Self::finish_custom_shaders`])
    /// will store it or drop it.
    pub fn custom_shader_pending(&self, path: &str) -> bool {
        self.pending_custom_shaders.iter().any(|p| p.path == path)
    }

    /// Compiles a standalone WGSL source string into a shader module, without
    /// building a pipeline or storing it.
    pub fn compile_shader(device: &wgpu::Device, src: &str) -> wgpu::ShaderModule {
        crate::pipeline_cache::create_shader_module(
            device,
            wgpu::ShaderModuleDescriptor {
                label: Some("wgsl shader"),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            },
        )
    }
}

impl Drop for WgpuSurface {
    fn drop(&mut self) {
        // Defense in depth for hosts that drop a WgpuSurface normally --
        // this crate's own tests build an offscreen surface and let it go
        // out of scope at the end of the test function, which does run
        // Drop. It does NOT cover headless E2E replays or MCP test
        // sessions: both tear their process down by means that skip Rust
        // destructors entirely (`std::process::exit` in
        // `bsengine-runtime/src/main.rs`, `Child::kill` in
        // `bsengine-mcp/src/session.rs`), so this never runs on either of
        // those paths. `render_frame`'s inline `device.poll(Maintain::Wait)`
        // on the offscreen branch (see there) is what actually covers those
        // -- this Drop impl alone was tried first and confirmed
        // insufficient: CI failed identically with only this in place.
        wait_for_gpu(&self.device);
    }
}

/// Blocks until the GPU has finished everything submitted so far, any
/// `map_async` callback for that work included.
///
/// A plain indefinite wait since wgpu 30. Under wgpu 22 this was a loop of
/// non-blocking polls, because `Maintain::Wait` waited on the fence for at
/// most wgpu-core's `CLEANUP_WAIT_MS`, 60 s, and then -- ignoring that the
/// wait had timed out -- triaged the submission as finished, reset its
/// command allocators and freed its staging buffers while the GPU was still
/// running it; the D3D12 debug layer ended the process ("CORRUPTION: ...
/// (wgpu internal) Staging", exit 2173). One job that long is ordinary on
/// Windows CI's software adapter: WARP compiles a compute shader on its first
/// dispatch, and the realtime GI update's first dispatch ran past a minute
/// there.
///
/// wgpu 30 fixed both halves: `PollType::Wait` with no timeout waits without
/// limit (the D3D12 HAL turns `None` into `Duration::MAX`), and after any wait
/// `Device::maintain` reads the fence's real value and retires only the
/// submissions it has passed. `tests/long_gpu_wait.rs` -- a 74 s dispatch on
/// WARP, which killed wgpu 22's wait at 60 s -- passes through this.
///
/// Public only for `tests/long_gpu_wait.rs`.
#[doc(hidden)]
pub fn wait_for_gpu(device: &wgpu::Device) {
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
}

/// The text of every text shape in `shapes`, nested groups included, in
/// order: what [`WgpuSurface::last_ui_texts`] reports.
fn collect_texts<'a>(shapes: impl Iterator<Item = &'a egui::Shape>, out: &mut Vec<String>) {
    for shape in shapes {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_string()),
            egui::Shape::Vec(inner) => collect_texts(inner.iter(), out),
            _ => {}
        }
    }
}

/// ECS resource wrapping the app's [`WgpuSurface`].
#[derive(Resource)]
pub struct WgpuSurfaceResource(pub WgpuSurface);

/// The sRGB view a window surface of `format` is drawn through, if it needs
/// one.
///
/// A WebGPU canvas offers no sRGB format at all -- only `Bgra8Unorm` /
/// `Rgba8Unorm` -- but does allow an sRGB *view* of one. Without it the final
/// composite's linear values are stored as they are, and the whole frame comes
/// out dark (a mid-grey 0.2 shows as 51/255, not 124/255). So where the
/// surface has no sRGB format, it is drawn through an sRGB view of the one it
/// has, as Bevy and three.js do; `Output::format` and `Output::acquire` both
/// use that view format. On a desktop an sRGB format is found, and so is
/// `None` here. A format with no sRGB twin (a float one, say) has nothing to
/// view it as, and is drawn as it is.
fn srgb_view_of(format: wgpu::TextureFormat) -> Option<wgpu::TextureFormat> {
    let srgb = format.add_srgb_suffix();
    (srgb != format).then_some(srgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[android] graphics_apis` becomes the backends tried, one each, in its
    /// order: `["gles"]` must never let Vulkan in, and the order is the
    /// project's, not wgpu's.
    #[test]
    fn graphics_apis_become_backends_in_order() {
        use bsengine_core::{GraphicsApi, GraphicsApis};
        assert_eq!(
            backends_for(&GraphicsApis::default()),
            [wgpu::Backends::VULKAN, wgpu::Backends::GL]
        );
        assert_eq!(
            backends_for(&GraphicsApis(vec![GraphicsApi::Gles])),
            [wgpu::Backends::GL]
        );
        assert_eq!(
            backends_for(&GraphicsApis(vec![GraphicsApi::Gles, GraphicsApi::Vulkan])),
            [wgpu::Backends::GL, wgpu::Backends::VULKAN]
        );
    }

    /// `WGPU_ADAPTER_NAME` picks the adapter it names, by any part of its name
    /// in any case, and a name no adapter has is an error -- never another
    /// GPU, which is what a pinned run must not silently get. The error is
    /// the side a picker that ignored the name would fail, and it holds on a
    /// machine with one adapter (CI); where there are several (a desktop's
    /// two GPUs and WARP), each is also picked out from the others.
    #[test]
    fn an_adapter_is_picked_by_its_name_or_not_at_all() {
        let instance = new_instance();
        let names: Vec<String> =
            pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
                .iter()
                .map(|a| a.get_info().name)
                .collect();
        assert!(!names.is_empty(), "premise: this machine has an adapter");
        let pick = |asked: &str| {
            pollster::block_on(adapter_named(&instance, None, Some(asked)))
                .unwrap_or_else(|e| panic!("{asked:?}: {e}"))
                .get_info()
                .name
        };
        // Each by its whole name upper-cased: not its case. (Two backends'
        // adapters for one GPU share a name, and either is that GPU.)
        for name in &names {
            assert_eq!(&pick(&name.to_uppercase()), name);
        }
        // And by a part of it.
        let part: String = names[0].chars().skip(1).collect();
        let part = part.as_str();
        assert!(pick(part).contains(part), "{part:?} picked another adapter");
        let err = pollster::block_on(adapter_named(&instance, None, Some("no such adapter")))
            .expect_err("a name no adapter has picks none");
        assert!(
            err.contains(&names[0]),
            "the error lists the adapters there are: {err}"
        );
    }

    /// The swapchain under HDR output: HDR10 first unless scRGB is asked for,
    /// the other signal where the preferred one is not offered, SDR where
    /// neither is or HDR is off -- never an error. Offered is by colour space:
    /// a float format the surface configures only as plain sRGB is SDR.
    #[test]
    fn hdr_output_takes_the_signal_asked_for_where_it_is_offered() {
        use bsengine_core::HdrOutputFormat as H;
        use wgpu::SurfaceColorSpace as S;
        use wgpu::SurfaceColorSpaces as Spaces;
        use wgpu::TextureFormat as F;
        let cap = |format, color_spaces| wgpu::SurfaceFormatCapabilities {
            format,
            color_spaces,
        };
        let on = |format| bsengine_core::HdrOutputSettings {
            enabled: true,
            format,
            ..Default::default()
        };
        let sdr = cap(F::Bgra8UnormSrgb, Spaces::SRGB);
        let hdr10 = cap(F::Rgb10a2Unorm, Spaces::SRGB | Spaces::BT2100_PQ);
        let scrgb = cap(F::Rgba16Float, Spaces::SRGB | Spaces::EXTENDED_SRGB_LINEAR);
        let both = [sdr, hdr10, scrgb];
        let pq = Some((F::Rgb10a2Unorm, S::Bt2100Pq));
        let linear = Some((F::Rgba16Float, S::ExtendedSrgbLinear));
        // A display that says nothing of its mode, as most Vulkan ones do.
        let unknown = wgpu::DisplayHdrInfo::default();
        let pick = |caps: &[wgpu::SurfaceFormatCapabilities], hdr| {
            choose_hdr_swapchain(caps, hdr, &unknown)
        };

        assert_eq!(pick(&both, on(H::Auto)), pq, "auto: HDR10");
        assert_eq!(pick(&both, on(H::Hdr10)), pq);
        assert_eq!(pick(&both, on(H::Scrgb)), linear);
        assert_eq!(
            pick(&[sdr, scrgb], on(H::Hdr10)),
            linear,
            "HDR10 asked for and not offered: scRGB stands in"
        );
        assert_eq!(
            pick(&[sdr, hdr10], on(H::Scrgb)),
            pq,
            "scRGB asked for and not offered: HDR10 stands in"
        );
        assert_eq!(
            pick(&both, bsengine_core::HdrOutputSettings::default()),
            None,
            "off unless asked for"
        );
        assert_eq!(
            pick(
                &[
                    sdr,
                    cap(F::Rgba16Float, Spaces::SRGB),
                    cap(F::Rgb10a2Unorm, Spaces::SRGB)
                ],
                on(H::Auto)
            ),
            None,
            "the HDR formats without their HDR colour spaces are SDR ones"
        );
    }

    /// A display the OS is not running in HDR gets SDR, though its swapchain
    /// could be configured HDR -- DXGI offers PQ on a plain SDR monitor (this
    /// is what one reported: `high_dynamic_range: Some(false)`, 270 nits) --
    /// as Unity, Unreal and Godot do; one in HDR, or one that does not say,
    /// gets HDR as before.
    #[test]
    fn a_display_not_in_hdr_mode_renders_sdr() {
        use wgpu::SurfaceColorSpaces as Spaces;
        use wgpu::TextureFormat as F;
        let caps = [wgpu::SurfaceFormatCapabilities {
            format: F::Rgb10a2Unorm,
            color_spaces: Spaces::SRGB | Spaces::BT2100_PQ,
        }];
        let on = bsengine_core::HdrOutputSettings {
            enabled: true,
            ..Default::default()
        };
        let mode = |hdr: Option<bool>| wgpu::DisplayHdrInfo {
            coarse: Some(wgpu::DisplayCoarseRange {
                high_dynamic_range: hdr,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(choose_hdr_swapchain(&caps, on, &mode(Some(false))), None);
        let pq = Some((F::Rgb10a2Unorm, wgpu::SurfaceColorSpace::Bt2100Pq));
        assert_eq!(choose_hdr_swapchain(&caps, on, &mode(Some(true))), pq);
        assert_eq!(choose_hdr_swapchain(&caps, on, &mode(None)), pq);
        assert_eq!(
            choose_hdr_swapchain(&caps, on, &wgpu::DisplayHdrInfo::default()),
            pq,
            "a display that reports nothing may still be HDR"
        );
    }

    /// The CPU decode of the HDR10 signal against values worked out from the
    /// standards by hand, so a test reading frames through it is reading the
    /// right numbers: PQ code 1023 is 10,000 nits, 0 is black, and the code
    /// for 200 nits of BT.2020 white -- 0.579133 of full scale, ST 2084, so
    /// code 592 -- is 2.5 in scRGB. Pure BT.2020 green is outside BT.709:
    /// negative red and blue, which only the matrix (not a plain rescale)
    /// gives.
    #[test]
    fn the_hdr10_decode_inverts_the_standards() {
        let white_200 = (0.579_133_f32 * 1023.0).round() as u16;
        assert_eq!(white_200, 592);
        let w = hdr10_to_scrgb([white_200; 3]);
        assert!(
            w.iter().all(|&v| (v - 2.5).abs() < 0.03),
            "200 nits of white is scRGB 2.5: {w:?}"
        );
        assert_eq!(hdr10_to_scrgb([0; 3]), [0.0; 3]);
        let peak = hdr10_to_scrgb([1023; 3]);
        assert!(peak.iter().all(|&v| (v - 125.0).abs() < 0.1), "{peak:?}");
        let green = hdr10_to_scrgb([0, white_200, 0]);
        assert!(
            green[0] < 0.0 && green[2] < 0.0 && green[1] > 2.5,
            "BT.2020 green is outside BT.709: {green:?}"
        );
    }

    /// A browser's canvas formats get an sRGB view; a surface that is sRGB
    /// already, or has no sRGB twin, gets none (the desktop path, unchanged).
    #[test]
    fn a_linear_canvas_format_is_drawn_through_its_srgb_view() {
        use wgpu::TextureFormat as F;
        assert_eq!(srgb_view_of(F::Bgra8Unorm), Some(F::Bgra8UnormSrgb));
        assert_eq!(srgb_view_of(F::Rgba8Unorm), Some(F::Rgba8UnormSrgb));
        assert_eq!(srgb_view_of(F::Bgra8UnormSrgb), None);
        assert_eq!(srgb_view_of(F::Rgba16Float), None);
    }

    // A `(view_proj, cam_proj)` pair of the exact shape `render_frame`
    // receives. The camera is deliberately off-origin and rotated: with a
    // camera at the origin looking down -Z the view matrix is the identity,
    // `view_proj == cam_proj`, and jittering the combined matrix would be
    // indistinguishable from jittering the projection -- the test would
    // certify nothing.
    fn test_camera() -> (Mat4, Mat4) {
        let proj = Mat4::perspective_rh(60.0_f32.to_radians(), 16.0 / 9.0, 0.1, 100.0);
        let view = Mat4::look_at_rh(
            Vec3::new(3.0, 2.0, 5.0),
            Vec3::new(-1.0, 0.5, -2.0),
            Vec3::Y,
        );
        (proj * view, proj)
    }

    fn ndc(view_proj: Mat4, world: Vec3) -> (f32, f32) {
        let clip = view_proj * world.extend(1.0);
        (clip.x / clip.w, clip.y / clip.w)
    }

    /// One `struct <name> { ... };` declaration, lifted out of a WGSL source.
    ///
    /// A substring search rather than a parse: it is exactly as strong as the
    /// property under test (these two texts must be identical) and it stays
    /// correct as the shaders around the declaration change.
    fn struct_decl(wgsl: &str, name: &str) -> String {
        let head = format!("struct {name} {{");
        let start = wgsl
            .find(&head)
            .unwrap_or_else(|| panic!("no `{head}` in:\n{wgsl}"));
        let end = wgsl[start..]
            .find("};")
            .unwrap_or_else(|| panic!("`{head}` is never closed with `}};`"));
        wgsl[start..start + end + 2].to_string()
    }

    #[test]
    fn the_shadergraph_preamble_matches_the_mesh_pipeline_uniforms() {
        // Custom shaders -- generated ones included -- are compiled against the
        // standard mesh pipeline's `pipeline_layout` (see
        // `compile_and_store_shader`). A single renamed field, reordered pair,
        // or dropped `_pad` in the generated preamble makes pipeline creation
        // fail inside wgpu validation, with a message that names the pipeline
        // and says nothing about the compiler that emitted the mismatch. This
        // test is what turns that far-away failure into a local one.
        //
        // It lives here rather than in `bsengine-shadergraph` because MESH_WGSL
        // is `pub(crate)`: only this crate can see both texts at once.
        let graph = bsengine_shadergraph::ShaderGraph {
            nodes: vec![
                bsengine_shadergraph::GraphNode {
                    id: 0,
                    kind: bsengine_shadergraph::NodeKind::ConstantVec3([1.0, 1.0, 1.0]),
                    position: [0.0, 0.0],
                },
                bsengine_shadergraph::GraphNode {
                    id: 1,
                    kind: bsengine_shadergraph::NodeKind::Output,
                    position: [0.0, 0.0],
                },
            ],
            edges: vec![bsengine_shadergraph::Edge {
                from: (0, "out".to_string()),
                to: (1, "color".to_string()),
            }],
        };
        let generated =
            bsengine_shadergraph::compile(&graph).expect("a constant into Output must compile");

        for name in ["CameraUniform", "ModelUniform"] {
            assert_eq!(
                struct_decl(&generated, name),
                struct_decl(MESH_WGSL, name),
                "the generated `{name}` has drifted from the mesh pipeline's. \
                 Copy it verbatim from MESH_WGSL -- including every `_pad` \
                 field -- or every generated shader will fail pipeline creation."
            );
        }
    }

    #[test]
    fn the_shadergraph_normal_map_matches_the_mesh_pipelines() {
        // The `Normal` node hands a graph the normal the lit surface is shaded
        // with, which holds only while its `normal_mapped` is this crate's.
        // A copy that drifted -- a fixed handedness, a dropped Gram-Schmidt --
        // would compile and draw, just with a normal the standard shader never
        // produces, so nothing but a text comparison notices.
        let node = |id, kind| bsengine_shadergraph::GraphNode {
            id,
            kind,
            position: [0.0, 0.0],
        };
        let graph = bsengine_shadergraph::ShaderGraph {
            nodes: vec![
                node(0, bsengine_shadergraph::NodeKind::Normal),
                node(1, bsengine_shadergraph::NodeKind::Output),
            ],
            edges: vec![bsengine_shadergraph::Edge {
                from: (0, "out".to_string()),
                to: (1, "color".to_string()),
            }],
        };
        let generated =
            bsengine_shadergraph::compile(&graph).expect("Normal into Output must compile");
        assert!(
            generated.contains(normal_map_wgsl!()),
            "the generated `normal_mapped` has drifted from `normal_map_wgsl!`. \
             Copy it verbatim into bsengine-shadergraph's NORMAL_BINDINGS:\n{generated}"
        );
    }

    #[test]
    fn a_graph_of_every_node_validates_against_the_lit_half() {
        // A lit graph is half a shader, and every node's expression has to mean
        // something in the other half: what `Uv`, `Time`, `TextureSample` and
        // `Normal` read are the mesh shader's names there, not the unlit
        // preamble's. Renaming one in `MESH_WGSL` breaks only lit graphs, and
        // only ones that use that node; this asks naga about all of them.
        use bsengine_shadergraph::{Edge, GraphNode, NodeKind, ShaderGraph};
        let node = |id, kind| GraphNode {
            id,
            kind,
            position: [0.0, 0.0],
        };
        let edge = |from: u32, to: u32, port: &str| Edge {
            from: (from, "out".to_string()),
            to: (to, port.to_string()),
        };
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Uv),
                node(1, NodeKind::Time),
                node(2, NodeKind::TextureSample),
                node(3, NodeKind::Normal),
                node(4, NodeKind::Constant(0.5)),
                node(5, NodeKind::ConstantVec3([0.5, 0.5, 0.5])),
                node(6, NodeKind::Sin),
                node(7, NodeKind::Fract),
                node(8, NodeKind::Step),
                node(9, NodeKind::Dot),
                node(10, NodeKind::Add),
                node(11, NodeKind::Multiply),
                node(12, NodeKind::Lerp),
                node(13, NodeKind::LitOutput),
            ],
            edges: vec![
                edge(0, 2, "uv"),
                edge(1, 6, "x"),
                edge(6, 7, "x"),
                edge(4, 8, "edge"),
                edge(7, 8, "x"),
                edge(3, 9, "a"),
                edge(5, 9, "b"),
                edge(2, 10, "a"),
                edge(5, 10, "b"),
                edge(10, 11, "a"),
                edge(9, 11, "b"),
                edge(11, 12, "a"),
                edge(5, 12, "b"),
                edge(8, 12, "t"),
                edge(12, 13, "base_color"),
                edge(3, 13, "normal"),
                edge(8, 13, "metallic"),
                edge(9, 13, "roughness"),
                edge(7, 13, "occlusion"),
                edge(5, 13, "emissive"),
            ],
        };
        let generated = bsengine_shadergraph::compile(&graph).expect("the graph must compile");
        let whole = lit_shader_source(&generated, true);
        WgpuSurface::validate_wgsl("every_node", &whole)
            .unwrap_or_else(|e| panic!("a lit graph must validate: {e}\n{generated}"));
    }

    #[test]
    fn the_mesh_shader_and_the_lit_half_differ_only_by_surface() {
        // What makes "a lit shader is lit by the standard material's code" true
        // of the text, and not of whoever last kept two copies alike.
        let rest = MESH_WGSL
            .strip_prefix(MESH_LIT_WGSL)
            .expect("MESH_WGSL must open with the lit half, whole");
        assert!(rest.contains("fn surface("), "{rest}");
        assert_eq!(
            rest.matches("fn ").count(),
            1,
            "the standard material may add only its `surface`: {rest}"
        );
    }

    #[test]
    fn jitter_shifts_ndc_by_the_same_amount_at_every_depth() {
        // The whole reason the offset goes on the projection's third column
        // (the one scaled by `w`) rather than onto the combined
        // view-projection: a sub-pixel nudge has to move near and far
        // geometry by the SAME amount in NDC. Applied to the combined matrix
        // the shift would scale with world-space z, shearing the scene
        // instead of resampling it, and TAA would blur rather than resolve.
        let (view_proj, proj) = test_camera();
        let jitter = (0.004_f32, -0.003_f32);
        let jittered = jittered_view_proj(view_proj, proj, jitter);

        // Four points spread over two decades of distance and off the view
        // axis in both screen directions, so a shift that scaled with depth
        // (or with a world coordinate) could not hide.
        let probes = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(-2.0, 1.5, -1.0),
            Vec3::new(4.0, -3.0, -20.0),
            Vec3::new(-6.0, 2.0, -55.0),
        ];
        let shifts: Vec<(f32, f32)> = probes
            .iter()
            .map(|p| {
                let (a, b) = ndc(view_proj, *p);
                let (c, d) = ndc(jittered, *p);
                (c - a, d - b)
            })
            .collect();
        for (i, s) in shifts.iter().enumerate() {
            assert!(
                (s.0 - shifts[0].0).abs() < 1e-5 && (s.1 - shifts[0].1).abs() < 1e-5,
                "jitter must be depth-independent, but probe {i} at {:?} shifted \
                 by {s:?} while the first shifted by {:?}",
                probes[i],
                shifts[0]
            );
        }
        // ...and by exactly the amount asked for. The sign flips because the
        // third column is multiplied by view-space z while the divide is by
        // `w = -z`, so a `+jitter` column entry lands as a `-jitter` NDC
        // shift. Which direction is irrelevant to TAA -- the Halton offsets
        // are symmetric about zero -- but pinning it keeps the magnitude
        // assertion from passing on a matrix that merely moved *somewhere*.
        assert!(
            (shifts[0].0 + jitter.0).abs() < 1e-5 && (shifts[0].1 + jitter.1).abs() < 1e-5,
            "expected an NDC shift of {:?}, got {:?}",
            (-jitter.0, -jitter.1),
            shifts[0]
        );
    }

    #[test]
    fn zero_jitter_leaves_the_matrix_bit_for_bit_alone() {
        // Every camera without a `Taa` component takes this path, so any
        // drift here would change what all eight existing pixel tests render.
        let (view_proj, proj) = test_camera();
        assert_eq!(jittered_view_proj(view_proj, proj, (0.0, 0.0)), view_proj);
    }

    #[test]
    fn a_degenerate_projection_falls_back_instead_of_producing_nans() {
        // `InspectorState::editor_proj` starts as an all-zero matrix, and the
        // editor override installs it before the orbit camera has ever run.
        // Inverting it would poison the whole frame.
        let (view_proj, _) = test_camera();
        let jittered = jittered_view_proj(view_proj, Mat4::ZERO, (0.004, -0.003));
        assert_eq!(jittered, view_proj);
    }

    #[test]
    fn near_and_far_come_back_out_of_the_projection_they_went_into() {
        // The froxel slicing spans exactly this range and the apply pass
        // inverts that span, so a wrong pair puts the fog at the wrong
        // distance -- which reads as a density problem, not a mapping one.
        for (near, far) in [(0.1_f32, 100.0_f32), (0.05, 500.0), (1.0, 20.0)] {
            let proj = Mat4::perspective_rh(60.0_f32.to_radians(), 16.0 / 9.0, near, far);
            let (n, f) = camera_near_far(proj);
            assert!(
                (n - near).abs() < near * 1e-3,
                "near {n} should have been {near}"
            );
            assert!(
                (f - far).abs() < far * 1e-3,
                "far {f} should have been {far}"
            );
        }
    }

    #[test]
    fn a_degenerate_projection_yields_usable_near_and_far() {
        // Same all-zero `editor_proj` as the jitter fallback above. A zero
        // near would divide by `log(far/0)` in the froxel mapping and fill
        // every slice with NaN.
        let (near, far) = camera_near_far(Mat4::ZERO);
        assert!(
            near > 0.0 && far > near && near.is_finite() && far.is_finite(),
            "expected a usable range, got near {near}, far {far}"
        );
    }

    #[test]
    fn point_light_face_view_projs_all_invertible() {
        let vps = point_light_face_view_projs(Vec3::new(1.0, 2.0, 3.0), 10.0);
        for (i, vp) in vps.iter().enumerate() {
            assert!(
                vp.determinant().abs() > 1e-6,
                "face {i} view-proj should be invertible"
            );
        }
    }

    #[test]
    fn point_light_face_view_projs_point_along_face_direction_projects_near_center() {
        let light_pos = Vec3::ZERO;
        let vps = point_light_face_view_projs(light_pos, 10.0);
        let dirs = [
            Vec3::X,
            Vec3::NEG_X,
            Vec3::Y,
            Vec3::NEG_Y,
            Vec3::Z,
            Vec3::NEG_Z,
        ];
        for (vp, dir) in vps.iter().zip(dirs.iter()) {
            let world = light_pos + *dir * 5.0;
            let clip = *vp * world.extend(1.0);
            let ndc = clip.truncate() / clip.w;
            assert!(
                ndc.x.abs() < 1e-4 && ndc.y.abs() < 1e-4,
                "point along face direction {dir:?} should project near NDC (0,0), got {ndc:?}"
            );
        }
    }

    #[test]
    fn point_shadow_wgsl_face_selection_matches_view_proj_ndc() {
        // Independently reimplements point_shadow_factor's manual cube-face
        // selection + UV math from MESH_WGSL in Rust, and checks it agrees
        // with the ACTUAL NDC the corresponding point_light_face_view_projs
        // matrix produces for the same point -- that matrix is what actually
        // gets rendered into each shadow face, so agreement here is what
        // proves the shader samples the correct texel. Deliberately uses
        // off-axis points (not purely along one axis) so a U/V swap or sign
        // error would be caught -- a point exactly on-axis projects to NDC
        // (0,0) either way and can't distinguish those bugs (see the
        // "projects_near_center" test above, which only checks that case).
        fn wgsl_face_uv(to_frag: Vec3) -> (usize, f32, f32) {
            let ax = to_frag.x.abs();
            let ay = to_frag.y.abs();
            let az = to_frag.z.abs();
            let (face, u, v, ma) = if ax >= ay && ax >= az {
                if to_frag.x > 0.0 {
                    (0, -to_frag.z, -to_frag.y, ax)
                } else {
                    (1, to_frag.z, -to_frag.y, ax)
                }
            } else if ay >= ax && ay >= az {
                if to_frag.y > 0.0 {
                    (2, to_frag.x, to_frag.z, ay)
                } else {
                    (3, to_frag.x, -to_frag.z, ay)
                }
            } else if to_frag.z > 0.0 {
                (4, to_frag.x, -to_frag.y, az)
            } else {
                (5, -to_frag.x, -to_frag.y, az)
            };
            (face, u / ma, v / ma)
        }

        let light_pos = Vec3::ZERO;
        let vps = point_light_face_view_projs(light_pos, 10.0);
        let cases: [(Vec3, usize); 6] = [
            (Vec3::new(3.0, 0.5, -1.0), 0),
            (Vec3::new(-3.0, 0.5, -1.0), 1),
            (Vec3::new(0.5, 3.0, -1.0), 2),
            (Vec3::new(0.5, -3.0, -1.0), 3),
            (Vec3::new(0.5, -1.0, 3.0), 4),
            (Vec3::new(0.5, -1.0, -3.0), 5),
        ];
        for (to_frag, expected_face) in cases {
            let (face, u, v) = wgsl_face_uv(to_frag);
            assert_eq!(
                face, expected_face,
                "face selection mismatch for {to_frag:?}"
            );
            let world = light_pos + to_frag;
            let clip = vps[face] * world.extend(1.0);
            let ndc = clip.truncate() / clip.w;
            assert!(
                (ndc.x - u).abs() < 1e-4 && (ndc.y - v).abs() < 1e-4,
                "face {face}: WGSL-equivalent uv=({u},{v}) does not match actual NDC {ndc:?} for {to_frag:?}"
            );
        }
    }

    #[test]
    fn half_floats_decode_to_their_values() {
        for (bits, value) in [
            (0x0000u16, 0.0f32),
            (0x3c00, 1.0),
            (0x3800, 0.5),
            (0xc000, -2.0),
            (0x7bff, 65504.0),
            // The smallest subnormal: the branch a velocity of a few
            // hundredths of a pixel lands in.
            (0x0001, 2f32.powi(-24)),
            (0x8400, -(2f32.powi(-14))),
        ] {
            assert_eq!(f16_to_f32(bits), value, "{bits:#06x}");
        }
        assert_eq!(f16_to_f32(0x7c00), f32::INFINITY);
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn mesh_shader_compiles() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());
        let _module = WgpuSurface::compile_shader(&device, MESH_WGSL);
    }

    #[test]
    fn camera_uniform_data_time_field_at_correct_byte_offset() {
        let data = CameraUniformData {
            view_proj: [[0.0; 4]; 4],
            cascade_view_proj: [[[0.0; 4]; 4]; crate::shadow::MAX_CASCADES],
            cam_pos: [1.0, 2.0, 3.0],
            time: 42.5,
            cam_forward: [0.0, 0.0, -1.0],
            cascade_blend: 0.0,
            cascade_splits: [f32::MAX; 4],
            cascade_count: 1,
            shadow_filter: 0,
            _pad: [0; 2],
            unjittered_view_proj: [[0.0; 4]; 4],
            prev_view_proj: [[0.0; 4]; 4],
        };
        assert_eq!(
            std::mem::size_of::<CameraUniformData>(),
            CAMERA_UNIFORM_SIZE as usize
        );
        let bytes = bytemuck::bytes_of(&data);
        // view_proj(64) + cascade_view_proj(4*64=256) + cam_pos(12) = 332, so `time`
        // occupies 332..336. The offset moved when the cascade array landed between
        // `view_proj` and `cam_pos`; the point of pinning it is unchanged -- WGSL
        // computes this offset from the struct the shaders declare, and a Rust struct
        // that disagrees would feed `camera.time` whatever happens to sit there.
        let time_bytes = &bytes[332..336];
        assert_eq!(f32::from_ne_bytes(time_bytes.try_into().unwrap()), 42.5);
    }

    #[test]
    fn map_keycode_to_egui_covers_digits() {
        use bsengine_input::KeyCode;
        assert_eq!(map_keycode_to_egui(KeyCode::Key0), Some(egui::Key::Num0));
        assert_eq!(map_keycode_to_egui(KeyCode::Key9), Some(egui::Key::Num9));
    }

    #[test]
    fn map_keycode_to_egui_covers_editing_keys() {
        use bsengine_input::KeyCode;
        assert_eq!(
            map_keycode_to_egui(KeyCode::Backspace),
            Some(egui::Key::Backspace)
        );
        assert_eq!(
            map_keycode_to_egui(KeyCode::Delete),
            Some(egui::Key::Delete)
        );
        assert_eq!(map_keycode_to_egui(KeyCode::Enter), Some(egui::Key::Enter));
        assert_eq!(
            map_keycode_to_egui(KeyCode::Escape),
            Some(egui::Key::Escape)
        );
        assert_eq!(map_keycode_to_egui(KeyCode::Minus), Some(egui::Key::Minus));
        assert_eq!(
            map_keycode_to_egui(KeyCode::Period),
            Some(egui::Key::Period)
        );
    }

    #[test]
    fn map_keycode_to_egui_excludes_modifier_keys() {
        use bsengine_input::KeyCode;
        assert_eq!(map_keycode_to_egui(KeyCode::ControlLeft), None);
        assert_eq!(map_keycode_to_egui(KeyCode::ShiftLeft), None);
        assert_eq!(map_keycode_to_egui(KeyCode::AltLeft), None);
        assert_eq!(map_keycode_to_egui(KeyCode::Unknown), None);
    }

    #[test]
    fn skybox_shader_compiles() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());
        let _module = WgpuSurface::compile_shader(&device, SKYBOX_WGSL);
    }

    #[test]
    fn custom_shader_wgsl_compiles() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());
        let wgsl = r#"
@vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}
"#;
        let _module = WgpuSurface::compile_shader(&device, wgsl);
    }

    /// The shape `compile_and_store_shader` builds a pipeline from: a vertex
    /// entry named `vs_main` and a fragment entry named `fs_main`.
    const VALID_CUSTOM_WGSL: &str = r#"
@vertex fn vs_main(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0, 1.0);
}
"#;

    #[test]
    fn validate_wgsl_accepts_a_valid_custom_shader() {
        assert_eq!(
            WgpuSurface::validate_wgsl("assets/glow.wgsl", VALID_CUSTOM_WGSL),
            Ok(()),
            "the shader shape custom pipelines are built from must pass \
             validation; if it does not, hot reload rejects every edit"
        );
    }

    #[test]
    fn terrain_wgsl_is_valid() {
        assert_eq!(
            WgpuSurface::validate_wgsl("terrain.wgsl", TERRAIN_WGSL),
            Ok(()),
            "TERRAIN_WGSL must pass the same validation MESH_WGSL does"
        );
    }

    // The message has to be good enough to fix the shader from, not just
    // "error": this fires while someone is mid-edit, and the log line is all
    // they get. Asserts on the concrete line:column and the offending token so
    // a regression to a bare "invalid shader" string fails here.
    #[test]
    fn validate_wgsl_rejects_a_syntax_error_naming_line_column_and_token() {
        let broken = r#"
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(1.0, 0.0, 0.0 1.0);
}
"#;
        let err = WgpuSurface::validate_wgsl("assets/broken.wgsl", broken)
            .expect_err("a missing argument separator is not valid WGSL");
        assert!(
            err.contains("assets/broken.wgsl:3:36"),
            "the error must locate the mistake by path, line and column; got: {err}"
        );
        // naga quotes the token in backticks since 0.2x (it was `')'`).
        assert!(
            err.contains("expected `)`"),
            "the error must say what was expected where; got: {err}"
        );
    }

    // The half that `naga::front::wgsl::parse_str` alone would miss, and the
    // reason `validate_wgsl` runs `Validator` as well: all three of these parse
    // cleanly and are rejected only by validation -- which is precisely what
    // `create_shader_module` runs on the device, where a rejection panics the
    // process. Delete the `Validator` call and this test fails.
    #[test]
    fn validate_wgsl_rejects_what_parsing_alone_accepts() {
        let vertex_without_position = r#"
@vertex fn vs_main() -> @location(0) vec4<f32> {
    return vec4<f32>(0.0, 0.0, 0.0, 1.0);
}
"#;
        // A vector of the wrong scalar type: naga's front-end now rejects a
        // bare `1.0` itself (it cannot convert an abstract float to a
        // vector), which would make this a parse error and not a test of
        // the validator; `vec4<i32>` still parses and fails validation.
        let wrong_return_type = r#"
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return vec4<i32>(1);
}
"#;
        let conflicting_bindings = r#"
@group(0) @binding(0) var<uniform> a: vec4<f32>;
@group(0) @binding(0) var<uniform> b: vec4<f32>;
@fragment fn fs_main() -> @location(0) vec4<f32> {
    return a + b;
}
"#;
        for (src, expected_fragment) in [
            (vertex_without_position, "@builtin(position)"),
            (wrong_return_type, "does not match the declared return type"),
            (conflicting_bindings, "conflict with other resource"),
        ] {
            assert!(
                wgpu::naga::front::wgsl::parse_str(src).is_ok(),
                "precondition: this source is supposed to parse and fail only \
                 in validation, which is what makes it a test of the validator \
                 pass; it no longer parses: {src}"
            );
            let err = WgpuSurface::validate_wgsl("assets/broken.wgsl", src)
                .expect_err("the validator rejects this, so validate_wgsl must too");
            assert!(
                err.contains(expected_fragment),
                "expected the validator's reason ({expected_fragment}) in: {err}"
            );
        }
    }

    // `compile_and_store_shader` cannot be called without a real
    // `WgpuSurface` (which needs a real winit window -- see
    // `compile_pending_shaders_runs_before_render_frame` in bsengine-render),
    // so this pins the mechanism it relies on at the level a test can reach: a
    // validation error scope turns a device rejection into a returned error
    // instead of the default uncaptured-error handler's panic. Without the
    // scope this test aborts the process rather than failing.
    #[test]
    fn a_validation_error_scope_captures_a_device_rejection_instead_of_panicking() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());

        let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _module = WgpuSurface::compile_shader(
            &device,
            "@fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(0.0 1.0); }",
        );
        let err = pollster::block_on(error_scope.pop());
        assert!(
            err.is_some(),
            "a broken shader must surface as a captured error; None means the \
             rejection went to the uncaptured handler, which panics"
        );

        let error_scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _module = WgpuSurface::compile_shader(&device, VALID_CUSTOM_WGSL);
        assert!(
            pollster::block_on(error_scope.pop()).is_none(),
            "a valid shader must leave the scope empty; otherwise every reload \
             would be treated as a failure and no pipeline would ever update"
        );
    }

    /// Both shadow shaders, in both variants.
    ///
    /// The per-object variant only ever runs on an adapter without
    /// `VERTEX_STORAGE`, which cannot be simulated here -- so compiling it
    /// is the only coverage it can have, and worth keeping for that
    /// reason: without this, a typo in the fallback branch would ship
    /// undetected.
    #[test]
    fn shadow_shader_compiles() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());
        let _instanced = WgpuSurface::compile_shader(&device, &shadow_wgsl(true));
        let _per_object = WgpuSurface::compile_shader(&device, &shadow_wgsl(false));
    }

    /// The clipping shadow shaders (`shadow_clip_wgsl`,
    /// `point_shadow_clip_wgsl`) pass naga's validation as the mesh shader
    /// does: a WGSL error in one would otherwise surface only as a panic
    /// in whichever test first built a surface.
    #[test]
    fn the_shadow_clip_shaders_are_valid() {
        for (name, source) in [
            ("shadow_clip.wgsl", shadow_clip_wgsl()),
            ("point_shadow_clip.wgsl", point_shadow_clip_wgsl()),
        ] {
            WgpuSurface::validate_wgsl(name, &source)
                .unwrap_or_else(|e| panic!("{name} must validate: {e}"));
        }
    }

    /// The terrain shader's tile is [`TERRAIN_TILE_SIZE`], which GI's copy of
    /// a chunk is drawn with: two values, a chunk's GI colour would repeat
    /// at another size than the ground's.
    #[test]
    fn the_terrain_tile_size_is_the_shaders() {
        let line = format!("const TILE_SIZE: f32 = {TERRAIN_TILE_SIZE:?};");
        assert!(TERRAIN_WGSL.contains(&line), "TERRAIN_WGSL lacks `{line}`");
        assert!(
            TERRAIN_CAPTURE_WGSL.contains(&line),
            "TERRAIN_CAPTURE_WGSL lacks `{line}`"
        );
    }

    /// Every pipeline built on group 2 stays within WebGPU's 16 sampled
    /// textures per shader stage, counted across all of its bind groups --
    /// the way a browser counts. Native wgpu checks each bind group on its
    /// own and accepts more, so nothing on this side failed when spot
    /// shadows took the terrain's pipeline to 17: the browser smoke test on
    /// CI did, with nothing in its log but "invalid due to a previous
    /// error". The terrain used to be the tight one; see below.
    #[test]
    fn every_pipeline_fits_webgpus_sampled_texture_limit() {
        let textures = |entries: &[wgpu::BindGroupLayoutEntry]| {
            entries
                .iter()
                .filter(|e| {
                    matches!(e.ty, wgpu::BindingType::Texture { .. })
                        && e.visibility.contains(wgpu::ShaderStages::FRAGMENT)
                })
                .count()
        };
        let limit = wgpu::Limits::default().max_sampled_textures_per_shader_stage as usize;
        let lighting = textures(&light_bgl_entries(true));
        // The terrain binds the whole lighting group, as a mesh does: it is
        // shaded by the mesh shader's `shade` (`TERRAIN_WGSL`), which samples
        // all of it. It used to bind a cut of it -- six of these textures,
        // none of the sky's, the probes' or the reflections' -- because its
        // shader read none of those; the cut is what kept the room its own
        // group 3 now spends.
        let terrain = lighting + textures(&terrain_texture_bgl_entries());
        assert!(
            terrain <= limit,
            "the terrain pipeline binds {terrain} sampled textures; WebGPU allows {limit}"
        );
        // The terrain's own group: one array each of the layers' colours,
        // normal maps and ORM maps, and the weights -- one more per kind of
        // layer map, not four (`terrain_layers`). With a texture per layer
        // per kind the first two kinds took nine, and twelve lighting
        // textures beside them would be 21. Asserted exactly, so a layout
        // that quietly dropped one could not pass for one under the limit.
        assert_eq!(
            textures(&terrain_texture_bgl_entries()),
            4,
            "the layers' colours, normal maps and ORM maps as one array each, and the weights"
        );
        // At the limit, as the mesh pipeline is: a new layer map has to come
        // out of an array that is there already, not a binding of its own.
        assert_eq!(
            terrain, limit,
            "twelve lighting textures and four of the terrain's own"
        );
        // Mesh, transparent and custom-shader pipelines: group 3 is the
        // material's textures (`material_textures`), every one of which a
        // new map adds -- the budget the PBR maps were planned against.
        let mesh = lighting + textures(&crate::material_textures::layout_entries());
        assert!(
            mesh <= limit,
            "the mesh pipeline binds {mesh} sampled textures; WebGPU allows {limit}"
        );
    }

    #[test]
    fn point_shadow_shader_compiles() {
        let (device, _queue) = pollster::block_on(WgpuSurface::headless_device_for_testing());
        let _instanced = WgpuSurface::compile_shader(&device, &point_shadow_wgsl(true));
        let _per_object = WgpuSurface::compile_shader(&device, &point_shadow_wgsl(false));
    }

    /// The instanced model struct must be exactly `MODEL_STRIDE` bytes.
    ///
    /// It aliases the same buffer the main pass reads as a uniform at that
    /// stride, so if the two disagree every instance past the first reads
    /// a transform straddling two objects. Naga will not catch that -- the
    /// shader is valid either way -- so the size is asserted here.
    #[test]
    fn instanced_model_entry_matches_the_uniform_stride() {
        let fields = std::mem::size_of::<ModelUniformData>() as u64;
        let tail_vec4s = INSTANCED_MODEL_DECL
            .split("array<vec4<f32>, ")
            .nth(1)
            .and_then(|rest| rest.split('>').next())
            .and_then(|n| n.parse::<u64>().ok())
            .expect("_tail should be declared as array<vec4<f32>, N>");
        assert_eq!(
            fields + tail_vec4s * 16,
            MODEL_STRIDE,
            "ModelEntry is {fields} bytes of fields plus {tail_vec4s} vec4s of \
             padding, which does not add up to MODEL_STRIDE ({MODEL_STRIDE}). \
             The storage array and the uniform view would disagree about where \
             object N begins."
        );
    }

    #[test]
    fn probe_capture_wgsl_is_valid() {
        assert_eq!(
            WgpuSurface::validate_wgsl("probe_capture.wgsl", PROBE_CAPTURE_WGSL),
            Ok(()),
            "PROBE_CAPTURE_WGSL must pass the same validation MESH_WGSL does"
        );
    }

    #[test]
    fn probe_capture_sky_wgsl_is_valid() {
        assert_eq!(
            WgpuSurface::validate_wgsl("probe_capture_sky.wgsl", PROBE_CAPTURE_SKY_WGSL),
            Ok(()),
            "PROBE_CAPTURE_SKY_WGSL must pass the same validation SKYBOX_WGSL does"
        );
    }

    /// The capture shades **direct light only**, and this is the guard that
    /// keeps it that way. Sampling IBL (or, later, probes) from the capture
    /// would make the bake feed on its own output: probes lit by probes, and
    /// sky light counted twice over -- once as the captured background and
    /// again as the irradiance convolved from that same sky. The result is
    /// meant to be exactly one bounce.
    ///
    /// A source-level assertion rather than a rendered one because the failure
    /// it guards against is *plausible-looking*: an IBL-contaminated bake is
    /// brighter, not obviously broken, and no pixel test would flag it.
    #[test]
    fn the_probe_capture_shader_never_reads_the_ibl_resources() {
        for forbidden in [
            "irradiance_cube",
            "prefilter_cube",
            "brdf_lut",
            "ibl_sampler",
            // The branch itself, not the struct field: `ibl_enabled` must
            // still be *declared*, since this shader shares `light_buffer`
            // with MESH_WGSL and the layouts have to match byte for byte.
            "light.ibl_enabled",
        ] {
            assert!(
                !PROBE_CAPTURE_WGSL.contains(forbidden),
                "the probe capture shader references `{forbidden}`; capturing \
                 IBL into a probe makes the bake recursive"
            );
        }
        assert!(
            PROBE_CAPTURE_WGSL.contains("ibl_enabled: u32,"),
            "LightUniform must still declare ibl_enabled: this shader reads the \
             same buffer MESH_WGSL does, and a shorter struct would misalign \
             every field after it"
        );
    }

    /// Inside a volume the probe irradiance **replaces** the ambient/IBL
    /// irradiance; it must never be added to it.
    ///
    /// The probes captured the real scene including its skybox background and
    /// its flat ambient term, so their SH already carries both. Adding would
    /// count sky light twice and wash the scene out -- and, like the recursive
    /// bake this file's other source-level guard catches, the failure is merely
    /// *brighter* rather than obviously broken, so no pixel test would flag it.
    #[test]
    fn the_scene_shader_replaces_the_ibl_irradiance_inside_a_probe_volume() {
        assert!(
            MESH_WGSL.contains("diffuse_term = probe_irradiance * albedo * kd_ibl;"),
            "the probe branch must assign the diffuse half, replacing whatever the \
             ambient/IBL path produced"
        );
        for adding in [
            "ambient_term +=",
            "ambient_term = ambient_term +",
            "diffuse_term +=",
            "diffuse_term = diffuse_term +",
        ] {
            assert!(
                !MESH_WGSL.contains(adding),
                "`{adding}` accumulates onto the ambient term; probe irradiance \
                 already contains the sky, so adding double-counts it"
            );
        }
    }

    /// The reflection-probe counterpart: inside a probe's box its capture
    /// **replaces** the sky's specular. The capture already saw the sky
    /// wherever the sky was visible, so adding would reflect it twice -- and,
    /// as with the light probes above, the result is merely brighter, which
    /// no pixel test flags on its own. With blending the sky keeps only what
    /// the probes leave (`left`, 0 deep inside a box), never all of itself on
    /// top of them.
    #[test]
    fn the_scene_shader_replaces_the_sky_specular_inside_a_reflection_probe() {
        assert!(
            MESH_WGSL.contains("specular_ibl = reflected + specular_ibl * left;"),
            "the reflection branch must assign `specular_ibl`: the probes' share, \
             and the sky's only for what they leave"
        );
        for adding in ["specular_ibl +=", "specular_ibl = specular_ibl +"] {
            assert!(
                !MESH_WGSL.contains(adding),
                "`{adding}` adds the probe's reflection to the sky's"
            );
        }
    }

    /// The shader's probe array and loop bound are hand-written literals;
    /// only this ties them to `MAX_REFLECTION_PROBES`, which sizes the
    /// uniform and the cube array. Raising one without the other would read
    /// past the uniform or leave probes unconsidered.
    #[test]
    fn the_scene_shader_reflection_array_is_sized_from_max_reflection_probes() {
        let n = bsengine_core::MAX_REFLECTION_PROBES;
        for expected in [
            format!("entries: array<ReflectionProbeEntry, {n}>"),
            format!("min(reflection_probes.count, {n}u)"),
        ] {
            assert!(
                MESH_WGSL.contains(&expected),
                "MESH_WGSL must declare `{expected}` for MAX_REFLECTION_PROBES = {n}"
            );
        }
    }

    /// The shader's probe-index clamp follows the buffer's capacity: a fixed
    /// one would leave the probes past it reading the last one's
    /// coefficients, or let an index read past the end of the buffer.
    #[test]
    fn the_scene_shader_probe_clamp_is_the_buffers_last_probe() {
        assert!(
            MESH_WGSL.contains("var<storage, read> probes: ProbeGrid;"),
            "the probe grid is a read-only storage buffer"
        );
        // Every clamp of a probe index -- the coefficients', the offsets', the
        // moments', the brick table's positions -- is the buffer's last probe,
        // which grows with it: a literal would leave the probes past the
        // default reading the last one's light once the buffer had grown.
        let right = "min(index, last_probe())";
        assert!(
            MESH_WGSL.contains(right),
            "the shader's probe-index clamp is the buffer's last probe"
        );
        assert!(
            MESH_WGSL.contains(
                "fn last_probe() -> u32 {
    return probes.capacity - 1u;"
            ),
            "which is the header's capacity less one"
        );
        assert_eq!(
            MESH_WGSL.matches("min(index, ").count(),
            MESH_WGSL.matches(right).count(),
            "every probe-index clamp is that"
        );
    }

    /// Closes the loop on the per-texel direction: for each face, take the
    /// direction `probe_face_texel_direction` reports for a texel, project it
    /// through the **actual** matrix that face was rendered with, and require
    /// the result to land back on that texel's NDC.
    ///
    /// Deliberately uses off-centre texels including the corners. A texel at
    /// the face centre projects to NDC (0, 0) under any axis swap or sign
    /// error, so a centre-only check certifies nothing.
    #[test]
    fn probe_face_texel_direction_matches_the_capture_matrix_ndc() {
        let probe_pos = Vec3::new(2.0, -1.0, 4.0);
        let view_projs = point_light_face_view_projs(probe_pos, PROBE_CAPTURE_RANGE);
        let n = PROBE_FACE_SIZE;
        let texels = [
            (0, 0),
            (n - 1, 0),
            (0, n - 1),
            (n - 1, n - 1),
            (n / 2, n / 2),
            (3, n - 4),
            (n - 2, 5),
        ];
        for (face, vp) in view_projs.iter().enumerate() {
            for (x, y) in texels {
                let dir = probe_face_texel_direction(face, x, y);
                assert!(
                    (dir.length() - 1.0).abs() < 1e-5,
                    "face {face} texel ({x},{y}): direction must be unit length, got {dir:?}"
                );
                // A point out along the ray, from the probe. Any positive
                // distance inside the frustum projects to the same NDC.
                let world = probe_pos + dir * 10.0;
                let clip = *vp * world.extend(1.0);
                let got = (clip.x / clip.w, clip.y / clip.w);
                let want = probe_face_texel_ndc(x, y);
                assert!(
                    (got.0 - want.0).abs() < 1e-4 && (got.1 - want.1).abs() < 1e-4,
                    "face {face} texel ({x},{y}): the direction we attribute this \
                     texel to projects to NDC {got:?}, but the texel sits at \
                     {want:?} -- the capture and the projection disagree about \
                     which way this texel looks"
                );
            }
        }
    }

    /// The six faces' texels must tile the whole sphere exactly once. This is
    /// what makes the projection an integral over the sphere rather than an
    /// arbitrarily scaled sum, and it is the assertion a wrong normalisation
    /// cannot survive.
    #[test]
    fn probe_face_texel_solid_angles_sum_to_the_full_sphere() {
        let mut total = 0.0f64;
        for _face in 0..6 {
            for y in 0..PROBE_FACE_SIZE {
                for x in 0..PROBE_FACE_SIZE {
                    total += probe_face_texel_solid_angle(x, y) as f64;
                }
            }
        }
        let four_pi = 4.0 * std::f64::consts::PI;
        assert!(
            (total - four_pi).abs() < 0.02,
            "the six faces must cover 4*pi steradians, got {total} (want {four_pi})"
        );
    }

    /// The specific mistake the projected solid angle exists to avoid: a flat
    /// `4*pi / (6*n*n)` per texel. It sums to 4*pi too, so the test above
    /// would not catch it -- what distinguishes the two is that a real cube
    /// face's corner texels are further away and seen edge-on, so they cover
    /// *less* sky than the centre ones, not the same amount.
    #[test]
    fn a_corner_texel_covers_less_sky_than_a_centre_texel() {
        let n = PROBE_FACE_SIZE;
        let centre = probe_face_texel_solid_angle(n / 2, n / 2);
        let corner = probe_face_texel_solid_angle(0, 0);
        assert!(
            corner < centre,
            "a corner texel ({corner}) must subtend less solid angle than a \
             centre texel ({centre}); equal values mean the flat \
             4*pi/(6*n*n) shortcut crept back in and the face corners are \
             being over-weighted"
        );
        let flat = 4.0 * std::f32::consts::PI / (6.0 * (n * n) as f32);
        assert!(
            corner < flat * 0.75,
            "the corner texel's real solid angle ({corner}) should be well \
             below the flat share ({flat}); if it is not, the foreshortening \
             factor is not being applied"
        );
    }

    #[test]
    fn f16_decodes_normal_subnormal_and_special_values() {
        assert_eq!(f16_bits_to_f32(0x0000), 0.0);
        assert_eq!(f16_bits_to_f32(0x3C00), 1.0);
        assert_eq!(f16_bits_to_f32(0xBC00), -1.0);
        assert_eq!(f16_bits_to_f32(0x4000), 2.0);
        assert!((f16_bits_to_f32(0x3555) - 1.0 / 3.0).abs() < 1e-3);
        // Largest subnormal: 1023 * 2^-24.
        assert!((f16_bits_to_f32(0x03FF) - 1023.0 * 2.0f32.powi(-24)).abs() < 1e-12);
        assert!(f16_bits_to_f32(0x7C00).is_infinite());
        assert!(f16_bits_to_f32(0x7E00).is_nan());
    }

    /// One emissive quad, standing off-axis, plus a probe at the origin --
    /// everything a bake needs and nothing else.
    ///
    /// The scene is deliberately minimal: the directional light and the
    /// ambient term are both black, so the *only* radiance in the capture is
    /// the quad's emissive and the pass's own background clear. That makes
    /// the l=1 coefficients an almost pure readout of where the quad is.
    struct ProbeBakeScene {
        surface: WgpuSurface,
        registry: crate::mesh::GpuMeshRegistry,
        draw_calls: Vec<(u64, Mat4, Option<u64>, MaterialParams, Option<String>)>,
    }

    impl ProbeBakeScene {
        /// `corners` are the quad's four vertices in counter-clockwise order
        /// *as seen from the origin*, so the front face points at the probe
        /// and back-face culling does not swallow it.
        fn new(corners: [Vec3; 4], emissive: Vec3) -> Self {
            Self::build(corners, emissive, false)
        }

        fn build(corners: [Vec3; 4], emissive: Vec3, fast_render: bool) -> Self {
            let surface = pollster::block_on(WgpuSurface::new_offscreen(64, 64, fast_render))
                .expect("an offscreen surface is what every GPU test here uses");
            Self::on(surface, corners, emissive)
        }

        fn on(surface: WgpuSurface, corners: [Vec3; 4], emissive: Vec3) -> Self {
            let mut registry = crate::mesh::GpuMeshRegistry::new(surface.device.clone());
            let normal = (corners[1] - corners[0])
                .cross(corners[2] - corners[0])
                .normalize();
            let vertices: Vec<crate::mesh::Vertex> = corners
                .iter()
                .map(|p| crate::mesh::Vertex {
                    position: p.to_array(),
                    color: [1.0, 1.0, 1.0],
                    normal: normal.to_array(),
                    uv: [0.0, 0.0],
                    uv2: [0.0, 0.0],
                    tangent: [0.0; 4],
                })
                .collect();
            let mesh_id = registry.register(&vertices, &[0, 1, 2, 0, 2, 3]);
            let draw_calls = vec![(
                mesh_id,
                Mat4::IDENTITY,
                None,
                MaterialParams {
                    metallic: 0.0,
                    roughness: 1.0,
                    emissive,
                    // Black albedo: nothing reflects, so the quad contributes
                    // its emissive and only its emissive.
                    base_color: Vec3::ZERO,
                    opacity: 1.0,
                    lightmap: None,
                    ..MaterialParams::default()
                },
                None,
            )];
            let scene = Self {
                surface,
                registry,
                draw_calls,
            };
            scene.upload_uniforms();
            scene
        }

        /// Adds another emissive quad, `corners` in the same order
        /// [`Self::new`] takes them, and re-uploads the model buffer.
        fn push_quad(&mut self, corners: [Vec3; 4], emissive: Vec3) {
            let normal = (corners[1] - corners[0])
                .cross(corners[2] - corners[0])
                .normalize();
            let vertices: Vec<crate::mesh::Vertex> = corners
                .iter()
                .map(|p| crate::mesh::Vertex {
                    position: p.to_array(),
                    color: [1.0, 1.0, 1.0],
                    normal: normal.to_array(),
                    uv: [0.0, 0.0],
                    uv2: [0.0, 0.0],
                    tangent: [0.0; 4],
                })
                .collect();
            let mesh_id = self.registry.register(&vertices, &[0, 1, 2, 0, 2, 3]);
            self.draw_calls.push((
                mesh_id,
                Mat4::IDENTITY,
                None,
                MaterialParams {
                    metallic: 0.0,
                    roughness: 1.0,
                    emissive,
                    base_color: Vec3::ZERO,
                    opacity: 1.0,
                    lightmap: None,
                    ..MaterialParams::default()
                },
                None,
            ));
            self.upload_uniforms();
        }

        /// Captures reflection probes through the real bake, with the same
        /// stand-in cascades [`Self::bake`] uses.
        fn bake_reflections(&self, probes: &[ReflectionProbeParams]) {
            self.surface.bake_reflection_probes(
                &crate::shadow::DirectionalCascades::new(
                    Vec3::new(0.0, -1.0, 0.0),
                    Mat4::perspective_rh(1.0, 1.0, 0.1, 60.0)
                        * Mat4::look_at_rh(Vec3::new(0.0, 20.0, 0.0), Vec3::ZERO, Vec3::Z),
                    60.0,
                    1,
                    0.0,
                ),
                &self.draw_calls,
                &self.registry,
                None,
                &[],
                probes,
            );
        }

        /// Mip 0 of reflection slot `slot`: six faces of
        /// `REFLECTION_FACE_SIZE`^2 RGB texels, in layer order -- exactly
        /// what the scene shader samples at roughness 0.
        fn read_reflection_slot(&self, slot: usize) -> Vec<Vec<Vec3>> {
            const BYTES_PER_TEXEL: u32 = 8;
            let row = REFLECTION_FACE_SIZE * BYTES_PER_TEXEL;
            let padded = row.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
            let layer_bytes = (padded * REFLECTION_FACE_SIZE) as u64;
            let device = &self.surface.device;
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("reflection slot readback"),
                size: layer_bytes * 6,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.surface.reflection_cubes,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: (slot * 6) as u32,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded),
                        rows_per_image: Some(REFLECTION_FACE_SIZE),
                    },
                },
                wgpu::Extent3d {
                    width: REFLECTION_FACE_SIZE,
                    height: REFLECTION_FACE_SIZE,
                    depth_or_array_layers: 6,
                },
            );
            self.surface.queue.submit(std::iter::once(encoder.finish()));
            let slice = buffer.slice(..);
            slice.map_async(wgpu::MapMode::Read, |r| r.expect("map reflection slot"));
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            let mapped = slice.get_mapped_range().expect("a mapped buffer");
            let half = |t: &[u8], i: usize| f16_bits_to_f32(u16::from_le_bytes([t[i], t[i + 1]]));
            let faces = (0..6u64)
                .map(|face| {
                    let mut texels = Vec::new();
                    for y in 0..REFLECTION_FACE_SIZE {
                        for x in 0..REFLECTION_FACE_SIZE {
                            let at = (face * layer_bytes
                                + (y * padded) as u64
                                + (x * BYTES_PER_TEXEL) as u64)
                                as usize;
                            let t = &mapped[at..];
                            texels.push(Vec3::new(half(t, 0), half(t, 2), half(t, 4)));
                        }
                    }
                    texels
                })
                .collect();
            drop(mapped);
            buffer.unmap();
            faces
        }

        /// `capture_probes` reads `model_buffer` and `light_buffer` rather
        /// than writing them -- `render_frame` fills both before any pass runs.
        /// A test that skips this bakes whatever was left in GPU memory.
        fn upload_uniforms(&self) {
            for (i, (_, model, _, mat, _)) in self.draw_calls.iter().enumerate() {
                let data = ModelUniformData {
                    model: model.to_cols_array_2d(),
                    prev_model: model.to_cols_array_2d(),
                    metallic: mat.metallic,
                    roughness: mat.roughness,
                    alpha_cutoff: mat.alpha_cutoff,
                    _pad1: 0.0,
                    emissive: mat.emissive.to_array(),
                    _pad2: 0.0,
                    base_color: mat.base_color.to_array(),
                    opacity: mat.opacity,
                    // Zero would mean "layer 0" to the shader, not "none".
                    lightmap_scale_offset: [1.0, 1.0, 0.0, 0.0],
                    lightmap_layer: -1.0,
                    normal_scale: 0.0,
                    occlusion_strength: 0.0,
                    lightmap_directional: 0.0,
                };
                self.surface.queue.write_buffer(
                    &self.surface.model_buffer,
                    i as u64 * MODEL_STRIDE,
                    bytemuck::cast_slice(&[data]),
                );
            }
            // Zeroed: no point or spot lights, no IBL, black sun, black
            // ambient. `direction` still has to be a real unit vector because
            // the shader normalizes it.
            let mut light_data: LightUniformData = bytemuck::Zeroable::zeroed();
            light_data.direction = [0.0, -1.0, 0.0];
            self.surface.queue.write_buffer(
                &self.surface.light_buffer,
                0,
                bytemuck::cast_slice(&[light_data]),
            );
        }

        fn bake(&self, positions: &[Vec3]) -> Vec<crate::sh::ShL2> {
            let mut encoder =
                self.surface
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("probe bake test encoder"),
                    });
            self.surface.capture_probes(
                &mut encoder,
                // No shadow map has been rendered, and the directional light
                // is black anyway; any fit that keeps the shadow lookup in
                // range would do.
                &crate::shadow::DirectionalCascades::new(
                    Vec3::new(0.0, -1.0, 0.0),
                    Mat4::perspective_rh(1.0, 1.0, 0.1, 60.0)
                        * Mat4::look_at_rh(Vec3::new(0.0, 20.0, 0.0), Vec3::ZERO, Vec3::Z),
                    60.0,
                    1,
                    0.0,
                ),
                &self.draw_calls,
                &self.registry,
                None,
                &[],
                positions,
            );
            self.surface.queue.submit(std::iter::once(encoder.finish()));
            self.surface.project_captures_to_sh(positions.len())
        }

        /// One real `render_frame`, with everything this scene does not care
        /// about at its neutral value. The `Result` is returned rather than
        /// swallowed so a wgpu validation error fails the test instead of
        /// becoming a log line.
        fn render(
            &mut self,
            volume: Option<ProbeVolumeParams>,
        ) -> Result<std::collections::HashSet<String>, String> {
            let ui_state = bsengine_core::UiState::default();
            self.surface.render_frame(
                Mat4::IDENTITY,
                Vec3::new(0.0, 0.0, 5.0),
                &crate::shadow::DirectionalCascades::new(
                    Vec3::new(0.0, -1.0, 0.0),
                    Mat4::IDENTITY,
                    bsengine_core::shadow_config::DEFAULT_SHADOW_DISTANCE,
                    bsengine_core::shadow_config::DEFAULT_CASCADES,
                    0.0,
                ),
                None,
                &self.draw_calls,
                &[],
                &[],
                0,
                &self.registry,
                LightData::default(),
                None,
                &std::collections::HashMap::new(),
                &ui_state,
                &std::collections::HashMap::new(),
                0.0,
                0.0,
                false,
                false,
                Mat4::IDENTITY,
                None,
                None,
                None,
                None,
                None,
                &[],
                false,
                false,
                false,
                None,
                None,
                0.0,
                &[],
                None,
                (0.0, 0.0),
                0,
                Mat4::IDENTITY,
                volume,
                &[],
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
            )
        }

        /// Repaints the quad, so a later frame's capture would differ from an
        /// earlier one's -- the lever that makes "it did not re-bake"
        /// observable rather than merely asserted about a cached field.
        fn set_emissive(&mut self, emissive: Vec3) {
            self.draw_calls[0].3.emissive = emissive;
        }
    }

    /// The grid holds `MAX_PROBES`, not the `MAX_BAKED_PROBES` the uniform it
    /// replaced did -- and the shader reads past the old limit.
    ///
    /// A raster bake cannot make more than 32 probes, so the grid is uploaded
    /// directly: a 16^3 volume with probes 0..32 black and every later one
    /// white. A white quad fills the frame (the view-projection is the
    /// identity, so world xy is clip xy) inside the volume, where the centre
    /// pixel's eight probes all have indices past 31. Read as the old shader
    /// read -- every index clamped to 31 -- they would all be the black probe
    /// 31, and the frame would equal the all-black one.
    #[test]
    fn the_shader_reads_probes_past_the_baked_limit() {
        use bsengine_core::{MAX_BAKED_PROBES, MAX_PROBES};
        let mut scene = ProbeBakeScene::new(
            [
                Vec3::new(-1.0, -1.0, 0.5),
                Vec3::new(1.0, -1.0, 0.5),
                Vec3::new(1.0, 1.0, 0.5),
                Vec3::new(-1.0, 1.0, 0.5),
            ],
            Vec3::ZERO,
        );
        scene.draw_calls[0].3.base_color = Vec3::ONE;
        scene.upload_uniforms();
        let volume = ProbeVolumeParams {
            origin: Vec3::new(-1.1, -1.1, 0.0),
            extent: Vec3::new(2.2, 2.2, 1.0),
            resolution: [16, 16, 16],
        };
        assert_eq!(
            16 * 16 * 16,
            MAX_PROBES,
            "premise: the volume fills the grid"
        );
        // Premise: the centre pixel (world (0, 0, 0.5)) sits in lattice cell
        // (7, 7, 7), whose lowest-index corner is far past the old limit.
        let lowest_corner = (7 * 16 + 7) * 16 + 7;
        assert!(lowest_corner >= MAX_BAKED_PROBES);
        // Marked as baked, so `render_frame` keeps the upload below rather
        // than baking over it.
        scene.surface.baked_probe_volume = Some(volume);

        let centre_with_probes_lit_from = |scene: &mut ProbeBakeScene, first_lit: usize| {
            let header = ProbeGridHeader {
                origin: volume.origin.to_array(),
                enabled: 1,
                extent: volume.extent.to_array(),
                flags: 0,
                resolution: volume.resolution,
                coeff_offset: 0,
                capacity: MAX_PROBES as u32,
                _pad: [0; 3],
            };
            let mut coeffs = vec![[0.0f32; 4]; MAX_PROBES * crate::sh::SH_COEFF_COUNT];
            for probe in first_lit..MAX_PROBES {
                coeffs[probe * crate::sh::SH_COEFF_COUNT] = [1.0, 1.0, 1.0, 0.0];
            }
            let queue = &scene.surface.queue;
            queue.write_buffer(&scene.surface.probe_buffer, 0, bytemuck::bytes_of(&header));
            queue.write_buffer(
                &scene.surface.probe_buffer,
                PROBE_GRID_HEADER_SIZE,
                bytemuck::cast_slice(&coeffs),
            );
            scene.render(Some(volume)).expect("the frame renders");
            let pixels = scene.surface.read_pixels().expect("offscreen readback");
            let at = (32 * 64 + 32) * 4;
            [pixels[at], pixels[at + 1], pixels[at + 2]]
        };
        let dark = centre_with_probes_lit_from(&mut scene, MAX_PROBES);
        let lit = centre_with_probes_lit_from(&mut scene, MAX_BAKED_PROBES);
        assert!(
            dark.iter().all(|&c| c < 200),
            "premise: the unlit frame leaves room to brighten: {dark:?}"
        );
        assert!(
            (0..3).all(|c| lit[c] as i32 > dark[c] as i32 + 30),
            "probes past {MAX_BAKED_PROBES} must light the quad: {dark:?} -> {lit:?}"
        );
    }

    /// A test volume big enough to hold `ProbeBakeScene`'s quad.
    fn test_volume(origin: Vec3) -> ProbeVolumeParams {
        ProbeVolumeParams {
            origin,
            extent: Vec3::splat(8.0),
            resolution: [2, 2, 2],
        }
    }

    fn a_red_quad_scene() -> ProbeBakeScene {
        ProbeBakeScene::new(
            [
                Vec3::new(3.0, 0.75, 0.0),
                Vec3::new(3.0, 0.75, 1.5),
                Vec3::new(3.0, 2.25, 1.5),
                Vec3::new(3.0, 2.25, 0.0),
            ],
            Vec3::new(20.0, 0.0, 0.0),
        )
    }

    /// The direction an L2 expansion attributes its brightest lobe to, read
    /// out of the l=1 band of one colour channel. `sh_basis` orders l=1 as
    /// `(y, z, x)`, so this un-permutes it.
    fn dominant_direction_red(sh: &crate::sh::ShL2) -> Vec3 {
        Vec3::new(sh.coeffs[3].x, sh.coeffs[1].x, sh.coeffs[2].x).normalize()
    }

    /// A reflection probe's slot is laid out in the hardware cube convention
    /// the scene shader samples it through (`ibl.rs`'s
    /// `cube_face_direction`): each face's texel `(u, v)` holds what the
    /// probe sees in direction `cube_face_direction(face, (u, v))`.
    ///
    /// Two quads, each occupying one *corner* of a face -- +X upper and
    /// toward +Z, +Y toward +X and -Z -- and four texels checked per face:
    /// the one inside the corner lit, and its mirror images across each
    /// axis of the face dark. A vertical flip (what the unflipped capture
    /// produces on every face), a horizontal mirror, a swapped face or a
    /// capture pipeline that culls its front faces each fail a different
    /// one of them; "lit somewhere" would pass most.
    #[test]
    fn a_reflection_capture_is_laid_out_in_the_hardware_cube_convention() {
        let glow = Vec3::new(0.0, 4.0, 0.0);
        // +X wall, the region y in [1, 4], z in [1, 4]. Counter-clockwise
        // as seen from the origin (screen right is +Z looking along +X).
        let mut scene = ProbeBakeScene::new(
            [
                Vec3::new(5.0, 1.0, 1.0),
                Vec3::new(5.0, 1.0, 4.0),
                Vec3::new(5.0, 4.0, 4.0),
                Vec3::new(5.0, 4.0, 1.0),
            ],
            glow,
        );
        // Ceiling, the region x in [1, 4], z in [-4, -1], facing down.
        scene.push_quad(
            [
                Vec3::new(1.0, 5.0, -4.0),
                Vec3::new(4.0, 5.0, -4.0),
                Vec3::new(4.0, 5.0, -1.0),
                Vec3::new(1.0, 5.0, -1.0),
            ],
            glow,
        );
        scene.bake_reflections(&[ReflectionProbeParams {
            center: Vec3::ZERO,
            half_extents: Vec3::splat(6.0),
            box_projection: false,
            intensity: 1.0,
            realtime: false,
            blend_distance: 0.0,
        }]);
        let faces = scene.read_reflection_slot(0);

        let n = REFLECTION_FACE_SIZE;
        let texel = |face: usize, u: f32, v: f32| {
            let x = ((u * n as f32) as u32).min(n - 1);
            let y = ((v * n as f32) as u32).min(n - 1);
            faces[face][(y * n + x) as usize]
        };
        let lit = |c: Vec3| c.y > 1.0;

        // +X is layer 0: direction (1, -(2v-1), -(2u-1)). The quad is at
        // y > 0 (v < 0.5) and z > 0 (u < 0.5).
        for (u, v, want, what) in [
            (0.2, 0.2, true, "the quad's own corner (+Y, +Z)"),
            (0.8, 0.2, false, "the mirror across u (+Y, -Z)"),
            (0.2, 0.8, false, "the mirror across v (-Y, +Z)"),
            (0.8, 0.8, false, "the opposite corner"),
        ] {
            let c = texel(0, u, v);
            assert_eq!(lit(c), want, "+X face at ({u}, {v}), {what}: {c}");
        }
        // +Y is layer 2: direction (2u-1, 1, 2v-1). The quad is at x > 0
        // (u > 0.5) and z < 0 (v < 0.5).
        for (u, v, want, what) in [
            (0.8, 0.2, true, "the quad's own corner (+X, -Z)"),
            (0.2, 0.2, false, "the mirror across u (-X, -Z)"),
            (0.8, 0.8, false, "the mirror across v (+X, +Z)"),
            (0.2, 0.8, false, "the opposite corner"),
        ] {
            let c = texel(2, u, v);
            assert_eq!(lit(c), want, "+Y face at ({u}, {v}), {what}: {c}");
        }
        // And no other face sees either quad at its centre.
        for face in [1usize, 3, 4, 5] {
            let c = texel(face, 0.5, 0.5);
            assert!(!lit(c), "face {face}'s centre should be background: {c}");
        }
    }

    /// The sky in a reflection capture is upright too. The sky is drawn by
    /// its own pipeline through the inverse face matrix, not the mesh
    /// pipeline, so the clip-space flip has to reach it separately -- the
    /// quad test above would pass with the sky upside down. A two-texel sky,
    /// red above the horizon and green below: the +X face's upper texels
    /// must read red and its lower ones green, +Y's centre red, -Y's green.
    #[test]
    fn a_reflection_capture_of_the_sky_is_upright() {
        // No geometry in view: the quad is far behind the probe and small.
        let mut scene = ProbeBakeScene::new(
            [
                Vec3::new(-50.0, -0.1, -0.1),
                Vec3::new(-50.0, -0.1, 0.1),
                Vec3::new(-50.0, 0.1, 0.1),
                Vec3::new(-50.0, 0.1, -0.1),
            ],
            Vec3::ZERO,
        );
        scene
            .surface
            .set_skybox_from_rgba(1, 2, &[255, 0, 0, 255, 0, 255, 0, 255]);
        scene.bake_reflections(&[ReflectionProbeParams {
            center: Vec3::ZERO,
            half_extents: Vec3::splat(6.0),
            box_projection: false,
            intensity: 1.0,
            realtime: false,
            blend_distance: 0.0,
        }]);
        let faces = scene.read_reflection_slot(0);
        let n = REFLECTION_FACE_SIZE;
        let texel = |face: usize, u: f32, v: f32| {
            let x = ((u * n as f32) as u32).min(n - 1);
            let y = ((v * n as f32) as u32).min(n - 1);
            faces[face][(y * n + x) as usize]
        };
        let red = |c: Vec3| c.x > 0.5 && c.y < 0.2;
        let green = |c: Vec3| c.y > 0.5 && c.x < 0.2;

        let (top, bottom) = (texel(0, 0.5, 0.05), texel(0, 0.5, 0.95));
        assert!(red(top), "+X face, top edge looks up at red sky: {top}");
        assert!(
            green(bottom),
            "+X face, bottom edge looks down at green: {bottom}"
        );
        let (up, down) = (texel(2, 0.5, 0.5), texel(3, 0.5, 0.5));
        assert!(red(up), "+Y face looks straight up at red: {up}");
        assert!(green(down), "-Y face looks straight down at green: {down}");
    }

    /// The end-to-end version of `probe_face_texel_direction_matches_...`:
    /// render a real emissive quad, project the real capture, and require the
    /// reconstructed lobe to point at where the quad actually is.
    ///
    /// Two placements, on two different cube faces, because face 0 (+X, up
    /// -Y) and face 2 (+Y, up +Z) use different up-vectors -- a bug that
    /// permutes faces or flips one face's V axis survives a single-face test.
    /// Both quads are off-axis in two coordinates at once, so no axis swap can
    /// hide.
    #[test]
    fn a_baked_probe_points_its_brightest_lobe_at_the_emissive_quad() {
        let cases: [([Vec3; 4], &str); 2] = [
            (
                [
                    Vec3::new(3.0, 0.75, 0.0),
                    Vec3::new(3.0, 0.75, 1.5),
                    Vec3::new(3.0, 2.25, 1.5),
                    Vec3::new(3.0, 2.25, 0.0),
                ],
                "+X face",
            ),
            (
                [
                    Vec3::new(0.75, 3.0, 0.0),
                    Vec3::new(2.25, 3.0, 0.0),
                    Vec3::new(2.25, 3.0, 1.5),
                    Vec3::new(0.75, 3.0, 1.5),
                ],
                "+Y face",
            ),
        ];
        for (corners, label) in cases {
            let centre = (corners[0] + corners[1] + corners[2] + corners[3]) / 4.0;
            let expected = centre.normalize();
            let scene = ProbeBakeScene::new(corners, Vec3::new(20.0, 0.0, 0.0));
            let sh = scene.bake(&[Vec3::ZERO]);
            assert_eq!(sh.len(), 1);

            // The pass's own 0.08 grey background alone integrates to
            // 0.282095 * 4*pi * 0.08 ~= 0.28 in *every* channel, so "is
            // anything there?" has to be asked as "is red above grey?", not
            // as an absolute floor. A capture that drew no geometry leaves
            // these two equal.
            assert!(
                sh[0].coeffs[0].x > sh[0].coeffs[0].y * 2.0 && sh[0].coeffs[0].x > 1.0,
                "{label}: l=0 is ({}, {}) -- red barely exceeds green, so the \
                 red quad was never rendered into the probe and all that was \
                 captured is the grey background",
                sh[0].coeffs[0].x,
                sh[0].coeffs[0].y
            );
            let got = dominant_direction_red(&sh[0]);
            assert!(
                got.dot(expected) > 0.9,
                "{label}: the probe's brightest red direction is {got:?} but the \
                 quad is at {expected:?} (dot {}). A probe lit from the wrong \
                 side still looks like lighting, which is why this is asserted \
                 rather than eyeballed",
                got.dot(expected)
            );
            // The quad is pure red; the only other radiance is the grey
            // background clear, which is isotropic and so cancels in l=1.
            assert!(
                sh[0].coeffs[3].x.abs() > sh[0].coeffs[3].y.abs() * 3.0,
                "{label}: the red channel must carry the directional signal, \
                 not the grey background -- got red {} vs green {}",
                sh[0].coeffs[3].x,
                sh[0].coeffs[3].y
            );
        }
    }

    /// CI's headless replays re-render the same scenes and compare pixels, so
    /// a bake that wobbled between runs would make every downstream test
    /// flaky rather than failing here.
    #[test]
    fn baking_the_same_scene_twice_gives_the_same_coefficients() {
        let scene = ProbeBakeScene::new(
            [
                Vec3::new(3.0, 0.75, 0.0),
                Vec3::new(3.0, 0.75, 1.5),
                Vec3::new(3.0, 2.25, 1.5),
                Vec3::new(3.0, 2.25, 0.0),
            ],
            Vec3::new(20.0, 8.0, 2.0),
        );
        // More than one probe, and none of them at the origin: a bake that
        // reused one probe's capture for all of them, or that mixed up the
        // layer indices, would still pass a single-probe check.
        let positions = [
            Vec3::ZERO,
            Vec3::new(0.5, -0.5, 0.25),
            Vec3::new(-1.0, 0.75, 1.5),
        ];
        let first = scene.bake(&positions);
        let second = scene.bake(&positions);
        assert_eq!(first.len(), positions.len());
        assert_eq!(
            first, second,
            "two bakes of one unchanged scene must produce identical \
             coefficients; CI's replay tests depend on that reproducibility"
        );
        // A determinism check passes trivially if both bakes are all zeros.
        assert!(
            first.iter().any(|sh| sh.coeffs[0].length() > 0.5),
            "the bake produced nothing to compare -- every probe's l=0 \
             coefficient is ~0, so this test would pass on a no-op capture"
        );
        // The probes sit at different points and the quad is close, so their
        // coefficients must actually differ from each other.
        assert_ne!(
            first[0], first[1],
            "two probes at different positions saw identical radiance, which \
             means the per-probe view-projections are not being applied"
        );
    }

    /// Probes sit on the grid's lattice points and are indexed x-fastest, and
    /// the scene shader's `probe_cell_index` hardcodes that same order. Nothing
    /// but this ties the two together -- swap them and every probe would be
    /// read from the wrong lattice corner, which still looks like lighting.
    #[test]
    fn probe_positions_sit_on_the_lattice_corners_of_the_box() {
        let params = ProbeVolumeParams {
            origin: Vec3::new(-2.0, 1.0, 5.0),
            extent: Vec3::new(4.0, 6.0, 10.0),
            // Deliberately unequal per axis: an implementation that walked the
            // grid in the wrong nesting order still passes on a cube.
            resolution: [2, 3, 4],
        };
        let positions = probe_positions(&params);
        assert_eq!(positions.len(), 2 * 3 * 4);
        assert_eq!(
            positions[0], params.origin,
            "the first probe must sit exactly on the box's minimum corner"
        );
        assert_eq!(
            positions[positions.len() - 1],
            params.origin + params.extent,
            "the last probe must sit exactly on the box's maximum corner -- \
             probes on cell centres would leave the outer half-cell of the \
             volume extrapolating"
        );
        // x fastest, then y, then z: index (z*ry + y)*rx + x, exactly what
        // `probe_cell_index` computes in MESH_WGSL for a grid.
        let [rx, ry, _rz] = params.resolution;
        for (i, p) in positions.iter().enumerate() {
            let x = i as u32 % rx;
            let y = (i as u32 / rx) % ry;
            let z = i as u32 / (rx * ry);
            let expected = params.origin
                + params.extent
                    * Vec3::new(
                        x as f32 / (rx - 1) as f32,
                        y as f32 / (ry - 1) as f32,
                        z as f32 / 3.0,
                    );
            assert!(
                (*p - expected).length() < 1e-5,
                "probe {i} is at {p:?} but x-fastest ordering puts it at \
                 {expected:?}"
            );
        }
    }

    /// "Automatic bake once after load", as actually enforced: a volume is
    /// baked when it appears, is **not** re-baked while it is unchanged even
    /// though the scene inside it moved, is re-baked when the volume itself
    /// changes, and is replaced by a disabled grid when it goes away.
    ///
    /// The middle case is the one worth writing a GPU test for. It is the
    /// documented cost of baking once -- move a wall after load and the floor
    /// keeps the old colour -- and it is asserted here by repainting the quad
    /// between two frames and requiring the uploaded coefficients not to
    /// budge. Asserting on `baked_probe_volume` alone would only restate the
    /// cache key back to itself.
    #[test]
    fn a_volume_is_baked_once_and_rebaked_only_when_the_volume_itself_changes() {
        let mut scene = a_red_quad_scene();
        assert_eq!(scene.surface.baked_probe_volume, None);
        assert_eq!(
            scene.surface.read_probe_grid().enabled,
            0,
            "a fresh surface must start with probes disabled, or every scene \
             that never places a volume would be lit by whatever the buffer \
             happened to contain"
        );

        let volume = test_volume(Vec3::splat(-4.0));
        scene.render(Some(volume)).expect(
            "a frame with a probe volume must render without a \
                     validation error",
        );
        assert_eq!(scene.surface.baked_probe_volume, Some(volume));
        let baked = scene.surface.read_probe_grid();
        assert_eq!(baked.enabled, 1);
        assert_eq!(baked.origin, volume.origin.to_array());
        assert_eq!(baked.extent, volume.extent.to_array());
        assert_eq!(baked.resolution, volume.resolution);
        assert!(
            baked.coeffs[..8]
                .iter()
                .all(|probe| probe[0][0].abs() > 1e-4),
            "every probe of a 2x2x2 grid must have captured something; an \
             all-zero l=0 means the bake ran but drew nothing"
        );

        // Same volume, different scene. The bake must not re-run.
        scene.set_emissive(Vec3::new(0.0, 20.0, 0.0));
        scene
            .render(Some(volume))
            .expect("a second frame must render");
        let after = scene.surface.read_probe_grid();
        assert_eq!(
            after.coeffs[0], baked.coeffs[0],
            "the volume did not change, so no re-bake should have happened -- \
             repainting the quad red-to-green must leave the baked \
             coefficients exactly as they were"
        );

        // Moving the volume is a change to the volume, so it does re-bake --
        // and now picks up the green quad.
        let moved = test_volume(Vec3::splat(-3.0));
        scene
            .render(Some(moved))
            .expect("a third frame must render");
        assert_eq!(scene.surface.baked_probe_volume, Some(moved));
        let rebaked = scene.surface.read_probe_grid();
        assert_eq!(rebaked.origin, moved.origin.to_array());
        assert!(
            rebaked.coeffs[0][0][1] > rebaked.coeffs[0][0][0],
            "the re-bake must see the *current* scene: the quad is green now, \
             so probe 0's l=0 should be green-dominant, got {:?}",
            rebaked.coeffs[0][0]
        );

        // Removing the volume uploads the disabled grid rather than leaving
        // the last bake lighting the scene forever.
        scene.render(None).expect("a fourth frame must render");
        assert_eq!(scene.surface.baked_probe_volume, None);
        let cleared = scene.surface.read_probe_grid();
        assert_eq!(cleared.enabled, 0);
        assert_eq!(cleared.coeffs[0][0], [0.0; 4]);
    }

    /// `fast_render` -- the mode CI's headless replays use -- must never bake.
    /// A bake is up to 192 render passes and a synchronous readback, which is
    /// exactly the expensive work that mode exists to skip; the neutral result
    /// is a disabled grid, the same way the shadow pass still clears its map
    /// to "nothing occludes anything".
    #[test]
    fn a_fast_render_surface_never_bakes_a_probe_volume() {
        let mut scene = ProbeBakeScene::build(
            [
                Vec3::new(3.0, 0.75, 0.0),
                Vec3::new(3.0, 0.75, 1.5),
                Vec3::new(3.0, 2.25, 1.5),
                Vec3::new(3.0, 2.25, 0.0),
            ],
            Vec3::new(20.0, 0.0, 0.0),
            true,
        );
        scene
            .render(Some(test_volume(Vec3::splat(-4.0))))
            .expect("a fast_render frame with a volume must still render");
        assert_eq!(
            scene.surface.baked_probe_volume, None,
            "fast_render must leave the surface with nothing baked, so the \
             next frame does not try again"
        );
        assert_eq!(
            scene.surface.read_probe_grid().enabled,
            0,
            "fast_render skips the bake, so probes must be disabled rather \
             than enabled over zeroed coefficients"
        );
    }
}

/// Length of the GPU timestamp readback ring: how many frames' timings can
/// be in flight between the GPU writing them and the CPU reading them. Three
/// covers the swapchain's own frames in flight, so in steady state no frame
/// skips its timings.
const TIMESTAMP_READBACK_RING: usize = 3;

/// Where one ring slot's readback is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadbackState {
    /// Unmapped; a frame may copy its timestamps in.
    Free,
    /// Copied into and `map_async` requested; the GPU has not got there.
    Pending,
    /// Mapped; the CPU can read it.
    Ready,
    /// The mapping failed; the slot is freed without reporting anything.
    Failed,
}

/// One slot of the timestamp readback ring: a `MAP_READ` buffer, what the
/// frame that filled it named its passes, and that frame's number. `state`
/// is shared with the `map_async` callback, which may run on whichever
/// thread polls the device.
struct TimestampReadback {
    buffer: wgpu::Buffer,
    state: std::sync::Arc<std::sync::Mutex<ReadbackState>>,
    pass_names: Vec<&'static str>,
    frame: u64,
}

/// The swapchain format and colour space for HDR output, when `hdr` asks for
/// it: HDR10 -- `Rgb10a2Unorm` under BT.2100 PQ (DXGI's G2084/P2020, Vulkan's
/// HDR10_ST2084, Metal's PQ) -- or scRGB -- `Rgba16Float` under extended linear
/// sRGB (DXGI's FP16, Vulkan's extended sRGB, Metal's EDR) -- in the order
/// `hdr.format` prefers, whichever the surface offers. `None` -- SDR --
/// otherwise, logged when HDR was asked for and could not be had, so a
/// project that set it is not left wondering.
fn choose_hdr_swapchain(
    caps: &[wgpu::SurfaceFormatCapabilities],
    hdr: bsengine_core::HdrOutputSettings,
    display: &wgpu::DisplayHdrInfo,
) -> Option<(wgpu::TextureFormat, wgpu::SurfaceColorSpace)> {
    if !hdr.enabled {
        return None;
    }
    // A browser's canvas has no PQ, and no linear scRGB either (wgpu's
    // `SurfaceColorSpace` docs): HDR output there is a later piece of work.
    if cfg!(target_arch = "wasm32") {
        tracing::warn!("[render] hdr_output asked for, but a browser build renders SDR");
        return None;
    }
    // A display the OS is not running in HDR is an SDR one, whatever the
    // swapchain could be configured as: DXGI offers PQ and scRGB on a plain
    // SDR monitor (wgpu: capabilities do not reflect the display's mode), and
    // the compositor squeezes what is sent back into SDR. Unity's HDR output,
    // Unreal's and Godot's all render SDR there too. Only an explicit "no":
    // a display that reports nothing (most Vulkan ones) may still be HDR.
    if display.coarse.and_then(|c| c.high_dynamic_range) == Some(false) {
        tracing::info!(
            "[render] hdr_output asked for, but the display is not in HDR mode; \
             rendering SDR (turn on HDR in the OS and restart to get it)"
        );
        return None;
    }
    // By the colour spaces each format can be configured with, not by the
    // format alone: a float swapchain configured as plain sRGB is an SDR one.
    let offers = |format, space| {
        caps.iter()
            .any(|c| c.format == format && c.color_spaces.contains(space))
    };
    let hdr10 = offers(
        crate::hdr_output::PQ_SWAPCHAIN_FORMAT,
        wgpu::SurfaceColorSpaces::BT2100_PQ,
    )
    .then_some((
        crate::hdr_output::PQ_SWAPCHAIN_FORMAT,
        wgpu::SurfaceColorSpace::Bt2100Pq,
    ));
    let scrgb = offers(
        wgpu::TextureFormat::Rgba16Float,
        wgpu::SurfaceColorSpaces::EXTENDED_SRGB_LINEAR,
    )
    .then_some((
        wgpu::TextureFormat::Rgba16Float,
        wgpu::SurfaceColorSpace::ExtendedSrgbLinear,
    ));
    // `Auto` prefers HDR10, as an explicit `hdr10` does; the difference is
    // only whether standing in with the other signal is worth a warning.
    let (preferred, other) = match hdr.format {
        bsengine_core::HdrOutputFormat::Auto | bsengine_core::HdrOutputFormat::Hdr10 => {
            (hdr10, scrgb)
        }
        bsengine_core::HdrOutputFormat::Scrgb => (scrgb, hdr10),
    };
    match (preferred, other) {
        (Some(chosen), _) => Some(chosen),
        (None, Some(chosen)) => {
            if hdr.format != bsengine_core::HdrOutputFormat::Auto {
                tracing::warn!(
                    "[render] hdr_output_format = {:?} is not offered here; using {:?}",
                    hdr.format,
                    chosen.1
                );
            }
            Some(chosen)
        }
        (None, None) => {
            let offered: Vec<_> = caps.iter().map(|c| (c.format, c.color_spaces)).collect();
            tracing::warn!(
                "[render] hdr_output asked for, but this surface offers neither HDR10 \
                 (Rgb10a2Unorm, BT.2100 PQ) nor scRGB (Rgba16Float, extended linear \
                 sRGB) -- it offers {offered:?}; rendering SDR"
            );
            None
        }
    }
}

/// Ten-bit HDR10 code values (PQ over BT.2020, as [`WgpuSurface::read_pixels_hdr10`]
/// returns them) back to linear scRGB -- BT.709, 1.0 = 80 nits: the exact
/// inverse of `hdr_output`'s encode, written out apart from it on the CPU.
pub fn hdr10_to_scrgb(codes: [u16; 3]) -> [f32; 3] {
    // SMPTE ST 2084's EOTF: the signal to absolute nits.
    let (m1, m2) = (0.159_301_757_812_5_f64, 78.843_75_f64);
    let (c1, c2, c3) = (0.835_937_5_f64, 18.851_562_5_f64, 18.6875_f64);
    let nits = codes.map(|code| {
        let e = (code as f64 / 1023.0).powf(1.0 / m2);
        ((e - c1).max(0.0) / (c2 - c3 * e)).powf(1.0 / m1) * 10_000.0
    });
    // BT.2020 to BT.709 primaries: the inverse of ITU-R BT.2087's matrix.
    let m = [
        [1.660_491, -0.587_641, -0.072_850],
        [-0.124_550, 1.132_900, -0.008_349],
        [-0.018_151, -0.100_579, 1.118_730],
    ];
    std::array::from_fn(|row| {
        ((m[row][0] * nits[0] + m[row][1] * nits[1] + m[row][2] * nits[2]) / 80.0) as f32
    })
}

/// The HDR signal a renderer's output carries (`bsengine_core::HdrOutputFormat`
/// chooses it, the display decides what is on offer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrSignal {
    /// PQ over BT.2020 primaries, ten bits a channel.
    Hdr10,
    /// Linear BT.709 in half floats, 1.0 = 80 nits.
    Scrgb,
}
