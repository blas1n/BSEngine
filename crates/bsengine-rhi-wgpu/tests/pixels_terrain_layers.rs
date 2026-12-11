//! A terrain's layers as texture arrays (`terrain_layers`): each kind of
//! layer texture is copied into one array the shader indexes by layer,
//! instead of a binding per layer, which had the terrain at fifteen of
//! WebGPU's sixteen textures.
//!
//! The arrays are copies, so what these tests hold them to is what a copy can
//! get wrong: a layer landing in another layer's slot, one of the two ways of
//! filling an array drawing something the other does not, a copy that is not
//! redone when its source changes -- or is redone every frame -- and a copy
//! kept after nothing draws it.

mod common;

use bsengine_core::{
    AmbientOcclusion, Bloom, TextureCompression, TextureImportSettings, ToneMap, ToneMappingMode,
};
use common::{Harness, Light, Pixels, Scene};
use glam::{Mat4, Vec3};

/// A `size` x `size` texture of one colour, with `settings`.
fn solid(h: &mut Harness, size: u32, rgba: [u8; 4], settings: TextureImportSettings) -> u64 {
    let texels: Vec<u8> = (0..size * size).flat_map(|_| rgba).collect();
    h.texture_with(settings, size, size, &texels)
}

/// Four clearly different layer colours.
const COLOURS: [[u8; 4]; 4] = [
    [200, 40, 40, 255],
    [40, 200, 40, 255],
    [40, 40, 200, 255],
    [200, 200, 40, 255],
];

/// A weight texture putting all of the chunk on `layer`.
fn all_on(h: &mut Harness, layer: usize) -> u64 {
    let mut rgba = [0u8; 4];
    rgba[layer] = 255;
    h.two_colour_texture(rgba, rgba)
}

/// A flat chunk filling the view, lit plainly from above.
fn render(h: &mut Harness, layers: [u64; 4], weight: u64) -> Pixels {
    let cube = h.cube();
    h.render(&Scene {
        terrain: vec![bsengine_rhi_wgpu::TerrainDrawCall::new(
            cube,
            Mat4::from_scale(Vec3::new(20.0, 1.0, 20.0)),
            layers,
            weight,
        )],
        camera_pos: Vec3::new(0.0, 6.5, 0.01),
        look_at: Vec3::new(0.0, 0.5, 0.0),
        ..Scene::default()
    })
}

/// The centre pixel with all of the chunk on each layer in turn.
fn each_layer(h: &mut Harness, layers: [u64; 4]) -> [[u8; 4]; 4] {
    std::array::from_fn(|l| {
        let weight = all_on(h, l);
        render(h, layers, weight).centre()
    })
}

/// Each layer shows its own texture, whichever way its array was filled:
/// copied, when the four layer textures share a format, size and level count,
/// or drawn, when they do not. Solid colours, so a layer drawn at another
/// size reads the same as one copied as it is, and any difference between the
/// two is a layer in the wrong slot or a fill that did not land.
#[test]
fn each_layer_shows_its_own_texture_copied_or_drawn() {
    let mut h = Harness::new();
    let settings = TextureImportSettings::default();
    let same_shape = COLOURS.map(|c| solid(&mut h, 8, c, settings));
    let sizes = [8, 4, 16, 2];
    let mixed: [u64; 4] = std::array::from_fn(|l| solid(&mut h, sizes[l], COLOURS[l], settings));

    let before = h.surface().terrain_layer_array_stats();
    let copied = each_layer(&mut h, same_shape);
    let after_copied = h.surface().terrain_layer_array_stats();
    let drawn = each_layer(&mut h, mixed);
    let after_drawn = h.surface().terrain_layer_array_stats();

    for a in 0..4 {
        for b in a + 1..4 {
            assert_ne!(
                copied[a], copied[b],
                "premise: layers {a} and {b} look different: {copied:?}"
            );
        }
    }
    // The colour array once, and the (empty) normal-map array once: four
    // frames with the same layers fill neither again.
    assert_eq!(
        (
            after_copied.copied - before.copied,
            after_copied.drawn - before.drawn
        ),
        (1, 1),
        "premise: one shape copies the colours; the normal maps, none, are drawn"
    );
    // The normal maps are the same four `None`s, so the same array.
    assert_eq!(
        (
            after_drawn.copied - after_copied.copied,
            after_drawn.drawn - after_copied.drawn
        ),
        (0, 1),
        "premise: four sizes draw the colours"
    );
    assert_eq!(
        copied, drawn,
        "a layer reads the same whether its array was copied or drawn"
    );
}

