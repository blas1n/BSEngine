//! Alpha clipping (`MaterialParams::alpha_cutoff`): a pixel whose alpha is
//! below the material's cutoff is not drawn, in the main pass and in the
//! depth the decals and the reflections read.
//!
//! Every test here compares against two references rather than against a
//! threshold: what is behind the pane (the pane at opacity 0, which still
//! casts its whole shadow) and the whole pane. A clipped pixel must be the
//! first exactly, a kept one the second exactly.
//!
//! The shadows clip too, so the clipped pane's shadow has holes the
//! reference's has not. The sun here shines from behind the pane, towards
//! the camera, so every shadow falls in front of it -- where the pane hides
//! nothing and the two references agree, and the comparison leaves it out.
//! Seen through a hole, the floor is lit in all three. The shadows' own
//! clipping is measured on its own, from overhead, at the end of the file.

mod common;

use bsengine_core::ScreenSpaceReflections;
use bsengine_core::{AmbientOcclusion, Bloom, ToneMap, ToneMappingMode};
use bsengine_rhi_wgpu::decals::DecalDraw;
use bsengine_rhi_wgpu::{ReflectionProbeParams, SpotLightEntry};
use common::{Draw, Harness, Light, Pixels, Scene};
use glam::{Mat4, Quat, Vec3};

/// A white texture whose left texel has alpha `left` and right texel alpha
/// 255. Filtered across a cube face's UVs (repeat addressing, texel centres
/// at u = 0.25 and 0.75), alpha 0 on the left gives an alpha that reaches
/// 0.5 exactly at u = 0.5: a cutoff of 0.5 keeps half of every face.
fn half_alpha_texture(h: &mut Harness, left: u8) -> u64 {
    h.two_colour_texture([255, 255, 255, left], [255, 255, 255, 255])
}

/// A lit custom shader whose alpha is the material's mirrored: it keeps
/// exactly the half of a [`half_alpha_texture`] pane the material's own clip
/// would cut away, and cuts the half it would keep. So wherever a pass clips
/// by the material's albedo texture rather than by the shader's `surface`,
/// it clips the other half -- not a few pixels off, the mirror image.
const MIRRORED: &str = "// bsengine: lit
fn surface(in: VertOut) -> Surface {
    var s = material_surface(in);
    s.alpha = 1.0 - s.alpha;
    return s;
}
";

/// `draw` drawn with [`MIRRORED`], compiled into `h` before it renders.
fn mirrored(h: &mut Harness, draw: Draw) -> Draw {
    h.compile_shader("mirrored", MIRRORED)
        .expect("the mirrored lit shader must compile");
    draw.shader("mirrored")
}

/// A big floor, top face at y = 0.5, and a pane standing on it between the
/// camera and the floor's far part.
fn scene(cube: u64, pane: Draw) -> Scene {
    Scene {
        draws: vec![
            Draw::new(cube, Vec3::ZERO)
                .scaled(Vec3::new(20.0, 1.0, 20.0), Vec3::ZERO)
                .colour(Vec3::new(0.3, 0.6, 0.4)),
            pane.scaled(Vec3::new(3.0, 3.0, 0.2), Vec3::new(0.0, 2.0, 2.0))
                .colour(Vec3::new(0.9, 0.9, 0.2)),
        ],
        camera_pos: Vec3::new(0.0, 4.0, 7.0),
        look_at: Vec3::new(0.0, 1.0, 0.0),
        // Towards the camera: the pane's shadow falls in front of it, out of
        // what its holes show (see the file's comment).
        light: Light {
            direction: Vec3::new(-0.3, -0.8, 0.5).normalize(),
            ..Light::default()
        },
        // Off: the reference pane at opacity 0 writes no depth, so its base
        // has none of the occlusion the solid pane's has -- and that strip
        // is in the shadow the clipped pane casts with holes, where the
        // references must agree for the comparison to leave it out.
        ssao: Some(AmbientOcclusion::default().disabled()),
        ..Default::default()
    }
}

