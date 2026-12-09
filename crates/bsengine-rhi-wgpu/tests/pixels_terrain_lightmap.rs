//! A terrain lit from a baked lightmap.
//!
//! A terrain chunk is shaded by the mesh shader's `shade` (`TERRAIN_WGSL`),
//! so given a lightmap it is lit exactly as a mesh with the same lightmap,
//! texture and roughness: the lightmap replaces the diffuse ambient, baked
//! lights are skipped, and a directional lightmap shades its layers' normal
//! maps. Before, `render_frame` wrote "no lightmap" into every chunk's model
//! slot, and a terrain was lit by probes whatever had been baked.
//!
//! The fixture is `pixels_lightmap.rs`'s quad laid flat and seen from above
//! -- a terrain's normal maps take world +x and +z for their frame, which a
//! quad facing the camera does not have -- with a `uv2` running 0..1 along
//! +x and a `uv` that is one point, so only `uv2` tells the halves apart.
//! Nothing lights it but the lightmap: no sun, no ambient, no bloom, no
//! SSAO, tonemap `None`.

mod common;

use bsengine_core::{AmbientOcclusion, Bloom, TextureImportSettings, ToneMap, ToneMappingMode};
use bsengine_rhi_wgpu::{LightmapParams, TerrainDrawCall, Vertex};
use common::{Draw, Harness, Light, Pixels, Scene, HEIGHT, WIDTH};
use glam::{Mat4, Vec3};

const CX: u32 = WIDTH / 2;
const CY: u32 = HEIGHT / 2;
const RANGE: f32 = bsengine_core::LIGHTMAP_RGBM_RANGE;
/// The terrain's roughness (`render_frame` writes it into a chunk's slot),
/// which the mesh it is held to is given too.
const TERRAIN_ROUGHNESS: f32 = 0.9;
/// The whole-atlas rectangle.
const WHOLE: [f32; 4] = [1.0, 1.0, 0.0, 0.0];

/// A colour of any brightness as the RGBM texel the baker would write.
fn rgbm(rgb: [f32; 3]) -> [u8; 4] {
    let peak = rgb.iter().cloned().fold(0.0, f32::max);
    let m = ((peak / RANGE).clamp(1e-4, 1.0) * 255.0).ceil() / 255.0;
    let channel = |v: f32| ((v / (m * RANGE)).clamp(0.0, 1.0) * 255.0).round() as u8;
    [
        channel(rgb[0]),
        channel(rgb[1]),
        channel(rgb[2]),
        (m * 255.0).round() as u8,
    ]
}

/// A 16x16 linear texture of `texel(x)` in every row.
fn linear_16(h: &mut Harness, texel: impl Fn(u32) -> [u8; 4]) -> u64 {
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for _y in 0..16 {
        for x in 0..16 {
            rgba.extend_from_slice(&texel(x));
        }
    }
    h.texture_with(
        // Linear, as a real lightmap's sidecar says.
        TextureImportSettings {
            srgb: false,
            mipmaps: false,
            ..TextureImportSettings::default()
        },
        16,
        16,
        &rgba,
    )
}

/// A 16x16 atlas, `left` in the left half and `right` in the right.
fn atlas(h: &mut Harness, left: [f32; 3], right: [f32; 3]) -> u64 {
    linear_16(h, |x| rgbm(if x < 8 { left } else { right }))
}

/// A 16x16 directions texture, every texel `direction`, as the bake writes
/// it (`v * 0.5 + 0.5`, linear).
fn directions(h: &mut Harness, direction: Vec3) -> u64 {
    let enc = |c: f32| ((c * 0.5 + 0.5) * 255.0).round() as u8;
    linear_16(h, |_| {
        [enc(direction.x), enc(direction.y), enc(direction.z), 255]
    })
}

/// A one-texel normal map tilting the surface `degrees` toward world +x,
/// the tangent a terrain layer's map is laid on with.
fn tilt(h: &mut Harness, degrees: f32) -> u64 {
    let (s, c) = degrees.to_radians().sin_cos();
    let enc = |v: f32| ((v * 0.5 + 0.5) * 255.0).round() as u8;
    h.texture_with(
        TextureImportSettings {
            srgb: false,
            mipmaps: false,
            ..TextureImportSettings::default()
        },
        1,
        1,
        &[enc(s), enc(0.0), enc(c), 255],
    )
}

/// A two-unit quad lying flat at y = 0, facing up. `uv2.x` runs 0..1 along
/// +x (screen left to right from above); `uv` is one point.
fn ground(h: &mut Harness) -> u64 {
    let vertex = |x: f32, z: f32, u: f32, v: f32| Vertex {
        position: [x, 0.0, z],
        color: [1.0; 3],
        normal: [0.0, 1.0, 0.0],
        uv: [0.25, 0.25],
        uv2: [u, v],
        tangent: [0.0; 4],
    };
    // `pixels_lightmap`'s quad, turned to face up: (x, y) -> (x, 0, -y).
    h.mesh(
        &[
            vertex(-1.0, 1.0, 0.0, 1.0),
            vertex(1.0, 1.0, 1.0, 1.0),
            vertex(1.0, -1.0, 1.0, 0.0),
            vertex(-1.0, -1.0, 0.0, 0.0),
        ],
        &[0, 1, 2, 0, 2, 3],
    )
}