/// A block-compressed layer is copied as it is -- still compressed -- block
/// for block, down to the mip levels smaller than a block, whose copy is the
/// whole padded block.
#[test]
fn compressed_layers_are_copied_compressed() {
    let mut h = Harness::new();
    if !h.bc_supported() {
        eprintln!("skipped: this adapter does not sample BC textures");
        return;
    }
    let bc1 = TextureImportSettings {
        compression: TextureCompression::Bc1,
        ..Default::default()
    };
    let plain = COLOURS.map(|c| solid(&mut h, 8, c, TextureImportSettings::default()));
    let compressed = COLOURS.map(|c| solid(&mut h, 8, c, bc1));
    let (format, levels) = h.gpu_shape(compressed[0]).unwrap();
    assert!(
        format.is_compressed() && levels == 4,
        "premise: 8x8 with every level down to 1x1, compressed: {format:?}, {levels} levels"
    );

    let reference = each_layer(&mut h, plain);
    let before = h.surface().terrain_layer_array_stats();
    let from_compressed = each_layer(&mut h, compressed);
    let after = h.surface().terrain_layer_array_stats();

    assert_eq!(
        after.copied - before.copied,
        1,
        "the compressed colours were copied"
    );
    for l in 0..4 {
        let off = (0..3)
            .map(|c| reference[l][c].abs_diff(from_compressed[l][c]))
            .max()
            .unwrap();
        // BC1 keeps a solid colour to its 5:6:5 endpoints.
        assert!(
            off <= 8,
            "layer {l}: {:?} compressed, {:?} not",
            from_compressed[l],
            reference[l]
        );
    }
}

/// A layer texture reloaded -- a new object behind the same id -- is copied
/// again the next frame, and the terrain shows it. The other side matters as
/// much: a frame in which nothing changed copies nothing, or the arrays would
/// be refilled every frame, which is what they are not for.
#[test]
fn a_reloaded_layer_is_copied_again_and_nothing_else_is() {
    let mut h = Harness::new();
    let settings = TextureImportSettings::default();
    let layers = COLOURS.map(|c| solid(&mut h, 8, c, settings));
    let weight = all_on(&mut h, 0);

    let first = render(&mut h, layers, weight);
    let settled = h.surface().terrain_layer_array_stats();
    let again = render(&mut h, layers, weight);
    let unchanged = h.surface().terrain_layer_array_stats();
    assert_eq!(
        unchanged, settled,
        "a frame with nothing changed fills nothing"
    );
    assert!(!again.differs_from(&first), "and draws the same");

    let texels: Vec<u8> = (0..64).flat_map(|_| COLOURS[2]).collect();
    assert!(h.replace_texture(layers[0], settings, 8, 8, &texels));
    let reloaded = render(&mut h, layers, weight);
    let after = h.surface().terrain_layer_array_stats();

    assert_eq!(
        after.copied - unchanged.copied,
        1,
        "the reloaded layer's array is copied again"
    );
    let blue = all_on(&mut h, 2);
    assert_eq!(
        reloaded.centre(),
        render(&mut h, layers, blue).centre(),
        "layer 0 now shows what was loaded into it"
    );
    assert_ne!(
        reloaded.centre(),
        first.centre(),
        "premise: what was loaded looks different"
    );
}

/// An array nothing draws any more is dropped: a terrain removed from the
/// scene leaves no copies of its layers on the GPU.
#[test]
fn arrays_no_terrain_draws_are_dropped() {
    let mut h = Harness::new();
    let layers = COLOURS.map(|c| solid(&mut h, 8, c, TextureImportSettings::default()));
    let weight = all_on(&mut h, 0);

    render(&mut h, layers, weight);
    assert_eq!(
        h.surface().terrain_layer_array_stats().live,
        2,
        "premise: a drawn terrain holds its colours and its normal maps"
    );
    h.render(&Scene::default());
    assert_eq!(h.surface().terrain_layer_array_stats().live, 0);
}

/// The centre row of a render, each pixel read as nearer the red end of the
/// row than the blue one: by its share of red, `r / (r + b)`, against the
/// halfway point between the row's least and most. Not `r > b`: the scene's
/// light is bluish, and a fully red texel comes out at about a third of a
/// fully blue one's brightness.
fn red_row(px: &Pixels) -> Vec<bool> {
    let y = px.height / 2;
    let share: Vec<f32> = (0..px.width)
        .map(|x| {
            let p = px.at(x, y);
            f32::from(p[0]) / (f32::from(p[0]) + f32::from(p[2])).max(1.0)
        })
        .collect();
    let lo = share.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = share.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    share.iter().map(|&q| q > (lo + hi) / 2.0).collect()
}

