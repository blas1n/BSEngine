// The GPU lightmap baker: one invocation per texel, the CPU tracer
// (`trace.rs`, `scene.rs`, `bvh.rs`) moved to WGSL step for step. The CPU
// backend is the reference; where this one has to differ -- a 32-bit RNG, an
// explicit stack instead of recursion -- the result is the same estimate of
// the same integral, not the same bits.
//
// Compiled after `gpu_scene::TRACE_WGSL` (common.wgsl, trace.wgsl,
// light.wgsl), which this file declares the globals of and builds on.

struct Job {
    pos: vec3<f32>,
    layer: u32,
    normal: vec3<f32>,
    // x in the low 16 bits, y in the high.
    xy: u32,
};
struct Params {
    // All of a texel's samples, and the ones this pass traces: the samples
    // are split across passes (see `gpu.rs`), every texel in each.
    total_samples: u32,
    sample_offset: u32,
    sample_count: u32,
    bounces: u32,
    seed: u32,
    job_offset: u32,
    job_count: u32,
    bake_direct: u32,
};

@group(0) @binding(0) var<storage, read> nodes: array<Node>;
@group(0) @binding(1) var<storage, read> tris: array<Tri>;
@group(0) @binding(2) var<storage, read> jobs: array<Job>;
// Two entries a texel: `out[2 i]` the radiance sum, `out[2 i + 1]` the
// luminance-weighted direction sum (xyz) and the weights' sum (w) -- one
// buffer, not two, because this pass already binds the four storage buffers
// the WebGPU baseline guarantees.
@group(0) @binding(3) var<storage, read_write> out: array<vec4<f32>>;
@group(0) @binding(4) var<uniform> params: Params;
@group(0) @binding(5) var<uniform> scene: Scene;
@group(0) @binding(6) var sky: texture_2d<f32>;
// The surfaces' textures, a layer each (`BakeTexture`), and the bilinear,
// repeating sampler `BakeTexture::sample` reads them as.
@group(0) @binding(7) var textures: texture_2d_array<f32>;
@group(0) @binding(8) var textures_sampler: sampler;

// ---- the holes a ray passes through (`bvh.rs::Bvh::stops`) ---------------
// `trace.wgsl`'s any-hit hook: a clipping triangle (`albedo.w`, its alpha
// cutoff over its opacity) stops the ray where its texture's alpha is at
// least that, and an untextured one is alpha 1. Level 0, as the CPU tree
// reads it: a coarser level averages a leaf's alpha with the gaps beside it
// and thins the leaf, the reason the mesh shader's clip has no level of its
// own either.
fn hit_passes(i: u32, instance: u32, o: vec3<f32>, d: vec3<f32>) -> bool {
    let threshold = tris[i].albedo.w;
    if threshold <= 0.0 {
        return true;
    }
    var alpha = 1.0;
    let layer = tris[i].uv2_texture.z;
    if layer >= 0.0 {
        alpha = textureSampleLevel(
            textures, textures_sampler, tri_uv(i, o, d), i32(layer + 0.5), 0.0).a;
    }
    return alpha >= threshold;
}

// ---- the surface where a ray lands (`trace.rs::World::surface`) ----------
struct Surface {
    albedo: vec3<f32>,
    emissive: vec3<f32>,
};
// Triangle `tri`'s albedo and emission where the ray `o + t d` crosses it:
// the corners' albedos (each the material's times its vertex colour) mixed
// by the hit's weights, and each factor times its texture at the hit's uv
// when it names one (`uv2_texture.z` and `.w`, -1 for none). The weights
// as Moller-Trumbore finds them -- the CPU tree's `Hit::b1`, `b2`. At the
// top level: the samples average the footprint (`BakeTexture`).
fn surface(tri: Tri, o: vec3<f32>, d: vec3<f32>) -> Surface {
    var emissive = tri.emissive.xyz;
    let layer = tri.uv2_texture.z;
    let emissive_layer = tri.uv2_texture.w;
    let p0 = tri.p0.xyz;
    let e1 = tri.p1.xyz - p0;
    let e2 = tri.p2.xyz - p0;
    let p = cross(d, e2);
    let det = dot(e1, p);
    var b = vec2<f32>(0.0);
    if abs(det) >= 1e-12 {
        let inv = 1.0 / det;
        let s = o - p0;
        b = vec2<f32>(dot(s, p) * inv, dot(d, cross(s, e1)) * inv);
    }
    let b0 = 1.0 - b.x - b.y;
    var albedo = tri.albedo.xyz * b0 + tri.albedo1.xyz * b.x + tri.albedo2.xyz * b.y;
    let uv = tri.uv01.xy * b0 + tri.uv01.zw * b.x + tri.uv2_texture.xy * b.y;
    if layer >= 0.0 {
        albedo = albedo * textureSampleLevel(
            textures, textures_sampler, uv, i32(layer + 0.5), 0.0).rgb;
    }
    if emissive_layer >= 0.0 {
        emissive = emissive * textureSampleLevel(
            textures, textures_sampler, uv, i32(emissive_layer + 0.5), 0.0).rgb;
    }
    return Surface(albedo, emissive);
}

