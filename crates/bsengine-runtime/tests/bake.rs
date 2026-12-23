//! `bsengine-runtime --bake <dir>` end to end: the real binary, a real scene,
//! real files.
//!
//! The baker's arithmetic is `bsengine-bake`'s tests' business, against closed
//! forms. What only this file can prove is the chain around it: that the
//! scene's static entities -- and only those -- reach the baker with the
//! triangles the renderer draws, that their shadows land where their geometry
//! is, and that the files a scene load reads back are written where it looks.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway project, removed on drop.
struct Probe(PathBuf);

impl Drop for Probe {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn write(path: &Path, contents: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create directories");
    std::fs::write(path, contents).expect("write");
}

const STATIC: &str = r#"components: [("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]"#;

impl Probe {
    /// An 8 x 8 floor with a crate standing in its middle, both static; a
    /// ball beside them that is not; an overcast sky (the sun's ambient) and
    /// a sun. `extra` is appended to the entity list.
    fn create(extra: &str) -> Self {
        Self::create_with("Indirect", extra)
    }

    /// [`Self::create`] with the sun's `bake_mode`.
    fn create_with(sun_mode: &str, extra: &str) -> Self {
        Self::with_scene(
            sun_mode,
            &format!(
                r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), transform: Some((position: (0.0, 0.0, 0.0), scale: (8.0, 1.0, 8.0))), {STATIC}),
    EntityDescriptor(name: "Crate", primitive: Some(Cube), transform: Some((position: (0.0, 0.5, 0.0))), {STATIC}),
    EntityDescriptor(name: "Ball", primitive: Some(Sphere), transform: Some((position: (3.0, 0.5, 0.0)))),
    {extra}"#
            ),
        )
    }

    /// A camera, an overcast sky and a sun with `sun_mode`, then `entities`.
    fn with_scene(sun_mode: &str, entities: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bsengine-bake-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        write(
            &dir.join("project.toml"),
            "[project]\nname = \"Bake Probe\"\nentry_scene = \"assets/scenes/main.ron\"\n\n\
             [window]\nwidth = 64\nheight = 64\n",
        );
        write(
            &dir.join("assets/scenes/main.ron"),
            &format!(
                r#"SceneDescriptor(entities: [
    EntityDescriptor(name: "Camera", camera: true, transform: Some((position: (0.0, 6.0, 10.0))), look_at: Some((0.0, 0.0, 0.0))),
    EntityDescriptor(name: "Sun", directional_light: Some((direction: (-0.3, -1.0, -0.2), color: (1.0, 1.0, 1.0), ambient: (0.5, 0.5, 0.5), bake_mode: {sun_mode}))),
    {entities}
])
"#
            ),
        );
        Self(dir)
    }

    /// A one-colour sRGB PNG at `relative` in the project.
    fn solid_png(&self, relative: &str, rgb: [u8; 3]) {
        let path = self.0.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([rgb[0], rgb[1], rgb[2], 255]))
            .save(&path)
            .unwrap();
    }

    /// [`Self::lightmap_at`] averaged over a 3 x 3 grid across the middle
    /// of `entity`'s chart: a lightmap of 24 samples a texel is noisy one
    /// texel at a time.
    fn lightmap_mean(&self, entity: &str) -> [f32; 3] {
        let mut sum = glam::Vec3::ZERO;
        for u in [0.3, 0.5, 0.7] {
            for v in [0.3, 0.5, 0.7] {
                sum += glam::Vec3::from(self.lightmap_at(entity, u, v));
            }
        }
        (sum / 9.0).to_array()
    }

    /// The lightmap of `entity` at its uv2 `(u, v)`, decoded (`E / PI`).
    fn lightmap_at(&self, entity: &str, u: f32, v: f32) -> [f32; 3] {
        let data = self.data();
        let e = data.entries.iter().find(|e| e.entity == entity).unwrap();
        let img = image::open(self.0.join(&e.texture)).unwrap().to_rgba8();
        let [sx, sy, ox, oy] = e.scale_offset;
        let (w, h) = img.dimensions();
        let p = img.get_pixel(
            (((ox + u * sx) * w as f32) as u32).min(w - 1),
            (((oy + v * sy) * h as f32) as u32).min(h - 1),
        );
        bsengine_bake::decode_rgbm([p[0], p[1], p[2], p[3]], bsengine_core::LIGHTMAP_RGBM_RANGE)
            .to_array()
    }

    fn bake(&self) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_bsengine-runtime"))
            .arg("--bake")
            .arg(&self.0)
            .args([
                "--samples",
                "24",
                "--bounces",
                "1",
                "--texels-per-unit",
                "8",
            ])
            .output()
            .expect("the runtime binary runs")
    }

    /// [`Self::bake`] on a named backend, with the `--json` report parsed.
    fn bake_on(&self, backend: &str) -> (std::process::Output, serde_json::Value) {
        let out = Command::new(env!("CARGO_BIN_EXE_bsengine-runtime"))
            .arg("--bake")
            .arg(&self.0)
            .args([
                "--samples",
                "24",
                "--bounces",
                "1",
                "--texels-per-unit",
                "8",
                "--json",
                "--backend",
                backend,
            ])
            .output()
            .expect("the runtime binary runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last = stdout
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("");
        let report = serde_json::from_str(last.trim()).unwrap_or_else(|e| {
            panic!(
                "no JSON report ({e}): {stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out, report)
    }

    /// The floor's lightmap at its open corner and under the crate.
    fn floor_open_and_under(&self) -> (f32, f32) {
        let data = self.data();
        let floor = data.entries.iter().find(|e| e.entity == "Floor").unwrap();
        let img = image::open(self.0.join(&floor.texture)).unwrap().to_rgba8();
        let [sx, sy, ox, oy] = floor.scale_offset;
        let at = |u: f32, v: f32| texel(&img, ox + u * sx, oy + v * sy);
        (at(0.06, 0.06), at(0.5, 0.5))
    }

    fn data(&self) -> bsengine_scene::lightmaps::LightmapData {
        let text = std::fs::read_to_string(self.0.join("assets/scenes/main.lightmaps"))
            .expect("the bake wrote the data file beside the scene");
        ron::from_str(&text).expect("the data file parses")
    }
}

fn texel(img: &image::RgbaImage, u: f32, v: f32) -> f32 {
    let (w, h) = img.dimensions();
    let p = img.get_pixel(
        ((u * w as f32) as u32).min(w - 1),
        ((v * h as f32) as u32).min(h - 1),
    );
    bsengine_bake::decode_rgbm([p[0], p[1], p[2], p[3]], bsengine_core::LIGHTMAP_RGBM_RANGE).x
}

/// The static entities -- and only they -- are baked into an RGBM layer with a
/// linear sidecar, and the floor is dark where the crate stands on it and
/// open-sky bright at its edge: the crate's geometry reached the baker in the
/// right place.
#[test]
fn a_scene_bakes_its_static_entities_and_their_shadows() {
    let probe = Probe::create("");
    let out = probe.bake();
    assert!(
        out.status.success(),
        "bake failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let data = probe.data();
    let names: Vec<&str> = data.entries.iter().map(|e| e.entity.as_str()).collect();
    assert_eq!(
        names,
        ["Crate", "Floor"],
        "the static two, by name; not the ball"
    );
    assert_eq!(
        data.scene_fingerprint,
        bsengine_scene::lightmaps::fingerprint(
            &std::fs::read_to_string(probe.0.join("assets/scenes/main.ron")).unwrap()
        )
    );

    let floor = &data.entries[1];
    let layer = probe.0.join(&floor.texture);
    let meta = std::fs::read_to_string(format!("{}.meta", layer.display()))
        .expect("the layer has a sidecar");
    assert!(meta.contains("srgb: false"), "RGBM is linear: {meta}");
    let img = image::open(&layer).expect("the layer is a PNG").to_rgba8();

    // The floor's own uv2 spans its rectangle; its centre is under the crate
    // and its corner is open to the sky.
    let [sx, sy, ox, oy] = floor.scale_offset;
    let at = |u: f32, v: f32| texel(&img, ox + u * sx, oy + v * sy);
    let open = at(0.06, 0.06);
    let under = at(0.5, 0.5);
    assert!(
        open > 0.2,
        "premise: an open corner of the floor sees the sky: {open}"
    );
    assert!(
        under < open * 0.5,
        "under the crate the floor is shadowed: {under} vs {open}"
    );
}

/// `--backend gpu` and `--backend cpu` bake the same scene to the same light,
/// through the whole chain -- the scene gathered, traced, written -- and each
/// report says which ran. The sun is `Baked`, so the direct term and its
/// shadow under the crate are in both; the two agree within the noise of 24
/// samples. (Texel for texel against closed forms is `bsengine-bake`'s; what
/// this adds is that the runtime hands the GPU the same input.)
#[test]
fn the_gpu_and_cpu_backends_bake_the_same_light() {
    let probe = Probe::create_with("Baked", "");
    let mut seen = Vec::new();
    for backend in ["cpu", "gpu"] {
        let (out, report) = probe.bake_on(backend);
        assert!(
            out.status.success(),
            "--backend {backend}: {report}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            report["backend"], backend,
            "the report names the backend that ran"
        );
        seen.push(probe.floor_open_and_under());
    }
    let ((cpu_open, cpu_under), (gpu_open, gpu_under)) = (seen[0], seen[1]);
    assert!(
        gpu_open > 0.5 && gpu_under < gpu_open * 0.5,
        "premise: the GPU bake lit the open floor and shadowed under the crate: {gpu_open}, {gpu_under}"
    );
    assert!(
        (gpu_open - cpu_open).abs() < 0.05,
        "open: gpu {gpu_open} vs cpu {cpu_open}"
    );
    assert!(
        (gpu_under - cpu_under).abs() < 0.05,
        "under: gpu {gpu_under} vs cpu {cpu_under}"
    );
}

/// `auto` takes a hardware GPU when the machine has one and the CPU when it
/// has none or only a software rasteriser -- the same answer
/// `GpuBaker::new_hardware` gives this test, whichever machine it runs on.
#[test]
fn auto_bakes_on_a_hardware_gpu_when_there_is_one() {
    let expected = if bsengine_bake::GpuBaker::new_hardware().is_ok() {
        "gpu"
    } else {
        "cpu"
    };
    let probe = Probe::create("");
    let (out, report) = probe.bake_on("auto");
    assert!(out.status.success(), "{report}");
    assert_eq!(report["backend"], expected);
}

/// A backend that does not exist is refused, by name, and nothing is written.
#[test]
fn an_unknown_backend_is_refused() {
    let probe = Probe::create("");
    let (out, report) = probe.bake_on("vulkan");
    assert!(!out.status.success());
    let error = report["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("vulkan") && error.contains("cpu, gpu or auto"),
        "{error}"
    );
    assert!(!probe.0.join("assets/scenes/main.lightmaps").exists());
}

/// A bake of an unchanged scene is the same bytes, and keeps each layer's
/// identity: re-baking should not churn a project's history.
#[test]
fn baking_twice_writes_the_same_files() {
    let probe = Probe::create("");
    assert!(probe.bake().status.success());
    let layer = probe.0.join(&probe.data().entries[0].texture);
    let first = std::fs::read(&layer).unwrap();
    let first_meta = std::fs::read_to_string(format!("{}.meta", layer.display())).unwrap();
    assert!(probe.bake().status.success());
    assert_eq!(std::fs::read(&layer).unwrap(), first, "the same pixels");
    assert_eq!(
        std::fs::read_to_string(format!("{}.meta", layer.display())).unwrap(),
        first_meta,
        "the same identity and hash"
    );
}

/// Two static entities with one name cannot both be recorded by name: the
/// bake refuses, says which name, and writes nothing.
#[test]
fn duplicate_static_names_are_refused() {
    let probe = Probe::create(&format!(
        r#"EntityDescriptor(name: "Crate", primitive: Some(Cube), transform: Some((position: (2.0, 0.5, 2.0))), {STATIC}),"#
    ));
    let out = probe.bake();
    assert!(!out.status.success(), "a duplicate name must fail the bake");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Crate"), "the message names it: {stderr}");
    assert!(!probe.0.join("assets/scenes/main.lightmaps").exists());
}

/// A `Baked` sun's direct light is in the lightmap, an `Indirect` one's is
/// not: on the open floor the first stores the sky plus the sun's E / pi, the
/// second the sky alone (0.5, the ambient). The sun's cosine on the floor is
/// 1 / |(-0.3, -1, -0.2)| ~= 0.94, so the difference is about 0.94 / pi.
#[test]
fn a_baked_suns_direct_light_is_in_the_lightmap() {
    let open_floor = |probe: &Probe| {
        let out = probe.bake();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = probe.data();
        let floor = data.entries.iter().find(|e| e.entity == "Floor").unwrap();
        let img = image::open(probe.0.join(&floor.texture))
            .unwrap()
            .to_rgba8();
        let [sx, sy, ox, oy] = floor.scale_offset;
        texel(&img, ox + 0.06 * sx, oy + 0.06 * sy)
    };
    let indirect = open_floor(&Probe::create_with("Indirect", ""));
    let baked = open_floor(&Probe::create_with("Baked", ""));
    assert!(
        (indirect - 0.5).abs() < 0.05,
        "premise: the sky alone: {indirect}"
    );
    let sun = 1.0 / (0.3f32 * 0.3 + 1.0 + 0.2 * 0.2).sqrt() / std::f32::consts::PI;
    assert!(
        (baked - indirect - sun).abs() < 0.05,
        "the baked sun adds its E / pi ({sun}): {baked} vs {indirect}"
    );
}

/// Each layer's directions are written beside it as `lightmap_<n>_dir.png`,
/// linear like the layer, and the data names them per entry. What they hold
/// is where the light came from: on the open floor the sky alone arrives from
/// above, and a baked sun pulls the mean toward itself -- toward
/// `(0.3, 0.2)` in x/z, the reverse of its direction. (The direction's own
/// arithmetic is `bsengine-bake`'s; this is the runtime writing what it got.)
#[test]
fn a_bake_writes_where_each_texels_light_came_from() {
    let open_floor = |probe: &Probe| {
        let out = probe.bake();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = probe.data();
        let floor = data.entries.iter().find(|e| e.entity == "Floor").unwrap();
        assert_eq!(
            floor.direction,
            floor.texture.replace(".png", "_dir.png"),
            "the entry names its layer's directions"
        );
        let file = probe.0.join(&floor.direction);
        let meta = std::fs::read_to_string(format!("{}.meta", file.display()))
            .expect("the directions have a sidecar");
        assert!(
            meta.contains("srgb: false"),
            "directions are linear: {meta}"
        );
        let img = image::open(&file).expect("a PNG").to_rgba8();
        let (w, h) = img.dimensions();
        let [sx, sy, ox, oy] = floor.scale_offset;
        let p = img.get_pixel(
            (((ox + 0.06 * sx) * w as f32) as u32).min(w - 1),
            (((oy + 0.06 * sy) * h as f32) as u32).min(h - 1),
        );
        bsengine_bake::decode_direction([p[0], p[1], p[2], p[3]])
    };
    let sky = open_floor(&Probe::create_with("Indirect", ""));
    let baked = open_floor(&Probe::create_with("Baked", ""));
    assert!(
        sky.y > 0.3 && sky.length() < 1.02,
        "premise: the sky's light comes from above, and a mean is no longer than 1: {sky}"
    );
    let toward_sun = (baked - sky).x * 0.3 + (baked - sky).z * 0.2;
    assert!(
        toward_sun > 0.02,
        "the baked sun pulls the mean toward itself: {baked} vs {sky}"
    );
}

/// An adaptive volume baked `Once`, over the probe scene's floor and crate.
const ADAPTIVE_VOLUME: &str = r#"EntityDescriptor(name: "Probes", transform: Some((position: (0.0, 2.0, 0.0))), components: [("bsengine_core::light_probe::LightProbeVolume", "(half_extents: (3.0, 3.0, 3.0), placement: Adaptive, update: Once, min_probe_spacing: 0.3, max_probe_spacing: 1.5)")]),"#;

/// A scene with an adaptive volume baked `Once` gets its probes baked with
/// its lightmaps: `probes.bin` beside the layers, named for the volume in the
/// scene's data, reading back as a layout cut around the crate and floor. And
/// they hold the scene's light: a probe at the volume's top, nothing above it
/// but the overcast sky (0.5), receives that sky facing up -- within L2's
/// ringing of the floor's step below.
#[test]
fn an_adaptive_volume_is_baked_with_the_lightmaps() {
    let probe = Probe::create(ADAPTIVE_VOLUME);
    let out = probe.bake();
    assert!(
        out.status.success(),
        "bake failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let data = probe.data();
    let entry = data.probes.expect("the data names the baked probes");
    assert_eq!(entry.volume, "Probes");
    assert_eq!(entry.file, "assets/lightmaps/main/probes.bin");
    let bytes = std::fs::read(probe.0.join(&entry.file)).expect("the probes were written");
    let baked = bsengine_bake::probe_bake::decode(&bytes).expect("and read back");
    assert_eq!(baked.probes.len(), baked.layout.probes.len());
    assert!(
        baked.layout.bricks.iter().any(|b| b.level == 1),
        "premise: the crate and floor refined the bricks near them"
    );
    assert!(
        baked.layout.bricks.iter().any(|b| b.level == 0),
        "and open air stays coarse"
    );
    let top = baked
        .layout
        .probes
        .iter()
        .position(|p| (p.position.y - 5.0).abs() < 1e-3 && p.position.x.abs() < 1e-3)
        .expect("a probe at the volume's top, over the crate");
    let sh = baked.probes[top].sh;
    // E / PI facing up, the cosine lobe's band factors as shading has them.
    use std::f32::consts::{FRAC_PI_4, PI};
    let up = (sh[0] * (0.282_095 * PI)
        + sh[1] * (0.488_603 * 2.0 * PI / 3.0)
        + sh[6] * (0.315_392 * 2.0 * FRAC_PI_4))
        / PI;
    assert!((up.x - 0.5).abs() < 0.05, "the sky above the volume: {up}");

    // Without the volume, a re-bake removes them: no stale probes to ship.
    let scene = probe.0.join("assets/scenes/main.ron");
    let text = std::fs::read_to_string(&scene).unwrap();
    std::fs::write(&scene, text.replace(ADAPTIVE_VOLUME, "")).unwrap();
    assert!(probe.bake().status.success());
    assert!(probe.data().probes.is_none());
    assert!(
        !probe.0.join(&entry.file).exists(),
        "the old probes are gone"
    );
}

/// A grid volume, or a realtime one, bakes no probes: the raster bake and the
/// update are theirs.
#[test]
fn only_an_adaptive_volume_baked_once_bakes_probes() {
    for volume in [
        ADAPTIVE_VOLUME.replace("placement: Adaptive, ", ""),
        ADAPTIVE_VOLUME.replace("update: Once", "update: Realtime"),
    ] {
        let probe = Probe::create(&volume);
        assert!(probe.bake().status.success());
        assert!(probe.data().probes.is_none(), "{volume}");
    }
}

/// A baked scene's lightmaps ship with it: a packaged build (both a loose
/// copy and a single archive) carries the data file and every layer it
/// names, each with the sidecar that says it is linear -- without which the
/// layer would load as an sRGB colour and every texel would decode wrong.
/// Nothing in the scene names any of them, which is why this can break.
#[test]
fn a_package_carries_the_scenes_lightmaps() {
    let probe = Probe::create("");
    assert!(probe.bake().status.success());
    let layer = probe.data().entries[0].texture.clone();
    let package = |mode: &str| {
        let out = probe.0.join(format!("build-{mode}"));
        let status = Command::new(env!("CARGO_BIN_EXE_bsengine-runtime"))
            .arg("--package")
            .arg(&probe.0)
            .arg("--out")
            .arg(&out)
            .arg("--mode")
            .arg(mode)
            .status()
            .expect("run --package");
        assert!(status.success(), "packaging as {mode} failed");
        out
    };

    let direction = probe.data().entries[0].direction.clone();
    assert!(!direction.is_empty(), "premise: the bake is directional");

    let loose = package("loose");
    for file in [
        "assets/scenes/main.lightmaps",
        layer.as_str(),
        &format!("{layer}.meta"),
        direction.as_str(),
        &format!("{direction}.meta"),
    ] {
        assert!(loose.join(file).is_file(), "the loose build has {file}");
    }

    let pak = package("pak");
    let archive = bsengine_asset::pak::Pak::open(pak.join(bsengine_asset::cook::PAK_FILE_NAME))
        .expect("the archive opens");
    for file in [
        "assets/scenes/main.lightmaps",
        layer.as_str(),
        direction.as_str(),
    ] {
        assert!(archive.get(file).is_some(), "the archive has {file}");
    }
    let meta = archive
        .get(&format!("{layer}.meta"))
        .expect("the layer's sidecar is archived");
    assert!(
        String::from_utf8_lossy(meta).contains("srgb: false"),
        "and it still says linear"
    );
}

/// A board 2 x 2, static, facing down at `y`: its lightmap is what is under it.
fn plate(y: f32) -> String {
    format!(
        r#"EntityDescriptor(name: "Plate", primitive: Some(Plane), transform: Some((position: (0.0, {y}, 0.0), rotation: (1.0, 0.0, 0.0, 0.0), scale: (2.0, 1.0, 2.0))), {STATIC}),"#
    )
}

fn assert_baked(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "bake failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A terrain takes part in the bake: it is not baked (no lightmap entry --
/// the probes light it), but what is baked sees it. A board facing down
/// over a red terrain stores the terrain's red; with no ground in the bake
/// it would store the overcast sky below it, grey. The adaptive volume over
/// it bakes red from below likewise.
///
/// The layer's normal map is the premise of the wait: the terrain asks for
/// it only once its layers are up, so its chunks spawn on frame 3 -- past
/// the two frames the bake runs after the meshes are in. Without it they
/// come on frame 2 and the bake would see them without waiting.
#[test]
fn a_terrain_shades_the_lightmaps_and_the_baked_probes_over_it() {
    let probe = Probe::with_scene(
        "Indirect",
        &format!(
            r#"{plate}
    EntityDescriptor(name: "Ground", transform: Some((position: (-20.0, 0.0, -20.0))), components: [("bsengine_scene::types::Terrain", "(heightmap_path: \"assets/terrain/flat.png\", chunk_count: (1, 1), chunk_size: 40.0, height_scale: 1.0, layer0_texture_path: \"assets/terrain/red.png\", layer1_texture_path: \"assets/terrain/red.png\", layer2_texture_path: \"assets/terrain/red.png\", layer3_texture_path: \"assets/terrain/red.png\", splatmap_path: None, layer0_normal_path: Some(\"assets/terrain/flat_normal.png\"))")]),
    EntityDescriptor(name: "Probes", transform: Some((position: (0.0, 3.0, 0.0))), components: [("bsengine_core::light_probe::LightProbeVolume", "(half_extents: (3.0, 3.0, 3.0), placement: Adaptive, update: Once, min_probe_spacing: 0.5, max_probe_spacing: 1.5)")]),"#,
            plate = plate(1.0)
        ),
    );
    probe.solid_png("assets/terrain/red.png", [255, 0, 0]);
    probe.solid_png("assets/terrain/flat_normal.png", [128, 128, 255]);
    image::ImageBuffer::<image::Luma<u16>, _>::from_pixel(9, 9, image::Luma([0u16]))
        .save(probe.0.join("assets/terrain/flat.png"))
        .unwrap();
    assert_baked(&probe.bake());

    let data = probe.data();
    let names: Vec<&str> = data.entries.iter().map(|e| e.entity.as_str()).collect();
    assert_eq!(names, ["Plate"], "the terrain has no lightmap of its own");
    // `r` only says the board is lit at all: the CPU baker (CI's Ubuntu,
    // with no hardware GPU) reads 0.1875 here and a GPU 0.24 -- 24
    // samples, in RGBM steps that coarse. The ground's colour is `g`.
    let [r, g, _] = probe.lightmap_at("Plate", 0.5, 0.5);
    assert!(
        r > 0.1 && g < 0.1 * r,
        "under the board is the red ground, not the grey sky: ({r}, {g})"
    );

    let entry = data.probes.expect("the volume's probes were baked");
    let bytes = std::fs::read(probe.0.join(&entry.file)).unwrap();
    let baked = bsengine_bake::probe_bake::decode(&bytes).unwrap();
    // E / PI facing down, as `an_adaptive_volume_is_baked_with_the_lightmaps`
    // has it facing up, for the probes clear of the board.
    use std::f32::consts::{FRAC_PI_4, PI};
    let downs: Vec<glam::Vec3> = baked
        .layout
        .probes
        .iter()
        .zip(&baked.probes)
        .filter(|(p, _)| p.position.x.abs().max(p.position.z.abs()) > 1.5 && p.position.y > 0.4)
        .map(|(_, b)| {
            let sh = b.sh;
            (sh[0] * (0.282_095 * PI) - sh[1] * (0.488_603 * 2.0 * PI / 3.0)
                + sh[6] * (0.315_392 * 2.0 * FRAC_PI_4))
                / PI
        })
        .collect();
    assert!(
        downs.len() > 8,
        "premise: probes clear of the board: {}",
        downs.len()
    );
    let mean = downs.iter().sum::<glam::Vec3>() / downs.len() as f32;
    // Not pure red: three SH bands cannot hold a hemisphere's sharp edge,
    // and some of the grey sky above rings into "down" (about a fifth).
    // With no ground it would be the sky's grey, green as red.
    assert!(
        mean.x > 0.2 && mean.y < 0.3 * mean.x,
        "the probes see the red ground below them: {mean}"
    );
}

/// A static terrain is baked: one lightmap entry under the `Terrain`'s name,
/// the rectangle all its chunks share, each chunk's `uv2` its place on the
/// whole terrain. A crate floating over the right-hand chunk shades the
/// baked sun's light where its shadow falls on that chunk -- found at the
/// terrain-wide `uv2` of the ground under it, so a chunk that baked into
/// its own `[0,1]²` (or the left chunk's place) would read lit there --
/// while open ground on both chunks reads lit, so both were baked.
#[test]
fn a_static_terrain_is_baked_into_one_rectangle_its_chunks_share() {
    // Two chunks of 4 x 4 texels, 10 units each: the terrain spans x -10..10
    // and z -5..5, so `uv2` is ((x + 10) / 20, (z + 5) / 10).
    let probe = Probe::with_scene(
        "Baked",
        &format!(
            r#"EntityDescriptor(name: "Ground", transform: Some((position: (-10.0, 0.0, -5.0))), components: [("bsengine_scene::types::Terrain", "(heightmap_path: \"assets/terrain/flat.png\", chunk_count: (2, 1), chunk_size: 10.0, height_scale: 1.0, layer0_texture_path: \"assets/terrain/grey.png\", layer1_texture_path: \"assets/terrain/grey.png\", layer2_texture_path: \"assets/terrain/grey.png\", layer3_texture_path: \"assets/terrain/grey.png\", splatmap_path: None)"), ("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]),
    EntityDescriptor(name: "Crate", primitive: Some(Cube), transform: Some((position: (5.0, 1.5, 0.0))), {STATIC}),"#
        ),
    );
    probe.solid_png("assets/terrain/grey.png", [180, 180, 180]);
    image::ImageBuffer::<image::Luma<u16>, _>::from_pixel(8, 4, image::Luma([0u16]))
        .save(probe.0.join("assets/terrain/flat.png"))
        .unwrap();
    // Both backends: CI's Ubuntu bakes on the CPU, and the GPU's reading of
    // the same texel has differed from it before.
    for backend in ["cpu", "gpu"] {
        let (out, report) = probe.bake_on(backend);
        assert!(
            out.status.success(),
            "--backend {backend}: {report}
{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let data = probe.data();
        let mut names: Vec<&str> = data.entries.iter().map(|e| e.entity.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            ["Crate", "Ground"],
            "{backend}: the terrain has its own entry"
        );

        let ground =
            |x: f32, z: f32| probe.lightmap_at("Ground", (x + 10.0) / 20.0, (z + 5.0) / 10.0)[0];
        // The sun comes down along (-0.3, -1, -0.2): the crate's centre, 1.5
        // up, falls on the ground at (5 - 0.45, 0, -0.3).
        let shadow = ground(4.55, -0.3);
        let (open_right, open_left) = (ground(8.0, -3.0), ground(-5.0, 0.0));
        assert!(
            open_right > 0.3 && open_left > 0.3,
            "{backend}: premise: the open ground of both chunks has the baked sun:              {open_right}, {open_left}"
        );
        // The sun's share of the open ground is `cos / PI`, about 0.3 (the
        // overcast sky is the rest): in the shadow most of it is gone.
        assert!(
            open_right - shadow > 0.2,
            "{backend}: the crate's shadow is on the right-hand chunk where it falls:              {shadow} vs {open_right}"
        );
    }
}

/// A static entity's texture reaches the bake: a board over a red-textured
/// floor stores red, where a white floor would give as much green. (The
/// floor's mesh is there on the first frame and its texture a frame later,
/// inside the two frames the bake runs after its wait -- which is why
/// waiting for the texture too is not something this test can see.)
#[test]
fn a_static_entitys_texture_reaches_the_bake() {
    let probe = Probe::with_scene(
        "Indirect",
        &format!(
            r#"{plate}
    EntityDescriptor(name: "Floor", primitive: Some(Plane), texture: Some("assets/red.png"), transform: Some((scale: (8.0, 1.0, 8.0))), {STATIC}),"#,
            plate = plate(0.5)
        ),
    );
    probe.solid_png("assets/red.png", [255, 0, 0]);
    assert_baked(&probe.bake());
    // Dim -- the board shades the floor under it -- but red: a white floor
    // would give as much green as red.
    let [r, g, _] = probe.lightmap_at("Plate", 0.5, 0.5);
    assert!(
        r > 0.02 && g < 0.15 * r,
        "under the board is the red floor, not a white one: ({r}, {g})"
    );
}

/// A board facing down, named `name`, `size` across, at `(x, y, 0)`.
fn board(name: &str, x: f32, y: f32, size: f32) -> String {
    format!(
        r#"EntityDescriptor(name: "{name}", primitive: Some(Plane), transform: Some((position: ({x}, {y}, 0.0), rotation: (1.0, 0.0, 0.0, 0.0), scale: ({size}, 1.0, {size}))), {STATIC}),"#
    )
}

/// An sRGB PNG at `relative`, `width` x `height`, its left half `left` and
/// its right half `right` (RGBA).
fn halves_png(probe: &Probe, relative: &str, size: (u32, u32), left: [u8; 4], right: [u8; 4]) {
    let path = probe.0.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image::RgbaImage::from_fn(size.0, size.1, |x, _| {
        image::Rgba(if x < size.0 / 2 { left } else { right })
    })
    .save(&path)
    .unwrap();
}

/// `--bake` reads a surface's texture where each ray lands -- as an albedo
/// texture and as an emissive map: boards over the two halves of a floor
/// whose texture is red on one side and green on the other store each its
/// own half's colour. Before, the bake had the floor's mean, yellow under
/// both. The texture's left half is the floor's -x side (the plane's u runs
/// along x), so the board at x = -2 is the red one.
#[test]
fn the_bake_reads_a_texture_where_each_ray_lands() {
    let boards = format!(
        "{}\n    {}",
        board("Left", -2.0, 0.5, 1.0),
        board("Right", 2.0, 0.5, 1.0)
    );
    for glow in [false, true] {
        let floor = if glow {
            r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), transform: Some((scale: (8.0, 1.0, 8.0))), components: [("bsengine_core::material::Material", "(base_color: (0.0, 0.0, 0.0), emissive: (2.0, 2.0, 2.0), emissive_map: \"assets/stripes.png\")"), ("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]),"#
                .to_string()
        } else {
            format!(
                r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), texture: Some("assets/stripes.png"), transform: Some((scale: (8.0, 1.0, 8.0))), {STATIC}),"#
            )
        };
        let probe = Probe::with_scene("Indirect", &format!("{boards}\n    {floor}"));
        halves_png(
            &probe,
            "assets/stripes.png",
            (64, 64),
            [255, 0, 0, 255],
            [0, 255, 0, 255],
        );
        // Both backends: CI's runners bake on the CPU, a hardware GPU on
        // the GPU, and the two read the layers through different code.
        for backend in ["cpu", "gpu"] {
            let (out, _) = probe.bake_on(backend);
            assert_baked(&out);
            let [lr, lg, _] = probe.lightmap_mean("Left");
            let [rr, rg, _] = probe.lightmap_mean("Right");
            // Each its own half's colour, the other's a sliver: the sky's
            // grey, and the far half seen past 76 degrees. A mean colour
            // would give red and green alike. And at the factor's
            // strength, not the mean's: the floor's white albedo times the
            // texel, its emission of 2 times the texel -- a factor of the
            // texture's mean (half red, half green) times the texel would
            // be half as bright. Measured (cpu, gpu): lit 0.14, 0.16 / 0.15,
            // 0.17; glowing 1.94, 1.90 / 1.95, 1.93.
            let least = if glow { 1.5 } else { 0.11 };
            assert!(
                lr > least && lg < 0.35 * lr && rg > least && rr < 0.35 * rg,
                "{backend}, glow {glow}: the left board over red, the right over green: \
                 ({lr}, {lg}), ({rr}, {rg})\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// `--bake` lets light through a cutout's holes and nowhere else: a black
/// roof 1 m over the floor, its texture's alpha 0 on its -x half (the
/// plane's u runs along x) and its material clipping at 0.5, lets the sun
/// and the sky onto the floor's -x half and shades its +x half; uncut, it
/// shades both (premise). The whole chain: the material's cutoff into the
/// row (`gi_scene`), the row into each triangle (`push_row`), the texture's
/// alpha through the layer the bake reads back -- on both backends, which
/// read it through different code.
///
/// Measured (cpu, gpu): -x 0.78, 0.77 and +x 0.05, 0.11; uncut -x 0.04,
/// 0.02.
#[test]
fn the_bake_lets_light_through_a_cutouts_holes() {
    let roof = |cutoff: f32| {
        format!(
            r#"EntityDescriptor(name: "Roof", primitive: Some(Plane), texture: Some("assets/holes.png"), transform: Some((position: (0.0, 1.0, 0.0), rotation: (1.0, 0.0, 0.0, 0.0), scale: (8.0, 1.0, 8.0))), components: [("bsengine_core::material::Material", "(base_color: (0.0, 0.0, 0.0), alpha_cutoff: {cutoff:?})"), ("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]),"#
        )
    };
    let floor = format!(
        r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), transform: Some((scale: (8.0, 1.0, 8.0))), {STATIC}),"#
    );
    for cutoff in [0.5f32, 0.0] {
        let probe = Probe::with_scene("Baked", &format!("{floor}\n    {}", roof(cutoff)));
        halves_png(
            &probe,
            "assets/holes.png",
            (64, 64),
            [255, 255, 255, 0],
            [255, 255, 255, 255],
        );
        for backend in ["cpu", "gpu"] {
            let (out, _) = probe.bake_on(backend);
            assert_baked(&out);
            // The middle of each half of the floor, along v as well.
            let half = |u: f32| {
                [0.3f32, 0.5, 0.7]
                    .map(|v| probe.lightmap_at("Floor", u, v)[0])
                    .iter()
                    .sum::<f32>()
                    / 3.0
            };
            let (open, shaded) = (half(0.25), half(0.75));
            if cutoff > 0.0 {
                assert!(
                    open > 0.4 && shaded < 0.25 * open,
                    "{backend}: lit under the holes alone: {open}, {shaded}\n{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            } else {
                assert!(
                    open < 0.2,
                    "{backend}: premise: uncut, the roof shades the -x half too: {open}"
                );
            }
        }
    }
}

/// `--bake` lets light through the holes a lit custom shader cuts: the roof of
/// the test above with no texture, its `surface`'s alpha 0 over its -x half,
/// its material clipping at 0.5 -- and at an opacity of 0.4, which the shader
/// leaves out of its alpha, so a cutoff taken over the opacity (1.25) would
/// open the solid half too. On both backends.
#[test]
fn the_bake_lets_light_through_a_lit_shaders_holes() {
    let roof = r#"EntityDescriptor(name: "Roof", primitive: Some(Plane), transform: Some((position: (0.0, 1.0, 0.0), rotation: (1.0, 0.0, 0.0, 0.0), scale: (8.0, 1.0, 8.0))), components: [("bsengine_core::material::Material", "(base_color: (0.0, 0.0, 0.0), alpha_cutoff: 0.5, opacity: 0.4)"), ("bsengine_core::custom_shader::CustomShader", "(path: \"assets/shaders/holes.wgsl\")"), ("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]),"#;
    let floor = format!(
        r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), transform: Some((scale: (8.0, 1.0, 8.0))), {STATIC}),"#
    );
    let probe = Probe::with_scene("Baked", &format!("{floor}\n    {roof}"));
    write(
        &probe.0.join("assets/shaders/holes.wgsl"),
        "// bsengine: lit\n\
         fn surface(in: VertOut) -> Surface {\n\
         \x20   var s = material_surface(in);\n\
         \x20   s.alpha = select(0.0, 1.0, in.uv.x >= 0.5);\n\
         \x20   return s;\n\
         }\n",
    );
    for backend in ["cpu", "gpu"] {
        let (out, _) = probe.bake_on(backend);
        assert_baked(&out);
        let half = |u: f32| {
            [0.3f32, 0.5, 0.7]
                .map(|v| probe.lightmap_at("Floor", u, v)[0])
                .iter()
                .sum::<f32>()
                / 3.0
        };
        let (open, shaded) = (half(0.25), half(0.75));
        eprintln!("{backend}: open {open}, shaded {shaded}");
        assert!(
            open > 0.4 && shaded < 0.25 * open,
            "{backend}: lit under the holes alone: {open}, {shaded}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// `--bake` reads what a lit custom shader emits where each ray lands, as
/// bright as it is: a floor whose `surface` glows 3 red on its -x half and 3
/// green on its +x half lights the board over each with its own half's
/// colour, at well over the 1 an sRGB byte holds. Its `Material` glows blue
/// (and is black): a bake that read the material -- the shader not
/// compiled yet when it gathered, or its layer's emission not read -- would
/// store blue under both.
#[test]
fn the_bake_reads_a_lit_custom_shaders_emission() {
    let boards = format!(
        "{}\n    {}",
        board("Left", -2.0, 0.5, 1.0),
        board("Right", 2.0, 0.5, 1.0)
    );
    let floor = r#"EntityDescriptor(name: "Floor", primitive: Some(Plane), transform: Some((scale: (8.0, 1.0, 8.0))), components: [("bsengine_core::material::Material", "(base_color: (0.0, 0.0, 0.0), emissive: (0.0, 0.0, 2.0))"), ("bsengine_core::custom_shader::CustomShader", "(path: \"assets/shaders/glow.wgsl\")"), ("bsengine_core::lightmap_static::LightmapStatic", "(resolution_scale: 1.0)")]),"#;
    let probe = Probe::with_scene("Indirect", &format!("{boards}\n    {floor}"));
    write(
        &probe.0.join("assets/shaders/glow.wgsl"),
        "// bsengine: lit\n\
         fn surface(in: VertOut) -> Surface {\n\
         \x20   var s = material_surface(in);\n\
         \x20   s.emissive = select(vec3<f32>(3.0, 0.0, 0.0), vec3<f32>(0.0, 3.0, 0.0), \
         in.world_pos.x > 0.0);\n\
         \x20   return s;\n\
         }\n",
    );
    for backend in ["cpu", "gpu"] {
        let (out, _) = probe.bake_on(backend);
        assert_baked(&out);
        let [lr, lg, lb] = probe.lightmap_mean("Left");
        let [rr, rg, rb] = probe.lightmap_mean("Right");
        assert!(
            lr > 2.0 && lg < 0.35 * lr && rg > 2.0 && rr < 0.35 * rg,
            "{backend}: the left board over red, the right over green, past 1: \
             ({lr}, {lg}), ({rr}, {rg})\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            lb < 0.2 && rb < 0.2,
            "{backend}: not the material's blue: {lb}, {rb}"
        );
    }
}

/// A terrain's painted layers reach the bake where each ray lands: a
/// splatmap red on its left half and green on its right, a board over each
/// stores its own half's colour -- the chunk's mix drawn into its uvs, as
/// the realtime GI keeps it. Before, the chunk bounced one mean of its
/// layers by its mean weights, yellow under both.
///
/// The splatmap is the heightmap's size, a weight per height sample, as
/// the chunks read it: 9 x 9 over 40 m, its left four columns red and the
/// rest green, so the weights blend between x = -5 and 0 and the boards sit
/// clear of that at x = -10 and 10.
///
/// The boards have a grey texture of their own, which takes the first
/// layer, so the chunk's is the second: a bake that read every surface's
/// first layer would see grey ground.
///
/// The baked probes read it likewise: an adaptive volume across both
/// halves, its probes over the red half see red below them and over the
/// green half green.
#[test]
fn the_bake_reads_a_terrains_paint_where_each_ray_lands() {
    let grey = |board: String| {
        board.replace(
            "primitive: Some(Plane),",
            r#"primitive: Some(Plane), texture: Some("assets/grey.png"),"#,
        )
    };
    let probe = Probe::with_scene(
        "Indirect",
        &(format!(
            r#"{left}
    {right}
    EntityDescriptor(name: "Ground", transform: Some((position: (-20.0, 0.0, -20.0))), components: [("bsengine_scene::types::Terrain", "(heightmap_path: \"assets/terrain/flat.png\", chunk_count: (1, 1), chunk_size: 40.0, height_scale: 1.0, layer0_texture_path: \"assets/terrain/red.png\", layer1_texture_path: \"assets/terrain/green.png\", layer2_texture_path: \"assets/terrain/red.png\", layer3_texture_path: \"assets/terrain/red.png\", splatmap_path: Some(\"assets/terrain/splat.png\"))")]),"#,
            left = grey(board("Left", -10.0, 1.0, 2.0)),
            right = grey(board("Right", 10.0, 1.0, 2.0)),
        ) + r#"
    EntityDescriptor(name: "Probes", transform: Some((position: (0.0, 2.0, 6.0))), components: [("bsengine_core::light_probe::LightProbeVolume", "(half_extents: (14.0, 1.5, 2.0), placement: Adaptive, update: Once, min_probe_spacing: 2.0, max_probe_spacing: 4.0)")]),"#),
    );
    probe.solid_png("assets/grey.png", [128, 128, 128]);
    probe.solid_png("assets/terrain/red.png", [255, 0, 0]);
    probe.solid_png("assets/terrain/green.png", [0, 255, 0]);
    halves_png(
        &probe,
        "assets/terrain/splat.png",
        (9, 9),
        [255, 0, 0, 0],
        [0, 255, 0, 0],
    );
    image::ImageBuffer::<image::Luma<u16>, _>::from_pixel(9, 9, image::Luma([0u16]))
        .save(probe.0.join("assets/terrain/flat.png"))
        .unwrap();
    let out = probe.bake();
    assert_baked(&out);
    // Measured on a GPU: (0.22, 0.01) and (0, 0.11) at the boards'
    // centres; one mean mix gave (0.09, 0.14) and (0.05, 0.07).
    let [lr, lg, _] = probe.lightmap_mean("Left");
    let [rr, rg, _] = probe.lightmap_mean("Right");
    assert!(
        lr > 0.05 && lg < 0.35 * lr && rg > 0.05 && rr < 0.35 * rg,
        "the left board over the red paint, the right over the green: ({lr}, {lg}), ({rr}, \
         {rg})\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // E / PI facing down (as `a_terrain_shades_the_lightmaps_and_the_baked_
    // probes_over_it` has it), for the probes over each half -- the volume
    // lies beside the boards, clear of them.
    let entry = probe.data().probes.expect("the volume's probes were baked");
    let bytes = std::fs::read(probe.0.join(&entry.file)).unwrap();
    let baked = bsengine_bake::probe_bake::decode(&bytes).unwrap();
    use std::f32::consts::{FRAC_PI_4, PI};
    let down = |side: f32| {
        let downs: Vec<glam::Vec3> = baked
            .layout
            .probes
            .iter()
            .zip(&baked.probes)
            .filter(|(p, _)| p.position.x * side > 8.0)
            .map(|(_, b)| {
                let sh = b.sh;
                (sh[0] * (0.282_095 * PI) - sh[1] * (0.488_603 * 2.0 * PI / 3.0)
                    + sh[6] * (0.315_392 * 2.0 * FRAC_PI_4))
                    / PI
            })
            .collect();
        assert!(downs.len() > 2, "premise: probes over the half at {side}");
        downs.iter().sum::<glam::Vec3>() / downs.len() as f32
    };
    // Measured on a GPU: (0.31, 0.05, 0.05) and (0.05, 0.31, 0.05), of
    // 160 probes -- the grey a fifth, as SH rings the sky into "down".
    let (red, green) = (down(-1.0), down(1.0));
    assert!(
        red.x > 0.1 && red.y < 0.35 * red.x && green.y > 0.1 && green.x < 0.35 * green.y,
        "the probes over the red half see red below, over the green half green: {red}, {green}"
    );
}