/// The lengths of the runs of one value in `row`, the two cut off by the
/// edges of the view left out.
fn inner_runs(row: &[bool]) -> Vec<usize> {
    let mut runs = Vec::new();
    let mut len = 1;
    for w in row.windows(2) {
        if w[0] == w[1] {
            len += 1;
        } else {
            runs.push(len);
            len = 1;
        }
    }
    runs.push(len);
    let n = runs.len();
    runs.into_iter().skip(1).take(n.saturating_sub(2)).collect()
}

/// A layer repeats every `TILE_SIZE` (2 m) over the whole terrain, not just
/// in the square at the world origin. The layer is a red texel and a blue
/// one, so each 2 m of ground is one red stripe and one blue one, and every
/// pair of stripes is one period, the same width across the view.
///
/// Before the layers had a repeating sampler of their own they were read
/// through the clamping one the weights need: past 2 m the layer was its
/// last texel, and the chunk below showed a red half and a blue half, one
/// change of colour across the whole view (measured: one; now a period of
/// 43-44 pixels, eight stripes between the two the edges cut).
#[test]
fn a_layer_repeats_every_two_metres_over_the_whole_terrain() {
    let mut h = Harness::new();
    let layer = h.two_colour_texture([220, 30, 30, 255], [30, 30, 220, 255]);
    let weight = all_on(&mut h, 0);
    let px = render(&mut h, [layer; 4], weight);
    let runs = inner_runs(&red_row(&px));
    // The view is about nine metres of the 20 m chunk: four periods and
    // more. Clamped, there is nothing between the two edge runs.
    assert!(
        runs.len() >= 6,
        "expected red and blue stripes across the view, got runs {runs:?}"
    );
    // One period throughout: a red stripe and the blue one beside it span
    // the same width wherever they are. (Their split is not even -- red's
    // share of a blend is not linear in what the eye sees -- but the sum
    // is the tile.) The camera looks straight down, so perspective
    // changes it by a pixel or so.
    let periods: Vec<usize> = runs.windows(2).map(|w| w[0] + w[1]).collect();
    let (lo, hi) = (
        *periods.iter().min().unwrap(),
        *periods.iter().max().unwrap(),
    );
    assert!(
        hi - lo <= 3,
        "every period should be one tile wide, got runs {runs:?}"
    );
}

/// The weights are still read clamped: at a chunk's edge they are the edge
/// texel's, not a blend with the texel on the far side. Weights of a left
/// half all on layer 0 (red) and a right half all on layer 1 (blue), read
/// just inside the chunk's left edge. Repeated, the texel there is a third
/// the far side's, and the ground a third blue.
#[test]
fn a_chunks_weights_do_not_wrap_at_its_edge() {
    let mut h = Harness::new();
    let settings = TextureImportSettings::default();
    let red = solid(&mut h, 8, [220, 30, 30, 255], settings);
    let blue = solid(&mut h, 8, [30, 30, 220, 255], settings);
    let weight = h.two_colour_texture([255, 0, 0, 0], [0, 255, 0, 0]);
    let cube = h.cube();
    let px = h.render(&Scene {
        terrain: vec![bsengine_rhi_wgpu::TerrainDrawCall::new(
            cube,
            Mat4::from_scale(Vec3::new(8.0, 1.0, 8.0)),
            [red, blue, red, red],
            weight,
        )],
        camera_pos: Vec3::new(0.0, 6.5, 0.01),
        look_at: Vec3::new(0.0, 0.5, 0.0),
        ..Scene::default()
    });
    // The chunk's columns: the ones not the clear colour.
    let y = px.height / 2;
    let background = px.at(0, y);
    let on_chunk: Vec<u32> = (0..px.width)
        .filter(|&x| px.at(x, y) != background)
        .collect();
    let (left, right) = (on_chunk[0], *on_chunk.last().unwrap());
    assert!(
        left > 0 && right < px.width - 1,
        "premise: both edges of the chunk are in view, got {left}..{right} of {}",
        px.width
    );
    // A twentieth of the chunk in from its left edge, where a repeated
    // sample would reach over to the right half's texel.
    let edge = px.at(left + (right - left) / 20, y);
    let middle_right = px.at(left + (right - left) * 3 / 4, y);
    assert!(
        middle_right[2] > middle_right[0] * 2,
        "premise: the right half is on the blue layer, got {middle_right:?}"
    );
    assert!(
        u32::from(edge[2]) * 5 < u32::from(edge[0]),
        "the left edge should be the left half's red alone, got {edge:?}"
    );
}

