//! `bsengine-runtime --bake <project>`: bakes a scene's lightmaps.
//!
//! The scene is loaded exactly as `--test` loads it (`build_test_app`: the
//! real plugin stack, prefabs and glTF resolved, transforms propagated), with
//! two differences: scripts do not run -- a bake is of the scene as authored,
//! not of wherever a script moved things to -- and the mesh registry keeps a
//! CPU copy of every mesh ([`RetainCpuMeshCopies`]), so the bake traces the
//! very triangles and `uv2` the renderer draws.
//!
//! What goes in, each converted the way the render plugin converts it for the
//! GPU (`bsengine-render`'s `point_light_entry` and friends): every
//! [`LightmapStatic`] entity's mesh and material -- its albedo texture and
//! emissive map as the realtime GI's layers of them, read back, so a ray
//! reads the colour where it lands --, every terrain chunk (its painted mix
//! likewise) -- baked
//! into one atlas rectangle under the `Terrain`'s name when the terrain is
//! itself `LightmapStatic`, else only traced for its shadow and its bounce
//! (probes light it) --
//! every light whose
//! [`LightBakeMode`] is not `Realtime` (the first directional light only, as
//! the renderer shades only the first), and the sky -- the skybox panorama if
//! there is one, else the directional light's ambient, which is what the
//! renderer lights with in either case.
//!
//! What comes out, under the project:
//! * `assets/lightmaps/<scene>/lightmap_<n>.png` -- one RGBM layer each, with a
//!   `.meta` that says `srgb: false` (the encoded values are not colours);
//! * `<scene>.lightmaps` beside the scene file (`bsengine_scene::lightmaps`),
//!   which loading the scene reads back to give each entity its `Lightmap`.

use bevy_ecs::prelude::World;
use bsengine_bake::{
    BakeInput, BakeLight, BakeSettings, BakeTriangle, LightmapBaker, RendererInfo, Sky,
    TraceSettings,
};
use bsengine_core::LightmapStatic;
use bsengine_rhi_wgpu::{GpuMeshRegistry, RetainCpuMeshCopies};

/// What `--bake` was asked to do.
#[derive(Debug, Clone)]
pub struct BakeArgs {
    pub project_dir: String,
    /// Project-relative scene path; the manifest's entry scene when absent.
    pub scene: Option<String>,
    /// `cpu`, `gpu` or `auto` (see [`select_baker`]).
    pub backend: String,
    pub samples: Option<u32>,
    pub bounces: Option<u32>,
    pub texels_per_unit: Option<f32>,
}

/// What a bake produced, for the summary line, `--json` and tests.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BakeReport {
    /// The backend that ran -- `cpu` or `gpu` -- which for `auto` is the only
    /// place the choice is visible.
    pub backend: String,
    pub renderers: usize,
    pub layers: usize,
    pub texels_per_unit: f32,
    pub data_path: String,
    pub layer_paths: Vec<String>,
    /// Each layer's directions (`lightmap_<n>_dir.png`), in layer order.
    pub direction_paths: Vec<String>,
    /// The adaptive probe volume's baked probes (`probes.bin`), when the scene
    /// has a volume `Adaptive` and baked `Once`.
    pub probes_path: Option<String>,
    /// How many probes it holds.
    pub probes: usize,
}

/// The baker `--backend` names. `gpu` insists -- any adapter, a software one
/// included, and an error when there is none, since asking for it by name
/// means a CPU bake is not what was wanted. `auto` (the default, and what the
/// editor's button and MCP send) takes a hardware GPU when there is one and
/// the CPU otherwise, saying why on the log; the report's `backend` says
/// which ran.
fn select_baker(backend: &str) -> Result<Box<dyn LightmapBaker>, String> {
    match backend {
        "cpu" => Ok(Box::new(bsengine_bake::CpuBaker)),
        "gpu" => bsengine_bake::GpuBaker::new()
            .map(|b| Box::new(b) as Box<dyn LightmapBaker>)
            .map_err(|e| format!("--backend gpu: {e}")),
        "auto" => Ok(match bsengine_bake::GpuBaker::new_hardware() {
            Ok(b) => Box::new(b),
            Err(why) => {
                tracing::info!("lightmap bake: on the CPU ({why})");
                Box::new(bsengine_bake::CpuBaker)
            }
        }),
        other => Err(format!("--backend {other}: expected cpu, gpu or auto")),
    }
}

