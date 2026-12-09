//! Chunked terrain: a `Terrain` entity names a heightmap; once it loads,
//! `generate_terrain_chunks` spawns one child entity per chunk (render mesh
//! + Rapier heightfield collider), using `terrain_chunking::generate_chunks`
//! for the actual geometry/heightfield split.
//!
//! The request-once / poll-every-frame / wait-for-both-asset-and-registry /
//! spawn-once control flow mirrors `bsengine-gltf`'s `load_gltf_assets`
//! (`crates/bsengine-gltf/src/plugin.rs`), which solves the identical
//! problem for glTF meshes.

use bevy_app::{App, Plugin, Update};
use bevy_ecs::prelude::ReflectComponent;
use bevy_reflect::Reflect;
use bsengine_asset::{AssetServer, Assets, HeightmapAsset, Polled, TextureAsset};
use bsengine_core::{Lightmap, Transform};
use bsengine_ecs::{Commands, Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Without};
use bsengine_physics::{Collider, ColliderShape, PhysicsInput, RigidBody};
use bsengine_render::components::{LodLevels, Occluder, TerrainSplat};
use bsengine_render::texture_cache::TextureCache;
use bsengine_render::MeshRenderer;
use bsengine_rhi_wgpu::{GpuMeshRegistry, GpuTextureRegistry};
use glam::{Quat, Vec3};
use tracing::warn;

/// `texel_stride` (see `terrain_chunking::generate_chunks_with_splatmap`)
/// for the two lower-resolution LOD mesh variants generated per terrain
/// chunk at chunk-creation time: LOD 1 samples every 2nd texel, LOD 2 every
/// 4th. Never used to build a `Collider` -- see `generate_terrain_chunks`'s
/// per-chunk loop, which builds the heightfield only from the `texel_stride:
/// 1` chunk.
const CHUNK_LOD_1_TEXEL_STRIDE: u32 = 2;
const CHUNK_LOD_2_TEXEL_STRIDE: u32 = 4;

/// Camera-distance ratios, relative to a `Terrain`'s own `chunk_size`, at
/// which a chunk switches to a lower-detail LOD mesh, and the hysteresis
/// band around each switch (see `select_lod_level`'s doc comment in
/// `bsengine-render` for why a band prevents popping). Ratios rather than
/// fixed absolute distances so they scale sensibly across differently-sized
/// terrains -- multiplied by `params.chunk_size` at the point of use in
/// `generate_terrain_chunks`. Simple module-level tuning-knob constants,
/// matching this codebase's existing precedent for such values
/// (`SNOW_HEIGHT_RATIO` etc. in `terrain_chunking.rs`).
const CHUNK_LOD_DISTANCE_1_RATIO: f32 = 2.0;
const CHUNK_LOD_DISTANCE_2_RATIO: f32 = 5.0;
const CHUNK_LOD_HYSTERESIS_BAND_RATIO: f32 = 0.2;

/// Re-exported from `bsengine-scene` rather than defined here: `Terrain`'s
/// fields are plain, RON-serializable data with no runtime-only handles (the
/// same shape as `PhysicsBodyDesc`/`PrimitiveMesh`, which live in
/// `bsengine-scene` for the identical reason), and `bsengine-editor`'s
/// `terrain_write` MCP tool needs to construct one directly. `bsengine-app`
/// depends on `bsengine-editor`, so defining `Terrain` here would put it out
/// of `bsengine-editor`'s reach without a dependency cycle. See
/// `bsengine_scene::Terrain`'s doc comment for the full rationale. This
/// module keeps `TerrainPlugin`/`generate_terrain_chunks` -- the systems that
/// actually act on the component -- since those depend on
/// `bsengine-asset`/`bsengine-physics`/`bsengine-rhi-wgpu`, which
/// `bsengine-scene` does not.
pub use bsengine_scene::Terrain;

/// Tracks a `Terrain`'s in-flight heightmap load, the same way `PendingGltf`
/// tracks a `GltfAsset`'s load in `bsengine-gltf`. A separate,
/// non-reflected component (not a field on `Terrain` itself) for the same
/// reason `PendingGltf`/`PendingShader` are separate: an `AssetSlot` isn't
/// meaningfully serializable scene state, so keeping it off the reflected
/// component keeps `Terrain`'s RON representation clean.
///
/// Private, matching `PendingGltf`'s exact precedent -- an implementation
/// detail of this module's own load-tracking, not part of any other crate's
/// API (unlike `TerrainChunksGenerated` below, which `bsengine-runtime`'s
/// tests genuinely need to observe). `AssetSlot` doesn't implement `Reflect`
/// (by design -- see above), so this type can't be registered even if it
/// were public; the component catalogue's R1 rule ("every *public*
/// `#[derive(Component)]` type must be registered") only applies to public
/// types for exactly this reason.
///
/// The 4 layer textures (`layer0..3_texture_path`) are *not* tracked here.
/// They go through `bsengine_render::texture_cache::TextureCache`, which
/// requests, polls and uploads them exactly as it does a material's texture,
/// so an image a terrain shares with a material is one GPU copy and not two
/// -- and so the cache can release the pixels from `Assets` after the upload
/// (`TextureImportSettings::release_pixels`) without a terrain finding them
/// gone. `generate_terrain_chunks` asks the cache for all 4 every frame until
/// it has ids for them and the heightmap has arrived; it needs all 5 to build
/// the `TerrainSplat` it attaches to each chunk.
///
/// `splatmap` additionally tracks the optional 6th asset named by
/// `Terrain::splatmap_path`: `None` when the `Terrain` has no splatmap (the
/// procedural-weights path, unchanged), `Some` with its own in-flight
/// `AssetSlot` when it does. It stays a slot of its own because its pixels
/// are read on the CPU, for the blend weights baked into the chunk vertices;
/// it is data, not a texture the GPU samples.
#[derive(Component)]
struct PendingTerrain {
    heightmap: bsengine_asset::AssetSlot<HeightmapAsset>,
    splatmap: Option<bsengine_asset::AssetSlot<TextureAsset>>,
}

/// Marks a `Terrain` entity whose chunks have already been spawned, so
/// `generate_terrain_chunks` (which still polls every frame while a load is
/// in flight) never double-spawns. Public and reflected (registered in
/// `TerrainPlugin::build` below) because `bsengine-runtime`'s terrain
/// integration test queries for it directly to detect when generation has
/// finished.
#[derive(Component, Reflect)]
#[reflect(Component)]
pub struct TerrainChunksGenerated;

/// Back-reference from a chunk entity to the `Terrain` entity it belongs
/// to. Public and reflected for the same reason `TerrainChunksGenerated`
/// is: the terrain brush tool's picking/apply systems need to query it
/// directly, and nothing about it is meaningfully serializable scene state
/// (it's derived, re-created every time chunks are generated), so it's
/// still excluded from RON the same way `PendingTerrain` is -- being
/// `Reflect`-registered for R1 compliance doesn't mean scenes author it.
#[derive(Component, Debug, Clone, Copy, Reflect)]
#[reflect(Component)]
pub struct TerrainChunkOf(pub Entity);

/// Bevy plugin that loads each `Terrain`'s heightmap and spawns its chunk
/// entities once both the heightmap and a `GpuMeshRegistry` are available.
pub struct TerrainPlugin;