// ---- the path (`trace.rs::World::incoming`, without recursion) -----------
// The CPU's `emissive + albedo * (E_direct / pi + incoming(next))`, unrolled:
// each hit adds `throughput * (emissive + albedo * E_direct / pi)`, and the
// next bounce is weighted by the albedos so far. The first hit is always
// shaded; further ones only while `depth < bounces`, as on the CPU.
fn incoming(o0: vec3<f32>, d0: vec3<f32>) -> vec3<f32> {
    var o = o0;
    var d = d0;
    var throughput = vec3<f32>(1.0);
    var radiance = vec3<f32>(0.0);
    var depth = 1u;
    loop {
        let hit = traverse(o, d, 3.0e38, false);
        if hit.tri == NO_HIT {
            radiance += throughput * sky_radiance(d);
            break;
        }
        let tri = tris[hit.tri];
        let ng = tri.n.xyz;
        if dot(ng, d) >= 0.0 {
            break;
        }
        let y = o + d * hit.t + ng * EPS;
        let surf = surface(tri, o, d);
        radiance += throughput * (surf.emissive + surf.albedo * all_lights(y, ng) / PI);
        if depth >= params.bounces {
            break;
        }
        throughput *= surf.albedo;
        d = cosine_hemisphere(ng);
        o = y;
        depth += 1u;
    }
    return radiance;
}

@compute @workgroup_size(64, 1, 1)
fn cs_bake(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.job_count {
        return;
    }
    let index = params.job_offset + gid.x;
    let job = jobs[index];
    let x = job.xy & 0xffffu;
    let y = job.xy >> 16u;
    // Per texel and per sample, from where the texel is and which sample this
    // is -- never from which pass or batch ran it: the same texel draws the
    // same numbers however the work is split.
    let texel_seed = pcg(params.seed ^ pcg(job.layer ^ pcg(x ^ pcg(y))));
    let n = job.normal;
    let origin = job.pos + n * EPS;
    // Running sums, divided by `total_samples` once every pass is in
    // (`gpu.rs`). The buffer starts zeroed.
    var sum = out[2u * index].xyz;
    var toward = out[2u * index + 1u];
    for (var s = params.sample_offset; s < params.sample_offset + params.sample_count; s++) {
        rng_state = pcg(texel_seed ^ pcg(s));
        let d = cosine_hemisphere(n);
        let l = incoming(origin, d);
        sum += l;
        // `trace.rs::World::texel_directional`: each sample's direction,
        // weighted by the luminance it brought.
        let w = luminance(l);
        toward += vec4<f32>(d * w, w);
    }
    // The direct term once, in the first pass, weighted so the final divide
    // leaves it whole.
    if params.bake_direct != 0u && params.sample_offset == 0u {
        rng_state = pcg(texel_seed ^ 0x9e3779b9u);
        for (var i = 0u; i < scene.light_count; i++) {
            let li = scene.lights[i];
            if li.contribution == 1u {
                let e = irradiance(li, origin, n) / PI * f32(params.total_samples);
                sum += e;
                let w = luminance(e);
                toward += vec4<f32>(light_direction(li, origin) * w, w);
            }
        }
    }
    out[2u * index] = vec4<f32>(sum, 1.0);
    out[2u * index + 1u] = toward;
}

// Rec. 709 luminance, as `trace.rs::luminance`.
fn luminance(c: vec3<f32>) -> f32 {
    return dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
}