struct Fixture {
    quad: u64,
    grey: u64,
    layer0: u64,
}

impl Fixture {
    fn new(h: &mut Harness) -> Self {
        Self {
            quad: ground(h),
            grey: h.two_colour_texture([200, 200, 200, 255], [200, 200, 200, 255]),
            layer0: h.two_colour_texture([255, 0, 0, 0], [255, 0, 0, 0]),
        }
    }

    /// The quad as a terrain chunk, at `x`, all of it layer 0 (grey).
    fn terrain(&self, x: f32, lightmap: Option<LightmapParams>) -> TerrainDrawCall {
        TerrainDrawCall::new(
            self.quad,
            Mat4::from_translation(Vec3::new(x, 0.0, 0.0)),
            [self.grey; 4],
            self.layer0,
        )
        .with_lightmap(lightmap)
    }

    /// The same quad as a mesh with the terrain's surface.
    fn mesh(&self, x: f32) -> Draw {
        Draw::new(self.quad, Vec3::new(x, 0.0, 0.0))
            .textured(self.grey)
            .roughness(TERRAIN_ROUGHNESS)
    }
}

fn lightmap(texture_id: u64, scale_offset: [f32; 4]) -> Option<LightmapParams> {
    Some(LightmapParams {
        texture_id,
        direction_id: None,
        scale_offset,
    })
}

/// From straight above, close enough that the quad fills the middle of the
/// frame; nothing lights it but what a test adds.
fn scene(terrain: Vec<TerrainDrawCall>, draws: Vec<Draw>) -> Scene {
    Scene {
        terrain,
        draws,
        camera_pos: Vec3::new(0.0, 4.0, 0.01),
        look_at: Vec3::ZERO,
        light: Light {
            color: Vec3::ZERO,
            ambient: Vec3::ZERO,
            ..Light::default()
        },
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        ..Scene::default()
    }
}

fn rgb(p: &Pixels, x: u32, y: u32) -> [i32; 3] {
    let [r, g, b, _] = p.at(x, y);
    [r as i32, g as i32, b as i32]
}

/// The pixel `fraction` of the way from the centre to the frame's edge.
fn x_at(fraction: f32) -> u32 {
    (CX as f32 + fraction * CX as f32) as u32
}

/// Half-way out to the quad's left and right edges, measured: from 4 units
/// up the quad spans well past a sixth of the half-frame either side.
const L: f32 = -0.15;
const R: f32 = 0.15;

fn assert_same(terrain: [i32; 3], mesh: [i32; 3], what: &str) {
    assert!(
        terrain.iter().zip(&mesh).all(|(a, b)| (a - b).abs() <= 1),
        "{what}: the terrain {terrain:?} against the mesh {mesh:?}"
    );
}

/// The terrain shows the atlas where its `uv2` points, inside the rectangle
/// its terrain owns, exactly as a mesh does. For the whole atlas the left
/// half is red and the right blue; for the right half's rectangle both
/// sides are blue -- so neither a terrain that read no lightmap (black, like
/// the unlit premise) nor one that ignored the rectangle passes.
#[test]
fn a_lightmapped_terrain_is_lit_as_a_lightmapped_mesh_is() {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let map = atlas(&mut h, [0.5, 0.0, 0.0], [0.0, 0.0, 0.5]);

    let unlit = h.render(&scene(vec![f.terrain(0.0, None)], vec![]));
    assert!(
        rgb(&unlit, CX, CY).iter().all(|&c| c < 4),
        "premise: nothing but the lightmap lights it: {:?}",
        rgb(&unlit, CX, CY)
    );

    let right_half = [0.5, 1.0, 0.5, 0.0];
    for (scale_offset, left_is_red) in [(WHOLE, true), (right_half, false)] {
        let terrain = h.render(&scene(
            vec![f.terrain(0.0, lightmap(map, scale_offset))],
            vec![],
        ));
        let mesh = h.render(&scene(
            vec![],
            vec![f.mesh(0.0).lightmapped(map, scale_offset)],
        ));
        let (left, right) = (rgb(&terrain, x_at(L), CY), rgb(&terrain, x_at(R), CY));
        if left_is_red {
            assert!(
                left[0] > 60 && left[2] < 10,
                "{scale_offset:?}: the left is the atlas's red: {left:?}"
            );
        } else {
            assert!(
                left[2] > 60 && left[0] < 10,
                "{scale_offset:?}: the rectangle is the atlas's right half, blue: {left:?}"
            );
        }
        assert!(
            right[2] > 60 && right[0] < 10,
            "{scale_offset:?}: the right is the atlas's blue: {right:?}"
        );
        for fraction in [L, R] {
            assert_same(
                rgb(&terrain, x_at(fraction), CY),
                rgb(&mesh, x_at(fraction), CY),
                &format!("{scale_offset:?} at {fraction}"),
            );
        }
    }
}