impl Plugin for TerrainPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<Terrain>()
            .register_type::<TerrainChunksGenerated>()
            .register_type::<TerrainChunkOf>()
            // The layers go through the texture cache (see `PendingTerrain`).
            // `RenderPlugin` owns the cache in every real app; initialised
            // here too so a terrain works -- and its tests run -- in an app
            // built without the renderer, and `init_resource` leaves an
            // existing one alone.
            .init_resource::<TextureCache>()
            .add_systems(
                Update,
                (
                    generate_terrain_chunks,
                    // Before the paths are resolved, so a chunk's atlas is
                    // asked for on the frame it gets one.
                    sync_terrain_lightmaps
                        .after(generate_terrain_chunks)
                        .before(bsengine_render::texture_cache::resolve_texture_paths),
                ),
            );
    }
}

/// Gives every chunk its terrain's [`Lightmap`], and takes it away when the
/// terrain loses it.
///
/// The bake writes a lightmapped terrain's atlas rectangle under the
/// `Terrain` entity's name (`bsengine_scene::lightmaps`), since that is the
/// entity a scene names: the chunks are spawned later, unnamed, once the
/// heightmap has loaded, and again whenever the brush rebuilds them. So the
/// `Lightmap` lands on the terrain -- at scene load, or when the editor's
/// Bake applies a new one to a scene already open -- and the renderer,
/// which draws chunks and cannot see `TerrainChunkOf` (this crate's),
/// reads it from each chunk. One rectangle for all of them, Unity's one
/// `lightmapScaleOffset` per terrain: each chunk's `uv2` is its place on the
/// whole terrain (`terrain_chunking`), so the copies are identical.
///
/// Compared every frame rather than on change: a chunk spawned after its
/// terrain got its lightmap is itself the change, and the comparison is a
/// few dozen chunks' worth of string equality.
fn sync_terrain_lightmaps(
    mut commands: Commands,
    terrains: Query<Option<&Lightmap>, bsengine_ecs::With<Terrain>>,
    chunks: Query<(Entity, &TerrainChunkOf, Option<&Lightmap>)>,
) {
    for (chunk, of, have) in &chunks {
        let want = terrains.get(of.0).ok().flatten();
        if have == want {
            continue;
        }
        match want {
            Some(l) => {
                commands.entity(chunk).insert(l.clone());
            }
            None => {
                commands.entity(chunk).remove::<Lightmap>();
            }
        }
    }
}