/// Frames to wait for every static entity's mesh to load before giving up.
const MAX_LOAD_FRAMES: u32 = 600;

pub fn run_bake(args: &BakeArgs) -> Result<BakeReport, String> {
    let baker = select_baker(&args.backend)?;
    let pak = crate::open_pak(&args.project_dir);
    let manifest = crate::read_manifest(&args.project_dir, pak.as_deref());
    let relative_scene = args
        .scene
        .clone()
        .unwrap_or_else(|| manifest.project.entry_scene.clone());
    let scene_path = format!("{}/{relative_scene}", args.project_dir);
    let scene_text = std::fs::read_to_string(&scene_path)
        .map_err(|e| format!("cannot read {scene_path}: {e}"))?;

    let mut app = crate::test_mode::build_test_app(&args.project_dir, args.scene.as_deref(), true);
    app.insert_resource(RetainCpuMeshCopies);
    // Scripts stay stopped: the bake is of the scene as written.
    app.world_mut()
        .resource_mut::<bsengine_core::InspectorState>()
        .play_state = bsengine_core::EditorPlayState::Stopped;

    // Everything the bake reads arrives over frames: the static meshes, the
    // terrain's chunks (spawned once its heightmap and layers have loaded),
    // and the textures the surfaces bounce their colours from. The
    // meshes are there on the first frame; the rest came in only by the
    // grace of the two frames below. Measured: a floor's texture lands on
    // frame 1, a terrain with no normal maps on frame 2 -- the last frame
    // a meshes-only wait gives it -- and one with them on frame 3, too late:
    // it would be traced with no ground at all.
    let mut ready = false;
    for _ in 0..MAX_LOAD_FRAMES {
        app.update();
        if not_ready(app.world_mut()).is_empty() {
            ready = true;
            break;
        }
    }
    // Two more, so the transforms of anything that arrived last are propagated.
    app.update();
    app.update();
    if !ready {
        let missing = not_ready(app.world_mut());
        return Err(format!(
            "these never finished loading: {}",
            missing.join(", ")
        ));
    }

    let world = app.world_mut();
    let gathered = gather(world)?;
    let lights = gather_lights(world);
    let sky = gather_sky(world);

    let defaults = BakeSettings::default();
    let settings = BakeSettings {
        trace: TraceSettings {
            samples: args.samples.unwrap_or(defaults.trace.samples),
            bounces: args.bounces.unwrap_or(defaults.trace.bounces),
            seed: 0,
        },
        texels_per_unit: args.texels_per_unit.unwrap_or(defaults.texels_per_unit),
        layer_size: bsengine_rhi_wgpu::lightmap::LIGHTMAP_SIZE,
        max_layers: bsengine_rhi_wgpu::lightmap::MAX_LIGHTMAPS as u32,
        // `Baked` lights' direct light and shadows go into the atlas: the mesh
        // shader skips those lights on every lightmapped draw, so they are not
        // drawn twice. (`Indirect` lights stay the runtime's to draw.)
        bake_direct: true,
    };
    let started = std::time::Instant::now();
    let output = baker.bake(
        &BakeInput {
            triangles: &gathered.triangles,
            renderers: &gathered.renderers,
            lights: &lights,
            sky: &sky,
            textures: &gathered.textures,
        },
        &settings,
    );
    tracing::info!(
        "lightmap bake ({}): {} renderers, {} layers at {:.1} texels/unit, {:.1}s",
        baker.name(),
        gathered.names.len(),
        output.layers.len(),
        output.texels_per_unit,
        started.elapsed().as_secs_f32()
    );
    if output.texels_per_unit < settings.texels_per_unit {
        tracing::warn!(
            "lightmap bake: the scene did not fit in {} layers at {} texels per unit; baked at {:.1}",
            settings.max_layers,
            settings.texels_per_unit,
            output.texels_per_unit
        );
    }

    let probes = bake_probe_volume(app.world_mut(), &gathered, &lights, &sky, &settings)?;
    write_output(
        args,
        baker.name(),
        &relative_scene,
        &scene_path,
        &scene_text,
        &gathered.names,
        &output,
        probes,
    )
}

/// Rays each baked probe traces: four times the realtime update's most, as a
/// bake can afford what a frame cannot -- less noise in the SH and in the
/// moments than the update reaches only by accumulating frames.
const PROBE_RAYS: u32 = 1024;