/// One frame, in a harness of its own: what reads last frame (the
/// reflections' history) must not carry one render into the next.
fn render(make: impl FnOnce(&mut Harness, u64) -> Scene) -> Pixels {
    render_in(Harness::new(), make)
}

fn render_in(mut h: Harness, make: impl FnOnce(&mut Harness, u64) -> Scene) -> Pixels {
    let cube = h.cube();
    let s = make(&mut h, cube);
    h.render(&s);
    h.render(&s)
}

/// How a picture's pane pixels split: as `behind`, as `whole`, or neither.
/// A pixel where the two references agree is not the pane's, and is left out.
struct Split {
    as_behind: Vec<(u32, u32)>,
    as_whole: usize,
    neither: usize,
}

fn split(p: &Pixels, behind: &Pixels, whole: &Pixels) -> Split {
    let mut s = Split {
        as_behind: Vec::new(),
        as_whole: 0,
        neither: 0,
    };
    for y in 0..p.height {
        for x in 0..p.width {
            let (b, w, c) = (behind.at(x, y), whole.at(x, y), p.at(x, y));
            if b[..3] == w[..3] {
                continue;
            }
            if c[..3] == b[..3] {
                s.as_behind.push((x, y));
            } else if c[..3] == w[..3] {
                s.as_whole += 1;
            } else {
                s.neither += 1;
            }
        }
    }
    s
}

/// Half see-through, half solid -- and nothing else but the seam.
fn assert_halves(what: &str, s: &Split) {
    let pane = s.as_behind.len() + s.as_whole + s.neither;
    assert!(
        pane > 1000,
        "premise of {what}: the pane covers {pane} pixels"
    );
    assert!(
        s.neither * 20 < pane,
        "{what}: {} of {pane} pane pixels are neither what is behind nor the pane",
        s.neither
    );
    for (kind, n) in [("clipped", s.as_behind.len()), ("kept", s.as_whole)] {
        assert!(
            n * 4 > pane,
            "{what}: only {n} of {pane} pane pixels are {kind}"
        );
    }
}

/// The main pass: the half whose alpha is below the cutoff is exactly what
/// is behind it, the other half exactly the pane.
///
/// The hard side is "exactly what is behind": a pane drawn whole fails it
/// everywhere, and so does one that leaves a hole without its colour, depth
/// or velocity right. The easy side's guard is the cutoff of 0: the same
/// texture, alpha 0 and all, with nothing clipped.
#[test]
fn pixels_below_the_cutoff_are_not_drawn() {
    let behind = render(|_, cube| scene(cube, Draw::new(cube, Vec3::ZERO).opacity(0.0)));
    let whole = render(|h, cube| {
        let t = half_alpha_texture(h, 255);
        scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5))
    });
    let clipped = render(|h, cube| {
        let t = half_alpha_texture(h, 0);
        scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5))
    });
    assert_halves("a cutoff of 0.5", &split(&clipped, &behind, &whole));

    let unclipped = render(|h, cube| {
        let t = half_alpha_texture(h, 0);
        scene(cube, Draw::new(cube, Vec3::ZERO).textured(t))
    });
    assert_eq!(
        unclipped.max_channel_diff(&whole),
        0,
        "a cutoff of 0 clips nothing, not even alpha 0: {} pixels differ",
        unclipped.differing_pixels(&whole)
    );
}

