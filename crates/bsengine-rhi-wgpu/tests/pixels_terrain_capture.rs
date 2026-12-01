//! The terrain in the probes' captures: a light probe or a reflection probe
//! over a terrain floor records the floor's layers, as it records a mesh
//! floor with the same texture (`TERRAIN_CAPTURE_WGSL`). Before, the captures
//! drew only `draw_calls`: a scene of `TerrainDrawCall`s had no ground at all
//! in them, and in the engine -- where every chunk is also a plain mesh in the
//! draw list, untextured -- the probes saw that copy, white.
//!
//! The subject is a cube floating at the origin, inside the probes, over a
//! floor, under the flat ambient light alone. Inside a probe volume the
//! probes replace that ambient on the subject, while the captures count it
//! as the floor's direct light (`PROBE_CAPTURE_WGSL`): so what colours the
//! subject's face is what the probes saw of the floor. Not the sun: the
//! captures run before the frame's shadow pass, and the first frame's -- the
//! one a volume is baked on -- has an empty shadow map, which shadowed the
//! whole floor in every capture and left nothing of its colour to see.

mod common;

use bsengine_core::{AmbientOcclusion, Bloom, LightProbeVolume, ToneMap, ToneMappingMode};
use bsengine_rhi_wgpu::{ReflectionProbeParams, TerrainDrawCall};
use common::{Draw, Harness, Light, Scene};
use glam::{Mat4, Vec3};

const FLOOR_SCALE: Vec3 = Vec3::new(20.0, 1.0, 20.0);
/// The floor at y = -2, under every probe of [`volume`]. A plane, white at
/// every vertex: the harness cube's faces each carry a tint, and its top
/// one took most of the red out of a red floor -- the colour under test.
const FLOOR_AT: Vec3 = Vec3::new(0.0, -2.0, 0.0);
/// The terrain's own roughness, which a layer without an ORM map keeps.
const TERRAIN_ROUGHNESS: f32 = 0.9;

struct Fixture {
    cube: u64,
    plane: u64,
    red: u64,
    grey: u64,
    layer0: u64,
}

impl Fixture {
    fn new(h: &mut Harness) -> Self {
        Self {
            cube: h.cube(),
            plane: h.plane(),
            red: h.two_colour_texture([220, 40, 40, 255], [220, 40, 40, 255]),
            grey: h.two_colour_texture([90, 90, 90, 255], [90, 90, 90, 255]),
            layer0: h.two_colour_texture([255, 0, 0, 0], [255, 0, 0, 0]),
        }
    }

    fn terrain_floor(&self, layer: u64) -> TerrainDrawCall {
        TerrainDrawCall::new(
            self.plane,
            Mat4::from_scale_rotation_translation(FLOOR_SCALE, glam::Quat::IDENTITY, FLOOR_AT),
            [layer; 4],
            self.layer0,
        )
    }

    /// The same floor as a mesh: the same texture and the terrain's roughness.
    fn mesh_floor(&self, texture: u64) -> Draw {
        Draw::new(self.plane, Vec3::ZERO)
            .scaled(FLOOR_SCALE, FLOOR_AT)
            .textured(texture)
            .roughness(TERRAIN_ROUGHNESS)
    }

    /// The chunk's plain-mesh copy as the engine draws it: the chunk's own
    /// mesh and matrix, no material -- white, the default roughness.
    fn white_copy(&self) -> Draw {
        Draw::new(self.plane, Vec3::ZERO).scaled(FLOOR_SCALE, FLOOR_AT)
    }

    fn subject(&self, metallic: f32, roughness: f32) -> Draw {
        Draw::new(self.cube, Vec3::ZERO)
            .metallic(metallic)
            .roughness(roughness)
    }
}

/// Probes at y = -1.5 and 1.5, all above the floor's top at -2.
fn volume() -> LightProbeVolume {
    LightProbeVolume {
        half_extents: Vec3::new(6.0, 1.5, 6.0).into(),
        resolution: [3, 2, 3],
        ..Default::default()
    }
}

/// Beside the subject, its box over the whole scene: from here the capture
/// looks down on the floor.
fn reflection_probe() -> ReflectionProbeParams {
    ReflectionProbeParams {
        center: Vec3::new(0.0, 0.0, 2.0),
        half_extents: Vec3::new(8.0, 4.0, 8.0),
        box_projection: false,
        intensity: 1.0,
        realtime: false,
        blend_distance: 0.0,
    }
}