/// The scene's first light-probe volume, when it is `Adaptive` and baked
/// `Once`: its bricks cut around the static set, as the realtime update cuts
/// them, and every probe traced with the lightmap bake's lights, sky and
/// bounces. `None` when the scene has no such volume. The same volume the
/// renderer uses -- the first -- so the probes land where they are read.
fn bake_probe_volume(
    world: &mut World,
    gathered: &Gathered,
    lights: &[BakeLight],
    sky: &Sky,
    settings: &BakeSettings,
) -> Result<Option<(String, bsengine_bake::probe_bake::BakedProbes)>, String> {
    use bsengine_core::{
        GlobalTransform, LightProbeVolume, ProbePlacement, ProbeUpdate, Transform,
    };
    let mut q = world.query::<(
        &LightProbeVolume,
        &Transform,
        Option<&GlobalTransform>,
        Option<&bsengine_scene::Name>,
    )>();
    let Some((volume, t, gt, name)) = q.iter(world).next() else {
        return Ok(None);
    };
    if volume.placement != ProbePlacement::Adaptive || volume.update != ProbeUpdate::Once {
        return Ok(None);
    }
    let name = name
        .map(|n| n.0.clone())
        .ok_or("the adaptive light-probe volume has no name to record its probes by")?;
    let centre = gt
        .map(|g| g.to_matrix().w_axis.truncate())
        .unwrap_or(t.position.0);
    let half = *volume.half_extents;
    let layout = bsengine_bake::probe_bricks::BrickLayout::build(
        &bsengine_bake::probe_bricks::BrickSettings {
            origin: centre - half,
            extent: half * 2.0,
            min_spacing: volume.min_probe_spacing,
            max_spacing: volume.max_probe_spacing,
            max_probes: bsengine_core::MAX_ADAPTIVE_PROBES,
            max_bricks: bsengine_core::MAX_PROBE_BRICKS,
        },
        &gathered
            .triangles
            .iter()
            .map(|t| t.positions)
            .collect::<Vec<_>>(),
    );
    if layout.truncated || layout.coarsened {
        tracing::warn!(
            "probe bake: '{name}' needs more than {} probes at its spacings; it is coarser {}",
            bsengine_core::MAX_ADAPTIVE_PROBES,
            if layout.coarsened {
                "everywhere"
            } else {
                "near geometry"
            }
        );
    }
    let started = std::time::Instant::now();
    let probes = bsengine_bake::probe_bake::bake_probes(
        &BakeInput {
            triangles: &gathered.triangles,
            renderers: &gathered.renderers,
            lights,
            sky,
            textures: &gathered.textures,
        },
        layout,
        &bsengine_bake::probe_bake::ProbeBakeSettings {
            rays: PROBE_RAYS,
            bounces: settings.trace.bounces,
            seed: settings.trace.seed,
            // Always, as the realtime update always relocates: the bricks
            // put probes inside walls, and a probe left there gives nothing.
            relocation: true,
        },
    );
    tracing::info!(
        "probe bake: '{name}', {} probes in {} bricks, {:.1}s",
        probes.probes.len(),
        probes.layout.bricks.len(),
        started.elapsed().as_secs_f32()
    );
    Ok(Some((name, probes)))
}