/// The decals project onto the depth prepass's depth. Through a hole that
/// depth must be the floor's: a prepass that drew the pane whole would
/// put the hole's depth on the pane, outside the decal's box, and the decal
/// would vanish behind a hole the frame shows.
#[test]
fn a_decal_behind_a_hole_lands_on_what_is_behind_it() {
    let red = |h: &mut Harness| h.two_colour_texture([255, 0, 0, 255], [255, 0, 0, 255]);
    // Flat on the floor, over all of it the pane hides (z = -10 .. 1.6);
    // not reaching the pane, which stands at z = 1.9 .. 2.1.
    let decal = |texture| DecalDraw {
        model: Mat4::from_translation(Vec3::new(0.0, 0.5, -4.2))
            * Mat4::from_scale(Vec3::new(20.0, 1.0, 11.6)),
        opacity: 1.0,
        normal_fade: 0.0,
        texture: Some(texture),
        normal_texture: None,
    };
    let with_decal = |mut s: Scene, texture| {
        s.decals = vec![decal(texture)];
        s
    };

    let behind_plain = render(|_, cube| scene(cube, Draw::new(cube, Vec3::ZERO).opacity(0.0)));
    let behind = render(|h, cube| {
        let r = red(h);
        with_decal(scene(cube, Draw::new(cube, Vec3::ZERO).opacity(0.0)), r)
    });
    let whole = render(|h, cube| {
        let r = red(h);
        let t = half_alpha_texture(h, 255);
        with_decal(
            scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5)),
            r,
        )
    });
    let clipped = render(|h, cube| {
        let r = red(h);
        let t = half_alpha_texture(h, 0);
        with_decal(
            scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5)),
            r,
        )
    });
    // A lit custom shader's holes are its `surface`'s, the mirror image of
    // the texture's: a prepass clipping by the texture would leave the
    // decal off in every one of them, and those pixels would be neither
    // reference.
    let clipped_lit = render(|h, cube| {
        let r = red(h);
        let t = half_alpha_texture(h, 0);
        let pane = mirrored(h, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5));
        with_decal(scene(cube, pane), r)
    });
    for (what, clipped) in [
        ("with a decal behind the pane", &clipped),
        ("with a decal behind a lit shader's pane", &clipped_lit),
    ] {
        let s = split(clipped, &behind, &whole);
        assert_halves(what, &s);
        // Premise: the decal is in the holes -- each of them would be the
        // same colour without it, and the test would only be the one above.
        let decal_in_holes = s
            .as_behind
            .iter()
            .filter(|&&(x, y)| behind.at(x, y)[..3] != behind_plain.at(x, y)[..3])
            .count();
        assert!(
            decal_in_holes * 2 > s.as_behind.len(),
            "premise of {what}: the decal shows in only {decal_in_holes} of {} hole pixels",
            s.as_behind.len()
        );
    }
    // Premise: the shader's holes are not the texture's -- were they the
    // same, the lit run would be the plain one again.
    assert!(
        clipped_lit.differing_pixels(&clipped) > 1000,
        "premise: the lit shader's holes are where the texture's are"
    );
}

/// The reflections trace from the depth prepass and from the normals the
/// reflections' prepass draws on it. Through a hole both must be the
/// mirror floor's -- the pane's depth there would leave the floor without
/// a normal (no reflection), and the pane's normal would reflect what the
/// pane would.
#[test]
fn the_floor_behind_a_hole_reflects_as_the_floor() {
    let mirror = |mut s: Scene, ssr: bool| {
        s.draws[0].roughness = 0.02;
        s.ssr = ssr.then(ScreenSpaceReflections::default);
        // No sun: in its shadow in front of the pane the references differ
        // by the pane's reflection (the opacity-0 one reflects nothing), and
        // that shadow is the clipped pane's with holes -- shadows are the
        // tests below, the reflections are this one.
        s.light.color = Vec3::ZERO;
        // A bright wall behind the pane, for the floor seen through the
        // holes to reflect -- with only the sky above it, a reflection is
        // the sky the floor already shows without one.
        let wall = Draw::new(s.draws[0].mesh, Vec3::ZERO)
            .scaled(Vec3::new(20.0, 8.0, 1.0), Vec3::new(0.0, 4.0, -6.0))
            .colour(Vec3::new(0.2, 0.3, 0.9))
            .emissive(Vec3::new(1.5, 0.2, 0.2));
        s.draws.push(wall);
        s
    };
    let behind_unreflected =
        render(|_, cube| mirror(scene(cube, Draw::new(cube, Vec3::ZERO).opacity(0.0)), false));
    let behind =
        render(|_, cube| mirror(scene(cube, Draw::new(cube, Vec3::ZERO).opacity(0.0)), true));
    let whole = render(|h, cube| {
        let t = half_alpha_texture(h, 255);
        mirror(
            scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5)),
            true,
        )
    });
    let clipped = render(|h, cube| {
        let t = half_alpha_texture(h, 0);
        mirror(
            scene(cube, Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5)),
            true,
        )
    });
    let s = split(&clipped, &behind, &whole);
    assert_halves("over a mirror floor", &s);
    let reflected_in_holes = s
        .as_behind
        .iter()
        .filter(|&&(x, y)| behind.at(x, y)[..3] != behind_unreflected.at(x, y)[..3])
        .count();
    assert!(
        reflected_in_holes * 4 > s.as_behind.len(),
        "premise: the reflections show in only {reflected_in_holes} of {} hole pixels",
        s.as_behind.len()
    );
}

