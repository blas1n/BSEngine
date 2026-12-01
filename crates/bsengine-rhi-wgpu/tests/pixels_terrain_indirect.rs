//! Terrain's indirect light: it is shaded by the mesh shader's own `shade`
//! (`TERRAIN_WGSL`), so the sky, the light probes and the reflection probes
//! light a terrain chunk exactly as they light a mesh with the same surface.
//! It used to be lit by a copy of the direct lighting and a flat ambient
//! term: under a sky it stayed as dark as without one, and a metallic layer
//! reflected nothing at all.
//!
//! Each test draws the same ground twice -- as a terrain chunk with one grey
//! layer, and as a mesh with the same grey texture, roughness and metallic --
//! and holds the two to the same pixel, after asserting that the light under
//! test changes that pixel at all (or a terrain that ignored it would match a
//! mesh that ignored it too).
//!
//! These are about the terrain *receiving* the probes' light. What the
//! probes see of a terrain -- their captures drawing it -- is
//! `pixels_terrain_capture.rs`: here the glowing block and the ceiling
//! dominate the captures, and a capture that left the ground out was
//! measured to change neither pixel past the ±1 these compare at.

mod common;

use bsengine_core::{AmbientOcclusion, Bloom, TextureImportSettings, ToneMap, ToneMappingMode};
use bsengine_rhi_wgpu::{ReflectionProbeParams, TerrainDrawCall};
use common::{Draw, Harness, Light, Scene};
use glam::{Mat4, Vec3};

const GROUND_SCALE: Vec3 = Vec3::new(20.0, 1.0, 20.0);

/// The terrain chunk's own roughness and metallic (`render_frame` writes them
/// into its model slot), which a layer without an ORM map keeps.
const TERRAIN_ROUGHNESS: f32 = 0.9;

struct Ground {
    cube: u64,
    grey: u64,
    layer0: u64,
}

impl Ground {
    fn new(h: &mut Harness) -> Self {
        Self {
            cube: h.cube(),
            grey: h.two_colour_texture([150, 150, 150, 255], [150, 150, 150, 255]),
            layer0: h.two_colour_texture([255, 0, 0, 0], [255, 0, 0, 0]),
        }
    }

    /// The ground as a terrain chunk, `lift` above the origin, with `orm` as
    /// its one layer's ORM map.
    fn terrain(&self, lift: f32, orm: Option<u64>) -> TerrainDrawCall {
        TerrainDrawCall::new(
            self.cube,
            Mat4::from_scale_rotation_translation(
                GROUND_SCALE,
                glam::Quat::IDENTITY,
                Vec3::new(0.0, lift, 0.0),
            ),
            [self.grey; 4],
            self.layer0,
        )
        .with_orms([orm, None, None, None])
    }

    /// The same ground as a mesh: the same texture, and the surface the
    /// terrain's layer has.
    fn mesh(&self, roughness: f32, metallic: f32) -> Draw {
        Draw::new(self.cube, Vec3::ZERO)
            .scaled(GROUND_SCALE, Vec3::ZERO)
            .textured(self.grey)
            .roughness(roughness)
            .metallic(metallic)
    }
}

/// Seen from straight above, with nothing between the shading and the pixel.
fn scene(light: Light) -> Scene {
    Scene {
        camera_pos: Vec3::new(0.0, 6.5, 0.01),
        look_at: Vec3::new(0.0, 0.5, 0.0),
        light,
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        ..Scene::default()
    }
}

/// No direct light, and no flat ambient either: whatever lights the ground
/// is the indirect light under test.
fn dark() -> Light {
    Light {
        color: Vec3::ZERO,
        ambient: Vec3::ZERO,
        ..Light::default()
    }
}

fn rgb(p: [u8; 4]) -> [i32; 3] {
    [p[0] as i32, p[1] as i32, p[2] as i32]
}

fn assert_same(terrain: [u8; 4], mesh: [u8; 4], what: &str) {
    let (t, m) = (rgb(terrain), rgb(mesh));
    assert!(
        t.iter().zip(&m).all(|(a, b)| (a - b).abs() <= 1),
        "{what}: the terrain {t:?} against the mesh {m:?}"
    );
}

/// A one-texel ORM map, linear, as the terrain uploads one.
fn orm_map(h: &mut Harness, occlusion: u8, roughness: u8, metallic: u8) -> u64 {
    h.texture_with(
        TextureImportSettings {
            srgb: false,
            mipmaps: false,
            ..Default::default()
        },
        1,
        1,
        &[occlusion, roughness, metallic, 255],
    )
}

/// Under a sky the terrain takes the sky's light -- its irradiance in place
/// of the flat ambient, and its reflection -- as the mesh does.
#[test]
fn under_a_sky_the_terrain_is_lit_as_a_mesh_is() {
    let mut h = Harness::new();
    let g = Ground::new(&mut h);
    let terrain = |sky| Scene {
        terrain: vec![g.terrain(0.0, None)],
        with_skybox: sky,
        ..scene(dark())
    };
    // Before the sky is installed: once it is, its light stays on whatever
    // `with_skybox` says, which only decides whether the backdrop is drawn.
    let unlit = h.render(&terrain(false)).centre();
    h.set_test_skybox([90, 140, 230, 255]);
    let lit = h.render(&terrain(true)).centre();
    assert!(
        rgb(lit)[2] > rgb(unlit)[2] + 20,
        "the sky lights the terrain: {lit:?} against {unlit:?} without it"
    );
    let mesh = h
        .render(&Scene {
            draws: vec![g.mesh(TERRAIN_ROUGHNESS, 0.0)],
            with_skybox: true,
            ..scene(dark())
        })
        .centre();
    assert_same(lit, mesh, "under the sky");
}