/// What the bake is still waiting for, described: [`missing_meshes`], each
/// terrain whose chunks are not spawned yet, and each static entity's
/// texture or emissive map still loading. A texture the cache gave up on is
/// not waited for -- it counts as white. A terrain whose heightmap cannot
/// load is: it asks again every frame (`generate_terrain_chunks` drops the
/// failed request and makes a new one), so the bake names it and stops
/// rather than baking a scene with its ground missing.
fn not_ready(world: &mut World) -> Vec<String> {
    use bsengine_core::{Material, TexturePath};
    let mut out: Vec<String> = missing_meshes(world)
        .into_iter()
        .map(|name| format!("the mesh of '{name}'"))
        .collect();

    let mut terrains = world.query_filtered::<
        &bsengine_scene::types::Terrain,
        bevy_ecs::query::Without<bsengine_app::terrain::TerrainChunksGenerated>,
    >();
    out.extend(
        terrains
            .iter(world)
            .map(|t| format!("the terrain '{}'", t.heightmap_path)),
    );

    let mut q = world.query_filtered::<(
        Option<&bsengine_scene::Name>,
        &Material,
        Option<&TexturePath>,
    ), bevy_ecs::query::With<LightmapStatic>>();
    let cache = world.resource::<bsengine_render::texture_cache::TextureCache>();
    for (name, m, path) in q.iter(world) {
        let name = name.map(|n| n.0.as_str()).unwrap_or("<unnamed>");
        if let Some(p) = path.filter(|_| m.texture_id.is_none()) {
            if !cache.gave_up(&p.0) {
                out.push(format!("the texture '{}' of '{name}'", p.0));
            }
        }
        let map = &m.emissive_map;
        if !map.is_empty() && cache.id_for(map).is_none() && !cache.gave_up(map) {
            out.push(format!("the emissive map '{map}' of '{name}'"));
        }
    }

    // A static renderer's custom shader, until it is compiled: a lit one's
    // GI layer -- its albedo and its emission -- is drawn only then
    // (`gi_scene::lit_surface`), and a bake taken before bakes its
    // `Material` instead, without a word. One that cannot load or compile
    // is not waited for, as a texture the cache gave up on is not.
    let mut shaders = world.query_filtered::<(
        Option<&bsengine_scene::Name>,
        &bsengine_core::CustomShader,
    ), bevy_ecs::query::With<LightmapStatic>>();
    let named: Vec<(String, String)> = shaders
        .iter(world)
        .map(|(name, cs)| {
            (
                name.map(|n| n.0.clone())
                    .unwrap_or_else(|| "<unnamed>".into()),
                cs.path.clone(),
            )
        })
        .collect();
    if let Some(surface) = world.get_resource::<bsengine_rhi_wgpu::WgpuSurfaceResource>() {
        for (name, path) in named {
            let settling = surface.0.custom_shader_pending(&path)
                || (!surface.0.has_custom_shader(&path)
                    && bsengine_render::plugin::custom_shader_loading(world, &path));
            if settling {
                out.push(format!("the custom shader '{path}' of '{name}'"));
            }
        }
    }
    out
}

/// Static entities with no CPU mesh yet, by name. (A skinned mesh counts as
/// arrived: it has no copy to wait for, and `gather` refuses it by name.)
///
/// A static `Terrain` is not one of them: it has no mesh of its own, and
/// `not_ready` waits for its chunks instead.
fn missing_meshes(world: &mut World) -> Vec<String> {
    let mut q = world.query_filtered::<(
        &LightmapStatic,
        Option<&bsengine_scene::Name>,
        Option<&bsengine_render::MeshRenderer>,
    ), bevy_ecs::query::Without<bsengine_scene::types::Terrain>>();
    let wanted: Vec<(String, Option<u64>)> = q
        .iter(world)
        .map(|(_, name, mesh)| {
            (
                name.map(|n| n.0.clone())
                    .unwrap_or_else(|| "<unnamed>".into()),
                mesh.map(|m| m.mesh_id),
            )
        })
        .collect();
    let registry = world.get_resource::<GpuMeshRegistry>();
    wanted
        .into_iter()
        .filter(|(_, id)| match (registry, id) {
            (Some(r), Some(id)) => r.cpu_mesh(*id).is_none() && !r.is_skinned(*id),
            _ => true,
        })
        .map(|(name, _)| name)
        .collect()
}

struct Gathered {
    triangles: Vec<BakeTriangle>,
    renderers: Vec<RendererInfo>,
    /// The entity name of each renderer, by renderer index.
    names: Vec<String>,
    /// What the triangles' `texture` and `emissive_texture` index
    /// ([`read_layers`]).
    textures: Vec<bsengine_bake::BakeTexture>,
}

/// The layers a row's surface is read from where a ray lands: its albedo
/// texture -- a terrain chunk's painted mix and a lit custom shader's
/// `surface` included -- and its emissive
/// map, each as the realtime GI asks for it. A lit custom shader's emission
/// is its own layer's ([`push_row`]), so its material's map is not asked for.
fn layer_sources(
    row: &bsengine_render::gi_scene::StaticRow,
) -> [Option<bsengine_rhi_wgpu::gi_albedo::LayerSource>; 2] {
    use bsengine_rhi_wgpu::gi_albedo::LayerSource;
    [
        row.texture.map(|(source, _)| LayerSource {
            source,
            mesh_id: row.mesh_id,
            model: row.model,
        }),
        row.emissive_map
            .filter(|_| !is_lit(row))
            .map(|(id, _)| LayerSource {
                source: bsengine_rhi_wgpu::realtime_gi::GiAlbedoSource::Texture(id),
                mesh_id: 0,
                model: glam::Mat4::IDENTITY,
            }),
    ]
}