/// A two-texel map read as data (linear, as the terrain uploads normal and
/// ORM maps): `left` and `right`, a texel each.
fn data_map(h: &mut Harness, left: [u8; 4], right: [u8; 4]) -> u64 {
    h.texture_with(
        TextureImportSettings {
            srgb: false,
            mipmaps: false,
            ..Default::default()
        },
        2,
        1,
        &[left, right].concat(),
    )
}

/// The grey chunk of [`render`], all on layer 0 with `normals` and `orms`,
/// lit only by a sun from +x, 45 degrees up, with nothing between the
/// shading and the pixel.
fn render_mapped(h: &mut Harness, normals: Option<u64>, orms: Option<u64>) -> Pixels {
    let grey = h.two_colour_texture([150, 150, 150, 255], [150, 150, 150, 255]);
    let weight = all_on(h, 0);
    let cube = h.cube();
    h.render(&Scene {
        terrain: vec![bsengine_rhi_wgpu::TerrainDrawCall::new(
            cube,
            Mat4::from_scale(Vec3::new(20.0, 1.0, 20.0)),
            [grey; 4],
            weight,
        )
        .with_normals([normals, None, None, None])
        .with_orms([orms, None, None, None])],
        camera_pos: Vec3::new(0.0, 6.5, 0.01),
        look_at: Vec3::new(0.0, 0.5, 0.0),
        light: Light {
            direction: -(Vec3::X + Vec3::Y).normalize(),
            ambient: Vec3::ZERO,
            ..Light::default()
        },
        bloom: Some(Bloom::default().disabled()),
        ssao: Some(AmbientOcclusion::default().disabled()),
        tone_map: Some(ToneMap::new(ToneMappingMode::None)),
        ..Scene::default()
    })
}

/// [`inner_runs`] of the centre row by brightness: each pixel brighter or
/// not than halfway between the row's darkest and brightest.
fn bright_runs(px: &Pixels) -> Vec<usize> {
    let y = px.height / 2;
    let luma: Vec<f32> = (0..px.width)
        .map(|x| {
            let p = px.at(x, y);
            0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
        })
        .collect();
    let lo = luma.iter().copied().fold(f32::INFINITY, f32::min);
    let hi = luma.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    assert!(
        hi - lo > 20.0,
        "premise: the map makes the ground brighter and darker, got {lo}..{hi}"
    );
    inner_runs(
        &luma
            .iter()
            .map(|&l| l > (lo + hi) / 2.0)
            .collect::<Vec<_>>(),
    )
}

/// Every period of `runs` (a stripe and the next) one width, and enough of
/// them to say so: what [`a_layer_repeats_every_two_metres_over_the_whole_terrain`]
/// asserts of the colours.
fn assert_repeats(runs: &[usize], what: &str) {
    assert!(
        runs.len() >= 6,
        "{what}: expected stripes across the view, got runs {runs:?}"
    );
    let periods: Vec<usize> = runs.windows(2).map(|w| w[0] + w[1]).collect();
    let (lo, hi) = (
        *periods.iter().min().unwrap(),
        *periods.iter().max().unwrap(),
    );
    assert!(
        hi - lo <= 3,
        "{what}: every period should be one tile wide, got runs {runs:?}"
    );
}

/// The layers' normal maps repeat as their colours do: a map leaning toward
/// +x in one texel and -x in the other stripes the ground lit from +x,
/// bright and dark, every 2 m. Read through the clamping sampler they were
/// one lean past 2 m and the other before it.
#[test]
fn a_layer_normal_map_repeats_with_its_colours() {
    let mut h = Harness::new();
    let lean = |x: f32| {
        let n = Vec3::new(x, 0.0, 1.0).normalize();
        let enc = |c: f32| ((c * 0.5 + 0.5) * 255.0).round() as u8;
        [enc(n.x), enc(n.y), enc(n.z), 255]
    };
    let normals = data_map(&mut h, lean(0.6), lean(-0.6));
    let px = render_mapped(&mut h, Some(normals), None);
    assert_repeats(&bright_runs(&px), "normal map");
}

/// The layers' ORM maps, the same way: metallic in one texel and not in the
/// other stripes the diffuse light the side sun gives.
#[test]
fn a_layer_orm_map_repeats_with_its_colours() {
    let mut h = Harness::new();
    let orms = data_map(&mut h, [255, 230, 0, 255], [255, 230, 255, 255]);
    let px = render_mapped(&mut h, None, Some(orms));
    assert_repeats(&bright_runs(&px), "ORM map");
}