/// A blended draw's alpha is its texture's alpha times its opacity, as
/// glTF's `BLEND` defines it: a texture at alpha 128 under an opacity just
/// below 1 blends as a white texture at opacity 0.5 does.
#[test]
fn a_blended_draws_alpha_includes_its_textures() {
    let pane = |h: &mut Harness, cube, alpha: u8, opacity: f32| {
        let t = h.two_colour_texture([255, 255, 255, alpha], [255, 255, 255, alpha]);
        scene(
            cube,
            Draw::new(cube, Vec3::ZERO).textured(t).opacity(opacity),
        )
    };
    // 128/255 * 0.996 = 0.49996.
    let textured = render(|h, cube| pane(h, cube, 128, 0.996));
    let by_opacity = render(|h, cube| pane(h, cube, 255, 0.5));
    let untextured = render(|h, cube| pane(h, cube, 255, 0.996));
    assert!(
        textured.differs_from(&untextured),
        "premise: the texture's alpha shows at all"
    );
    assert!(
        textured.max_channel_diff(&by_opacity) <= 1,
        "alpha 128 at opacity 0.996 must blend as opacity 0.5: {} pixels differ, by up to {}",
        textured.differing_pixels(&by_opacity),
        textured.max_channel_diff(&by_opacity)
    );
}

/// A floor seen from straight above, lit by `light` alone, under a 2 x 2
/// pane at height 2 whose top face is the half-alpha texture: from overhead
/// the clipped half's hole shows the floor, and the light's shadow of the
/// pane reaches past the pane's own outline on the floor.
fn overhead(cube: u64, pane: Draw, light: Light) -> Scene {
    Scene {
        draws: vec![
            Draw::new(cube, Vec3::ZERO)
                .scaled(Vec3::new(40.0, 0.2, 40.0), Vec3::new(0.0, -0.1, 0.0))
                .colour(Vec3::ONE)
                .roughness(1.0),
            pane.scaled(Vec3::new(2.0, 0.1, 2.0), Vec3::new(0.0, 2.0, 0.0))
                .colour(Vec3::new(0.9, 0.9, 0.2)),
        ],
        camera_pos: Vec3::new(0.0, 6.0, 0.01),
        look_at: Vec3::ZERO,
        light,
        // Hard edges: a filtered one blurs the shadow's seam into a line of
        // pixels that are neither reference, along the whole shadow.
        soft_shadows: false,
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        ..Scene::default()
    }
}

/// No ambient: the floor's only light is `light`'s, so a shadow is dark.
fn only(light: Light) -> Light {
    Light {
        ambient: Vec3::ZERO,
        ..light
    }
}