/// Whether `row` is drawn by a lit custom shader the GI can draw.
fn is_lit(row: &bsengine_render::gi_scene::StaticRow) -> bool {
    matches!(
        row.texture,
        Some((bsengine_rhi_wgpu::realtime_gi::GiAlbedoSource::Lit(_), _))
    )
}

/// The renderer's layers of `sources` ([`bsengine_rhi_wgpu::gi_albedo::read_back_layers`])
/// and each source's index among them. With no renderer to draw them -- or
/// for a source with no layer -- none, and that surface bakes with its mean
/// colour, as every surface did before; said on the log, since the bake
/// then differs from what the realtime GI shows.
///
/// Drawn by the surface (`WgpuSurface::read_back_gi_layers`), which holds a
/// lit custom shader's pipelines: its layer is the shader's `surface`, as the
/// realtime GI's is.
fn read_layers(
    world: &mut World,
    sources: &[bsengine_rhi_wgpu::gi_albedo::LayerSource],
) -> bsengine_rhi_wgpu::gi_albedo::ReadBackLayers {
    let none = |n: usize| bsengine_rhi_wgpu::gi_albedo::ReadBackLayers {
        textures: Vec::new(),
        indices: vec![None; n],
        emission: vec![None; n],
    };
    if sources.is_empty() {
        return none(0);
    }
    let has_all = world.contains_resource::<bsengine_rhi_wgpu::WgpuSurfaceResource>()
        && world.contains_resource::<bsengine_rhi_wgpu::GpuTextureRegistry>()
        && world.contains_resource::<GpuMeshRegistry>();
    if !has_all {
        tracing::warn!(
            "lightmap bake: no renderer to draw the surfaces' textures with; they bake with \
             their mean colours"
        );
        return none(sources.len());
    }
    let read = world.resource_scope(
        |world, mut surface: bevy_ecs::prelude::Mut<bsengine_rhi_wgpu::WgpuSurfaceResource>| {
            surface.0.read_back_gi_layers(
                world.resource::<bsengine_rhi_wgpu::GpuTextureRegistry>(),
                world.resource::<GpuMeshRegistry>(),
                sources,
            )
        },
    );
    let missing = read.indices.iter().filter(|i| i.is_none()).count();
    if missing > 0 {
        tracing::warn!(
            "lightmap bake: {missing} of {} surface textures have no layer to read; those \
             surfaces bake with their mean colours",
            sources.len()
        );
    }
    read
}

/// `row`'s triangles, reading their layers where `layers` has them: then
/// each colour is the material's factor, the texel multiplying it where a
/// ray lands, as the realtime GI builds its own (`land_geometry`); where
/// not, the mean colour `row` carries. A lit custom shader's emission is
/// its layer's (`lit_emission`, read back with it: a texture and the factor
/// it was divided by), where it has one.
fn push_row(
    vertices: &[bsengine_rhi_wgpu::mesh::Vertex],
    indices: &[u32],
    row: &bsengine_render::gi_scene::StaticRow,
    (layers, lit_emission): ([Option<u32>; 2], Option<(u32, f32)>),
    renderer: u32,
    out: &mut Vec<BakeTriangle>,
) {
    let (albedo, texture) = match (row.texture, layers[0]) {
        (Some((_, factor)), Some(layer)) => (factor, layer),
        _ => (row.albedo, bsengine_bake::NO_TEXTURE),
    };
    let (emissive, emissive_texture) = match (lit_emission, row.emissive_map, layers[1]) {
        (Some((texture, scale)), _, _) if is_lit(row) => (glam::Vec3::splat(scale), texture),
        (_, Some((_, factor)), Some(layer)) => (factor, layer),
        _ => (row.emissive, bsengine_bake::NO_TEXTURE),
    };
    let start = out.len();
    bsengine_render::gi_scene::world_triangles(
        vertices,
        indices,
        &bsengine_render::gi_scene::StaticRow {
            albedo,
            emissive,
            ..row.clone()
        },
        renderer,
        out,
    );
    // The cutoff whether or not the layer came back: without one the
    // alpha is 1, so only a surface whose opacity is under its cutoff --
    // which the renderer draws nothing of -- lets light through, as the
    // realtime GI treats a texture past its layers.
    for t in &mut out[start..] {
        t.texture = texture;
        t.emissive_texture = emissive_texture;
        t.alpha_clip = row.alpha_clip;
    }
}

