//! Alpha clipping (`MaterialParams::alpha_cutoff`): a pixel whose alpha is
//! below the material's cutoff is not drawn, in the main pass and in the
//! depth the decals and the reflections read.
//!
//! Every test here compares against two references rather than against a
//! threshold: what is behind the pane (the pane at opacity 0, which still
//! casts its shadow -- the shadow passes do not clip yet, so a reference
//! without the pane would differ by the shadow and measure nothing) and the
//! whole pane. A clipped pixel must be the first exactly, a kept one the
//! second exactly.

mod common;

use bsengine_core::ScreenSpaceReflections;
use bsengine_rhi_wgpu::decals::DecalDraw;
use common::{Draw, Harness, Pixels, Scene};
use glam::{Mat4, Vec3};

/// A white texture whose left texel has alpha `left` and right texel alpha
/// 255. Filtered across a cube face's UVs (repeat addressing, texel centres
/// at u = 0.25 and 0.75), alpha 0 on the left gives an alpha that reaches
/// 0.5 exactly at u = 0.5: a cutoff of 0.5 keeps half of every face.
fn half_alpha_texture(h: &mut Harness, left: u8) -> u64 {
    h.two_colour_texture([255, 255, 255, left], [255, 255, 255, 255])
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
        ..Default::default()
    }
}

/// One frame, in a harness of its own: what reads last frame (the
/// reflections' history) must not carry one render into the next.
fn render(make: impl FnOnce(&mut Harness, u64) -> Scene) -> Pixels {
    let mut h = Harness::new();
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
    let s = split(&clipped, &behind, &whole);
    assert_halves("with a decal behind the pane", &s);
    // Premise: the decal is in the holes -- each of them would be the same
    // colour without it, and the test would only be the one above.
    let decal_in_holes = s
        .as_behind
        .iter()
        .filter(|&&(x, y)| behind.at(x, y)[..3] != behind_plain.at(x, y)[..3])
        .count();
    assert!(
        decal_in_holes * 2 > s.as_behind.len(),
        "premise: the decal shows in only {decal_in_holes} of {} hole pixels",
        s.as_behind.len()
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