/// A smooth metallic layer is a mirror: no diffuse light at all, only the
/// sky it reflects -- black before, with nothing but a flat ambient term the
/// metal had no diffuse share of.
#[test]
fn a_metallic_layer_reflects_the_sky_as_a_metal_mesh_does() {
    let mut h = Harness::new();
    let g = Ground::new(&mut h);
    // Roughness 51/255 = 0.2, metallic 1.
    let metal = orm_map(&mut h, 255, 51, 255);
    h.set_test_skybox([90, 140, 230, 255]);
    let terrain = h
        .render(&Scene {
            terrain: vec![g.terrain(0.0, Some(metal))],
            with_skybox: true,
            ..scene(dark())
        })
        .centre();
    assert!(
        rgb(terrain)[2] > 40,
        "the metal reflects the blue sky: {terrain:?}"
    );
    let mesh = h
        .render(&Scene {
            draws: vec![g.mesh(51.0 / 255.0, 1.0)],
            with_skybox: true,
            ..scene(dark())
        })
        .centre();
    assert_same(terrain, mesh, "a mirror under the sky");
}

/// Inside a light-probe volume the probes' light replaces the flat ambient
/// on the terrain as it does on a mesh. A red glowing block beside the
/// ground gives the probes something the ambient has not got.
#[test]
fn inside_a_light_probe_volume_the_terrain_takes_the_probes_light() {
    let mut h = Harness::new();
    let g = Ground::new(&mut h);
    let glow = || {
        Draw::new(g.cube, Vec3::ZERO)
            .scaled(Vec3::new(2.0, 6.0, 2.0), Vec3::new(4.0, 3.5, 0.0))
            .colour(Vec3::ZERO)
            .emissive(Vec3::new(4.0, 0.0, 0.0))
    };
    let light = Light {
        ambient: Vec3::splat(0.3),
        ..dark()
    };
    let volume = bsengine_core::LightProbeVolume {
        half_extents: Vec3::new(6.0, 3.0, 6.0).into(),
        resolution: [3, 2, 3],
        ..Default::default()
    };
    let with = |terrain: bool, probes: bool| Scene {
        draws: if terrain {
            vec![glow()]
        } else {
            vec![g.mesh(TERRAIN_ROUGHNESS, 0.0), glow()]
        },
        terrain: if terrain {
            vec![g.terrain(0.0, None)]
        } else {
            Vec::new()
        },
        light_probes: probes.then_some(volume),
        ..scene(light.clone())
    };
    let ambient = h.render(&with(true, false)).centre();
    let probed = h.render(&with(true, true)).centre();
    assert!(
        rgb(probed)[0] - rgb(probed)[1] > rgb(ambient)[0] - rgb(ambient)[1] + 5,
        "the probes carry the block's red onto the terrain: {probed:?} against \
         {ambient:?} under the ambient alone"
    );
    let mesh = h.render(&with(false, true)).centre();
    assert_same(probed, mesh, "inside the probe volume");
}

/// Inside a reflection probe's box a metallic layer reflects the probe's
/// capture -- a green ceiling the sky has not got -- as a metal mesh does.
#[test]
fn a_metallic_layer_reflects_a_reflection_probe_as_a_metal_mesh_does() {
    let mut h = Harness::new();
    let g = Ground::new(&mut h);
    let metal = orm_map(&mut h, 255, 51, 255);
    let ceiling = || {
        Draw::new(g.cube, Vec3::ZERO)
            .scaled(Vec3::new(30.0, 0.2, 30.0), Vec3::new(0.0, 9.0, 0.0))
            .colour(Vec3::ZERO)
            .emissive(Vec3::new(0.0, 2.0, 0.0))
    };
    let probe = ReflectionProbeParams {
        center: Vec3::new(0.0, 3.0, 0.0),
        half_extents: Vec3::new(8.0, 4.0, 8.0),
        box_projection: false,
        intensity: 1.0,
        realtime: false,
        blend_distance: 0.0,
    };
    let with = |terrain: bool, probes: Vec<ReflectionProbeParams>| Scene {
        draws: if terrain {
            vec![ceiling()]
        } else {
            vec![g.mesh(51.0 / 255.0, 1.0), ceiling()]
        },
        terrain: if terrain {
            vec![g.terrain(0.0, Some(metal))]
        } else {
            Vec::new()
        },
        reflection_probes: probes,
        ..scene(dark())
    };
    let bare = h.render(&with(true, Vec::new())).centre();
    let reflected = h.render(&with(true, vec![probe])).centre();
    assert!(
        rgb(reflected)[1] > rgb(bare)[1] + 20,
        "the probe's green ceiling shows in the metal: {reflected:?} against {bare:?}"
    );
    let mesh = h.render(&with(false, vec![probe])).centre();
    assert_same(reflected, mesh, "inside the reflection probe");
}