/// What one baked renderer is made of: a static entity's mesh, or a static
/// terrain's chunks, which share its one rectangle.
enum Source {
    // Boxed: a row can carry a lit custom shader's material (`GiLit`), which
    // made it several times the size of the terrain variant.
    Mesh(Box<bsengine_render::gi_scene::StaticRow>),
    Terrain {
        chunks: Vec<bsengine_render::gi_scene::StaticRow>,
        resolution_scale: f32,
    },
}

fn gather(world: &mut World) -> Result<Gathered, String> {
    let name_of = |world: &World, entity: bevy_ecs::entity::Entity| {
        world
            .get::<bsengine_scene::Name>(entity)
            .map(|n| n.0.clone())
            .ok_or_else(|| {
                format!("a LightmapStatic entity ({entity:?}) has no name to record it by")
            })
    };
    let mut rows: Vec<(String, Source)> = Vec::new();
    for row in bsengine_render::gi_scene::static_rows(world) {
        rows.push((name_of(world, row.entity)?, Source::Mesh(Box::new(row))));
    }

    // The terrain. A chunk of a `LightmapStatic` terrain is baked, all of a
    // terrain's chunks into the one renderer the `Terrain` entity's name
    // records -- Unity's one lightmap rectangle per terrain -- since the
    // chunks are spawned unnamed and rebuilt by the brush, and their `uv2`
    // is already each one's place on the whole terrain. Any other chunk is
    // traced, not baked (`NO_LIGHTMAP`): it blocks and bounces the light,
    // and probes light it, as before. In entity order, which the chunks are
    // spawned in -- row by row of the heightmap -- so the bake's bytes do
    // not move between runs.
    let mut traced_terrain = Vec::new();
    let mut baked_terrain: Vec<(bevy_ecs::entity::Entity, Vec<_>)> = Vec::new();
    for row in bsengine_render::gi_scene::terrain_rows(world) {
        let owner = world
            .get::<bsengine_app::terrain::TerrainChunkOf>(row.entity)
            .map(|o| o.0)
            .filter(|&t| world.get::<LightmapStatic>(t).is_some());
        match owner {
            Some(t) => match baked_terrain.iter_mut().find(|(e, _)| *e == t) {
                Some((_, chunks)) => chunks.push(row),
                None => baked_terrain.push((t, vec![row])),
            },
            None => traced_terrain.push(row),
        }
    }
    for (terrain, chunks) in baked_terrain {
        let resolution_scale = world
            .get::<LightmapStatic>(terrain)
            .map_or(1.0, |s| s.resolution_scale);
        rows.push((
            name_of(world, terrain)?,
            Source::Terrain {
                chunks,
                resolution_scale,
            },
        ));
    }
    // Entity order is the world's; sort by name so the bake (and its files)
    // do not depend on spawn order.
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen = std::collections::BTreeMap::<&str, usize>::new();
    for r in &rows {
        *seen.entry(&r.0).or_default() += 1;
    }
    let dupes: Vec<&str> = seen
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(k, _)| *k)
        .collect();
    if !dupes.is_empty() {
        return Err(format!(
            "LightmapStatic entities must have unique names, since the lightmap data is keyed by \
             name; these repeat: {}",
            dupes.join(", ")
        ));
    }

    // Every row's layers, read back at once, in the order the rows are
    // turned into triangles below: the baked renderers' rows, then the
    // traced terrain's.
    let ordered: Vec<&bsengine_render::gi_scene::StaticRow> = rows
        .iter()
        .flat_map(|(_, source)| match source {
            Source::Mesh(row) => std::slice::from_ref(&**row),
            Source::Terrain { chunks, .. } => chunks.as_slice(),
        })
        .chain(&traced_terrain)
        .collect();
    let wanted: Vec<[Option<_>; 2]> = ordered.iter().map(|r| layer_sources(r)).collect();
    let sources: Vec<_> = wanted.iter().flatten().flatten().copied().collect();
    let read = read_layers(world, &sources);
    let textures = read.textures;
    let mut found = read.indices.into_iter().zip(read.emission);
    // Each row's albedo and emissive map layers, and its lit emission: the
    // albedo source's, which is the lit layer where there is one.
    let mut layers = wanted
        .iter()
        .map(|w| {
            let [albedo, map] = w.map(|s| s.and_then(|_| found.next()));
            (
                [albedo.and_then(|a| a.0), map.and_then(|m| m.0)],
                albedo.and_then(|a| a.1),
            )
        })
        .collect::<Vec<([Option<u32>; 2], Option<(u32, f32)>)>>()
        .into_iter();

    let registry = world.resource::<GpuMeshRegistry>();
    let mut out = Gathered {
        triangles: Vec::new(),
        renderers: Vec::new(),
        names: Vec::new(),
        textures,
    };
    for (name, source) in rows {
        let renderer = out.renderers.len() as u32;
        let resolution_scale = match source {
            Source::Mesh(row) => {
                let mesh_id = row.mesh_id;
                if registry.is_skinned(mesh_id) {
                    return Err(format!(
                        "'{name}' is skinned; a lightmap is for static geometry (its uv2 is empty)"
                    ));
                }
                let (vertices, indices) = registry
                    .cpu_mesh(mesh_id)
                    .ok_or_else(|| format!("'{name}' has no mesh copy to bake"))?;
                if vertices.iter().all(|v| v.uv2 == [0.0, 0.0]) {
                    return Err(format!(
                        "'{name}' has no lightmap UVs (uv2 is zero everywhere)"
                    ));
                }
                push_row(
                    vertices,
                    indices,
                    &row,
                    layers.next().expect("a layer entry a row"),
                    renderer,
                    &mut out.triangles,
                );
                row.resolution_scale
            }
            Source::Terrain {
                chunks,
                resolution_scale,
            } => {
                // LOD 0: `MeshRenderer::mesh_id` is always the full-detail
                // chunk (`LodLevels` holds the others), so the bake is of
                // the terrain at its best whichever LOD the camera chose.
                for row in &chunks {
                    let (vertices, indices) = registry
                        .cpu_mesh(row.mesh_id)
                        .ok_or_else(|| format!("a chunk of '{name}' has no mesh copy to bake"))?;
                    push_row(
                        vertices,
                        indices,
                        row,
                        layers.next().expect("a layer entry a row"),
                        renderer,
                        &mut out.triangles,
                    );
                }
                resolution_scale
            }
        };
        out.renderers.push(RendererInfo { resolution_scale });
        out.names.push(name);
    }

    for row in traced_terrain {
        let (vertices, indices) = registry
            .cpu_mesh(row.mesh_id)
            .ok_or("a terrain chunk has no mesh copy to trace")?;
        push_row(
            vertices,
            indices,
            &row,
            layers.next().expect("a layer entry a row"),
            bsengine_bake::NO_LIGHTMAP,
            &mut out.triangles,
        );
    }
    Ok(out)
}