/// A terrain and a mesh with different atlases in one frame each read their
/// own. The atlas layers are handed out once per frame, the meshes' and the
/// chunks' together: given out twice, the terrain's atlas would be put in
/// the layer the mesh's had just been given, and both would show it.
#[test]
fn a_terrain_and_a_mesh_each_read_their_own_atlas() {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let red = atlas(&mut h, [0.5, 0.0, 0.0], [0.5, 0.0, 0.0]);
    let green = atlas(&mut h, [0.0, 0.5, 0.0], [0.0, 0.5, 0.0]);
    let p = h.render(&scene(
        vec![f.terrain(1.1, lightmap(green, WHOLE))],
        vec![f.mesh(-1.1).lightmapped(red, WHOLE)],
    ));
    let row: Vec<[i32; 3]> = (0..WIDTH).map(|x| rgb(&p, x, CY)).collect();
    let is_red = |c: &[i32; 3]| c[0] > 60 && c[1] < 10;
    let is_green = |c: &[i32; 3]| c[1] > 60 && c[0] < 10;
    let (left, right) = row.split_at(CX as usize);
    assert!(left.iter().any(is_red), "the mesh, on the left, is red");
    assert!(
        right.iter().any(is_green),
        "the terrain, on the right, is green"
    );
    assert!(!left.iter().any(is_green), "no green on the mesh's side");
    assert!(!right.iter().any(is_red), "no red on the terrain's side");
}

/// A lightmapped terrain skips the sun whose direct light is baked -- its
/// lightmap holds that already -- and a terrain without one does not.
#[test]
fn a_lightmapped_terrain_skips_a_baked_sun() {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let black = atlas(&mut h, [0.0; 3], [0.0; 3]);
    let sunlit = |terrain, baked| {
        let mut s = scene(vec![terrain], vec![]);
        s.light.direction = Vec3::NEG_Y;
        s.light.color = Vec3::ONE;
        s.light.sun_baked = baked;
        s
    };
    let realtime = rgb(
        &h.render(&sunlit(f.terrain(0.0, lightmap(black, WHOLE)), false)),
        CX,
        CY,
    )[0];
    let unbaked_terrain = rgb(&h.render(&sunlit(f.terrain(0.0, None), true)), CX, CY)[0];
    let skipped = rgb(
        &h.render(&sunlit(f.terrain(0.0, lightmap(black, WHOLE)), true)),
        CX,
        CY,
    )[0];
    assert!(
        realtime > 60,
        "a lightmapped terrain is lit by a sun that is not baked: {realtime}"
    );
    assert!(
        unbaked_terrain > 60,
        "a terrain with no lightmap is lit by a baked sun: {unbaked_terrain}"
    );
    assert!(
        skipped < 4,
        "a lightmapped terrain skips the baked sun: {skipped}"
    );
}

/// The red channel at `x`, back to linear, so ratios are the shader's.
fn linear_red(p: &Pixels, x: u32) -> f32 {
    let c = rgb(p, x, CY)[0] as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// A directional lightmap shades the terrain's layer normal maps by where
/// the baked light came from: 45 degrees off up toward +x, a layer tilted
/// 45 degrees toward it is lit by `2 / (1 + cos 45)` of the flat ground,
/// one tilted away by `1 / (1 + cos 45)` -- the closed forms
/// `pixels_lightmap` holds a mesh to, to 4%. Premise: without the
/// directions the tilt changes nothing (a plain lightmap does not see the
/// normal), so the change is the directions' alone.
#[test]
fn a_directional_lightmap_shades_the_terrain_layers_normal_maps() {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let map = atlas(&mut h, [0.3; 3], [0.3; 3]);
    let dirs = directions(&mut h, Vec3::new(1.0, 1.0, 0.0).normalize());
    let (toward, away) = (tilt(&mut h, 45.0), tilt(&mut h, -45.0));
    let red = |h: &mut Harness, bump: Option<u64>, directional: bool| {
        let chunk = f
            .terrain(
                0.0,
                Some(LightmapParams {
                    texture_id: map,
                    direction_id: directional.then_some(dirs),
                    scale_offset: WHOLE,
                }),
            )
            .with_normals([bump; 4]);
        linear_red(&h.render(&scene(vec![chunk], vec![])), CX)
    };
    let flat = red(&mut h, None, true);
    assert!(flat > 0.05, "premise: the lightmap lights it: {flat}");
    let bumped_plain = red(&mut h, Some(toward), false);
    assert!(
        (bumped_plain - flat).abs() < 0.01 * flat,
        "premise: a plain lightmap ignores the bump: {bumped_plain} vs {flat}"
    );
    let cos45 = std::f32::consts::FRAC_1_SQRT_2;
    let lit = red(&mut h, Some(toward), true) / flat;
    let shaded = red(&mut h, Some(away), true) / flat;
    assert!(
        (lit - 2.0 / (1.0 + cos45)).abs() < 0.04 * lit,
        "turned toward the light: {lit} vs {}",
        2.0 / (1.0 + cos45)
    );
    assert!(
        (shaded - 1.0 / (1.0 + cos45)).abs() < 0.04 * shaded,
        "turned away from it: {shaded} vs {}",
        1.0 / (1.0 + cos45)
    );
}