/// Requests each new `Terrain`'s heightmap exactly once, polls it every
/// frame while loading (mirrors `bsengine-gltf`'s `load_gltf_assets`), and
/// once both the heightmap and a `GpuMeshRegistry` are available, runs
/// `terrain_chunking::generate_chunks` and spawns one entity per chunk.
/// `spawn_bodies` (bsengine-physics) picks up the new `RigidBody`/`Collider`
/// pairs automatically -- no new physics-sync code needed.
#[allow(clippy::too_many_arguments)] // Bevy system params; the cache made it eight
fn generate_terrain_chunks(
    mut commands: Commands,
    asset_server: Res<AssetServer>,
    heightmaps: Res<Assets<HeightmapAsset>>,
    mut textures: ResMut<Assets<TextureAsset>>,
    mut texture_cache: ResMut<TextureCache>,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    mut tex_registry: Option<ResMut<GpuTextureRegistry>>,
    mut query: Query<
        (Entity, &Terrain, &Transform, Option<&mut PendingTerrain>),
        Without<TerrainChunksGenerated>,
    >,
) {
    for (entity, terrain, transform, pending) in query.iter_mut() {
        // Request exactly once, then retain the handles. See `PendingTerrain`.
        let Some(mut pending) = pending else {
            // By project path, like every other load: the terrain's paths are
            // the engine form, and `asset_key_or_raw` turns them into the key
            // `bevy_asset` knows the asset by.
            let heightmap_handle = asset_server
                .load::<HeightmapAsset>(bsengine_asset::asset_key_or_raw(&terrain.heightmap_path));
            let splatmap = terrain.splatmap_path.as_ref().map(|p| {
                bsengine_asset::AssetSlot::from_handle(
                    asset_server.load::<TextureAsset>(bsengine_asset::asset_key_or_raw(p)),
                )
            });
            commands.entity(entity).insert(PendingTerrain {
                heightmap: bsengine_asset::AssetSlot::from_handle(heightmap_handle),
                splatmap,
            });
            continue;
        };

        let heightmap_failed = matches!(
            pending.heightmap.poll(&asset_server, &heightmaps),
            Polled::Failed(_)
        );
        let splatmap_failed = pending
            .splatmap
            .as_mut()
            .map(|s| matches!(s.poll(&asset_server, &textures), Polled::Failed(_)))
            .unwrap_or(false);
        if heightmap_failed || splatmap_failed {
            // A failed load never resolves, so the path is dropped entirely --
            // otherwise a missing file retries silently forever.
            warn!(
                "[terrain] cannot load the heightmap or splatmap for '{}'",
                terrain.heightmap_path
            );
            commands.entity(entity).remove::<PendingTerrain>();
            continue;
        }
        // Deliberately not `Arrived`-only: the assets can land before
        // `GpuMeshRegistry`/`GpuTextureRegistry` exist (headless test mode,
        // or a frame before a window/surface is up), and this retries every
        // frame until the registries appear too.
        let heightmap_handle = pending.heightmap.handle().clone();
        let Some(heightmap) = heightmaps.get(&heightmap_handle) else {
            continue;
        };
        let Some(tex_reg) = tex_registry.as_mut() else {
            continue;
        };
        let Some(mesh_reg) = mesh_registry.as_mut() else {
            continue;
        };

        // The four layers, through the texture cache: requested the first
        // time this runs, polled every frame after, uploaded once each and
        // shared by every chunk of this `Terrain` -- and shared with any
        // material that draws the same image, which is why the cache and not
        // this system owns the upload (see `PendingTerrain`). A layer the
        // cache gave up on is given up here too, like a failed heightmap.
        let layer_paths = [
            terrain.layer0_texture_path.as_str(),
            terrain.layer1_texture_path.as_str(),
            terrain.layer2_texture_path.as_str(),
            terrain.layer3_texture_path.as_str(),
        ];
        let mut layer_ids = [0u64; 4];
        let mut all_uploaded = true;
        for (id, path) in layer_ids.iter_mut().zip(layer_paths) {
            match texture_cache.upload(path, &asset_server, &mut textures, tex_reg) {
                Some(uploaded) => *id = uploaded,
                None => all_uploaded = false,
            }
        }
        if !all_uploaded {
            if let Some(i) = layer_paths.iter().position(|p| texture_cache.gave_up(p)) {
                warn!(
                    "[terrain] cannot load layer {i} ('{}') of '{}'",
                    layer_paths[i], terrain.heightmap_path
                );
                commands.entity(entity).remove::<PendingTerrain>();
            }
            continue;
        }

        // The layers' normal and ORM maps, through the same cache but as
        // data (`upload_data`: linear whatever the sidecar says -- decoded as
        // sRGB, every normal would point the wrong way and every roughness
        // read rougher). Waited for like the layers, because the ids are baked
        // into each chunk's `TerrainSplat` once and never revisited: a map that
        // arrived a frame after the chunks would never be drawn. One that
        // cannot load is not worth the terrain, though -- unlike a missing
        // layer, a missing map has an obvious stand-in -- so that layer is
        // drawn without it, with a warning.
        let data_maps = [
            (
                "normal map",
                "flat",
                [
                    terrain.layer0_normal_path.as_deref(),
                    terrain.layer1_normal_path.as_deref(),
                    terrain.layer2_normal_path.as_deref(),
                    terrain.layer3_normal_path.as_deref(),
                ],
            ),
            (
                "ORM map",
                "with the terrain's own roughness",
                [
                    terrain.layer0_orm_path.as_deref(),
                    terrain.layer1_orm_path.as_deref(),
                    terrain.layer2_orm_path.as_deref(),
                    terrain.layer3_orm_path.as_deref(),
                ],
            ),
        ];
        let mut data_ids = [[None; 4]; 2];
        let mut maps_pending = false;
        for ((what, instead, paths), ids) in data_maps.into_iter().zip(&mut data_ids) {
            for (i, path) in paths.into_iter().enumerate() {
                let Some(path) = path else {
                    continue;
                };
                match texture_cache.upload_data(path, &asset_server, &mut textures, tex_reg) {
                    Some(id) => ids[i] = Some(id),
                    None if texture_cache.gave_up(path) => {
                        warn!(
                            "[terrain] cannot load the {what} of layer {i} ('{path}') of '{}'; \
                             that layer is drawn {instead}",
                            terrain.heightmap_path
                        );
                    }
                    None => maps_pending = true,
                }
            }
        }
        if maps_pending {
            continue;
        }
        let [normal_ids, orm_ids] = data_ids;

        let params = crate::terrain_chunking::ChunkParams {
            chunk_count: terrain.chunk_count,
            chunk_size: terrain.chunk_size,
            height_scale: terrain.height_scale,
        };

        let splatmap_override = match &pending.splatmap {
            None => None,
            Some(slot) => {
                let Some(tex) = textures.get(slot.handle()) else {
                    continue;
                };
                // The splatmap is read here, on the CPU, for the blend
                // weights baked into the chunk vertices. Nothing uploads it
                // as a texture, so nothing releases its pixels -- unless the
                // same image is also some material's texture, in which case
                // that upload may have. Said once, and the terrain is given
                // up, rather than baking weights out of an empty buffer.
                if tex.pixels_released {
                    warn!(
                        "[terrain] the splatmap of '{}' is also used as a material texture and \
                         its pixels were released after that upload (`release_pixels`); a \
                         splatmap is read on the CPU, so turn the setting off for that image",
                        terrain.heightmap_path
                    );
                    commands.entity(entity).remove::<PendingTerrain>();
                    continue;
                }
                Some(crate::terrain_chunking::SplatmapOverride {
                    width: tex.width,
                    height: tex.height,
                    data: tex.data.clone(),
                })
            }
        };

        let chunks = crate::terrain_chunking::generate_chunks_with_splatmap(
            heightmap,
            &params,
            splatmap_override.as_ref(),
            1,
        );
        // Two extra, lower-resolution mesh variants of the SAME chunks above,
        // from the same heightmap/params -- used ONLY to populate each
        // chunk's `LodLevels.mesh_ids` below. Their `heightfield_*` fields
        // are never read: the `Collider` a few lines down is built
        // exclusively from `chunks` (texel_stride 1), never from these.
        let lod1_chunks = crate::terrain_chunking::generate_chunks_with_splatmap(
            heightmap,
            &params,
            splatmap_override.as_ref(),
            CHUNK_LOD_1_TEXEL_STRIDE,
        );
        let lod2_chunks = crate::terrain_chunking::generate_chunks_with_splatmap(
            heightmap,
            &params,
            splatmap_override.as_ref(),
            CHUNK_LOD_2_TEXEL_STRIDE,
        );

        // Rapier's heightfield shape is centered on its own local origin
        // (confirmed against `bsengine-physics`'s
        // `heightfield_collider_supports_a_dynamic_body_at_the_expected_height`
        // test, which drops a body at the horizontal center of a heightfield
        // placed at `Transform::from_position(Vec3::ZERO)` and expects it to
        // land), while `ChunkData::vertices`/`world_offset` describe the
        // chunk's *min corner* in chunk-local space (see
        // `terrain_chunking::generate_chunks`). So the physics body has to
        // sit half a chunk further in +x/+z than the render `Transform`, or
        // collision would happen `chunk_size / 2` away from what is drawn.
        let half_chunk = Vec3::new(params.chunk_size / 2.0, 0.0, params.chunk_size / 2.0);

        for ((chunk, lod1_chunk), lod2_chunk) in
            chunks.into_iter().zip(lod1_chunks).zip(lod2_chunks)
        {
            let mesh_id = mesh_reg.register(&chunk.vertices, &chunk.indices);
            let lod1_mesh_id = mesh_reg.register(&lod1_chunk.vertices, &lod1_chunk.indices);
            let lod2_mesh_id = mesh_reg.register(&lod2_chunk.vertices, &lod2_chunk.indices);
            let weight_bytes: Vec<u8> = chunk.splat_weights.iter().flatten().copied().collect();
            let weight_id = tex_reg.load_from_rgba(
                chunk.heightfield_cols as u32,
                chunk.heightfield_rows as u32,
                &weight_bytes,
            );
            let world_min_corner =
                transform.position.0 + Vec3::new(chunk.world_offset.0, 0.0, chunk.world_offset.1);

            // Read before `chunk.heightfield_heights` is moved into the
            // `Collider` below. The occluder box rises from local y=0 to the
            // chunk's LOWEST height, so it stays under the real surface at
            // every point -- the conservative rule `Occluder` documents. An
            // all-zero chunk yields a zero-height box, which occludes
            // nothing: correct, and safe. `.max(0.0)` keeps the box's
            // half-extent non-negative even for a terrain authored with a
            // negative `height_scale`.
            let min_height = chunk
                .heightfield_heights
                .iter()
                .copied()
                .fold(f32::INFINITY, f32::min)
                .max(0.0);
            let half_chunk_extent = params.chunk_size / 2.0;

            commands.spawn((
                Transform::from_position(world_min_corner),
                MeshRenderer { mesh_id },
                TerrainSplat {
                    weight_texture_id: weight_id,
                    layer_texture_ids: layer_ids,
                    layer_normal_texture_ids: normal_ids,
                    layer_orm_texture_ids: orm_ids,
                    mean_weights: TerrainSplat::mean_weights_of(&chunk.splat_weights),
                },
                LodLevels {
                    mesh_ids: vec![lod1_mesh_id, lod2_mesh_id],
                    switch_distances: vec![
                        params.chunk_size * CHUNK_LOD_DISTANCE_1_RATIO,
                        params.chunk_size * CHUNK_LOD_DISTANCE_2_RATIO,
                    ],
                    hysteresis_band: params.chunk_size * CHUNK_LOD_HYSTERESIS_BAND_RATIO,
                    current_index: None,
                },
                // Local space: the chunk's mesh spans `(0,0)..(chunk_size,
                // chunk_size)` while its `Transform` sits at the min corner,
                // so the box's center x/z are `chunk_size / 2`, not zero.
                Occluder {
                    center: Vec3::new(half_chunk_extent, min_height / 2.0, half_chunk_extent)
                        .into(),
                    half_extents: Vec3::new(half_chunk_extent, min_height / 2.0, half_chunk_extent)
                        .into(),
                },
                TerrainChunkOf(entity),
                RigidBody::fixed(),
                // The heightfield below is built ONLY from `chunk`
                // (texel_stride 1, full resolution) -- never from
                // `lod1_chunk`/`lod2_chunk`. LOD is a rendering-only
                // concept (see `LodLevels` above); it must never be
                // reachable from anything that determines collision.
                Collider {
                    shape: ColliderShape::Heightfield {
                        heights: chunk.heightfield_heights,
                        rows: chunk.heightfield_rows,
                        cols: chunk.heightfield_cols,
                        scale: Vec3::new(params.chunk_size, 1.0, params.chunk_size).into(),
                    },
                    restitution: 0.0,
                    friction: 0.8,
                    density: 1.0,
                    sensor: false,
                },
                PhysicsInput {
                    position: (world_min_corner + half_chunk).into(),
                    rotation: Quat::IDENTITY.into(),
                },
            ));
        }

        commands
            .entity(entity)
            .insert(TerrainChunksGenerated)
            .remove::<PendingTerrain>();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsengine_rhi_wgpu::WgpuRHIPlugin;

    /// Encodes `values` (row-major, `width * height` long) as a 16-bit
    /// grayscale PNG, the format `HeightmapAssetLoader` decodes. Mirrors
    /// `heightmap_loader`'s own `make_test_png_16bit_gray` test helper.
    fn make_test_png_16bit_gray(width: u32, height: u32, values: &[u16]) -> Vec<u8> {
        let img: image::ImageBuffer<image::Luma<u16>, Vec<u16>> =
            image::ImageBuffer::from_raw(width, height, values.to_vec())
                .expect("test fixture dimensions must match values.len()");
        let mut bytes = Vec::new();
        image::DynamicImage::ImageLuma16(img)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .expect("encoding the test fixture PNG failed");
        bytes
    }

    /// The directory every fixture here is written to, one per test process,
    /// and the project each test app has (`fixture_project`): assets load by
    /// their project path, so a heightmap in the temp directory's root would
    /// be outside the project and never read.
    fn fixture_dir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bsengine_terrain_fixtures_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create the fixture directory");
        dir
    }

    /// [`fixture_dir`] as the test app's `ProjectDir`.
    fn fixture_project() -> bsengine_core::ProjectDir {
        bsengine_core::ProjectDir(fixture_dir().to_string_lossy().into_owned())
    }

    /// Writes a small real heightmap PNG to a fresh path under the temp
    /// directory (one per call, so parallel tests don't collide) and returns
    /// its path as a `String` -- the same shape `Terrain::heightmap_path`
    /// expects, and the same "write bytes with `image` at test time rather
    /// than committing a binary fixture" approach
    /// `texture_asset_loads_async_and_becomes_available` (bsengine-asset)
    /// uses for its own PNG.
    fn write_test_heightmap(name: &str, width: u32, height: u32, values: &[u16]) -> String {
        let bytes = make_test_png_16bit_gray(width, height, values);
        let path = fixture_dir().join(format!(
            "bsengine_terrain_test_{name}_{}.png",
            std::process::id()
        ));
        std::fs::write(&path, bytes).expect("write test heightmap fixture");
        path.to_str().unwrap().to_owned()
    }

    /// Writes a tiny 2x2 solid-color PNG to a fresh path under the temp
    /// directory (one per call, so parallel tests don't collide -- `name`
    /// must be distinct per call site, the same convention
    /// `write_test_heightmap` uses) and returns its path as a `String`, the
    /// same shape `Terrain::layer0..3_texture_path` expect.
    fn write_test_texture(name: &str, rgba: [u8; 4]) -> String {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
        let path = fixture_dir().join(format!(
            "bsengine_terrain_test_tex_{name}_{}.png",
            std::process::id()
        ));
        img.save(&path).expect("write test texture fixture");
        path.to_str().unwrap().to_owned()
    }

    /// Inserts a real `GpuMeshRegistry`, backed by a real headless `wgpu`
    /// device -- not a stand-in, the same type the renderer uses.
    ///
    /// `WgpuRHIPlugin::windowed()` only builds one once a `WindowHandle`
    /// (created by winit) exists, so a window-less headless test has to
    /// construct it directly. Mirrors `bsengine-gltf`'s
    /// `insert_headless_gpu_registries` test helper, trimmed to only the
    /// registry `generate_terrain_chunks` actually reads for meshes -- see
    /// `insert_headless_texture_registry` below for its texture counterpart.
    fn insert_headless_mesh_registry(app: &mut bevy_app::App) {
        // The renderer's instance and adapter choice, so a run pinned by
        // `WGPU_BACKEND` / `WGPU_ADAPTER_NAME` runs these tests there too.
        let instance = bsengine_rhi_wgpu::surface::new_instance();
        let adapter = pollster::block_on(bsengine_rhi_wgpu::surface::pick_adapter(&instance, None))
            .expect("a headless adapter; the rest of this suite already requires one");
        let (device, _queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("bsengine-app terrain test device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults(),
                memory_hints: wgpu::MemoryHints::default(),
                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                trace: wgpu::Trace::Off,
            }))
            .expect("headless device request");
        app.insert_resource(GpuMeshRegistry::new(std::sync::Arc::new(device)));
    }

    /// Inserts a real `GpuTextureRegistry`, backed by a real headless `wgpu`
    /// device/queue -- not a stand-in, the same type the renderer uses.
    /// Sibling to `insert_headless_mesh_registry` above, needed now that
    /// `generate_terrain_chunks` uploads layer/weight textures too.
    fn insert_headless_texture_registry(app: &mut bevy_app::App) {
        // As `insert_headless_mesh_registry`: the renderer's choice.
        let instance = bsengine_rhi_wgpu::surface::new_instance();
        let adapter = pollster::block_on(bsengine_rhi_wgpu::surface::pick_adapter(&instance, None))
            .expect("a headless adapter");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("bsengine-app terrain test texture device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            memory_hints: wgpu::MemoryHints::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            trace: wgpu::Trace::Off,
        }))
        .expect("headless device request");
        let device = std::sync::Arc::new(device);
        let queue = std::sync::Arc::new(queue);
        app.insert_resource(GpuTextureRegistry::new(device, queue));
    }

    /// An app with everything `generate_terrain_chunks` needs: a real
    /// `AssetServer` (`AssetPlugin`), real headless `GpuMeshRegistry`/
    /// `GpuTextureRegistry`s, and `TerrainPlugin` itself.
    fn test_app() -> bevy_app::App {
        let mut app = crate::new_app();
        app.insert_resource(fixture_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(TerrainPlugin);
        insert_headless_mesh_registry(&mut app);
        insert_headless_texture_registry(&mut app);
        app
    }

    /// Steps `app` until `entity` carries `TerrainChunksGenerated`, or panics
    /// after a generous frame budget -- loads finish on a background thread,
    /// so the exact landing frame isn't fixed.
    fn run_until_generated(app: &mut bevy_app::App, entity: Entity) {
        for _ in 0..200 {
            app.update();
            if app.world().get::<TerrainChunksGenerated>(entity).is_some() {
                return;
            }
        }
        panic!("terrain chunks were not generated within 200 frames");
    }

    #[test]
    fn terrain_plugin_builds_and_runs() {
        let mut app = test_app();
        app.update();
    }

    #[test]
    fn no_registry_leaves_terrain_intact() {
        // Mirrors bsengine-gltf's `no_registry_leaves_gltf_asset_intact`:
        // without a GpuMeshRegistry, the system must retry forever rather
        // than silently dropping the Terrain.
        let mut app = crate::new_app();
        app.insert_resource(fixture_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(TerrainPlugin);
        let path = write_test_heightmap("no-registry", 5, 5, &[0u16; 25]);
        let e = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (1, 1),
                    chunk_size: 10.0,
                    height_scale: 1.0,
                    layer0_texture_path: write_test_texture("no-registry-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("no-registry-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("no-registry-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("no-registry-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();
        for _ in 0..50 {
            app.update();
        }
        assert!(
            app.world().get::<Terrain>(e).is_some(),
            "Terrain should remain when GpuMeshRegistry is unavailable"
        );
        assert!(
            app.world().get::<TerrainChunksGenerated>(e).is_none(),
            "chunks must never be generated without a GpuMeshRegistry"
        );
    }

    #[test]
    fn missing_heightmap_is_given_up_on_instead_of_retried_forever() {
        let mut app = test_app();
        let e = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: "definitely/not/a/real/heightmap.png".to_string(),
                    chunk_count: (1, 1),
                    chunk_size: 10.0,
                    height_scale: 1.0,
                    layer0_texture_path: write_test_texture(
                        "missing-heightmap-l0",
                        [50, 200, 50, 255],
                    ),
                    layer1_texture_path: write_test_texture(
                        "missing-heightmap-l1",
                        [120, 120, 120, 255],
                    ),
                    layer2_texture_path: write_test_texture(
                        "missing-heightmap-l2",
                        [110, 80, 40, 255],
                    ),
                    layer3_texture_path: write_test_texture(
                        "missing-heightmap-l3",
                        [240, 240, 250, 255],
                    ),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        let mut gave_up = false;
        for _ in 0..200 {
            app.update();
            if app.world().get::<PendingTerrain>(e).is_none()
                && app.world().get::<TerrainChunksGenerated>(e).is_none()
            {
                // PendingTerrain was inserted then removed on failure -- give
                // the request frame a chance to land before checking.
                if app.world().get::<Terrain>(e).is_some() {
                    gave_up = true;
                    break;
                }
            }
        }
        assert!(
            gave_up,
            "a Terrain with an unloadable heightmap path must give up on \
             PendingTerrain, not retry it every frame forever"
        );
    }

    /// The end-to-end property this whole item exists for: a real 16-bit
    /// heightmap PNG, loaded async, turns into real chunk entities carrying a
    /// render mesh and a Rapier heightfield collider -- both derived from the
    /// same sampled height grid, per `terrain_chunking::generate_chunks`.
    #[test]
    fn terrain_spawns_the_expected_chunk_entities_with_render_and_physics_components() {
        let mut app = test_app();

        // A 9x9 heightmap divided into 2x2 chunks -- large enough that the
        // remainder-absorption path in `generate_chunks` is exercised too
        // (9 does not evenly divide by 2).
        let mut values = vec![0u16; 9 * 9];
        for (i, v) in values.iter_mut().enumerate() {
            *v = (i as u16 * 100) % u16::MAX;
        }
        let path = write_test_heightmap("chunks", 9, 9, &values);

        let chunk_count = (2u32, 2u32);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count,
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("chunks-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("chunks-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("chunks-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("chunks-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::from_position(Vec3::new(100.0, 0.0, -50.0)),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let mut query = app
            .world_mut()
            .query_filtered::<Entity, bevy_ecs::prelude::With<MeshRenderer>>();
        let chunk_entities: Vec<Entity> = query.iter(app.world()).collect();

        assert_eq!(
            chunk_entities.len(),
            (chunk_count.0 * chunk_count.1) as usize,
            "expected one chunk entity per (chunk_count.0 * chunk_count.1)"
        );

        for chunk in &chunk_entities {
            assert!(
                app.world().get::<MeshRenderer>(*chunk).is_some(),
                "every chunk must carry a MeshRenderer"
            );
            let rigid_body = app.world().get::<RigidBody>(*chunk);
            assert!(
                rigid_body.is_some(),
                "every chunk must carry a RigidBody so spawn_bodies picks it up"
            );
            let collider = app
                .world()
                .get::<Collider>(*chunk)
                .expect("every chunk must carry a Collider");
            assert!(
                matches!(collider.shape, ColliderShape::Heightfield { .. }),
                "a terrain chunk's collider must be a Heightfield, got {:?}",
                collider.shape
            );
        }
    }

    /// Verifies the centering fix documented on `half_chunk` above: a
    /// dynamic ball dropped above the middle of chunk (0, 0) must come to
    /// rest at that chunk's actual sampled height, not fall through (which
    /// is what happens if the physics body is misplaced by `chunk_size / 2`
    /// relative to where the collider's height data says the surface is).
    #[test]
    fn a_dropped_body_lands_on_the_chunk_it_visually_sits_above() {
        let mut app = test_app();
        app.add_plugins(bsengine_physics::PhysicsPlugin);

        // Flat, single-chunk terrain at a known height so the expected
        // resting position is unambiguous.
        let flat_height_raw: u16 = 32768; // -> (32768 / 65535) * height_scale
        let height_scale = 20.0f32;
        let expected_height = (flat_height_raw as f32 / u16::MAX as f32) * height_scale;

        let values = vec![flat_height_raw; 4 * 4];
        let path = write_test_heightmap("flat-drop", 4, 4, &values);

        let chunk_size = 10.0;
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (1, 1),
                    chunk_size,
                    height_scale,
                    layer0_texture_path: write_test_texture("flat-drop-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("flat-drop-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("flat-drop-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("flat-drop-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::from_position(Vec3::ZERO),
            ))
            .id();
        run_until_generated(&mut app, terrain_entity);

        // Drop a ball above the middle of the (only) chunk -- i.e. at
        // world (chunk_size / 2, y, chunk_size / 2), matching `half_chunk`.
        let radius = 0.5;
        let drop_xz = chunk_size / 2.0;
        let start = Vec3::new(drop_xz, expected_height + 10.0, drop_xz);
        let ball = app
            .world_mut()
            .spawn((
                Transform::from_position(start),
                bsengine_physics::RigidBody::dynamic(),
                bsengine_physics::Collider::ball(radius),
                bsengine_physics::PhysicsInput {
                    position: start.into(),
                    rotation: Quat::IDENTITY.into(),
                },
            ))
            .id();

        for _ in 0..200 {
            app.update();
        }

        let y = app.world().get::<Transform>(ball).unwrap().position.0.y;
        let expected = expected_height + radius;
        assert!(
            (y - expected).abs() < 0.1,
            "expected the ball to rest at y ~= {expected} (terrain height {expected_height} \
             + radius {radius}), but it settled at y={y} -- the heightfield collider is not \
             where the rendered chunk says it is"
        );
    }

    /// The property this task adds: once a `Terrain`'s heightmap and all 4
    /// layer textures have loaded, every spawned chunk entity carries a
    /// `TerrainSplat` whose weight texture and all 4 layer textures are real,
    /// registered `GpuTextureRegistry` ids -- not the zero-valued default a
    /// forgotten field would leave behind (`GpuTextureRegistry` ids start at
    /// 1; 0 is never issued, see `GpuTextureRegistry::new`/`load_from_rgba`).
    #[test]
    fn terrain_chunks_carry_a_terrain_splat_with_real_texture_ids() {
        let mut app = test_app();

        let values = vec![10_000u16; 5 * 5];
        let path = write_test_heightmap("splat", 5, 5, &values);

        let chunk_count = (2u32, 1u32);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count,
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("splat-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("splat-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("splat-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("splat-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let mut query = app
            .world_mut()
            .query_filtered::<Entity, bevy_ecs::prelude::With<MeshRenderer>>();
        let chunk_entities: Vec<Entity> = query.iter(app.world()).collect();
        assert_eq!(
            chunk_entities.len(),
            (chunk_count.0 * chunk_count.1) as usize,
            "expected one chunk entity per (chunk_count.0 * chunk_count.1)"
        );

        // The four layers are the texture cache's uploads, not the terrain's
        // own: every chunk's ids are exactly the ids the cache holds for the
        // four paths, and the cache uploaded exactly four images. A terrain
        // that uploaded its own copies would carry ids the cache never
        // handed out, and `release_pixels` would be back to unsafe.
        let cache = app.world().resource::<TextureCache>();
        let terrain = app.world().get::<Terrain>(terrain_entity).expect("terrain");
        let layer_paths = [
            &terrain.layer0_texture_path,
            &terrain.layer1_texture_path,
            &terrain.layer2_texture_path,
            &terrain.layer3_texture_path,
        ];
        let cached: Vec<u64> = layer_paths
            .iter()
            .map(|path| {
                cache
                    .id_for(path)
                    .unwrap_or_else(|| panic!("the cache must hold layer {path}"))
            })
            .collect();
        assert_eq!(
            cache.uploaded_count(),
            4,
            "four layer images, four uploads -- none by the terrain itself"
        );

        for chunk in &chunk_entities {
            let splat = app
                .world()
                .get::<TerrainSplat>(*chunk)
                .expect("every chunk must carry a TerrainSplat");
            assert!(
                splat.weight_texture_id > 0,
                "weight_texture_id must be a real registered id, got {}",
                splat.weight_texture_id
            );
            for (i, id) in splat.layer_texture_ids.iter().enumerate() {
                assert!(
                    *id > 0,
                    "layer_texture_ids[{i}] must be a real registered id, got {id}"
                );
            }
            assert_eq!(
                splat.layer_texture_ids.as_slice(),
                cached.as_slice(),
                "every chunk must draw the cache's copy of each layer"
            );
        }
    }

    /// Realtime GI bounces light off each chunk with its layers' colours,
    /// mixed by how much of it each covers -- not white, which is what the
    /// chunk's `MeshRenderer` (the shadow pass's untextured copy) gave it.
    ///
    /// The splatmap paints the two left columns of a 4x4 heightmap red's
    /// layer and the rest green's. The left chunk's vertices are columns
    /// 0, 1, 2: two thirds red. The right chunk's are 2, 3 and 4 (read as 3,
    /// the edge): all green. Pure primaries, so their sRGB decoding is exact
    /// and the expected colours are exact too.
    #[test]
    fn realtime_gi_bounces_each_chunk_with_its_layers_colours() {
        let mut app = test_app();
        let heightmap = write_test_heightmap("gi-albedo", 4, 4, &[10_000u16; 16]);
        let splat = image::RgbaImage::from_fn(4, 4, |x, _| {
            if x < 2 {
                image::Rgba([255, 0, 0, 0])
            } else {
                image::Rgba([0, 255, 0, 0])
            }
        });
        let splat_path = fixture_dir().join(format!(
            "bsengine_terrain_test_gi_albedo_splat_{}.png",
            std::process::id()
        ));
        splat.save(&splat_path).expect("write the splatmap fixture");
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: heightmap,
                    chunk_count: (2, 1),
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("gi-l0", [255, 0, 0, 255]),
                    layer1_texture_path: write_test_texture("gi-l1", [0, 255, 0, 255]),
                    layer2_texture_path: write_test_texture("gi-l2", [0, 0, 255, 255]),
                    layer3_texture_path: write_test_texture("gi-l3", [188, 188, 188, 255]),
                    splatmap_path: Some(splat_path.to_str().unwrap().to_owned()),
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();
        run_until_generated(&mut app, terrain_entity);

        // The chunks, left to right, by their mesh -- what a GI row names.
        let mut q = app
            .world_mut()
            .query_filtered::<(&Transform, &MeshRenderer), bevy_ecs::prelude::With<TerrainSplat>>();
        let mut chunks: Vec<(f32, u64)> = q
            .iter(app.world())
            .map(|(t, m)| (t.position.0.x, m.mesh_id))
            .collect();
        chunks.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(chunks.len(), 2, "premise: two chunks");

        let rows = bsengine_render::gi_scene::dynamic_rows(app.world_mut());
        let albedo_of = |mesh_id: u64| {
            rows.iter()
                .find(|r| r.mesh_id == mesh_id)
                .unwrap_or_else(|| panic!("realtime GI must trace chunk mesh {mesh_id}"))
                .albedo
        };
        for (mesh_id, expected) in [
            (chunks[0].1, Vec3::new(2.0 / 3.0, 1.0 / 3.0, 0.0)),
            (chunks[1].1, Vec3::new(0.0, 1.0, 0.0)),
        ] {
            let got = albedo_of(mesh_id);
            assert!(
                (got - expected).abs().max_element() < 1e-3,
                "chunk mesh {mesh_id}: GI albedo {got}, expected {expected}"
            );
        }
        assert!(
            rows.iter().all(|r| r.emissive == Vec3::ZERO),
            "a terrain emits nothing, as the renderer draws it"
        );
    }

    /// A layer's normal map reaches every chunk, as the cache's *data* copy:
    /// the linear upload, not the sRGB one a colour texture of the same file
    /// would get -- decoded through sRGB every texel would point elsewhere.
    /// The layers without one carry `None`, which draws them flat. An ORM map
    /// goes the same way, into its own slot: on another layer here, so a
    /// loader that put one kind's ids in the other's slot is seen.
    #[test]
    fn a_layers_normal_and_orm_maps_reach_every_chunk_as_their_linear_uploads() {
        let mut app = test_app();
        let path = write_test_heightmap("normals", 5, 5, &[10_000u16; 25]);
        let normal = write_test_texture("normals-n1", [200, 128, 255, 255]);
        let orm = write_test_texture("normals-orm2", [255, 60, 200, 255]);

        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (2, 1),
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("normals-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("normals-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("normals-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("normals-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: Some(normal.clone()),
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: Some(orm.clone()),
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let cache = app.world().resource::<TextureCache>();
        let linear = cache
            .id_for_data(&normal)
            .expect("the normal map is uploaded through the cache, as data");
        assert_eq!(
            cache.id_for(&normal),
            None,
            "and only as data: no colour (sRGB) copy of it exists"
        );
        let linear_orm = cache
            .id_for_data(&orm)
            .expect("the ORM map is uploaded through the cache, as data");
        assert_eq!(cache.id_for(&orm), None, "and only as data");
        let mut query = app.world_mut().query::<&TerrainSplat>();
        let splats: Vec<_> = query.iter(app.world()).collect();
        assert_eq!(splats.len(), 2, "premise: both chunks spawned");
        for splat in splats {
            assert_eq!(
                splat.layer_normal_texture_ids,
                [None, Some(linear), None, None]
            );
            assert_eq!(
                splat.layer_orm_texture_ids,
                [None, None, Some(linear_orm), None]
            );
        }
    }

    /// A normal map that cannot load is given up on -- the terrain still
    /// spawns, that layer flat. A missing layer *colour* gives the whole
    /// terrain up (there is nothing sensible to draw instead); a missing
    /// normal map has an exact stand-in, and waiting on it forever would
    /// lose the terrain to a cosmetic.
    #[test]
    fn a_normal_map_that_cannot_load_leaves_its_layer_flat() {
        let mut app = test_app();
        let path = write_test_heightmap("normals-missing", 5, 5, &[10_000u16; 25]);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (1, 1),
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("nm-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("nm-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("nm-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("nm-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: Some(
                        fixture_dir()
                            .join("bsengine_terrain_no_such_normal_map.png")
                            .to_str()
                            .unwrap()
                            .to_owned(),
                    ),
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    // An ORM map is given up on the same way.
                    layer1_orm_path: Some(
                        fixture_dir()
                            .join("bsengine_terrain_no_such_orm_map.png")
                            .to_str()
                            .unwrap()
                            .to_owned(),
                    ),
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let mut query = app.world_mut().query::<&TerrainSplat>();
        let splat = query.single(app.world()).expect("the one chunk spawned");
        assert_eq!(splat.layer_normal_texture_ids, [None; 4]);
        assert_eq!(splat.layer_orm_texture_ids, [None; 4]);
    }

    #[test]
    fn every_chunk_carries_a_terrain_chunk_of_pointing_back_to_its_terrain() {
        let mut app = test_app();
        let path = write_test_heightmap("chunk-of", 5, 5, &[10_000u16; 25]);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (2, 1),
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("chunk-of-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("chunk-of-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("chunk-of-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("chunk-of-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();
        run_until_generated(&mut app, terrain_entity);

        let mut query = app.world_mut().query::<&TerrainChunkOf>();
        let backrefs: Vec<Entity> = query.iter(app.world()).map(|c| c.0).collect();
        assert_eq!(
            backrefs.len(),
            2,
            "one chunk per (chunk_count.0 * chunk_count.1)"
        );
        assert!(
            backrefs.iter().all(|&e| e == terrain_entity),
            "every chunk's TerrainChunkOf must point at the Terrain entity it came from"
        );
    }

    /// A terrain's `Lightmap` reaches every chunk -- the renderer reads it
    /// there -- whether it was on the terrain before the chunks were spawned
    /// (a scene load: `.lightmaps` is applied before the heightmap has
    /// loaded) or arrived after (the editor's Bake applying a new one to an
    /// open scene); a change reaches them too, and so does its removal.
    /// Only that terrain's chunks: a second terrain's stay without.
    #[test]
    fn a_terrains_lightmap_reaches_its_chunks_and_only_its_own() {
        let mut app = test_app();
        let terrain = |name: &str| Terrain {
            heightmap_path: write_test_heightmap(name, 5, 5, &[10_000u16; 25]),
            chunk_count: (2, 1),
            chunk_size: 8.0,
            height_scale: 5.0,
            layer0_texture_path: write_test_texture(&format!("{name}-l0"), [50, 200, 50, 255]),
            layer1_texture_path: write_test_texture(&format!("{name}-l1"), [120, 120, 120, 255]),
            layer2_texture_path: write_test_texture(&format!("{name}-l2"), [110, 80, 40, 255]),
            layer3_texture_path: write_test_texture(&format!("{name}-l3"), [240, 240, 250, 255]),
            splatmap_path: None,
            layer0_normal_path: None,
            layer1_normal_path: None,
            layer2_normal_path: None,
            layer3_normal_path: None,
            layer0_orm_path: None,
            layer1_orm_path: None,
            layer2_orm_path: None,
            layer3_orm_path: None,
        };
        let baked = Lightmap {
            texture_path: "assets/lightmaps/s/lightmap_0.png".into(),
            direction_path: "assets/lightmaps/s/lightmap_0_dir.png".into(),
            scale_offset: [0.5, 0.25, 0.125, 0.0625],
        };
        // Given before its chunks exist, as a scene load gives it.
        let lit = app
            .world_mut()
            .spawn((terrain("lm-lit"), Transform::default(), baked.clone()))
            .id();
        let other = app
            .world_mut()
            .spawn((terrain("lm-other"), Transform::default()))
            .id();
        run_until_generated(&mut app, lit);
        run_until_generated(&mut app, other);
        app.update();

        let chunks_of = |app: &mut bevy_app::App, terrain: Entity| -> Vec<Option<Lightmap>> {
            let mut q = app
                .world_mut()
                .query::<(&TerrainChunkOf, Option<&Lightmap>)>();
            q.iter(app.world())
                .filter(|(of, _)| of.0 == terrain)
                .map(|(_, l)| l.cloned())
                .collect()
        };
        // The premise: each terrain has its two chunks to look at.
        assert_eq!(chunks_of(&mut app, lit).len(), 2);
        assert_eq!(chunks_of(&mut app, other).len(), 2);
        assert_eq!(chunks_of(&mut app, lit), vec![Some(baked.clone()); 2]);
        assert_eq!(chunks_of(&mut app, other), vec![None; 2]);

        // Arrives after the chunks: a re-bake into another rectangle.
        let rebaked = Lightmap {
            scale_offset: [1.0, 1.0, 0.0, 0.0],
            ..baked.clone()
        };
        app.world_mut().entity_mut(lit).insert(rebaked.clone());
        app.world_mut().entity_mut(other).insert(baked.clone());
        app.update();
        assert_eq!(chunks_of(&mut app, lit), vec![Some(rebaked); 2]);
        assert_eq!(chunks_of(&mut app, other), vec![Some(baked); 2]);

        app.world_mut().entity_mut(lit).remove::<Lightmap>();
        app.update();
        assert_eq!(chunks_of(&mut app, lit), vec![None; 2]);
    }

    /// Mirrors `terrain_chunks_carry_a_terrain_splat_with_real_texture_ids`'s
    /// shape, but for `LodLevels`: every chunk must carry two extra, real,
    /// distinct registered mesh ids (not the zero-valued default a forgotten
    /// registration would leave behind -- `GpuMeshRegistry` ids start at 1,
    /// see `terrain_chunks_carry_a_terrain_splat_with_real_texture_ids`'s own
    /// reasoning for its texture-id counterpart), and neither may collide
    /// with each other or with the chunk's own full-resolution
    /// `MeshRenderer.mesh_id`.
    #[test]
    fn terrain_chunks_carry_lod_levels_with_real_distinct_mesh_ids() {
        let mut app = test_app();

        let mut values = vec![0u16; 9 * 9];
        for (i, v) in values.iter_mut().enumerate() {
            *v = (i as u16 * 100) % u16::MAX;
        }
        let path = write_test_heightmap("lod", 9, 9, &values);

        let chunk_count = (2u32, 2u32);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count,
                    chunk_size: 8.0,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("lod-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("lod-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("lod-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("lod-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let mut query = app.world_mut().query::<(&MeshRenderer, &LodLevels)>();
        let chunks: Vec<(MeshRenderer, LodLevels)> = query
            .iter(app.world())
            .map(|(mr, lod)| (mr.clone(), lod.clone()))
            .collect();
        assert_eq!(
            chunks.len(),
            (chunk_count.0 * chunk_count.1) as usize,
            "expected one chunk entity per (chunk_count.0 * chunk_count.1)"
        );

        for (mesh_renderer, lod) in &chunks {
            assert_eq!(
                lod.mesh_ids.len(),
                2,
                "expected exactly 2 extra LOD mesh ids, got {:?}",
                lod.mesh_ids
            );
            for (i, id) in lod.mesh_ids.iter().enumerate() {
                assert!(
                    *id > 0,
                    "lod.mesh_ids[{i}] must be a real registered id, got {id}"
                );
            }
            assert_ne!(
                lod.mesh_ids[0], lod.mesh_ids[1],
                "the two LOD mesh ids must be distinct registrations"
            );
            assert_ne!(
                lod.mesh_ids[0], mesh_renderer.mesh_id,
                "LOD 1's mesh id must not collide with the full-res mesh id"
            );
            assert_ne!(
                lod.mesh_ids[1], mesh_renderer.mesh_id,
                "LOD 2's mesh id must not collide with the full-res mesh id"
            );
        }
    }

    /// The non-negotiable physics invariant this whole task exists to prove:
    /// a terrain chunk's `Collider` is built exclusively from full-resolution
    /// height data, completely independent of which LOD level is (or would
    /// be) selected for rendering. Mirrors
    /// `a_dropped_body_lands_on_the_chunk_it_visually_sits_above`'s setup,
    /// but additionally forces `LodLevels.current_index` to `Some(1)`
    /// (simulating "far away, lowest detail selected") before dropping the
    /// body -- if that render-only selection ever became reachable from
    /// collision, the ball would land at the wrong height (or not on the
    /// terrain at all, since a lower-res mesh's height samples don't
    /// necessarily coincide with the ball's drop point).
    #[test]
    fn a_dropped_body_lands_at_the_same_height_regardless_of_terrain_lod() {
        let mut app = test_app();
        app.add_plugins(bsengine_physics::PhysicsPlugin);

        let flat_height_raw: u16 = 32768; // -> (32768 / 65535) * height_scale
        let height_scale = 20.0f32;
        let expected_height = (flat_height_raw as f32 / u16::MAX as f32) * height_scale;

        let values = vec![flat_height_raw; 4 * 4];
        let path = write_test_heightmap("flat-drop-lod", 4, 4, &values);

        let chunk_size = 10.0;
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count: (1, 1),
                    chunk_size,
                    height_scale,
                    layer0_texture_path: write_test_texture("flat-drop-lod-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture(
                        "flat-drop-lod-l1",
                        [120, 120, 120, 255],
                    ),
                    layer2_texture_path: write_test_texture("flat-drop-lod-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture(
                        "flat-drop-lod-l3",
                        [240, 240, 250, 255],
                    ),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::from_position(Vec3::ZERO),
            ))
            .id();
        run_until_generated(&mut app, terrain_entity);

        // Force the render-only LOD selection to the lowest-detail level, as
        // if the camera were far away. This must have zero bearing on where
        // the collider is or how the body settles.
        let mut lod_query = app.world_mut().query::<(&TerrainChunkOf, &mut LodLevels)>();
        let mut forced_any = false;
        for (chunk_of, mut lod) in lod_query.iter_mut(app.world_mut()) {
            if chunk_of.0 == terrain_entity {
                lod.current_index = Some(1);
                forced_any = true;
            }
        }
        assert!(
            forced_any,
            "expected at least one chunk entity to force LodLevels.current_index on"
        );

        let radius = 0.5;
        let drop_xz = chunk_size / 2.0;
        let start = Vec3::new(drop_xz, expected_height + 10.0, drop_xz);
        let ball = app
            .world_mut()
            .spawn((
                Transform::from_position(start),
                bsengine_physics::RigidBody::dynamic(),
                bsengine_physics::Collider::ball(radius),
                bsengine_physics::PhysicsInput {
                    position: start.into(),
                    rotation: Quat::IDENTITY.into(),
                },
            ))
            .id();

        for _ in 0..200 {
            app.update();
        }

        let y = app.world().get::<Transform>(ball).unwrap().position.0.y;
        let expected = expected_height + radius;
        assert!(
            (y - expected).abs() < 0.1,
            "expected the ball to rest at y ~= {expected} (terrain height {expected_height} \
             + radius {radius}) regardless of the forced LOD selection, but it settled at \
             y={y} -- LOD must never be reachable from collision"
        );
    }

    /// Every terrain chunk must carry an `Occluder` whose box stays under the
    /// real surface: its top (`center.y + half_extents.y`) may never exceed
    /// the chunk's own minimum height. A box poking above the surface would
    /// claim coverage the terrain does not have, which is exactly the
    /// false-culling failure `Occluder`'s doc comment forbids. Horizontally
    /// the box spans the full chunk footprint, which is safe: the chunk mesh
    /// covers that whole footprint.
    ///
    /// The minimum is read back out of the chunk's own `Collider`
    /// heightfield rather than recomputed from the source heightmap, so the
    /// assertion proves the occluder and the collider agree about the same
    /// chunk's geometry.
    #[test]
    fn terrain_chunks_carry_a_conservative_occluder_under_the_surface() {
        let mut app = test_app();

        // Varied heights, all comfortably above zero, so every chunk's
        // minimum is a real non-degenerate value. A flat-at-zero heightmap
        // would pass trivially even for a box built from the maximum; this
        // one only passes if the minimum is genuinely used.
        let mut values = vec![0u16; 9 * 9];
        for (i, v) in values.iter_mut().enumerate() {
            *v = 8000 + (i as u16 * 700) % 50000;
        }
        let path = write_test_heightmap("occluder", 9, 9, &values);

        let chunk_size = 8.0f32;
        let chunk_count = (2u32, 2u32);
        let terrain_entity = app
            .world_mut()
            .spawn((
                Terrain {
                    heightmap_path: path,
                    chunk_count,
                    chunk_size,
                    height_scale: 5.0,
                    layer0_texture_path: write_test_texture("occluder-l0", [50, 200, 50, 255]),
                    layer1_texture_path: write_test_texture("occluder-l1", [120, 120, 120, 255]),
                    layer2_texture_path: write_test_texture("occluder-l2", [110, 80, 40, 255]),
                    layer3_texture_path: write_test_texture("occluder-l3", [240, 240, 250, 255]),
                    splatmap_path: None,
                    layer0_normal_path: None,
                    layer1_normal_path: None,
                    layer2_normal_path: None,
                    layer3_normal_path: None,
                    layer0_orm_path: None,
                    layer1_orm_path: None,
                    layer2_orm_path: None,
                    layer3_orm_path: None,
                },
                Transform::default(),
            ))
            .id();

        run_until_generated(&mut app, terrain_entity);

        let mut query = app.world_mut().query::<(&Occluder, &Collider)>();
        let chunks: Vec<(Occluder, Vec<f32>)> = query
            .iter(app.world())
            .map(|(occluder, collider)| {
                let ColliderShape::Heightfield { heights, .. } = &collider.shape else {
                    panic!(
                        "a terrain chunk's collider must be a Heightfield, got {:?}",
                        collider.shape
                    );
                };
                (*occluder, heights.clone())
            })
            .collect();
        assert_eq!(
            chunks.len(),
            (chunk_count.0 * chunk_count.1) as usize,
            "every chunk entity must carry an Occluder alongside its Collider"
        );

        let mut any_real_height = false;
        for (occluder, heights) in &chunks {
            assert!(
                !heights.is_empty(),
                "a chunk's heightfield must have samples to compare against"
            );
            let min_height = heights.iter().copied().fold(f32::INFINITY, f32::min);

            assert_eq!(
                occluder.half_extents.x,
                chunk_size / 2.0,
                "the occluder must span the chunk's full footprint in x"
            );
            assert_eq!(
                occluder.half_extents.z,
                chunk_size / 2.0,
                "the occluder must span the chunk's full footprint in z"
            );
            assert!(
                occluder.half_extents.x >= 0.0
                    && occluder.half_extents.y >= 0.0
                    && occluder.half_extents.z >= 0.0,
                "half_extents must be non-negative on every axis, got {:?}",
                occluder.half_extents
            );

            let box_top = occluder.center.y + occluder.half_extents.y;
            assert!(
                box_top <= min_height + 1e-4,
                "the occluder box's top ({box_top}) must stay under the chunk's lowest \
                 height ({min_height}) -- a box above the surface would occlude geometry \
                 the terrain does not actually cover (center {:?}, half_extents {:?})",
                occluder.center,
                occluder.half_extents
            );

            any_real_height |= occluder.half_extents.y > 0.0;
        }
        assert!(
            any_real_height,
            "at least one chunk of this above-zero heightmap must get a box with real \
             height -- an always-zero-height occluder would satisfy the conservative rule \
             by occluding nothing at all"
        );
    }
}
