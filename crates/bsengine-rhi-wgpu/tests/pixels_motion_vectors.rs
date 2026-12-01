//! Per-object motion vectors: the velocity the opaque pass writes, and what
//! TAA and motion blur do with it.
//!
//! The fixture is `pixels_motion_blur.rs`'s: a red backdrop 20 units from the
//! camera and, just in front of it, a green square about 40 pixels across in
//! the middle of the frame, everything emissive and nothing else lit. Here
//! the square moves on its own -- `Draw::moved_from` says where it was the
//! frame before -- while the camera holds still, which is exactly what a
//! camera-only reprojection cannot see.

mod common;

use bsengine_core::{AmbientOcclusion, Bloom, MotionBlur, ToneMap, ToneMappingMode};
use common::{Draw, Harness, Light, Pixels, Scene, HEIGHT, WIDTH};
use glam::{Mat4, Vec3};

const RED: Vec3 = Vec3::new(0.8, 0.0, 0.0);
const GREEN: Vec3 = Vec3::new(0.0, 0.8, 0.0);
const NONE: f32 = 65504.0;

/// The square, centred `x` units right of the middle.
fn square_at(cube: u64, x: f32) -> Draw {
    Draw::new(cube, Vec3::ZERO)
        .scaled(Vec3::new(6.0, 6.0, 0.2), Vec3::new(x, 0.0, -14.7))
        .colour(Vec3::ZERO)
        .emissive(GREEN)
}

fn backdrop(cube: u64) -> Draw {
    Draw::new(cube, Vec3::ZERO)
        .scaled(Vec3::new(80.0, 80.0, 0.2), Vec3::new(0.0, 0.0, -15.0))
        .colour(Vec3::ZERO)
        .emissive(RED)
}