/// The shadow of a clipped pane has the pane's holes: the clipped pane
/// renders as a solid pane the size of its kept half (`half`, x = 0 .. 1:
/// the top face's u runs along x, and alpha reaches the cutoff at u = 0.5)
/// -- the pane itself and every shadow of it, pixel for pixel but for the
/// seam.
///
/// The hard side is the hole's shadow. A shadow that did not clip covers
/// the floor `half` leaves lit: under the hole, where the camera sees it
/// through the hole, and past the pane's outline, where it sees it beside
/// the pane. Premises: the whole pane shades lit floor (`open` against
/// `whole`), and the hole's half of that shade is some of what `half`
/// leaves out -- `whole` and `half` differ by much more than any seam.
///
/// Run with instancing (each shadow pass's batches, the clipped casters
/// left out of them) and without it (`RenderCaps::instancing` off, as on an
/// adapter without vertex storage: one loop per pass, the clipped casters
/// skipped in it) -- two paths into the same clip pipelines.
///
/// `lit` draws the clipped pane with [`MIRRORED`], whose kept half is the
/// other one (x = -1 .. 0), and that is the solid half it must render as:
/// its shadow clipped by the material's texture would be the mirror image,
/// every pixel of the hole and its shadow wrong.
fn assert_shadow_clips(what: &str, light: Light, lit: bool) {
    for instanced in [true, false] {
        let what = &format!("{what}, instancing {instanced}");
        // Premise: the path named is the path taken -- on an adapter that
        // cannot instance, both runs would be the second.
        assert_eq!(
            Harness::new_with_caps(|caps| caps.instancing &= instanced)
                .render_caps()
                .instancing,
            instanced,
            "premise of {what}: this adapter's instancing"
        );
        assert_shadow_clips_in(what, light.clone(), lit, || {
            Harness::new_with_caps(|caps| caps.instancing &= instanced)
        });
    }
}

fn assert_shadow_clips_in(what: &str, light: Light, lit: bool, harness: impl Fn() -> Harness) {
    let open = render_in(harness(), |_, cube| {
        let mut s = overhead(cube, Draw::new(cube, Vec3::ZERO), only(light.clone()));
        s.draws.pop();
        s
    });
    let whole = render_in(harness(), |h, cube| {
        let t = half_alpha_texture(h, 255);
        overhead(
            cube,
            Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5),
            only(light.clone()),
        )
    });
    let clipped = render_in(harness(), |h, cube| {
        let t = half_alpha_texture(h, 0);
        let pane = Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5);
        let pane = if lit { mirrored(h, pane) } else { pane };
        overhead(cube, pane, only(light.clone()))
    });
    let half = render_in(harness(), |h, cube| {
        let t = half_alpha_texture(h, 255);
        let mut s = overhead(
            cube,
            Draw::new(cube, Vec3::ZERO).textured(t).clipped(0.5),
            only(light.clone()),
        );
        s.draws[1].transform = Mat4::from_scale_rotation_translation(
            Vec3::new(1.0, 0.1, 2.0),
            Quat::IDENTITY,
            Vec3::new(if lit { -0.5 } else { 0.5 }, 2.0, 0.0),
        );
        s
    });
    let shaded = (0..open.height)
        .flat_map(|y| (0..open.width).map(move |x| (x, y)))
        .filter(|&(x, y)| open.at(x, y)[0] > 40 && whole.at(x, y)[0] < 5)
        .count();
    assert!(
        shaded > 300,
        "premise of {what}: the whole pane shades only {shaded} pixels of lit floor"
    );
    let hole = whole.differing_pixels(&half);
    let wrong = clipped.differing_pixels(&half);
    assert!(
        hole > 1000,
        "premise of {what}: the hole and its shadow are only {hole} pixels"
    );
    assert!(
        wrong * 25 < hole,
        "{what}: {wrong} pixels differ from the solid kept half, of the {hole} \
         the hole and its shadow cover"
    );
}