fn gather_lights(world: &mut World) -> Vec<BakeLight> {
    use bsengine_render::gi_scene;
    gi_scene::lights(world, gi_scene::bake_contribution)
}

/// The skybox panorama if there is one, else the directional light's ambient:
/// what the renderer lights with in either case.
fn gather_sky(world: &mut World) -> Sky {
    use bsengine_render::gi_scene;
    let ambient = gi_scene::ambient(world);
    gi_scene::sky(gi_scene::skybox_path(world).as_deref(), ambient)
}

fn scene_stem(relative_scene: &str) -> String {
    std::path::Path::new(relative_scene)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "scene".into())
}

#[allow(clippy::too_many_arguments)] // one bake's outputs, each written once
fn write_output(
    args: &BakeArgs,
    backend: &str,
    relative_scene: &str,
    scene_path: &str,
    scene_text: &str,
    names: &[String],
    output: &bsengine_bake::BakeOutput,
    probes: Option<(String, bsengine_bake::probe_bake::BakedProbes)>,
) -> Result<BakeReport, String> {
    let stem = scene_stem(relative_scene);
    let relative_dir = format!("assets/lightmaps/{stem}");
    let dir = std::path::Path::new(&args.project_dir).join(&relative_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

    let mut layer_paths = Vec::new();
    let mut direction_paths = Vec::new();
    for (n, layer) in output.layers.iter().enumerate() {
        let file = dir.join(format!("lightmap_{n}.png"));
        let bytes = bsengine_bake::encode_rgbm(layer, bsengine_core::LIGHTMAP_RGBM_RANGE);
        image::RgbaImage::from_raw(output.layer_size, output.layer_size, bytes)
            .expect("a layer is layer_size squared")
            .save(&file)
            .map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        write_sidecar(&file)?;
        layer_paths.push(format!("{relative_dir}/lightmap_{n}.png"));
        // Its directions, beside it: linear like the layer, so the same
        // sidecar.
        let dir_file = dir.join(format!("lightmap_{n}_dir.png"));
        let bytes = bsengine_bake::encode_direction(&output.directions[n]);
        image::RgbaImage::from_raw(output.layer_size, output.layer_size, bytes)
            .expect("a layer is layer_size squared")
            .save(&dir_file)
            .map_err(|e| format!("cannot write {}: {e}", dir_file.display()))?;
        write_sidecar(&dir_file)?;
        direction_paths.push(format!("{relative_dir}/lightmap_{n}_dir.png"));
    }
    // Layers a previous, larger bake left behind would otherwise linger.
    for n in output.layers.len()..bsengine_rhi_wgpu::lightmap::MAX_LIGHTMAPS + 8 {
        for name in [format!("lightmap_{n}.png"), format!("lightmap_{n}_dir.png")] {
            let file = dir.join(name);
            if file.exists() {
                let _ = std::fs::remove_file(&file);
                let _ = std::fs::remove_file(bsengine_asset::identity::sidecar_path(&file));
            }
        }
    }

    // The probes beside the layers: binary, read whole by the renderer
    // (`bsengine_bake::probe_bake::decode`). A previous bake's, when this one
    // has no adaptive volume, would otherwise linger and ship.
    let probe_file = dir.join("probes.bin");
    let probe_count = probes.as_ref().map_or(0, |(_, p)| p.probes.len());
    let probe_entry = match &probes {
        Some((volume, baked)) => {
            std::fs::write(&probe_file, bsengine_bake::probe_bake::encode(baked))
                .map_err(|e| format!("cannot write {}: {e}", probe_file.display()))?;
            Some(bsengine_scene::lightmaps::ProbeEntry {
                volume: volume.clone(),
                file: format!("{relative_dir}/probes.bin"),
            })
        }
        None => {
            let _ = std::fs::remove_file(&probe_file);
            None
        }
    };
    let data = bsengine_scene::lightmaps::LightmapData {
        scene_fingerprint: bsengine_scene::lightmaps::fingerprint(scene_text),
        entries: names
            .iter()
            .zip(&output.placements)
            .map(|(name, p)| bsengine_scene::lightmaps::LightmapEntry {
                entity: name.clone(),
                texture: layer_paths[p.layer as usize].clone(),
                direction: direction_paths[p.layer as usize].clone(),
                scale_offset: p.scale_offset(output.layer_size),
            })
            .collect(),
        probes: probe_entry.clone(),
    };
    let data_path = bsengine_scene::lightmaps::data_path(scene_path);
    std::fs::write(
        &data_path,
        ron::ser::to_string_pretty(&data, ron::ser::PrettyConfig::default())
            .map_err(|e| format!("cannot encode the lightmap data: {e}"))?,
    )
    .map_err(|e| format!("cannot write {data_path}: {e}"))?;

    Ok(BakeReport {
        backend: backend.to_string(),
        renderers: names.len(),
        layers: output.layers.len(),
        texels_per_unit: output.texels_per_unit,
        data_path,
        layer_paths,
        direction_paths,
        probes_path: probe_entry.map(|e| e.file),
        probes: probe_count,
    })
}

/// The layer's `.meta`: linear, no mips. Keeps an existing identity, so a
/// re-bake changes the hash and nothing else.
fn write_sidecar(file: &std::path::Path) -> Result<(), String> {
    use bsengine_asset::identity::{measure_file, sidecar_path, ImportSettings, Sidecar};
    let (hash, size) =
        measure_file(file).map_err(|e| format!("cannot hash {}: {e}", file.display()))?;
    let existing = Sidecar::read(sidecar_path(file)).ok().flatten();
    let sidecar = Sidecar {
        guid: existing
            .as_ref()
            .map(|s| s.guid)
            .unwrap_or_else(bsengine_asset::AssetGuid::new),
        hash,
        size: Some(size),
        former_paths: existing.map(|s| s.former_paths).unwrap_or_default(),
        import: Some(ImportSettings::Texture(
            bsengine_core::TextureImportSettings {
                srgb: false,
                mipmaps: false,
                ..Default::default()
            },
        )),
    };
    sidecar
        .write(sidecar_path(file))
        .map_err(|e| format!("cannot write the sidecar for {}: {e}", file.display()))
}
