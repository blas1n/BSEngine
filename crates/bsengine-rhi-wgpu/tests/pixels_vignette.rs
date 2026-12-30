//! `Vignette`, measured at the pixel.
//!
//! The frame is one flat colour: an emissive cube close enough to fill it,
//! no light, no bloom, no SSAO, a tonemap of `None` (a clamp). Any difference
//! between two places in the picture is then the vignette's.

mod common;

use bsengine_core::{
    AmbientOcclusion, Bloom, HdrOutputFormat, HdrOutputSettings, ReflectColor, ToneMap,
    ToneMappingMode, Vignette,
};
use common::{Draw, Harness, Light, Pixels, Scene, HEIGHT, WIDTH};
use glam::Vec3;

fn scene(cube: u64, vignette: Option<Vignette>) -> Scene {
    Scene {
        draws: vec![Draw::new(cube, Vec3::ZERO)
            .scaled(Vec3::splat(20.0), Vec3::new(0.0, 0.0, -10.0))
            .colour(Vec3::ZERO)
            .emissive(Vec3::splat(0.5))],
        light: Light {
            color: Vec3::ZERO,
            ambient: Vec3::ZERO,
            ..Light::default()
        },
        camera_pos: Vec3::new(0.0, 0.0, 3.0),
        look_at: Vec3::ZERO,
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        vignette,
        ..Scene::default()
    }
}

fn vignette(intensity: f32, smoothness: f32) -> Vignette {
    Vignette {
        intensity,
        smoothness,
        ..Vignette::default()
    }
}

/// The red channel at the centre, the middle of the left edge and a corner.
fn samples(p: &Pixels) -> (u8, u8, u8) {
    (p.centre()[0], p.at(0, p.height / 2)[0], p.at(0, 0)[0])
}

#[test]
fn the_edges_darken_and_the_centre_does_not() {
    let mut h = Harness::new();
    let cube = h.cube();
    let none = h.render(&scene(cube, None));
    let (c, e, k) = samples(&none);
    assert!(
        c > 100 && c == e && c == k,
        "premise: the plain frame is one flat lit colour: {c} {e} {k}"
    );

    let on = h.render(&scene(cube, Some(vignette(0.5, 0.4))));
    let (centre, edge, corner) = samples(&on);
    assert!(
        centre.abs_diff(c) <= 1,
        "the centre is left alone: {centre}"
    );
    assert!(
        edge + 10 < centre && corner + 10 < edge,
        "darker at the edge, darker still in the corner: {centre} {edge} {corner}"
    );
    // The ellipse follows the screen: the four corners match.
    for (x, y) in [(on.width - 1, 0), (0, on.height - 1)] {
        assert!(on.at(x, y)[0].abs_diff(corner) <= 1);
    }

    // And the middles of the top and left edges, the same distance in UV.
    assert!(
        on.at(on.width / 2, 0)[0].abs_diff(edge) <= 3,
        "top {} against left {edge}",
        on.at(on.width / 2, 0)[0]
    );
}

#[test]
fn none_disabled_and_no_intensity_leave_the_frame_exactly() {
    let mut h = Harness::new();
    let cube = h.cube();
    let none = h.render(&scene(cube, None));
    for off in [
        Vignette {
            enabled: false,
            ..vignette(1.0, 1.0)
        },
        vignette(0.0, 1.0),
    ] {
        let p = h.render(&scene(cube, Some(off)));
        assert_eq!(p.max_channel_diff(&none), 0, "{off:?}");
    }
    // Taken off again after being on: nothing lingers.
    h.render(&scene(cube, Some(vignette(1.0, 1.0))));
    assert_eq!(h.render(&scene(cube, None)).max_channel_diff(&none), 0);
}

#[test]
fn intensity_smoothness_and_colour_each_have_their_say() {
    let mut h = Harness::new();
    let cube = h.cube();
    let mut edge = |v: Vignette| samples(&h.render(&scene(cube, Some(v)))).1;
    let weak = edge(vignette(0.3, 0.4));
    let strong = edge(vignette(0.6, 0.4));
    assert!(strong + 10 < weak, "intensity: {weak} then {strong}");
    // Inside the ellipse a higher exponent takes more away.
    let soft = edge(vignette(0.5, 0.1));
    let long = edge(vignette(0.5, 0.9));
    assert!(long + 10 < soft, "smoothness: {soft} then {long}");

    let red = h.render(&scene(
        cube,
        Some(Vignette {
            color: ReflectColor(Vec3::new(1.0, 0.0, 0.0)),
            ..vignette(0.6, 0.4)
        }),
    ));
    let plain = h.render(&scene(cube, None));
    let (corner, centre) = (red.at(0, 0), plain.centre());
    assert!(
        corner[0].abs_diff(centre[0]) <= 1,
        "a red vignette keeps red: {corner:?}"
    );
    assert!(
        corner[1] + 30 < centre[1] && corner[2] + 30 < centre[2],
        "and takes green and blue: {corner:?} against {centre:?}"
    );
}

#[test]
fn hdr_output_is_vignetted_too() {
    let mut h = Harness::new_hdr(HdrOutputSettings {
        enabled: true,
        format: HdrOutputFormat::Scrgb,
        paper_white_nits: Some(200.0),
        max_nits: Some(1000.0),
    });
    let cube = h.cube();
    let at = |h: &Harness, x: u32, y: u32| h.last_hdr()[((y * WIDTH + x) * 4) as usize];
    h.render(&scene(cube, None));
    let (centre, corner) = (at(&h, WIDTH / 2, HEIGHT / 2), at(&h, 0, 0));
    assert!(
        centre > 0.5 && (centre - corner).abs() < 0.01,
        "premise: a flat HDR frame: {centre} {corner}"
    );
    h.render(&scene(cube, Some(vignette(0.6, 0.4))));
    let corner = at(&h, 0, 0);
    assert!(corner < centre * 0.5, "{corner} against {centre}");
}