/// A spot light, pointing down from above the pane.
fn spot_down(position: Vec3) -> SpotLightEntry {
    let direction = Vec3::NEG_Y;
    let rotation = Quat::from_rotation_arc(Vec3::NEG_Z, direction);
    SpotLightEntry {
        baked: false,
        position,
        direction,
        right: rotation * Vec3::X,
        color: Vec3::ONE,
        intensity: 6.0,
        range: 12.0,
        inner_angle: 49.0_f32.to_radians(),
        outer_angle: 50.0_f32.to_radians(),
        cookie: None,
        cookie_is_profile: false,
        shadows: true,
    }
}

/// The sun's cascades, tilted along the seam (z; the top face's u runs
/// along x): each half's shadow is its own half moved 2 along z, so the
/// hole's shadow reaches past the pane's outline, where the camera sees it,
/// and the floor seen through the hole is under no shadow of the kept half.
fn sun() -> Light {
    Light {
        direction: Vec3::new(0.0, -1.0, 1.0).normalize(),
        color: Vec3::ONE,
        ..Light::default()
    }
}

/// A spot light's layer: the same pipeline as the cascades, its own pass.
fn spot() -> Light {
    Light {
        color: Vec3::ZERO,
        spots: vec![spot_down(Vec3::new(0.0, 4.0, 0.0))],
        ..Light::default()
    }
}

/// A point light's cube: a pipeline and a pass of its own.
///
/// At 3, nearer the floor (3 below) than the camera is to the pane (4
/// above): a pass that stored the pane's distance to anything but the light
/// -- the camera, say, which a lit shader's clip view also carries -- would
/// store more than any floor texel's distance, and cast no shadow at all.
/// With the light at 4 the two distances were within the shadow test's
/// 0.1 of each other over the floor the camera sees, and such a pass
/// passed.
fn point() -> Light {
    Light {
        points: vec![common::PointLight {
            position: Vec3::new(0.0, 3.0, 0.0),
            color: Vec3::ONE,
            intensity: 6.0,
            range: 12.0,
        }],
        color: Vec3::ZERO,
        ..Light::default()
    }
}

#[test]
fn a_clipped_pane_casts_the_suns_shadow_with_its_holes() {
    assert_shadow_clips("under the sun", sun(), false);
}

#[test]
fn a_clipped_pane_casts_a_spot_lights_shadow_with_its_holes() {
    assert_shadow_clips("under a spot light", spot(), false);
}

#[test]
fn a_clipped_pane_casts_a_point_lights_shadow_with_its_holes() {
    assert_shadow_clips("under a point light", point(), false);
}

/// A lit custom shader's casters clip by its `surface` (its capture
/// module's `fs_shadow_clip_lit`), in the cascades' passes.
#[test]
fn a_lit_shaders_pane_casts_the_suns_shadow_with_its_own_holes() {
    assert_shadow_clips("a lit shader under the sun", sun(), true);
}

/// The same, in a spot light's layer.
#[test]
fn a_lit_shaders_pane_casts_a_spot_lights_shadow_with_its_own_holes() {
    assert_shadow_clips("a lit shader under a spot light", spot(), true);
}

/// The same, in a point light's cube (`fs_point_shadow_clip_lit`, whose
/// distance is to the light the clip view names).
#[test]
fn a_lit_shaders_pane_casts_a_point_lights_shadow_with_its_own_holes() {
    assert_shadow_clips("a lit shader under a point light", point(), true);
}