fn scene(draws: Vec<Draw>, terrain: Vec<TerrainDrawCall>) -> Scene {
    Scene {
        draws,
        terrain,
        camera_pos: Vec3::new(0.0, 3.0, 5.0),
        // Just below the front face's top edge: the centre pixel is on the
        // face looking at the camera (+z), half of whose view is the floor.
        look_at: Vec3::new(0.0, 0.2, 0.5),
        light: Light {
            color: Vec3::ZERO,
            ambient: Vec3::splat(1.0),
            ..Light::default()
        },
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        ..Scene::default()
    }
}

fn rgb(p: [u8; 4]) -> [i32; 3] {
    [p[0] as i32, p[1] as i32, p[2] as i32]
}

/// How much redder than green: the floor's colour as the subject took it.
fn redness(p: [u8; 4]) -> i32 {
    rgb(p)[0] - rgb(p)[1]
}

fn assert_same(a: [u8; 4], b: [u8; 4], what: &str) {
    let (a, b) = (rgb(a), rgb(b));
    assert!(
        a.iter().zip(&b).all(|(x, y)| (x - y).abs() <= 1),
        "{what}: {a:?} against {b:?}"
    );
}

/// Each case on a fresh harness: a probe volume is baked when it appears,
/// not when the floor under it changes (`baked_probe_volume`), so one
/// harness would keep the first floor's capture for all of them.
fn lit_by_probes(build: impl FnOnce(&Fixture) -> Scene) -> [u8; 4] {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let s = Scene {
        light_probes: Some(volume()),
        ..build(&f)
    };
    h.render(&s).centre()
}

/// The light probes see a terrain floor's colour: a red floor reddens the
/// subject's face against a grey one, and exactly as a red mesh floor does.
#[test]
fn the_light_probes_see_a_terrain_floor_as_they_see_a_mesh_floor() {
    let red = lit_by_probes(|f| scene(vec![f.subject(0.0, 1.0)], vec![f.terrain_floor(f.red)]));
    let grey = lit_by_probes(|f| scene(vec![f.subject(0.0, 1.0)], vec![f.terrain_floor(f.grey)]));
    assert!(
        redness(red) > redness(grey) + 6,
        "the red terrain below reddens the face the probes light: {red:?} against {grey:?}"
    );
    let mesh = lit_by_probes(|f| scene(vec![f.subject(0.0, 1.0), f.mesh_floor(f.red)], Vec::new()));
    assert_same(red, mesh, "the terrain floor against the mesh floor");
}

/// In the engine a chunk is also a plain, white mesh in the draw list; the
/// probes still see the chunk's layers, not that copy -- the terrain is drawn
/// first, and the copy fails the depth test on the depth it wrote.
#[test]
fn the_light_probes_see_the_chunk_and_not_its_white_mesh_copy() {
    let alone = lit_by_probes(|f| scene(vec![f.subject(0.0, 1.0)], vec![f.terrain_floor(f.red)]));
    let copy_only = lit_by_probes(|f| scene(vec![f.subject(0.0, 1.0), f.white_copy()], Vec::new()));
    assert!(
        redness(alone) > redness(copy_only) + 6,
        "premise: the white copy alone gives the probes no red: {copy_only:?} against {alone:?}"
    );
    let both = lit_by_probes(|f| {
        scene(
            vec![f.subject(0.0, 1.0), f.white_copy()],
            vec![f.terrain_floor(f.red)],
        )
    });
    assert_same(
        both,
        alone,
        "the chunk with its copy against the chunk alone",
    );
}

fn reflecting(build: impl FnOnce(&Fixture) -> Scene) -> [u8; 4] {
    let mut h = Harness::new();
    let f = Fixture::new(&mut h);
    let mut s = Scene {
        reflection_probes: vec![reflection_probe()],
        ..build(&f)
    };
    // Dimmer: with no sky the flat ambient lights a metal too (`shade`'s
    // `light.ambient * albedo` has no metallic share in it), and at full
    // strength it clipped the face to 255 before any reflection showed.
    s.light.ambient = Vec3::splat(0.2);
    h.render(&s).centre()
}

/// A reflection probe sees a terrain floor too: a metal face looking down at
/// it through the probe reflects red off a red terrain, as off a red mesh.
#[test]
fn a_reflection_probe_sees_a_terrain_floor_as_it_sees_a_mesh_floor() {
    let red = reflecting(|f| scene(vec![f.subject(1.0, 0.1)], vec![f.terrain_floor(f.red)]));
    let grey = reflecting(|f| scene(vec![f.subject(1.0, 0.1)], vec![f.terrain_floor(f.grey)]));
    assert!(
        redness(red) > redness(grey) + 6,
        "the metal reflects the red terrain the probe captured: {red:?} against {grey:?}"
    );
    let mesh = reflecting(|f| scene(vec![f.subject(1.0, 0.1), f.mesh_floor(f.red)], Vec::new()));
    assert_same(red, mesh, "the terrain floor against the mesh floor");
}