fn scene(draws: Vec<Draw>) -> Scene {
    Scene {
        draws,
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

/// The square at `x`, having been at `from` the frame before.
fn moved(cube: u64, from: f32, x: f32) -> Draw {
    let previous: Mat4 = square_at(cube, from).transform;
    square_at(cube, x).moved_from(previous)
}

fn at(v: &[[f32; 2]], x: u32, y: u32) -> [f32; 2] {
    v[(y * WIDTH + x) as usize]
}

/// The green square's columns on the middle row, first and last.
fn square_span(p: &Pixels) -> (u32, u32) {
    let y = HEIGHT / 2;
    let green: Vec<u32> = (0..WIDTH).filter(|&x| p.at(x, y)[1] > 100).collect();
    assert!(green.len() > 20, "premise: the square is in view");
    (green[0], green[green.len() - 1])
}

/// Nothing moved: every surface's velocity is zero, and where nothing was
/// drawn at all -- here, around the square, with no backdrop -- the buffer
/// says "no velocity", which hands those pixels to camera reprojection.
#[test]
fn a_still_frame_has_zero_velocity_and_none_where_nothing_drew() {
    let mut h = Harness::new();
    let cube = h.cube();
    let s = scene(vec![square_at(cube, 0.0)]);
    let p = h.render_moving(&s, &s);
    let v = h.velocity();
    let (left, right) = square_span(&p);
    let y = HEIGHT / 2;
    for x in left + 2..right - 1 {
        let [vx, vy] = at(&v, x, y);
        assert!(
            vx.abs() < 1e-4 && vy.abs() < 1e-4,
            "({x}, {y}) on the still square: {vx}, {vy}"
        );
    }
    for x in [2, left - 3, right + 3, WIDTH - 3] {
        assert_eq!(at(&v, x, y), [NONE, NONE], "({x}, {y}) has no surface");
    }
}

/// The square moves right while the camera holds still: its pixels carry
/// its own motion -- as far as it moved on screen, measured from the two
/// frames themselves -- and the still backdrop's carry none.
#[test]
fn a_moving_object_writes_its_own_motion() {
    let mut h = Harness::new();
    let cube = h.cube();
    let before = h.render(&scene(vec![backdrop(cube), square_at(cube, 0.0)]));
    let after = h.render_moving(
        &scene(vec![backdrop(cube), square_at(cube, 0.0)]),
        &scene(vec![backdrop(cube), moved(cube, 0.0, 0.6)]),
    );
    let v = h.velocity();
    let shift = square_span(&after).0 as f32 - square_span(&before).0 as f32;
    assert!(
        shift >= 3.0,
        "premise: the square moved on screen: {shift} px"
    );

    let (left, right) = square_span(&after);
    let y = HEIGHT / 2;
    let [vx, vy] = at(&v, (left + right) / 2, y);
    assert!(
        (vx * WIDTH as f32 - shift).abs() < 1.0 && (vy * HEIGHT as f32).abs() < 0.5,
        "the square's velocity is its move: {} px, {} px against {shift} px measured",
        vx * WIDTH as f32,
        vy * HEIGHT as f32
    );
    let [bx, by] = at(&v, 5, 5);
    assert!(
        bx.abs() < 1e-4 && by.abs() < 1e-4,
        "the still backdrop has none: {bx}, {by}"
    );
}

/// Upward motion is upward velocity: uv's y runs down the screen, so a
/// square rising by some rows has a velocity of minus that many rows.
#[test]
fn a_rising_object_writes_upward_motion() {
    let mut h = Harness::new();
    let cube = h.cube();
    let rise = |from: f32, y: f32| {
        let previous = Mat4::from_scale_rotation_translation(
            Vec3::new(6.0, 6.0, 0.2),
            glam::Quat::IDENTITY,
            Vec3::new(0.0, from, -14.7),
        );
        Draw::new(cube, Vec3::ZERO)
            .scaled(Vec3::new(6.0, 6.0, 0.2), Vec3::new(0.0, y, -14.7))
            .colour(Vec3::ZERO)
            .emissive(GREEN)
            .moved_from(previous)
    };
    let top = |p: &Pixels| {
        (0..HEIGHT)
            .find(|&yy| p.at(WIDTH / 2, yy)[1] > 100)
            .expect("premise: the square is in view") as f32
    };
    let before = h.render(&scene(vec![backdrop(cube), square_at(cube, 0.0)]));
    let after = h.render_moving(
        &scene(vec![backdrop(cube), square_at(cube, 0.0)]),
        &scene(vec![backdrop(cube), rise(0.0, 0.6)]),
    );
    let v = h.velocity();
    let shift = top(&after) - top(&before);
    assert!(shift <= -3.0, "premise: the square rose: {shift} rows");
    let [vx, vy] = at(&v, WIDTH / 2, HEIGHT / 2);
    assert!(
        (vy * HEIGHT as f32 - shift).abs() < 1.0 && (vx * WIDTH as f32).abs() < 0.5,
        "the square's velocity is its rise: {} rows against {shift} measured",
        vy * HEIGHT as f32
    );
}

/// An object that was behind the camera last frame had no screen position
/// then, so it has no velocity now -- not a huge one from dividing by a
/// negative depth -- and TAA and motion blur treat it as camera reprojection
/// does, which gives up on it too.
#[test]
fn an_object_from_behind_the_camera_has_no_velocity() {
    let mut h = Harness::new();
    let cube = h.cube();
    // The camera stands at z = 5 looking down -z; z = 10 is behind it.
    let behind = Mat4::from_scale_rotation_translation(
        Vec3::new(6.0, 6.0, 0.2),
        glam::Quat::IDENTITY,
        Vec3::new(0.0, 0.0, 10.0),
    );
    let p = h.render_moving(
        &scene(vec![backdrop(cube)]),
        &scene(vec![
            backdrop(cube),
            square_at(cube, 0.0).moved_from(behind),
        ]),
    );
    let (left, right) = square_span(&p);
    assert_eq!(
        at(&h.velocity(), (left + right) / 2, HEIGHT / 2),
        [NONE, NONE]
    );
}

/// A translucent pane writes no velocity, as in Unity and Unreal: through a
/// still pane, the pixel keeps the motion of the opaque square moving behind
/// it, which is what TAA sees there.
#[test]
fn a_translucent_pane_keeps_the_motion_behind_it() {
    let mut h = Harness::new();
    let cube = h.cube();
    let pane = || {
        Draw::new(cube, Vec3::ZERO)
            .scaled(Vec3::new(30.0, 30.0, 0.2), Vec3::new(0.0, 0.0, -10.0))
            .colour(Vec3::ZERO)
            .emissive(Vec3::splat(0.8))
            .opacity(0.5)
    };
    let p = h.render_moving(
        &scene(vec![backdrop(cube), square_at(cube, 0.0), pane()]),
        &scene(vec![backdrop(cube), moved(cube, 0.0, 0.6), pane()]),
    );
    let [vx, _] = at(&h.velocity(), WIDTH / 2, HEIGHT / 2);
    assert!(
        p.at(WIDTH / 2, HEIGHT / 2)[0] > 40,
        "premise: the pane is in front of the square"
    );
    assert!(
        vx > 1e-3 && vx < 1000.0,
        "the square's motion shows through the pane: {vx}"
    );
}

/// The camera turns and nothing moves: still surfaces now move on screen,
/// and their velocity says by how much -- the camera's motion is in it too,
/// as it has to be for TAA to use it in place of camera reprojection.
#[test]
fn a_turning_camera_moves_still_surfaces() {
    let mut h = Harness::new();
    let cube = h.cube();
    let look = |x: f32| Scene {
        look_at: Vec3::new(x, 0.0, 0.0),
        ..scene(vec![backdrop(cube), square_at(cube, 0.0)])
    };
    let before = h.render(&look(0.0));
    let after = h.render_moving(&look(0.0), &look(0.5));
    let v = h.velocity();
    let shift = square_span(&after).0 as f32 - square_span(&before).0 as f32;
    assert!(shift <= -3.0, "premise: the square slid left: {shift} px");
    let (left, right) = square_span(&after);
    let [vx, _] = at(&v, (left + right) / 2, HEIGHT / 2);
    assert!(
        (vx * WIDTH as f32 - shift).abs() < 1.0,
        "the still square's velocity is the camera's turn: {} px against {shift} px",
        vx * WIDTH as f32
    );
}

/// A custom shader is the author's own WGSL and has no velocity to write:
/// its pixels say so, and fall back to camera reprojection.
#[test]
fn a_custom_shader_writes_no_velocity() {
    let mut h = Harness::new();
    let cube = h.cube();
    let shader = h.constant_colour_shader([0.0, 0.8, 0.0], "mv_custom");
    let s = scene(vec![backdrop(cube), square_at(cube, 0.0).shader(&shader)]);
    let p = h.render_moving(&s, &s);
    let v = h.velocity();
    let (left, right) = square_span(&p);
    assert_eq!(at(&v, (left + right) / 2, HEIGHT / 2), [NONE, NONE]);
    let [bx, _] = at(&v, 5, 5);
    assert!(bx.abs() < 1e-4, "premise: the backdrop beside it wrote one");
}

/// Terrain writes its own velocity -- it is shaded by the mesh shader's
/// `shade`, `fragment_velocity` included -- and does not inherit one from what
/// it hides: a square moving *behind* a terrain wall leaves the wall's pixels
/// with the wall's motion under a still camera, which is none, not the
/// square's -- which TAA would otherwise use to drag the wall's history after
/// the hidden square.
#[test]
fn terrain_writes_its_own_velocity_over_a_hidden_moving_object() {
    let mut h = Harness::new();
    let cube = h.cube();
    let wall = terrain_wall(&mut h, cube);
    let s = |square: Draw| Scene {
        terrain: vec![wall],
        ..scene(vec![square])
    };
    let seen = h.render_moving(
        &scene(vec![square_at(cube, 0.0)]),
        &scene(vec![moved(cube, 0.0, 0.6)]),
    );
    let (left, right) = square_span(&seen);
    let (cx, cy) = ((left + right) / 2, HEIGHT / 2);
    let [vx, _] = h.velocity()[(cy * WIDTH + cx) as usize];
    assert!(
        vx.abs() > 1e-3 && vx < 1000.0,
        "premise: uncovered, the square writes its motion there: {vx}"
    );

    let hidden = h.render_moving(&s(square_at(cube, 0.0)), &s(moved(cube, 0.0, 0.6)));
    assert!(
        (0..WIDTH).all(|x| hidden.at(x, cy)[1] < 100),
        "premise: the wall hides the square"
    );
    let [wx, wy] = h.velocity()[(cy * WIDTH + cx) as usize];
    assert!(
        wx.abs() < 1e-4 && wy.abs() < 1e-4,
        "the wall in front of it is still: ({wx}, {wy})"
    );
}

/// Under a turning camera the terrain's pixels move on screen like any
/// still surface's, and say so: the same velocity a mesh wall in its place
/// writes. It used to write "no velocity" (camera reprojection) -- right in
/// the long run, but not what the still test above can tell apart from zero.
#[test]
fn a_turning_camera_moves_the_terrain_as_it_moves_a_mesh() {
    let mut h = Harness::new();
    let cube = h.cube();
    let wall = terrain_wall(&mut h, cube);
    let look = |x: f32, terrain: bool| Scene {
        look_at: Vec3::new(x, 0.0, 0.0),
        terrain: if terrain { vec![wall] } else { Vec::new() },
        ..scene(if terrain {
            Vec::new()
        } else {
            vec![Draw::new(cube, Vec3::ZERO).scaled(WALL_SCALE, WALL_AT)]
        })
    };
    h.render_moving(&look(0.0, false), &look(0.5, false));
    let mesh = at(&h.velocity(), WIDTH / 2, HEIGHT / 2);
    assert!(
        mesh[0].abs() * WIDTH as f32 > 3.0,
        "premise: the turn moves the mesh wall by pixels: {mesh:?}"
    );
    h.render_moving(&look(0.0, true), &look(0.5, true));
    let terrain = at(&h.velocity(), WIDTH / 2, HEIGHT / 2);
    assert!(
        (terrain[0] - mesh[0]).abs() < 1e-4 && (terrain[1] - mesh[1]).abs() < 1e-4,
        "the terrain moves as the mesh does: {terrain:?} against {mesh:?}"
    );
}

const WALL_SCALE: Vec3 = Vec3::new(80.0, 80.0, 0.2);
const WALL_AT: Vec3 = Vec3::new(0.0, 0.0, -14.0);

/// A terrain chunk standing as a wall across the view, one grey layer.
fn terrain_wall(h: &mut Harness, cube: u64) -> bsengine_rhi_wgpu::TerrainDrawCall {
    let grey = h.two_colour_texture([120, 120, 120, 255], [120, 120, 120, 255]);
    let weight = h.two_colour_texture([255, 0, 0, 255], [255, 0, 0, 255]);
    bsengine_rhi_wgpu::TerrainDrawCall::new(
        cube,
        Mat4::from_scale_rotation_translation(WALL_SCALE, glam::Quat::IDENTITY, WALL_AT),
        [grey; 4],
        weight,
    )
}

/// Under MSAA the velocity is resolved like the colour: still the square's
/// move inside it.
#[test]
fn the_velocity_resolves_under_msaa() {
    let mut h = Harness::new();
    let cube = h.cube();
    let s = |draws| Scene {
        msaa: 4,
        ..scene(draws)
    };
    let before = h.render(&s(vec![backdrop(cube), square_at(cube, 0.0)]));
    let after = h.render_moving(
        &s(vec![backdrop(cube), square_at(cube, 0.0)]),
        &s(vec![backdrop(cube), moved(cube, 0.0, 0.6)]),
    );
    assert_eq!(h.msaa_samples(), 4, "premise: drawn multisampled");
    let v = h.velocity();
    let shift = square_span(&after).0 as f32 - square_span(&before).0 as f32;
    let (left, right) = square_span(&after);
    let [vx, _] = at(&v, (left + right) / 2, HEIGHT / 2);
    assert!(
        (vx * WIDTH as f32 - shift).abs() < 1.0,
        "{} px against {shift} px",
        vx * WIDTH as f32
    );
}

fn mixed(p: [u8; 4]) -> bool {
    p[0] > 12 && p[1] > 12
}

fn longest_mixed_run(pixels: impl Iterator<Item = [u8; 4]>) -> usize {
    let (mut longest, mut run) = (0, 0);
    for p in pixels {
        run = if mixed(p) { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    longest
}

/// With the camera still, a moving square streaks along its motion: its
/// left and right edges blur over about the distance it moved, its top and
/// bottom edges -- running along the motion -- stay hard. The same move
/// with no previous position given, which is all a camera-only blur could
/// see, leaves the frame sharp.
#[test]
fn motion_blur_streaks_a_moving_object_under_a_still_camera() {
    let mut h = Harness::new();
    let cube = h.cube();
    let blur = MotionBlur {
        intensity: 1.0,
        max_blur: 1.0,
        ..MotionBlur::default()
    };
    let with = |draws| Scene {
        motion_blur: Some(blur),
        ..scene(draws)
    };
    let first = with(vec![backdrop(cube), square_at(cube, 0.0)]);
    let unseen = h.render_moving(&first, &with(vec![backdrop(cube), square_at(cube, 2.0)]));
    let streaked = h.render_moving(&first, &with(vec![backdrop(cube), moved(cube, 0.0, 2.0)]));

    let y = HEIGHT / 2;
    let row = |p: &Pixels| longest_mixed_run((0..WIDTH).map(|x| p.at(x, y)));
    assert!(
        row(&unseen) <= 1,
        "premise: without a previous position nothing streaks: {}",
        row(&unseen)
    );
    assert!(
        row(&streaked) >= 3,
        "the moving square's left and right edges streak: {}",
        row(&streaked)
    );
    let (left, right) = square_span(&unseen);
    let column = |p: &Pixels| longest_mixed_run((0..HEIGHT).map(|yy| p.at((left + right) / 2, yy)));
    assert!(
        column(&streaked) <= 1,
        "its top and bottom edges run along the motion and stay hard: {}",
        column(&streaked)
    );
    for (x, yy) in [(5, 5), (WIDTH - 5, HEIGHT - 5)] {
        assert_eq!(
            streaked.at(x, yy),
            unseen.at(x, yy),
            "the still backdrop far from it is untouched"
        );
    }
}

/// TAA follows a moving object to its own history. The square slides right
/// over sixteen frames; the converged frame is compared with the square
/// standing still where it ended, converged as long. Reprojected by the
/// camera alone, the history at its leading edge is backdrop and at its
/// trailing edge square, and the clamp only partly hides that.
#[test]
fn taa_follows_a_moving_object_to_its_own_history() {
    let mut h = Harness::new();
    let cube = h.cube();
    let taa = Some(bsengine_core::Taa::default());
    let step = 0.05;
    let frames: Vec<Scene> = (0..16)
        .map(|i| {
            let x = i as f32 * step;
            let d = if i == 0 {
                square_at(cube, x)
            } else {
                moved(cube, x - step, x)
            };
            Scene {
                taa,
                ..scene(vec![backdrop(cube), d])
            }
        })
        .collect();
    let unseen: Vec<Scene> = (0..16)
        .map(|i| Scene {
            taa,
            ..scene(vec![backdrop(cube), square_at(cube, i as f32 * step)])
        })
        .collect();
    let end = 15.0 * step;
    let still = h.render_converged(
        &Scene {
            taa,
            ..scene(vec![backdrop(cube), square_at(cube, end)])
        },
        16,
    );
    let moving = h.render_sequence(&frames);
    let camera_only = h.render_sequence(&unseen);
    let err = |p: &Pixels| -> f32 {
        (0..HEIGHT)
            .flat_map(|y| (0..WIDTH).map(move |x| (x, y)))
            .map(|(x, y)| (p.luma(x, y) - still.luma(x, y)).abs())
            .sum()
    };
    let (e_moving, e_camera) = (err(&moving), err(&camera_only));
    eprintln!("taa error against the still square: velocity {e_moving}, camera only {e_camera}");
    assert!(
        e_camera > 1000.0,
        "premise: reprojected by the camera alone, the moving square visibly \
         trails: {e_camera}"
    );
    assert!(
        e_moving < e_camera * 0.6,
        "with its velocity, the moving square converges much as a still one \
         does: error {e_moving}, camera-only {e_camera}"
    );
}

/// The fixture with the square drawn either by the mesh pipeline or by a
/// custom shader of the same colour, the camera looking at `look_x`.
fn regular_or_custom(h: &mut Harness, cube: u64, custom: bool, look_x: f32) -> Scene {
    let shader = h.constant_colour_shader([0.0, 0.8, 0.0], "mv_fallback");
    let square = if custom {
        square_at(cube, 0.0).shader(&shader)
    } else {
        square_at(cube, 0.0)
    };
    Scene {
        look_at: Vec3::new(look_x, 0.0, 0.0),
        ..scene(vec![backdrop(cube), square])
    }
}

/// The square drawn by a custom shader writes no velocity, and the regular
/// one, identical on screen, writes zero. Both are still, so the camera
/// reprojection TAA falls back to for the first is exactly the history the
/// velocity finds for the second: converged, the two frames are the same.
/// Without the fallback the custom square would get no history at all.
#[test]
fn taa_reprojects_by_the_camera_where_no_velocity_was_written() {
    let mut h = Harness::new();
    let cube = h.cube();
    let regular = regular_or_custom(&mut h, cube, false, 0.0);
    let custom = regular_or_custom(&mut h, cube, true, 0.0);
    let single = h.render(&regular);
    assert!(
        !h.render(&custom).differs_from(&single),
        "premise: the two squares look the same"
    );
    let taa = |s: Scene| Scene {
        taa: Some(bsengine_core::Taa::default()),
        ..s
    };
    let converged_regular = h.render_converged(&taa(regular), 16);
    let converged_custom = h.render_converged(&taa(custom), 16);
    assert!(
        converged_regular.max_channel_diff(&single) > 20,
        "premise: TAA visibly smooths the edges"
    );
    assert!(
        converged_custom.max_channel_diff(&converged_regular) <= 2,
        "the custom-shaded square converges as the regular one does: {}",
        converged_custom.describe()
    );
}

/// Motion blur likewise: under a turning camera the custom-shaded square,
/// with no velocity, streaks by the camera reprojection exactly as far as
/// the regular one does by its velocity.
#[test]
fn motion_blur_reprojects_by_the_camera_where_no_velocity_was_written() {
    let mut h = Harness::new();
    let cube = h.cube();
    let blur = |s: Scene| Scene {
        motion_blur: Some(MotionBlur {
            intensity: 1.0,
            max_blur: 1.0,
            ..MotionBlur::default()
        }),
        ..s
    };
    let mut streak = |custom: bool| {
        let from = blur(regular_or_custom(&mut h, cube, custom, 0.0));
        let to = blur(regular_or_custom(&mut h, cube, custom, 0.5));
        h.render_moving(&from, &to)
    };
    let regular = streak(false);
    let custom = streak(true);
    let y = HEIGHT / 2;
    assert!(
        longest_mixed_run((0..WIDTH).map(|x| regular.at(x, y))) >= 3,
        "premise: the turn streaks the regular square"
    );
    assert!(
        custom.max_channel_diff(&regular) <= 2,
        "the custom-shaded square streaks as the regular one does: {}",
        custom.describe()
    );
}

/// The square as a skinned mesh standing still at the origin: whatever
/// moves it is the pose -- the one joint every vertex follows -- not its model
/// matrix. The joint moves in the mesh's own space, which `square_at`
/// scales by 6 in x, so a joint shift of 0.1 is the 0.6 the plain square
/// moves in `a_moving_object_writes_its_own_motion`.
fn skinned_square(h: &mut Harness) -> (u64, Draw) {
    let skinned = h.skinned_cube(1);
    (skinned, square_at(skinned, 0.0))
}

fn joint_at(x: f32) -> [Mat4; 1] {
    [Mat4::from_translation(Vec3::new(x, 0.0, 0.0))]
}

/// A skinned mesh whose bones move writes that motion, exactly as an entity
/// that moved as far does. It used to write only its model matrix's motion
/// -- none here -- so a walking character's swinging limbs were still to TAA
/// and to motion blur: smeared by one, left sharp by the other.
#[test]
fn a_skinned_mesh_writes_the_motion_of_its_pose() {
    let mut h = Harness::new();
    let cube = h.cube();
    // The reference: the plain square, moved by its model matrix from 0.3
    // to 0.6.
    h.render_moving(
        &scene(vec![backdrop(cube), square_at(cube, 0.3)]),
        &scene(vec![backdrop(cube), moved(cube, 0.3, 0.6)]),
    );
    let reference = h.velocity();

    // The pose moves twice running -- 0, then 0.05 (0.3 in the world), then
    // 0.1 -- and the second move is the one measured: the previous frame has
    // to be the 0.05 pose, copied before the dispatch that overwrote it. A
    // single move from a first pose would read right with no such copy at
    // all, since the first pose's own copy already put it there.
    let (skinned, draw) = skinned_square(&mut h);
    h.skin(skinned, &joint_at(0.0));
    h.skin(skinned, &joint_at(0.05));
    let s = scene(vec![backdrop(cube), draw]);
    let after = h.render_moving_with(
        &s,
        |h| {
            h.skin(skinned, &joint_at(0.1));
        },
        &s,
    );
    let v = h.velocity();

    let (left, right) = square_span(&after);
    let (x, y) = ((left + right) / 2, HEIGHT / 2);
    let [rx, ry] = at(&reference, x, y);
    assert!(
        rx * WIDTH as f32 >= 1.0,
        "premise: the reference square moved on screen: {} px",
        rx * WIDTH as f32
    );
    let [vx, vy] = at(&v, x, y);
    assert!(
        (vx - rx).abs() < 1e-3 && (vy - ry).abs() < 1e-3,
        "the pose's motion is the same velocity as the entity's: {vx}, {vy} against {rx}, {ry}"
    );
    let [bx, by] = at(&v, 5, 5);
    assert!(
        bx.abs() < 1e-4 && by.abs() < 1e-4,
        "the still backdrop has none: {bx}, {by}"
    );
}

/// A pose that held -- the skinning system ran, nothing posed this mesh --
/// has no motion. The previous frame is then the current one; a mesh that
/// kept its last *moving* frame as "previous" would smear forever after its
/// animation stopped.
#[test]
fn a_skinned_mesh_whose_pose_held_has_no_motion() {
    let mut h = Harness::new();
    let cube = h.cube();
    let (skinned, draw) = skinned_square(&mut h);
    h.skin(skinned, &joint_at(0.0));
    h.skin(skinned, &joint_at(0.1));
    let s = scene(vec![backdrop(cube), draw]);
    let after = h.render_moving_with(&s, |h| h.flush_skinning(), &s);
    let v = h.velocity();
    let (left, right) = square_span(&after);
    let [vx, vy] = at(&v, (left + right) / 2, HEIGHT / 2);
    assert!(
        vx.abs() < 1e-4 && vy.abs() < 1e-4,
        "a held pose is a still mesh: {vx}, {vy}"
    );
}

/// A skinned mesh's first pose has no previous frame: the rest pose before it
/// was never on screen, so jumping from it is not motion. Without this every
/// character smeared on the frame it appeared, by the distance from its bind
/// pose to its first animation frame.
#[test]
fn a_skinned_meshs_first_pose_has_no_motion() {
    let mut h = Harness::new();
    let cube = h.cube();
    let (skinned, draw) = skinned_square(&mut h);
    // The frame before has no square: the character appears already posed,
    // as one does when the skinning system runs before its first draw.
    let before = scene(vec![backdrop(cube)]);
    let s = scene(vec![backdrop(cube), draw]);
    let after = h.render_moving_with(
        &before,
        |h| {
            h.skin(skinned, &joint_at(0.1));
        },
        &s,
    );
    let v = h.velocity();
    let (left, right) = square_span(&after);
    let [vx, vy] = at(&v, (left + right) / 2, HEIGHT / 2);
    assert!(
        vx.abs() < 1e-4 && vy.abs() < 1e-4,
        "the first pose is where the mesh starts, not a move: {vx}, {vy}"
    );
}