/// A reflection probe's capture clips as the screen does. The only light
/// in the room is an emissive ceiling the camera never sees -- it looks
/// down at a mirror floor, which shows what the probe captured. The
/// ceiling at texture alpha 0 under a cutoff is not there for the screen;
/// a capture that drew it anyway would show it red in the mirror.
#[test]
fn a_probe_does_not_capture_what_is_clipped() {
    let room = |h: &mut Harness, alpha: u8| {
        let (plane, cube) = (h.plane(), h.cube());
        let t = h.two_colour_texture([255, 255, 255, alpha], [255, 255, 255, alpha]);
        Scene {
            draws: vec![
                Draw::new(plane, Vec3::ZERO)
                    .scaled(Vec3::new(40.0, 1.0, 40.0), Vec3::ZERO)
                    .colour(Vec3::ONE)
                    .metallic(1.0)
                    .roughness(0.05),
                Draw::new(cube, Vec3::ZERO)
                    .scaled(Vec3::new(40.0, 0.2, 40.0), Vec3::new(0.0, 4.1, 0.0))
                    .colour(Vec3::ZERO)
                    .emissive(Vec3::new(3.0, 0.0, 0.0))
                    .textured(t)
                    .clipped(0.5),
            ],
            light: only(Light {
                color: Vec3::ZERO,
                ..Light::default()
            }),
            camera_pos: Vec3::new(0.0, 3.0, 2.0),
            look_at: Vec3::ZERO,
            reflection_probes: vec![ReflectionProbeParams {
                center: Vec3::new(0.0, 2.0, 0.0),
                half_extents: Vec3::new(8.0, 3.0, 8.0),
                box_projection: false,
                intensity: 1.0,
                realtime: false,
                blend_distance: 0.0,
            }],
            ..Scene::default()
        }
    };
    // Red against the mean of green and blue: the clear colour the probe
    // captures where nothing is drawn is grey, not black.
    let red_bias = |p: [u8; 4]| p[0] as f32 - 0.5 * (p[1] as f32 + p[2] as f32);
    let kept = render(|h, _| room(h, 255)).centre();
    let clipped = render(|h, _| room(h, 0)).centre();
    assert!(
        red_bias(kept) > 40.0,
        "premise: the ceiling kept is captured and reflected red: {kept:?}"
    );
    assert!(
        red_bias(clipped).abs() < 4.0,
        "the ceiling clipped is not captured: the mirror shows {clipped:?}"
    );
}

/// A cutout seen small keeps as much of itself as the texture has, when the
/// texture's mips keep its coverage -- and, the premise, all but vanishes
/// when they do not. The texture is one texel in three opaque, scattered: a
/// few levels down every texel averages to about a third, under the cutoff.
#[test]
fn a_distant_cutout_keeps_its_coverage_in_the_mips() {
    const SIZE: u32 = 256;
    let speckles: Vec<u8> = (0..SIZE * SIZE)
        .flat_map(|i| {
            // A fixed scatter: no rows or diagonals a mip could keep whole.
            let mut x = i.wrapping_mul(0x9E37_79B1) ^ 0x5bd1_e995;
            x = (x ^ (x >> 15)).wrapping_mul(0x2c1b_3c6d);
            x ^= x >> 13;
            [255, 255, 255, if x % 100 < 35 { 255 } else { 0 }]
        })
        .collect();
    let pane = |coverage: f32, opacity: f32, cutoff: f32| {
        let speckles = &speckles;
        render(move |h, _| {
            // Tiled, so the whole pane samples levels far down the chain.
            let cube = h.cube_uv_scaled(8.0);
            let t = h.texture_with(
                bsengine_core::TextureImportSettings {
                    alpha_coverage: bsengine_core::CoverageCutoff(coverage),
                    ..Default::default()
                },
                SIZE,
                SIZE,
                speckles,
            );
            scene(
                cube,
                Draw::new(cube, Vec3::ZERO)
                    .textured(t)
                    .clipped(cutoff)
                    .opacity(opacity),
            )
        })
    };
    let behind = pane(0.0, 0.0, 0.0);
    let whole = pane(0.0, 1.0, 0.0);
    let kept = |p: &Pixels| {
        let s = split(p, &behind, &whole);
        let covered = s.as_whole + s.neither;
        covered as f32 / (covered + s.as_behind.len()) as f32
    };
    let plain = kept(&pane(0.0, 1.0, 0.6));
    assert!(
        plain < 0.05,
        "premise: the plain mips lose the cutout, {plain} of the pane left"
    );
    let preserved = kept(&pane(0.6, 1.0, 0.6));
    assert!(
        (0.2..0.55).contains(&preserved),
        "about the texture's 35% is left: {preserved}"
    );
}
