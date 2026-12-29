use bevy_app::{App, Plugin, Update};
use bevy_ecs::prelude::*;
use bsengine_core::{AnimationPlayer, Material, Transform};
use bsengine_render::MeshRenderer;
use bsengine_rhi_wgpu::{GpuMeshRegistry, GpuTextureRegistry};
use tracing::warn;

use crate::loader::{GltfLoader, LoadedGltf};
use crate::skinned_mesh::{AnimationClipLibrary, SkinnedMesh};

/// Marker component requesting that a GLTF/GLB file be loaded onto this
/// entity; replaced by `MeshRenderer`/`Material` once loading completes.
/// `GltfPlugin` does not register this type for reflection, and that is
/// deliberate: the plugin is absent from the headless
/// `bsengine-runtime --test` app (it needs the GPU registries), so a
/// registration made here would be missing from exactly the host the E2E
/// replays run in. `bsengine_scene::register_gameplay_reflect_types` — which
/// both hosts call, and which already depends on this crate — registers it
/// instead.
#[derive(Component, Clone, Debug, bevy_reflect::Reflect)]
#[reflect(Component)]
pub struct GltfAsset {
    /// Filesystem path to the GLTF/GLB file to load.
    pub path: String,
}

impl GltfAsset {
    /// Creates a new `GltfAsset` pointing at the given file path.
    pub fn new(path: impl Into<String>) -> Self {
        Self { path: path.into() }
    }
}

/// Marker component requesting extra, lower-detail glTF files be loaded
/// for an entity that already has (or is about to have) a `MeshRenderer`
/// from its own `GltfAsset`/base mesh. Consumed by `load_lod_assets`,
/// which attaches `bsengine_render::components::LodLevels` once every
/// requested file has loaded.
///
/// Registered for reflection (R1: every public `#[derive(Component)]` type
/// must be registered), but not from here: `GltfPlugin::build` is the wrong
/// place for the exact reason `GltfAsset`'s own doc comment gives -- the
/// plugin is absent from the headless `bsengine-runtime --test` app (it
/// needs the GPU registries), so a registration made in this crate would be
/// missing from exactly the host the E2E replays run in.
/// `bsengine_scene::register_gameplay_reflect_types` -- which both hosts
/// call, and which already depends on this crate -- registers it instead,
/// right alongside `GltfAsset`.
#[derive(Component, Clone, Debug, bevy_reflect::Reflect)]
#[reflect(Component)]
pub struct LodRequest {
    /// Filesystem paths to the extra glTF/GLB files, LOD 1 first.
    pub paths: Vec<String>,
    /// See `LodLevels::switch_distances`. Same length as `paths`.
    pub switch_distances: Vec<f32>,
    /// See `LodLevels::hysteresis_band`.
    pub hysteresis_band: f32,
}

/// Bevy plugin that loads `GltfAsset` entities into renderable meshes each frame.
pub struct GltfPlugin;

impl Plugin for GltfPlugin {
    fn build(&self, app: &mut App) {
        use bevy_asset::AssetApp;
        // The app's project root, for the `.gltf` read the loader makes from
        // disk itself (see `GltfSourceLoader::root`).
        let root = app
            .world()
            .get_resource::<bsengine_asset::ProjectRoot>()
            .cloned();
        app.init_asset::<LoadedGltf>()
            .register_asset_loader(crate::asset_loader::GltfSourceLoader { root })
            .add_systems(
                Update,
                (
                    load_gltf_assets,
                    load_lod_assets,
                    rebuild_modified_gltf,
                    switch_localized_gltf,
                )
                    .chain(),
            )
            // Before the skinning pass, whose flush dispatches what this
            // queues: weights written after it would reach the screen a frame
            // late.
            .add_systems(
                bevy_app::PostUpdate,
                sync_morph_weights.before(crate::skinned_mesh::update_skinned_meshes),
            );
    }
}

/// Uploads a changed `MorphWeights` to its mesh's GPU buffers. A skinned
/// mesh is dispatched every frame by the skinning pass anyway; one with
/// targets but no skin is dispatched here, with its single identity joint,
/// only when its weights change -- a static face that is not changing
/// expression costs nothing.
fn sync_morph_weights(
    query: Query<(
        Ref<bsengine_core::MorphWeights>,
        &MeshRenderer,
        Option<&SkinnedMesh>,
    )>,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    queue: Option<Res<bsengine_rhi_wgpu::GpuQueueResource>>,
) {
    let (Some(registry), Some(queue)) = (mesh_registry.as_mut(), queue) else {
        return;
    };
    for (weights, renderer, skinned) in &query {
        if !weights.is_changed() {
            continue;
        }
        if !registry.set_morph_weights(&queue.0, renderer.mesh_id, &weights.weights) {
            continue;
        }
        if skinned.is_none() {
            registry.skin(&queue.0, renderer.mesh_id, &[glam::Mat4::IDENTITY]);
        }
    }
}

/// The player a freshly imported, animated model starts with: the scene's
/// own if it authored one (its clip checked against the file, its duration
/// refreshed from it), otherwise one on the file's first clip. Shared by
/// skinned models and by morph-only ones, which play their weight tracks.
fn initial_player(
    clip_library: &AnimationClipLibrary,
    existing_player: Option<&AnimationPlayer>,
    path: &str,
) -> AnimationPlayer {
    let first_clip_name = clip_library
        .clips
        .keys()
        .next()
        .cloned()
        .unwrap_or_default();
    // AnimationPlayer::new defaults duration to 0.0, and
    // AnimationPlayer::tick is a no-op whenever duration <= 0.0
    // -- without this, the player's `time` would never
    // advance and the clip would appear frozen forever.
    let duration_of = |name: &str| {
        clip_library
            .clips
            .get(name)
            .map(|c| c.duration)
            .unwrap_or(0.0)
    };

    // A scene that authored its own `AnimationPlayer` keeps it.
    //
    // This used to insert a fresh player unconditionally, which
    // meant a skinned character's starting clip could not be
    // chosen in a scene at all: whatever was authored survived
    // or was clobbered depending on when the glTF finished
    // loading. The model's `Transform` has always had this guard
    // where it is inserted; `AnimationPlayer` simply never got one.
    //
    // The duration is refreshed from the clip library either
    // way. It is the one field an author cannot know -- it
    // comes out of the file -- and a wrong one silently either
    // freezes the animation (0.0) or loops it early.
    match existing_player {
        Some(authored) => {
            let mut p = authored.clone();
            if !clip_library.clips.contains_key(&p.clip) {
                tracing::warn!(
                    "[gltf] scene asked for clip {:?}, which {} does not                                      contain; falling back to {:?}",
                    p.clip,
                    path,
                    first_clip_name
                );
                p.clip = first_clip_name.clone();
            }
            p.duration = duration_of(&p.clip);
            p
        }
        None => AnimationPlayer::new(first_clip_name.clone())
            .with_duration(duration_of(&first_clip_name)),
    }
}

/// A mesh's morph targets flattened the way the compute pass reads them:
/// target-major, each vertex's position delta then normal delta.
fn morph_deltas(mesh: &crate::loader::MeshData) -> Vec<[f32; 6]> {
    mesh.morph_targets
        .iter()
        .flat_map(|t| {
            t.positions
                .iter()
                .zip(&t.normals)
                .map(|(p, n)| [p[0], p[1], p[2], n[0], n[1], n[2]])
        })
        .collect()
}

/// The skin of a mesh that has morph targets but no skeleton: every vertex
/// fully bound to joint 0, which is posed with the identity. It lets such a
/// mesh use the one compute path that applies targets, instead of a second.
fn identity_skin(vertex_count: usize) -> Vec<bsengine_rhi_wgpu::GpuVertexSkin> {
    vec![
        bsengine_rhi_wgpu::GpuVertexSkin {
            joints: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        vertex_count
    ]
}

/// The in-flight load for a [`GltfAsset`], held so the request is made once
/// rather than re-issued every frame.
///
/// See [`bsengine_asset::AssetSlot`] for why re-requesting a path whose load
/// has failed is the specific thing that must not happen, and why the handle is
/// kept strong between frames.
///
/// The terminal state here is not [`bsengine_asset::AssetSlot::GaveUp`] but the
/// removal of this component *and* `GltfAsset`: with nothing left naming the
/// path, a re-request becomes structurally impossible rather than merely
/// avoided. The slot reports; [`load_gltf_assets`] decides what that means.
///
/// Internal to this system — `GltfAsset.path` stays a plain `String`, so scene
/// RON, the scripting API and the MCP tools are unaffected.
///
/// The second field is the path the slot was requested by: the asset's own,
/// or its replacement in the locale current then (`[localization.remaps]`).
#[derive(Component)]
struct PendingGltf(bsengine_asset::AssetSlot<LoadedGltf>, String);

/// What a resolved [`GltfAsset`] produced, kept on the entity so a later reload
/// can rebuild it.
///
/// The handle is retained because `AssetEvent::Modified` only fires while a
/// strong handle exists — drop it and `Assets::track_assets` frees the asset and
/// `AssetServer::reload` becomes a silent no-op (measured by
/// `reload_emits_modified_only_while_a_handle_is_retained`).
///
/// The ids are recorded rather than re-derived because the rebuild replaces
/// buffer *contents* under them, leaving `MeshRenderer.mesh_id` and
/// `Material.texture_id` untouched — so the extra entities a multi-mesh glTF
/// spawns are updated without having to find them.
#[derive(Component)]
struct GltfLoaded {
    handle: bevy_asset::Handle<LoadedGltf>,
    /// GPU mesh ids created for this asset, in `LoadedGltf::meshes` order.
    mesh_ids: Vec<u64>,
    /// GPU texture ids created for this asset, in `LoadedGltf::images` order.
    texture_ids: Vec<u64>,
    /// The images the materials use as data -- normal and ORM maps -- each
    /// uploaded linear under an id of its own.
    data_texture_ids: Vec<(DataImage, u64)>,
    /// The `GltfAsset` path this came from, which the component no longer
    /// holds once loaded: what a change of locale looks its replacement up
    /// by.
    path: String,
    /// The path `handle` was loaded from: `path`, or its replacement.
    source: String,
    /// The load of another `source` after a change of locale, rebuilt under
    /// the ids above once it lands ([`switch_localized_gltf`]).
    switching: Option<(bsengine_asset::AssetSlot<LoadedGltf>, String)>,
}

/// An image a model's materials read as data rather than colour, built from
/// the file's images: a normal map is one of them as it is; an ORM map is
/// the metallic-roughness image (G, B) and the occlusion image (R), packed
/// into one when they are two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataImage {
    /// `normalTexture`'s image.
    Normal(usize),
    /// `metallicRoughnessTexture`'s and `occlusionTexture`'s images.
    Orm {
        /// G roughness, B metallic.
        metallic_roughness: Option<usize>,
        /// R occlusion.
        occlusion: Option<usize>,
    },
}

/// The name a model's data image is registered under
/// (`TextureCache::insert_named`): what `Material::normal_map` or
/// `Material::orm_map` holds for it, since an embedded image has no path of
/// its own.
pub fn data_image_name(model_path: &str, image: DataImage) -> String {
    let index = |i: Option<usize>| i.map_or_else(|| "-".to_string(), |i| i.to_string());
    match image {
        DataImage::Normal(i) => format!("{model_path}#normal{i}"),
        DataImage::Orm {
            metallic_roughness,
            occlusion,
        } => format!(
            "{model_path}#orm{}_{}",
            index(metallic_roughness),
            index(occlusion)
        ),
    }
}

/// The name a model's emissive image is registered under: its colour copy,
/// which is already decoded as the sRGB glTF says it is.
pub fn emissive_image_name(model_path: &str, image: usize) -> String {
    format!("{model_path}#emissive{image}")
}

/// glTF's normal and ORM textures are data: uploaded linear, with the default
/// sampler.
fn data_image_settings() -> bsengine_core::TextureImportSettings {
    bsengine_core::TextureImportSettings {
        srgb: false,
        ..Default::default()
    }
}

/// The pixels of a data image: a file image as it is, or -- for an ORM made
/// of two -- the metallic-roughness image with its R replaced by the
/// occlusion's, sampled nearest where the two differ in size (glTF allows
/// it). An occlusion image alone keeps G and B white, so the factors stand.
/// `None` for an index the file does not have.
fn data_image_pixels(
    image: DataImage,
    images: &[crate::loader::GltfImageData],
) -> Option<(u32, u32, Vec<u8>)> {
    let whole = |i: usize| {
        images
            .get(i)
            .map(|img| (img.width, img.height, img.rgba.clone()))
    };
    match image {
        DataImage::Normal(i) => whole(i),
        // One image holding all three -- glTF's ORM packing -- or a
        // metallic-roughness image alone (its R unread: the material's
        // occlusion strength is 0).
        DataImage::Orm {
            metallic_roughness: Some(mr),
            occlusion: None,
        } => whole(mr),
        DataImage::Orm {
            metallic_roughness: Some(mr),
            occlusion: Some(occ),
        } if occ == mr => whole(mr),
        DataImage::Orm {
            metallic_roughness: None,
            occlusion: Some(occ),
        } => {
            let (w, h, mut rgba) = whole(occ)?;
            for texel in rgba.as_chunks_mut::<4>().0 {
                texel[1] = 255;
                texel[2] = 255;
            }
            Some((w, h, rgba))
        }
        DataImage::Orm {
            metallic_roughness: Some(mr),
            occlusion: Some(occ),
        } => {
            let (w, h, mut rgba) = whole(mr)?;
            let o = images.get(occ)?;
            for y in 0..h {
                for x in 0..w {
                    let ox = (x as u64 * o.width as u64 / w as u64) as usize;
                    let oy = (y as u64 * o.height as u64 / h as u64) as usize;
                    rgba[((y * w + x) * 4) as usize] = o.rgba[(oy * o.width as usize + ox) * 4];
                }
            }
            Some((w, h, rgba))
        }
        DataImage::Orm {
            metallic_roughness: None,
            occlusion: None,
        } => None,
    }
}

/// The data images a material reads: its normal map and its ORM map.
fn data_images_of(m: &crate::loader::GltfMaterial) -> impl Iterator<Item = DataImage> {
    let orm = (m.metallic_roughness.is_some() || m.occlusion.is_some()).then_some(DataImage::Orm {
        metallic_roughness: m.metallic_roughness,
        occlusion: m.occlusion.map(|(i, _)| i),
    });
    m.normal
        .map(|(i, _)| DataImage::Normal(i))
        .into_iter()
        .chain(orm)
}

/// The engine's `alpha_cutoff` for a glTF material, 0 for one that clips
/// nothing.
///
/// `MASK`: glTF clips where `baseColorFactor.a * texture.a` is below
/// `alphaCutoff`. The opacity stays 1 -- below that the draw would be
/// blended, which `MASK` is not -- so the factor's alpha moves to the
/// threshold instead: `t * a < c` is `t < c / a`. An alpha of 0 clips
/// everything, which any threshold above 1 does.
fn alpha_cutoff_of(m: &crate::loader::GltfMaterial) -> f32 {
    match m.mask_cutoff {
        Some(cutoff) if m.base_color[3] > 0.0 => cutoff / m.base_color[3],
        Some(_) => 2.0,
        None => 0.0,
    }
}

/// The cutoff whose coverage a model's base colour image keeps in its mips
/// (`TextureImportSettings::alpha_coverage`): the one every mesh drawing it
/// clips at, or 0 when they do not agree. An embedded image has no `.meta` to
/// ask for it in, and the model already says what it is clipped at. A mesh
/// that blends or ignores the alpha rules it out -- a blended one would show
/// the rescaled alpha.
fn image_alpha_coverage(
    image: usize,
    mesh_tex_indices: &[Option<usize>],
    mesh_materials: &[crate::loader::GltfMaterial],
) -> f32 {
    let mut cutoffs = mesh_tex_indices
        .iter()
        .enumerate()
        .filter(|(_, tex)| **tex == Some(image))
        .map(|(k, _)| mesh_materials.get(k).map_or(0.0, alpha_cutoff_of));
    let Some(first) = cutoffs.next() else {
        return 0.0;
    };
    if first <= 1.0 && cutoffs.all(|c| c == first) {
        first
    } else {
        0.0
    }
}

/// A glTF material as the engine's: its factors, and its maps by the names
/// `load_gltf_assets` registered them under.
fn material_from_gltf(
    m: &crate::loader::GltfMaterial,
    texture_id: Option<u64>,
    model_path: &str,
) -> Material {
    let orm = data_images_of(m).find(|d| matches!(d, DataImage::Orm { .. }));
    Material {
        texture_id,
        base_color: glam::Vec3::new(m.base_color[0], m.base_color[1], m.base_color[2]).into(),
        // Only a `BLEND` material's alpha is an opacity; `OPAQUE` says to
        // ignore it, and `MASK` clips by it (below).
        opacity: if m.blend { m.base_color[3] } else { 1.0 },
        alpha_cutoff: alpha_cutoff_of(m),
        metallic: m.metallic,
        roughness: m.roughness,
        emissive: glam::Vec3::from(m.emissive).into(),
        normal_map: m
            .normal
            .map(|(i, _)| data_image_name(model_path, DataImage::Normal(i)))
            .unwrap_or_default(),
        normal_scale: m.normal.map_or(1.0, |(_, scale)| scale),
        orm_map: orm
            .map(|o| data_image_name(model_path, o))
            .unwrap_or_default(),
        // An ORM made from a metallic-roughness image alone has whatever
        // that image's R holds, which glTF does not define: occlusion off.
        occlusion_strength: m.occlusion.map_or(0.0, |(_, strength)| strength),
        emissive_map: m
            .emissive_texture
            .map(|i| emissive_image_name(model_path, i))
            .unwrap_or_default(),
    }
}

#[allow(clippy::too_many_arguments)] // Bevy system params
fn load_gltf_assets(
    mut commands: Commands,
    mut query: Query<
        (
            Entity,
            &GltfAsset,
            Option<&mut PendingGltf>,
            Option<&Transform>,
            Option<&AnimationPlayer>,
        ),
        Without<MeshRenderer>,
    >,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    mut tex_registry: Option<ResMut<GpuTextureRegistry>>,
    mut texture_cache: Option<ResMut<bsengine_render::texture_cache::TextureCache>>,
    mut gltf_assets: ResMut<bevy_asset::Assets<LoadedGltf>>,
    asset_server: Res<bevy_asset::AssetServer>,
    localization: Option<Res<bsengine_core::Localization>>,
) {
    for (entity, asset, pending, existing_transform, existing_player) in query.iter_mut() {
        // Request exactly once, then retain the handle. See `PendingGltf`.
        // From the current locale's replacement, if it has one.
        let Some(mut pending) = pending else {
            let source =
                bsengine_asset::localized_replacement(localization.as_deref(), &asset.path)
                    .unwrap_or(&asset.path)
                    .to_string();
            match bsengine_asset::load(
                bsengine_asset::LoadMode::Async,
                &asset_server,
                &mut gltf_assets,
                &source,
                GltfLoader::load_full,
            ) {
                Ok(handle) => {
                    commands.entity(entity).insert(PendingGltf(
                        bsengine_asset::AssetSlot::from_handle(handle),
                        source,
                    ));
                }
                Err(e) => {
                    // Unreachable: `LoadMode::Async` is infallible. This arm
                    // exists only because the shared `load()` signature
                    // returns `Result` for the benefit of `Sync` callers.
                    warn!("Failed to request GLTF: {e}");
                    commands.entity(entity).remove::<GltfAsset>();
                }
            }
            continue;
        };

        if let bsengine_asset::Polled::Failed(e) = pending.0.poll(&asset_server, &gltf_assets) {
            // A failed load never resolves, so the path is dropped entirely --
            // otherwise a missing file retries silently forever, where the old
            // blocking path warned once and gave up.
            warn!("Failed to load GLTF {}: {e}", asset.path);
            commands.entity(entity).remove::<(GltfAsset, PendingGltf)>();
            continue;
        }
        // Deliberately not `Arrived`-only: the data can land before
        // `GpuMeshRegistry` exists, and the spawn below then retries every frame
        // until it does. Acting only on the arrival frame would drop those loads.
        // Cloned out so the handle outlives the borrow of `pending`; a `Handle`
        // is refcounted, so this is a bump rather than a copy of the asset.
        let handle = pending.0.handle().clone();
        let Some(loaded) = gltf_assets.get(&handle) else {
            continue;
        };

        // The data is here, but turning it into meshes needs the GPU. Without
        // a registry (no window yet), keep both markers and retry next frame
        // — the load itself is already done, so this costs nothing.
        let Some(mesh_reg) = mesh_registry.as_mut() else {
            continue;
        };
        // glTF specifies that a base colour texture is sRGB-encoded, and its
        // default sampler is linear and repeating -- exactly the reference
        // import defaults. Before this they were uploaded linear and clamped
        // like everything else, which read every fox's fur brighter than
        // its author painted it.
        let tex_ids: Vec<Option<u64>> = if let Some(tr) = tex_registry.as_mut() {
            loaded
                .images
                .iter()
                .enumerate()
                .map(|(i, img)| {
                    let settings = bsengine_core::TextureImportSettings {
                        alpha_coverage: bsengine_core::CoverageCutoff(image_alpha_coverage(
                            i,
                            &loaded.mesh_tex_indices,
                            &loaded.mesh_materials,
                        )),
                        ..Default::default()
                    };
                    let id = tr.load_with(img.width, img.height, &img.rgba, settings);
                    // Its mean colour, for GI's tracers, which sample no
                    // texture: a model's colour is mostly its base colour
                    // texture, and its factor alone -- white by default --
                    // bounced every imported model grey.
                    let mean = bsengine_render::texture_cache::mean_linear_rgba(
                        img.width,
                        img.height,
                        &img.rgba,
                        settings.srgb,
                    );
                    if let (Some(cache), Some(mean)) = (texture_cache.as_mut(), mean) {
                        cache.record_mean(id, mean);
                    }
                    Some(id)
                })
                .collect()
        } else {
            vec![None; loaded.images.len()]
        };
        // The images the materials read as data -- normal maps, ORM maps --
        // again but linear: glTF stores them as data, and the copies above
        // are decoded as sRGB, which would turn every normal and shift every
        // roughness. Once per image (or pair, for an ORM packed from two),
        // named for the materials to find (`data_image_name`). An emissive
        // image is colour, and its copy above is the one: it is only named.
        let mut data_ids: Vec<(DataImage, u64)> = Vec::new();
        if let Some(tr) = tex_registry.as_mut() {
            for m in &loaded.mesh_materials {
                for image in data_images_of(m) {
                    if data_ids.iter().any(|&(d, _)| d == image) {
                        continue;
                    }
                    let Some((w, h, rgba)) = data_image_pixels(image, &loaded.images) else {
                        continue;
                    };
                    let id = tr.load_with(w, h, &rgba, data_image_settings());
                    if let Some(cache) = texture_cache.as_mut() {
                        cache.insert_named(&data_image_name(&asset.path, image), id);
                    }
                    data_ids.push((image, id));
                }
                if let (Some(i), Some(cache)) = (m.emissive_texture, texture_cache.as_mut()) {
                    if let Some(id) = tex_ids.get(i).copied().flatten() {
                        cache.insert_named(&emissive_image_name(&asset.path, i), id);
                    }
                }
            }
        }

        let mut first = true;
        // Recorded for `GltfLoaded`. Collected across the whole loop -- including
        // the extra entities spawned for meshes after the first -- because
        // replacing under those ids is exactly how those entities get updated,
        // and none of them are findable from this one later.
        let mut mesh_ids: Vec<u64> = Vec::with_capacity(loaded.meshes.len());
        for (k, (mesh_data, tex_idx)) in loaded
            .meshes
            .iter()
            .zip(loaded.mesh_tex_indices.iter())
            .enumerate()
        {
            // The first mesh is the one that gets skinning (see the
            // `SkinnedMesh` insert below); it is registered as a skinned mesh
            // so the GPU blends its vertices each frame. The same gate as
            // that insert -- per-vertex bindings *and* a skin to bind to.
            let skinned = first && !loaded.skins.is_empty() && mesh_data.skin.is_some();
            // Morph targets ride the skinning compute pass, so a mesh with
            // them is registered as skinned even without a skeleton. Like
            // skinning, only the first mesh gets them: the entity that
            // carries `MorphWeights` is the one that draws that mesh.
            let morphed = first && !mesh_data.morph_targets.is_empty();
            let mesh_id = if skinned || morphed {
                let deltas = morph_deltas(mesh_data);
                let morph = bsengine_rhi_wgpu::MorphDeltas {
                    deltas: &deltas,
                    target_count: mesh_data.morph_targets.len() as u32,
                };
                if skinned {
                    mesh_reg.register_skinned_morphed(
                        &mesh_data.vertices,
                        &gpu_skin(mesh_data.skin.as_deref().unwrap_or_default()),
                        &mesh_data.indices,
                        loaded.skins[0].joint_node_indices.len() as u32,
                        morph,
                    )
                } else {
                    mesh_reg.register_skinned_morphed(
                        &mesh_data.vertices,
                        &identity_skin(mesh_data.vertices.len()),
                        &mesh_data.indices,
                        1,
                        morph,
                    )
                }
            } else {
                mesh_reg.register(&mesh_data.vertices, &mesh_data.indices)
            };
            mesh_ids.push(mesh_id);
            let texture_id = tex_idx.and_then(|i| tex_ids.get(i).copied().flatten());
            let mat = material_from_gltf(
                &loaded.mesh_materials.get(k).cloned().unwrap_or_default(),
                texture_id,
                &asset.path,
            );

            if first {
                let mut e = commands.entity(entity);
                e.insert((MeshRenderer { mesh_id }, mat));
                if morphed {
                    // Inserted -- so changed -- which is what makes
                    // `sync_morph_weights` upload the default weights on the
                    // first frame.
                    e.insert(bsengine_core::MorphWeights {
                        names: mesh_data.morph_target_names.clone(),
                        weights: mesh_data.morph_default_weights.clone(),
                    });
                }
                if let Some(skin_verts) =
                    mesh_data.skin.clone().filter(|_| !loaded.skins.is_empty())
                {
                    let skin_data = loaded.skins[0].clone();
                    let clip_library = AnimationClipLibrary::from_clips(loaded.animations.clone());
                    let player = initial_player(&clip_library, existing_player, &asset.path);
                    e.insert((
                        SkinnedMesh {
                            mesh_id,
                            rest_vertices: mesh_data.vertices.clone(),
                            skin: skin_verts,
                            skin_data,
                            nodes: loaded.nodes.clone(),
                            pose_override: Vec::new(),
                            ik_tip_positions: Vec::new(),
                            animated_locals: Vec::new(),
                            pose_override_weight: 1.0,
                            joint_matrices: Vec::new(),
                        },
                        clip_library,
                        player,
                    ));
                } else if morphed && !loaded.animations.is_empty() {
                    // A morphed mesh with no skeleton still plays its clips'
                    // weight tracks -- a face, a flag -- so it gets the clip
                    // library and a player as a skinned one does.
                    let clip_library = AnimationClipLibrary::from_clips(loaded.animations.clone());
                    let player = initial_player(&clip_library, existing_player, &asset.path);
                    e.insert((clip_library, player));
                }
                if morphed {
                    if let Some(node) = mesh_data.node {
                        e.insert(crate::skinned_mesh::MorphSource { node });
                    }
                }
                e.remove::<(GltfAsset, PendingGltf)>();
                if existing_transform.is_none() {
                    e.insert(Transform::default());
                }
                first = false;
            } else {
                let t = existing_transform.cloned().unwrap_or_default();
                commands.spawn((MeshRenderer { mesh_id }, mat, t));
            }
        }

        if first {
            commands.entity(entity).remove::<(GltfAsset, PendingGltf)>();
            warn!("GLTF {} has no meshes", asset.path);
        } else {
            // Inserted here rather than beside the `remove` above because the
            // full id list is only known once the loop has run. Goes on the
            // same entity that just got `MeshRenderer`, so `rebuild_modified_gltf`
            // finds it. `tex_ids` is either all-`Some` (registry present) or
            // all-`None` (absent), never mixed, so flattening keeps
            // `LoadedGltf::images` order intact.
            commands.entity(entity).insert(GltfLoaded {
                handle: handle.clone(),
                mesh_ids,
                texture_ids: tex_ids.iter().flatten().copied().collect(),
                data_texture_ids: data_ids,
                path: asset.path.clone(),
                source: pending.1.clone(),
                switching: None,
            });
        }
    }
}

/// The in-flight loads for a [`LodRequest`], one [`bsengine_asset::AssetSlot`]
/// per extra glTF file, mirroring [`PendingGltf`]'s single-slot version (see
/// its own doc comment) but for a variable-length list.
#[derive(Component)]
struct PendingLod {
    slots: Vec<bsengine_asset::AssetSlot<LoadedGltf>>,
}

/// Loads every path in a [`LodRequest`], registers each as a GPU mesh (using
/// only the FIRST mesh in each loaded glTF -- a LOD level file is expected
/// to contain exactly one mesh; if it contains more, the rest are silently
/// ignored, matching the simplest reasonable interpretation of "this file
/// is one LOD level" rather than treating extra meshes as more sub-parts),
/// and attaches `bsengine_render::components::LodLevels` once every
/// requested file has arrived.
///
/// Gated on `With<MeshRenderer>` -- the opposite of [`load_gltf_assets`],
/// which gates on `Without<MeshRenderer>` -- because a `LodRequest` only
/// makes sense once the entity's own base mesh has finished loading. `GltfPlugin`
/// therefore chains this strictly after `load_gltf_assets` in the same
/// `Update` schedule, so an entity whose base glTF and LOD files both start
/// loading in the same frame cannot have its `LodRequest` processed before
/// `MeshRenderer` exists.
fn load_lod_assets(
    mut commands: Commands,
    mut query: Query<(Entity, &LodRequest, Option<&mut PendingLod>), With<MeshRenderer>>,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    mut gltf_assets: ResMut<bevy_asset::Assets<LoadedGltf>>,
    asset_server: Res<bevy_asset::AssetServer>,
    localization: Option<Res<bsengine_core::Localization>>,
) {
    for (entity, request, pending) in query.iter_mut() {
        // Request every path exactly once, then retain the handles. See
        // `PendingLod`/`PendingGltf`.
        let Some(mut pending) = pending else {
            let slots = request
                .paths
                .iter()
                .map(|path| {
                    // The current locale's replacement, as for the base
                    // model -- at the request only: a LOD level is not
                    // switched when the locale changes later.
                    let source =
                        bsengine_asset::localized_replacement(localization.as_deref(), path)
                            .unwrap_or(path);
                    match bsengine_asset::load(
                        bsengine_asset::LoadMode::Async,
                        &asset_server,
                        &mut gltf_assets,
                        source,
                        GltfLoader::load_full,
                    ) {
                        Ok(handle) => bsengine_asset::AssetSlot::from_handle(handle),
                        Err(_) => {
                            unreachable!("LoadMode::Async is infallible, see load_gltf_assets")
                        }
                    }
                })
                .collect();
            commands.entity(entity).insert(PendingLod { slots });
            continue;
        };

        let mut any_failed = false;
        for slot in pending.slots.iter_mut() {
            if matches!(
                slot.poll(&asset_server, &gltf_assets),
                bsengine_asset::Polled::Failed(_)
            ) {
                any_failed = true;
            }
        }
        if any_failed {
            warn!("[lod] one or more LOD levels failed to load; dropping LodRequest");
            commands.entity(entity).remove::<(LodRequest, PendingLod)>();
            continue;
        }

        let mut loaded_meshes = Vec::with_capacity(pending.slots.len());
        let mut all_arrived = true;
        for slot in pending.slots.iter() {
            match gltf_assets.get(slot.handle()) {
                Some(loaded) => loaded_meshes.push(loaded),
                None => {
                    all_arrived = false;
                    break;
                }
            }
        }
        if !all_arrived {
            continue;
        }

        let Some(mesh_reg) = mesh_registry.as_mut() else {
            continue;
        };

        let mesh_ids: Vec<u64> = loaded_meshes
            .iter()
            .filter_map(|loaded| loaded.meshes.first())
            .map(|mesh_data| mesh_reg.register(&mesh_data.vertices, &mesh_data.indices))
            .collect();

        if mesh_ids.len() != request.paths.len() {
            warn!(
                "[lod] expected {} LOD mesh(es), got {} (one or more LOD files had no meshes)",
                request.paths.len(),
                mesh_ids.len()
            );
        }

        commands
            .entity(entity)
            .insert(bsengine_render::components::LodLevels {
                mesh_ids,
                switch_distances: request.switch_distances.clone(),
                hysteresis_band: request.hysteresis_band,
                current_index: None,
            })
            .remove::<(LodRequest, PendingLod)>();
    }
}

/// Rebuilds GPU state for a glTF whose asset data was replaced.
///
/// Replaces buffer contents under the ids recorded at load time, so no entity
/// is touched. A structural change (different mesh or image count) cannot be
/// expressed this way — those entities were spawned at load time — so it warns
/// and rebuilds the overlap rather than pretending to succeed.
///
/// It also refreshes the CPU-side skinning state, which is not an optional
/// extra: `update_skinned_meshes` runs in PostUpdate and overwrites the very
/// buffer replaced here, re-deriving it from `SkinnedMesh.rest_vertices`. Leave
/// that at its load-time value and the reload is stomped in the same frame it
/// landed. See [`refresh_skinning`].
fn rebuild_modified_gltf(
    mut events: bevy_ecs::prelude::MessageReader<bevy_asset::AssetEvent<LoadedGltf>>,
    mut query: Query<(
        &GltfLoaded,
        Option<&mut SkinnedMesh>,
        Option<&mut AnimationClipLibrary>,
        Option<&mut AnimationPlayer>,
        Option<&mut bsengine_core::MorphWeights>,
    )>,
    gltf_assets: Res<bevy_asset::Assets<LoadedGltf>>,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    mut tex_registry: Option<ResMut<GpuTextureRegistry>>,
) {
    for event in events.read() {
        let bevy_asset::AssetEvent::Modified { id } = event else {
            continue;
        };
        for (loaded, skinned, library, player, morph_weights) in
            query.iter_mut().filter(|(l, ..)| l.handle.id() == *id)
        {
            let Some(data) = gltf_assets.get(&loaded.handle) else {
                continue;
            };
            rebuild_gltf(
                loaded,
                data,
                skinned,
                library,
                player,
                morph_weights,
                mesh_registry.as_deref_mut(),
                tex_registry.as_deref_mut(),
            );
        }
    }
}

/// Rebuilds what `loaded` made from `data`, under the ids it recorded: what
/// [`rebuild_modified_gltf`] does for an edited file and
/// [`switch_localized_gltf`] for another locale's -- one body, so the two
/// cannot drift apart (a switch that skipped [`refresh_skinning`] would be
/// stomped by the skinning pass the frame it landed).
#[allow(clippy::too_many_arguments)]
fn rebuild_gltf(
    loaded: &GltfLoaded,
    data: &LoadedGltf,
    skinned: Option<bevy_ecs::prelude::Mut<SkinnedMesh>>,
    library: Option<bevy_ecs::prelude::Mut<AnimationClipLibrary>>,
    player: Option<bevy_ecs::prelude::Mut<AnimationPlayer>>,
    morph_weights: Option<bevy_ecs::prelude::Mut<bsengine_core::MorphWeights>>,
    mut mesh_registry: Option<&mut GpuMeshRegistry>,
    mut tex_registry: Option<&mut GpuTextureRegistry>,
) {
    {
        if let Some(reg) = mesh_registry.as_mut() {
            if data.meshes.len() != loaded.mesh_ids.len() {
                warn!(
                    "reloaded glTF now has {} mesh(es), was {} -- rebuilding \
                         the overlap only; a structural change needs a restart",
                    data.meshes.len(),
                    loaded.mesh_ids.len()
                );
            }
            for (mesh_id, mesh_data) in loaded.mesh_ids.iter().zip(data.meshes.iter()) {
                // A skinned mesh is rebuilt as one, with the reloaded skin
                // and skeleton, so the next skin dispatch has the right
                // rest pose and palette size. A mesh that lost its skin on
                // reload is the structural change `refresh_skinning` warns
                // about; it keeps its skinning buffers and its old skin.
                let deltas = morph_deltas(mesh_data);
                let morph = bsengine_rhi_wgpu::MorphDeltas {
                    deltas: &deltas,
                    target_count: mesh_data.morph_targets.len() as u32,
                };
                let replaced = match (reg.is_skinned(*mesh_id), &mesh_data.skin) {
                    (true, Some(skin)) if !data.skins.is_empty() => reg.replace_skinned_morphed(
                        *mesh_id,
                        &mesh_data.vertices,
                        &gpu_skin(skin),
                        &mesh_data.indices,
                        data.skins[0].joint_node_indices.len() as u32,
                        morph,
                    ),
                    (true, None) if !mesh_data.morph_targets.is_empty() => reg
                        .replace_skinned_morphed(
                            *mesh_id,
                            &mesh_data.vertices,
                            &identity_skin(mesh_data.vertices.len()),
                            &mesh_data.indices,
                            1,
                            morph,
                        ),
                    _ => reg.replace(*mesh_id, &mesh_data.vertices, &mesh_data.indices),
                };
                if !replaced {
                    warn!(
                        "mesh id {mesh_id} recorded at load time is no longer \
                             registered; whatever draws it keeps the pre-reload geometry"
                    );
                }
            }
        }
        if let Some(reg) = tex_registry.as_mut() {
            if data.images.len() != loaded.texture_ids.len() {
                warn!(
                    "reloaded glTF now has {} image(s), was {} -- rebuilding \
                         the overlap only; a structural change needs a restart",
                    data.images.len(),
                    loaded.texture_ids.len()
                );
            }
            for (tex_id, img) in loaded.texture_ids.iter().zip(data.images.iter()) {
                if !reg.replace(*tex_id, img.width, img.height, &img.rgba) {
                    warn!(
                        "texture id {tex_id} recorded at load time is no longer \
                             loaded; whatever samples it keeps the pre-reload pixels"
                    );
                }
            }
            // The data images' linear copies, which the loop above does
            // not reach: each is an id of its own, rebuilt from the
            // reloaded images as at load.
            for &(image, tex_id) in &loaded.data_texture_ids {
                let Some((w, h, rgba)) = data_image_pixels(image, &data.images) else {
                    continue;
                };
                let settings = data_image_settings();
                if !reg.replace_with(tex_id, w, h, &rgba, settings) {
                    warn!(
                        "normal map id {tex_id} recorded at load time is no longer \
                             loaded; whatever samples it keeps the pre-reload map"
                    );
                }
            }
        }
        // A rebuilt morphed mesh starts with its weights at zero; marking
        // the component changed makes `sync_morph_weights` put them back.
        if let Some(mut weights) = morph_weights {
            weights.set_changed();
        }
        refresh_skinning(data, skinned, library, player);
    }
}

/// Follows a change of locale for every loaded glTF with a replacement in
/// `[localization.remaps]`: the new locale's file is loaded beside the shown
/// one and, once it lands, rebuilt **under the ids the first load recorded**
/// ([`rebuild_gltf`], the hot-reload path) -- so the entity and the extra
/// entities a multi-mesh file spawned keep drawing, with the new geometry and
/// images, and nothing is spawned or despawned. A file whose structure
/// differs (another mesh or image count, a skin gained or lost) is rebuilt
/// where it overlaps, with the warning a hot reload gives. A replacement that
/// fails to load leaves the model as it was.
///
/// Also run for a model that has just finished loading, not only when the
/// locale changes: one requested before a `setLocale` arrives with the old
/// locale's file, after the change was announced.
#[allow(clippy::type_complexity)]
fn switch_localized_gltf(
    localization: Option<Res<bsengine_core::Localization>>,
    mut query: Query<(
        &mut GltfLoaded,
        Option<&mut SkinnedMesh>,
        Option<&mut AnimationClipLibrary>,
        Option<&mut AnimationPlayer>,
        Option<&mut bsengine_core::MorphWeights>,
    )>,
    mut gltf_assets: ResMut<bevy_asset::Assets<LoadedGltf>>,
    asset_server: Res<bevy_asset::AssetServer>,
    mut mesh_registry: Option<ResMut<GpuMeshRegistry>>,
    mut tex_registry: Option<ResMut<GpuTextureRegistry>>,
) {
    let locale_changed = localization.as_ref().is_some_and(|l| l.is_changed());
    for (mut loaded, skinned, library, player, morph_weights) in query.iter_mut() {
        if locale_changed || loaded.is_added() {
            let wanted =
                bsengine_asset::localized_replacement(localization.as_deref(), &loaded.path)
                    .unwrap_or(&loaded.path)
                    .to_string();
            if wanted == loaded.source {
                if loaded.switching.is_some() {
                    loaded.switching = None;
                }
            } else if loaded.switching.as_ref().map(|(_, s)| s) != Some(&wanted) {
                let handle = match bsengine_asset::load(
                    bsengine_asset::LoadMode::Async,
                    &asset_server,
                    &mut gltf_assets,
                    &wanted,
                    GltfLoader::load_full,
                ) {
                    Ok(handle) => handle,
                    Err(_) => unreachable!("LoadMode::Async is infallible, see load_gltf_assets"),
                };
                loaded.switching = Some((bsengine_asset::AssetSlot::from_handle(handle), wanted));
            }
        }
        if loaded.switching.is_none() {
            continue;
        }
        let loaded = loaded.into_inner();
        let Some((slot, source)) = loaded.switching.as_mut() else {
            continue;
        };
        if let bsengine_asset::Polled::Failed(e) = slot.poll(&asset_server, &gltf_assets) {
            warn!(
                "glTF {} stays as it was: {source}, its replacement in this locale, \
                 failed to load: {e}",
                loaded.path
            );
        }
        if slot.gave_up() {
            loaded.switching = None;
            continue;
        }
        if gltf_assets.get(slot.handle()).is_none() {
            continue;
        }
        let Some((slot, source)) = loaded.switching.take() else {
            continue;
        };
        // The old file's handle goes: its asset is freed, and hot reload
        // follows the new one.
        loaded.handle = slot.handle().clone();
        loaded.source = source;
        let Some(data) = gltf_assets.get(&loaded.handle) else {
            continue;
        };
        rebuild_gltf(
            loaded,
            data,
            skinned,
            library,
            player,
            morph_weights,
            mesh_registry.as_deref_mut(),
            tex_registry.as_deref_mut(),
        );
    }
}

/// The per-vertex skin as the GPU reads it. Joint indices widen from the
/// glTF's `u16` to `u32`; the weights are the file's.
fn gpu_skin(skin: &[crate::loader::VertexSkin]) -> Vec<bsengine_rhi_wgpu::GpuVertexSkin> {
    skin.iter()
        .map(|s| bsengine_rhi_wgpu::GpuVertexSkin {
            joints: s.joints.map(u32::from),
            weights: s.weights,
        })
        .collect()
}

/// Re-derives an entity's CPU-side skinning state from reloaded asset data.
///
/// Must mirror what `load_gltf_assets` builds for the *first* mesh — the only
/// one that gets skinning — so the two have to be kept in step. It exists
/// because `update_skinned_meshes` (PostUpdate) re-uploads the same GPU buffer
/// `rebuild_modified_gltf` just replaced, deforming from `rest_vertices`: a
/// stale rest pose discards the reload one schedule later, and a stale rest
/// pose that is *longer* than the rebuilt buffer is a wgpu `BufferOverrun`.
///
/// `mesh_id` is deliberately left alone — the rebuild swapped contents under it,
/// so it still names the buffer this entity draws — and so is `player.clip`, in
/// case an `AnimationStateMachine` chose it. Only `player.duration` is re-taken,
/// since `AnimationPlayer::tick` wraps on it when looping and is a no-op at
/// `<= 0`, so an edited clip length would otherwise never take effect.
///
/// Gaining or losing a skin across a reload is a structural change of the same
/// kind as a changed mesh count: it would mean inserting or removing components
/// on an entity the reload has no other reason to touch. Both warn and leave the
/// entity as it is, matching what this system already does for extra meshes.
fn refresh_skinning(
    data: &LoadedGltf,
    skinned: Option<bevy_ecs::prelude::Mut<SkinnedMesh>>,
    library: Option<bevy_ecs::prelude::Mut<AnimationClipLibrary>>,
    player: Option<bevy_ecs::prelude::Mut<AnimationPlayer>>,
) {
    // Same gate as the load path: a skin only counts if the first mesh carries
    // per-vertex bindings *and* the document defines a skin to bind them to.
    let reloaded_skin = data
        .meshes
        .first()
        .and_then(|m| m.skin.clone())
        .filter(|_| !data.skins.is_empty());

    let Some(mut skinned) = skinned else {
        if reloaded_skin.is_some() {
            warn!(
                "reloaded glTF gained a skin, but it was imported without one -- \
                 it stays unskinned; attaching skinning needs a restart"
            );
        }
        return;
    };
    let (Some(mesh_data), Some(skin_verts)) = (data.meshes.first(), reloaded_skin) else {
        // Deliberately leaves rest_vertices alone rather than half-updating it:
        // the entity keeps deforming its pre-reload pose. If that pose no longer
        // fits the rebuilt buffer, `GpuMeshRegistry::update_vertices` refuses
        // the upload rather than letting wgpu panic.
        warn!(
            "reloaded glTF no longer has a skinned first mesh -- the entity keeps \
             its pre-reload rest pose and skeleton; removing skinning needs a restart"
        );
        return;
    };

    skinned.rest_vertices = mesh_data.vertices.clone();
    skinned.skin = skin_verts;
    skinned.skin_data = data.skins[0].clone();
    skinned.nodes = data.nodes.clone();

    let Some(mut library) = library else {
        return;
    };
    *library = AnimationClipLibrary::from_clips(data.animations.clone());

    let Some(mut player) = player else {
        return;
    };
    match library.clips.get(&player.clip) {
        Some(clip) => player.duration = clip.duration.max(0.0),
        None => warn!(
            "reloaded glTF no longer defines clip '{}'; the player keeps it and \
             the mesh holds the rebuilt rest pose until another clip is selected",
            player.clip
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsengine_app::new_app;
    use bsengine_rhi_wgpu::WgpuRHIPlugin;

    /// The project `fox.glb` -- the one committed glTF fixture -- belongs to,
    /// as a test's `ProjectDir`. Assets load by their project path and nothing
    /// outside the project is read, so a test that loads the fox from this
    /// crate's directory (`../../games/mini-arena/...`) makes that its project.
    fn fox_project() -> bsengine_core::ProjectDir {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../games/mini-arena");
        bsengine_core::ProjectDir(dir.to_string_lossy().into_owned())
    }

    #[test]
    fn gltf_plugin_builds_and_runs() {
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.update();
    }

    #[test]
    fn no_registry_leaves_gltf_asset_intact() {
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(GltfPlugin);
        let e = app.world_mut().spawn(GltfAsset::new("missing.gltf")).id();
        app.update();
        assert!(
            app.world().get::<GltfAsset>(e).is_some(),
            "GltfAsset should remain when GpuMeshRegistry is unavailable"
        );
    }

    #[test]
    fn with_rhi_plugin_but_no_window_gltf_asset_stays() {
        // WgpuRHIPlugin::windowed() only builds a GpuMeshRegistry once a
        // WindowHandle (created by winit) exists. Without a window,
        // load_gltf_assets returns early and the GltfAsset marker stays on
        // the entity.
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        let e = app.world_mut().spawn(GltfAsset::new("bad.gltf")).id();
        app.update();
        assert!(app.world().get::<GltfAsset>(e).is_some());
    }

    #[test]
    fn unskinned_gltf_asset_does_not_attach_skinning_components() {
        // Reuses the existing missing-file error path: even before hitting
        // the skin-attach branch, a load failure or an empty-skins result
        // must never insert SkinnedMesh. This is a smoke test that the new
        // branch is correctly gated, not a full skinned-asset test (that's
        // Task 7, once a real .glb fixture exists).
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        let e = app.world_mut().spawn(GltfAsset::new("missing.gltf")).id();
        app.update();
        assert!(app
            .world()
            .get::<crate::skinned_mesh::SkinnedMesh>(e)
            .is_none());
    }

    #[test]
    fn gltf_asset_loads_async_and_becomes_available() {
        use bevy_asset::{AssetServer, Assets};

        // Joined against CARGO_MANIFEST_DIR (this crate's own directory)
        // rather than assumed relative to the process's cwd, matching the
        // real, working convention `bsengine-mcp/tests` and
        // `bsengine-runtime/tests` already use for fixtures outside the
        // crate — robust regardless of how/where the test binary is
        // invoked from.
        let fixture_gltf_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);

        let handle = {
            let server = app.world().resource::<AssetServer>();
            server.load::<LoadedGltf>(
                bsengine_asset::asset_key(fixture_gltf_path.to_str().unwrap())
                    .expect("a project path"),
            )
        };

        let mut loaded = false;
        for _ in 0..200 {
            app.update();
            if app
                .world()
                .resource::<Assets<LoadedGltf>>()
                .get(&handle)
                .is_some()
            {
                loaded = true;
                break;
            }
        }
        assert!(
            loaded,
            "glTF asset did not finish loading within 200 frames"
        );
    }

    // Hot reload rests on `AssetEvent::Modified` reaching each consumer, and
    // that only happens while something still holds a strong handle: once the
    // last one drops, `Assets::track_assets` frees the asset and
    // `AssetServer::reload` on its path becomes a silent no-op. Measured here
    // rather than assumed, because it is the reason each consumer keeps its
    // handle after the load resolves instead of dropping it as dead weight --
    // a future cleanup that "tidies away" a retained handle would disable hot
    // reload for that asset type with no other symptom.
    // A file watcher reports native OS paths, while assets are loaded with the
    // engine's own form (`ProjectDir`-joined, forward slashes, relative to the
    // CWD). This pins how much of that difference `AssetServer::reload`
    // tolerates, because a mismatch is a *silent* no-op -- no warning, no
    // event, the watcher simply does nothing.
    //
    // Measured: on Windows, where `/` and `\` are both separators, either
    // spelling matches. A canonicalised spelling -- `..` segments resolved,
    // plus Windows' `\\?\` verbatim prefix -- does not, on either platform. So
    // the watcher must reconstruct the engine-form path from the event rather
    // than handing over what the OS gave it.
    //
    // The separator half is asserted `#[cfg(windows)]` only. On Unix `\` is a
    // legal filename character, so swapping separators there names a different,
    // nonexistent file rather than respelling the same one -- CI caught this
    // test claiming otherwise.
    //
    // If the canonicalised case ever starts matching, this test fails and that
    // is good news: the reconstruction in the watcher could then be dropped.
    #[test]
    fn reload_tolerates_separator_style_but_not_a_canonicalised_path() {
        use bevy_asset::{AssetEvent, AssetServer, Assets};
        use bevy_ecs::message::{MessageCursor, Messages};

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let loaded_form = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(GltfPlugin);

        let handle = {
            let server = app.world().resource::<AssetServer>();
            server.load::<LoadedGltf>(
                bsengine_asset::asset_key(&loaded_form).expect("a project path"),
            )
        };

        let mut ok = false;
        for _ in 0..200 {
            app.update();
            if app
                .world()
                .resource::<Assets<LoadedGltf>>()
                .get(&handle)
                .is_some()
            {
                ok = true;
                break;
            }
        }
        assert!(ok, "fixture must load first");

        let mut reader: MessageCursor<AssetEvent<LoadedGltf>> = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<LoadedGltf>>>()
            .get_cursor();

        // Spellings a watcher could plausibly hand us, all naming this file.
        let backslashed = loaded_form.replace('/', "\\");
        let forward = loaded_form.replace('\\', "/");
        let canonical = std::fs::canonicalize(&fixture)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|e| format!("<canonicalize failed: {e}>"));

        let mut modified_count = |app: &mut bevy_app::App, spelling: String| -> usize {
            {
                let events = app.world().resource::<Messages<AssetEvent<LoadedGltf>>>();
                let _ = reader.read(events).count();
            }
            // The server knows the asset by its project path, so a spelling
            // is reloaded through the same conversion a load makes. One with
            // no key -- the canonicalised spelling, `\\?\` and all -- cannot
            // name the asset at all.
            let Ok(key) = bsengine_asset::asset_key(&spelling) else {
                return 0;
            };
            app.world().resource::<AssetServer>().reload(key);
            let mut hits = 0;
            for _ in 0..40 {
                app.update();
                let events = app.world().resource::<Messages<AssetEvent<LoadedGltf>>>();
                hits += reader
                    .read(events)
                    .filter(|e| matches!(e, AssetEvent::Modified { .. }))
                    .count();
            }
            hits
        };

        assert_eq!(
            modified_count(&mut app, loaded_form.clone()),
            1,
            "reloading with the exact spelling the asset was loaded with must work"
        );
        // Windows only, and not an oversight: on Unix `\` is a perfectly legal
        // *filename* character, so swapping `/` for it does not respell the
        // same file -- it names a different, nonexistent one, and `reload`
        // correctly does nothing. The claim "separator direction is free" is
        // therefore a statement about Windows, where both are separators.
        #[cfg(windows)]
        assert_eq!(
            modified_count(&mut app, backslashed),
            1,
            "on Windows both separators name the same file, so the watcher's \
             native backslashes must not need normalising before reload"
        );
        #[cfg(not(windows))]
        let _ = backslashed;
        assert_eq!(
            modified_count(&mut app, forward),
            1,
            "the forward-slash spelling of the same path must work too"
        );
        assert_eq!(
            modified_count(&mut app, canonical.clone()),
            0,
            "a canonicalised spelling ({canonical}) does NOT match, which is why \
             the watcher reconstructs the engine-form path instead of forwarding \
             the OS path. If this ever starts matching, delete that \
             reconstruction."
        );
    }

    #[test]
    fn reload_emits_modified_only_while_a_handle_is_retained() {
        use bevy_asset::{AssetEvent, AssetServer, Assets};
        use bevy_ecs::message::{MessageCursor, Messages};

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        // GltfPlugin is what calls init_asset::<LoadedGltf>(); without it the
        // AssetServer panics on the first load. No entity carries GltfAsset
        // here, so its system is inert.
        app.add_plugins(GltfPlugin);

        let handle = {
            let server = app.world().resource::<AssetServer>();
            server.load::<LoadedGltf>(bsengine_asset::asset_key(&path).expect("a project path"))
        };
        let id = handle.id();

        let mut loaded = false;
        for _ in 0..200 {
            app.update();
            if app
                .world()
                .resource::<Assets<LoadedGltf>>()
                .get(&handle)
                .is_some()
            {
                loaded = true;
                break;
            }
        }
        assert!(
            loaded,
            "fixture must load before the experiment means anything"
        );

        let mut reader: MessageCursor<AssetEvent<LoadedGltf>> = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<LoadedGltf>>>()
            .get_cursor();

        let drain = |app: &mut bevy_app::App,
                     reader: &mut MessageCursor<AssetEvent<LoadedGltf>>|
         -> Vec<String> {
            let events = app.world().resource::<Messages<AssetEvent<LoadedGltf>>>();
            reader.read(events).map(|e| format!("{e:?}")).collect()
        };
        let _ = drain(&mut app, &mut reader);

        // --- A: handle retained ---
        app.world()
            .resource::<AssetServer>()
            .reload(bsengine_asset::asset_key(&path).expect("a project path"));
        let mut with_handle = Vec::new();
        for _ in 0..60 {
            app.update();
            with_handle.extend(drain(&mut app, &mut reader));
        }
        let still_present_after_reload = app
            .world()
            .resource::<Assets<LoadedGltf>>()
            .get(&handle)
            .is_some();

        // --- B: handle dropped ---
        drop(handle);
        for _ in 0..10 {
            app.update();
        }
        let present_after_drop = app
            .world()
            .resource::<Assets<LoadedGltf>>()
            .get(id)
            .is_some();
        let _ = drain(&mut app, &mut reader);

        app.world()
            .resource::<AssetServer>()
            .reload(bsengine_asset::asset_key(&path).expect("a project path"));
        let mut without_handle = Vec::new();
        for _ in 0..60 {
            app.update();
            without_handle.extend(drain(&mut app, &mut reader));
        }
        let present_after_reload_without_handle = app
            .world()
            .resource::<Assets<LoadedGltf>>()
            .get(id)
            .is_some();

        assert!(
            with_handle.iter().any(|e| e.starts_with("Modified")),
            "reloading a path whose handle is still held must emit \
             AssetEvent::Modified -- that event is the whole mechanism hot \
             reload runs on; got {with_handle:?}"
        );
        assert!(
            still_present_after_reload,
            "the asset must stay in Assets across a reload, or consumers would \
             see it vanish rather than change"
        );

        assert!(
            !present_after_drop,
            "dropping the last handle must free the asset; if this ever stops \
             being true the rest of this test proves nothing"
        );
        assert!(
            without_handle.is_empty(),
            "reloading a path with no handle held must emit nothing at all -- \
             this is why every consumer retains its handle after the load \
             resolves; got {without_handle:?}"
        );
        assert!(
            !present_after_reload_without_handle,
            "reload must not resurrect an asset nobody holds"
        );
    }

    /// Inserts real `GpuMeshRegistry`/`GpuTextureRegistry` resources built on a
    /// real headless `wgpu` device.
    ///
    /// These are not stand-ins: they are the same types the renderer uses,
    /// backed by an actual adapter, doing real buffer and texture uploads. The
    /// plugin only builds them next to a swapchain surface, which needs a winit
    /// window (see `with_rhi_plugin_but_no_window_gltf_asset_stays`), and
    /// `bsengine-rhi-wgpu` has no public constructor for a bare headless
    /// device usable outside that crate — so a headless test has to construct
    /// them here or the entire GPU-side load path, and therefore every claim
    /// hot reload rests on, is untestable.
    ///
    /// `GpuQueueResource` is inserted for the same reason, and is not optional
    /// dressing: `update_skinned_meshes` (PostUpdate) early-returns without it,
    /// so a helper that supplies only the two registries silently excludes the
    /// skinning system from every test built on it. `WgpuRHIPlugin` inserts all
    /// three together at surface-creation time, so supplying a strict subset
    /// here would be a configuration the engine itself never produces.
    /// A glTF material's `normalTexture` reaches the entity's `Material` --
    /// named for its embedded image, at the file's scale -- and that name
    /// resolves to a copy of the image uploaded *linear*: glTF stores normal
    /// textures as data, and the colour copy beside it is sRGB. Premise: the
    /// file has no base colour texture, so the only image in it is the map.
    #[test]
    fn a_gltf_normal_texture_becomes_the_materials_normal_map_uploaded_linear() {
        const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        let gltf = format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1}}, "material": 0}}]}}],
  "materials": [{{"normalTexture": {{"index": 0, "scale": 0.5}}}}],
  "textures": [{{"source": 0}}],
  "images": [{{"uri": "data:image/png;base64,{PNG_1X1}"}}],
  "buffers": [{{"byteLength": 60, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}}
  ]
}}"#,
            crate::loader::base64(&buffer)
        );
        let dir = std::env::temp_dir().join(format!("bsengine-gltf-normal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("normal.gltf");
        std::fs::write(&file, gltf).unwrap();
        let path = file.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app.world_mut().spawn(GltfAsset::new(path.clone())).id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfLoaded>(e).is_some() {
                break;
            }
        }
        let material = app
            .world()
            .get::<Material>(e)
            .expect("the triangle spawned");
        assert!(
            material.texture_id.is_none(),
            "premise: no base colour texture"
        );
        assert_eq!(
            material.normal_map,
            data_image_name(&path, DataImage::Normal(0))
        );
        assert_eq!(material.normal_scale, 0.5);
        let id = app
            .world()
            .resource::<bsengine_render::texture_cache::TextureCache>()
            .id_for_data(&material.normal_map)
            .expect("the name resolves to the uploaded map");
        let settings = app
            .world()
            .resource::<GpuTextureRegistry>()
            .get_settings(id)
            .expect("on the GPU");
        assert!(
            !settings.srgb,
            "a normal map is uploaded linear: {settings:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A one-triangle glTF whose corners are `(0,0,0)`, `(s,0,0)` and
    /// `(0,s,0)`: two files that differ only in `s` have meshes the GPU
    /// registry tells apart by their bounds.
    fn triangle_gltf(s: f32) -> String {
        let buffer: Vec<u8> = [0.0f32, 0.0, 0.0, s, 0.0, 0.0, 0.0, s, 0.0]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0}}}}]}}],
  "buffers": [{{"byteLength": 36, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [{{"buffer": 0, "byteOffset": 0, "byteLength": 36}}],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [{s}, {s}, 0]}}
  ]
}}"#,
            crate::loader::base64(&buffer)
        )
    }

    /// A model is loaded from the current locale's replacement
    /// (`[localization.remaps]`), and a change of locale rebuilds it from
    /// the other file **under the mesh id the entity already draws** -- no
    /// entity spawned or despawned. The replacement is the same triangle
    /// four times larger, so which file is on the GPU shows in its bounds.
    #[test]
    fn a_model_is_loaded_from_its_locales_replacement_and_switched_in_place() {
        let dir = std::env::temp_dir().join(format!("bsengine-gltf-l10n-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/sign.gltf"), triangle_gltf(1.0)).unwrap();
        std::fs::write(dir.join("assets/sign_ko.gltf"), triangle_gltf(4.0)).unwrap();
        let project = dir.to_string_lossy().replace('\\', "/");
        let mut localization =
            bsengine_core::Localization::from_csv_tables([("t.csv", "keys,en,ko\nA,a,가\n")], "en")
                .unwrap();
        localization
            .set_asset_remaps(
                &[(
                    "assets/sign.gltf".to_string(),
                    [("ko".to_string(), "assets/sign_ko.gltf".to_string())].into(),
                )]
                .into(),
            )
            .unwrap();
        localization.set_locale("ko");

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(project.clone()));
        app.insert_resource(localization);
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app
            .world_mut()
            .spawn(GltfAsset::new(format!("{project}/assets/sign.gltf")))
            .id();
        let radius = |app: &bevy_app::App| -> Option<f32> {
            let mesh_id = app.world().get::<MeshRenderer>(e)?.mesh_id;
            Some(
                app.world()
                    .resource::<GpuMeshRegistry>()
                    .get_bounds(mesh_id)?
                    .1,
            )
        };
        let update_until = |app: &mut bevy_app::App, what: &str, done: &dyn Fn(f32) -> bool| {
            for _ in 0..300 {
                app.update();
                if radius(app).is_some_and(done) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            panic!("never: {what} (radius {:?})", radius(app));
        };
        // The 1-unit triangle's bounding radius is under 1; the 4-unit one's
        // is over 2. Read the first frame the model is drawn at all: it must
        // already be the Korean one -- the original never loaded and then
        // switched away from.
        update_until(&mut app, "the model", &|_| true);
        assert!(
            radius(&app).is_some_and(|r| r > 2.0),
            "the first model drawn is the Korean one: radius {:?}",
            radius(&app)
        );
        let mesh_id = app.world().get::<MeshRenderer>(e).unwrap().mesh_id;
        let entities = app
            .world_mut()
            .query::<&MeshRenderer>()
            .iter(app.world())
            .count();

        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("en");
        update_until(&mut app, "the original model", &|r| r < 1.0);
        assert_eq!(
            app.world().get::<MeshRenderer>(e).unwrap().mesh_id,
            mesh_id,
            "rebuilt under the same mesh id"
        );
        assert_eq!(
            app.world_mut()
                .query::<&MeshRenderer>()
                .iter(app.world())
                .count(),
            entities,
            "nothing spawned or despawned"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A `LodRequest`'s levels are loaded from the current locale's
    /// replacements too: a sign's far, simplified mesh carries the same
    /// lettering as its near one.
    #[test]
    fn lod_levels_are_loaded_from_their_locales_replacement() {
        let dir =
            std::env::temp_dir().join(format!("bsengine-gltf-l10n-lod-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/sign.gltf"), triangle_gltf(1.0)).unwrap();
        std::fs::write(dir.join("assets/sign_lod1.gltf"), triangle_gltf(1.0)).unwrap();
        std::fs::write(dir.join("assets/sign_lod1_ko.gltf"), triangle_gltf(4.0)).unwrap();
        let project = dir.to_string_lossy().replace('\\', "/");
        let mut localization =
            bsengine_core::Localization::from_csv_tables([("t.csv", "keys,en,ko\nA,a,가\n")], "en")
                .unwrap();
        localization
            .set_asset_remaps(
                &[(
                    "assets/sign_lod1.gltf".to_string(),
                    [("ko".to_string(), "assets/sign_lod1_ko.gltf".to_string())].into(),
                )]
                .into(),
            )
            .unwrap();
        localization.set_locale("ko");

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(project.clone()));
        app.insert_resource(localization);
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app
            .world_mut()
            .spawn((
                GltfAsset::new(format!("{project}/assets/sign.gltf")),
                LodRequest {
                    paths: vec![format!("{project}/assets/sign_lod1.gltf")],
                    switch_distances: vec![10.0],
                    hysteresis_band: 0.0,
                },
            ))
            .id();
        for _ in 0..300 {
            app.update();
            if app
                .world()
                .get::<bsengine_render::components::LodLevels>(e)
                .is_some()
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let lod = app
            .world()
            .get::<bsengine_render::components::LodLevels>(e)
            .expect("the LOD level loaded");
        let radius = app
            .world()
            .resource::<GpuMeshRegistry>()
            .get_bounds(lod.mesh_ids[0])
            .unwrap()
            .1;
        assert!(radius > 2.0, "the Korean level: radius {radius}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A locale change that comes while the model is still loading -- its
    /// old-locale file requested, not yet built -- is followed once it is
    /// built: the change was announced before there was a model to switch.
    ///
    /// Made deterministic by holding the GPU registries back: the file
    /// arrives but cannot be built into a model, the change is seen on the
    /// frames that follow, and only then may the model be made. (Left to the
    /// file's timing, the model was built on the very frame the change was
    /// seen, and the test passed without the arrival case.)
    #[test]
    fn a_locale_change_during_the_load_is_followed_once_the_model_arrives() {
        let dir =
            std::env::temp_dir().join(format!("bsengine-gltf-l10n-late-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/sign.gltf"), triangle_gltf(1.0)).unwrap();
        std::fs::write(dir.join("assets/sign_ko.gltf"), triangle_gltf(4.0)).unwrap();
        let project = dir.to_string_lossy().replace('\\', "/");
        let mut localization =
            bsengine_core::Localization::from_csv_tables([("t.csv", "keys,en,ko\nA,a,가\n")], "en")
                .unwrap();
        localization
            .set_asset_remaps(
                &[(
                    "assets/sign.gltf".to_string(),
                    [("ko".to_string(), "assets/sign_ko.gltf".to_string())].into(),
                )]
                .into(),
            )
            .unwrap();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(project.clone()));
        app.insert_resource(localization);
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        let e = app
            .world_mut()
            .spawn(GltfAsset::new(format!("{project}/assets/sign.gltf")))
            .id();
        for _ in 0..300 {
            app.update();
            if app
                .world()
                .get::<PendingGltf>(e)
                .is_some_and(|p| p.0.is_ready())
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            app.world()
                .get::<PendingGltf>(e)
                .is_some_and(|p| p.0.is_ready() && p.1.ends_with("assets/sign.gltf")),
            "premise: the English file arrived, with no GPU to build it on"
        );
        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("ko");
        for _ in 0..3 {
            app.update();
        }
        assert!(
            app.world().get::<GltfLoaded>(e).is_none(),
            "premise: the change was seen before there was a model"
        );
        insert_headless_gpu_registries(&mut app);
        let radius = |app: &bevy_app::App| -> Option<f32> {
            let mesh_id = app.world().get::<MeshRenderer>(e)?.mesh_id;
            Some(
                app.world()
                    .resource::<GpuMeshRegistry>()
                    .get_bounds(mesh_id)?
                    .1,
            )
        };
        for _ in 0..300 {
            app.update();
            if radius(&app).is_some_and(|r| r > 2.0) {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!(
            "never switched to the Korean model: radius {:?}",
            radius(&app)
        );
    }

    fn image(
        width: u32,
        height: u32,
        texel: impl Fn(u32, u32) -> [u8; 4],
    ) -> crate::loader::GltfImageData {
        let mut rgba = Vec::new();
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&texel(x, y));
            }
        }
        crate::loader::GltfImageData {
            width,
            height,
            rgba,
        }
    }

    /// The ORM a material reads, from the images glTF gives it: occlusion
    /// (R) from the occlusion image and roughness and metallic (G, B) from the
    /// metallic-roughness one when they are two -- sampled nearest when their
    /// sizes differ -- and white G and B for an occlusion image alone, so
    /// the factors stand. Each image's other channels are distinct, so a
    /// channel taken from the wrong one shows.
    #[test]
    fn an_orm_is_packed_from_a_gltfs_two_images() {
        // 2 x 1: R 10/20, G 30, B 40 -- the metallic-roughness image.
        let mr = image(2, 1, |x, _| [10 + 10 * x as u8, 30, 40, 255]);
        // 1 x 1: R 200 -- the occlusion image, smaller.
        let occ = image(1, 1, |_, _| [200, 7, 9, 255]);
        let images = [mr, occ];
        let packed = data_image_pixels(
            DataImage::Orm {
                metallic_roughness: Some(0),
                occlusion: Some(1),
            },
            &images,
        )
        .unwrap();
        assert_eq!(packed.0, 2, "the metallic-roughness image's size");
        assert_eq!(packed.2, vec![200, 30, 40, 255, 200, 30, 40, 255]);

        let alone = data_image_pixels(
            DataImage::Orm {
                metallic_roughness: None,
                occlusion: Some(1),
            },
            &images,
        )
        .unwrap();
        assert_eq!(
            alone.2,
            vec![200, 255, 255, 255],
            "occlusion alone, factors kept"
        );

        let same = data_image_pixels(
            DataImage::Orm {
                metallic_roughness: Some(0),
                occlusion: Some(0),
            },
            &images,
        )
        .unwrap();
        assert_eq!(
            same.2, images[0].rgba,
            "one image holding all three, as it is"
        );
    }

    /// A glTF material's factors reach `Material` as glTF means them: base
    /// colour and emission, metallic and roughness; alpha only for a `BLEND`
    /// material; and the occlusion strength 0 when the ORM's R is not
    /// occlusion (a metallic-roughness image with no occlusion image).
    #[test]
    fn a_gltf_materials_factors_become_the_materials() {
        let m = crate::loader::GltfMaterial {
            base_color: [0.5, 0.25, 0.125, 0.4],
            blend: false,
            metallic: 0.7,
            roughness: 0.3,
            emissive: [0.9, 0.8, 0.0],
            metallic_roughness: Some(2),
            emissive_texture: Some(3),
            ..Default::default()
        };
        let mat = material_from_gltf(&m, None, "m.glb");
        assert_eq!(*mat.base_color, glam::Vec3::new(0.5, 0.25, 0.125));
        assert_eq!(mat.opacity, 1.0, "OPAQUE ignores alpha");
        assert_eq!((mat.metallic, mat.roughness), (0.7, 0.3));
        assert_eq!(*mat.emissive, glam::Vec3::new(0.9, 0.8, 0.0));
        assert_eq!(
            mat.orm_map,
            data_image_name(
                "m.glb",
                DataImage::Orm {
                    metallic_roughness: Some(2),
                    occlusion: None
                }
            )
        );
        assert_eq!(mat.occlusion_strength, 0.0, "no occlusion image: R unread");
        assert_eq!(mat.emissive_map, emissive_image_name("m.glb", 3));
        assert!(mat.normal_map.is_empty());

        let blended = material_from_gltf(
            &crate::loader::GltfMaterial {
                blend: true,
                occlusion: Some((1, 0.6)),
                ..m
            },
            None,
            "m.glb",
        );
        assert_eq!(blended.opacity, 0.4, "BLEND takes alpha as opacity");
        assert_eq!(blended.occlusion_strength, 0.6);
        assert_eq!(mat.alpha_cutoff, 0.0, "OPAQUE clips nothing");
        assert_eq!(blended.alpha_cutoff, 0.0, "BLEND clips nothing");
    }

    /// `MASK` is a cutout of an opaque draw: the opacity stays 1 (below it
    /// the draw would be blended), and the factor's alpha moves into the
    /// threshold, since the shader compares the texture's alpha times the
    /// opacity.
    #[test]
    fn a_mask_material_clips_by_its_cutoff_over_its_alpha() {
        let m = crate::loader::GltfMaterial {
            base_color: [1.0, 1.0, 1.0, 0.8],
            mask_cutoff: Some(0.4),
            ..Default::default()
        };
        let mat = material_from_gltf(&m, None, "m.glb");
        assert_eq!(mat.opacity, 1.0, "MASK is not blended");
        assert!(
            (mat.alpha_cutoff - 0.5).abs() < 1e-6,
            "texel alpha t is kept where t * 0.8 >= 0.4, i.e. t >= 0.5: {}",
            mat.alpha_cutoff
        );
        let invisible = material_from_gltf(
            &crate::loader::GltfMaterial {
                base_color: [1.0, 1.0, 1.0, 0.0],
                ..m
            },
            None,
            "m.glb",
        );
        assert!(
            invisible.alpha_cutoff > 1.0,
            "a MASK alpha of 0 clips every texel"
        );
    }

    /// The loader reads `alphaMode` and `alphaCutoff` out of the file, the
    /// cutoff's default of 0.5 included.
    #[test]
    fn the_loader_reads_a_mask_and_its_cutoff() {
        let gltf =
            |material: &str| format!(r#"{{"asset":{{"version":"2.0"}},"materials":[{material}]}}"#);
        let read = |json: String| {
            let doc = gltf::Gltf::from_slice(json.as_bytes()).expect("valid glTF");
            let m = doc.materials().next().expect("one material");
            crate::loader::GltfMaterial::read(m)
        };
        assert_eq!(
            read(gltf(r#"{"alphaMode":"MASK","alphaCutoff":0.25}"#)).mask_cutoff,
            Some(0.25)
        );
        assert_eq!(
            read(gltf(r#"{"alphaMode":"MASK"}"#)).mask_cutoff,
            Some(0.5),
            "glTF's default cutoff"
        );
        assert_eq!(read(gltf(r#"{"alphaMode":"BLEND"}"#)).mask_cutoff, None);
        assert_eq!(read(gltf("{}")).mask_cutoff, None);
    }

    /// Through the real plugin: a glTF whose metallic-roughness and
    /// occlusion are two images, and with an emissive one, spawns a
    /// `Material` whose ORM name resolves to a linear upload and whose
    /// emissive name resolves to the sRGB colour copy -- the two are opposite
    /// on purpose, so a map uploaded the other's way shows.
    #[test]
    fn a_gltfs_orm_is_uploaded_linear_and_its_emissive_map_as_colour() {
        const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        let image = format!(r#"{{"uri": "data:image/png;base64,{PNG_1X1}"}}"#);
        let gltf = format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1}}, "material": 0}}]}}],
  "materials": [{{
    "pbrMetallicRoughness": {{"metallicRoughnessTexture": {{"index": 0}}}},
    "occlusionTexture": {{"index": 1, "strength": 0.8}},
    "emissiveTexture": {{"index": 2}},
    "emissiveFactor": [1, 1, 1]
  }}],
  "textures": [{{"source": 0}}, {{"source": 1}}, {{"source": 2}}],
  "images": [{image}, {image}, {image}],
  "buffers": [{{"byteLength": 60, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}}
  ]
}}"#,
            crate::loader::base64(&buffer)
        );
        let dir = std::env::temp_dir().join(format!("bsengine-gltf-orm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("orm.gltf");
        std::fs::write(&file, gltf).unwrap();
        let path = file.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app.world_mut().spawn(GltfAsset::new(path.clone())).id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfLoaded>(e).is_some() {
                break;
            }
        }
        let material = app
            .world()
            .get::<Material>(e)
            .expect("the triangle spawned")
            .clone();
        assert_eq!(material.occlusion_strength, 0.8);
        let cache = app
            .world()
            .resource::<bsengine_render::texture_cache::TextureCache>();
        let registry = app.world().resource::<GpuTextureRegistry>();
        let orm = cache
            .id_for_data(&material.orm_map)
            .expect("the ORM resolves");
        let emissive = cache
            .id_for(&material.emissive_map)
            .expect("the emissive map resolves");
        assert!(!registry.get_settings(orm).unwrap().srgb, "the ORM is data");
        assert!(
            registry.get_settings(emissive).unwrap().srgb,
            "the emissive map is colour"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Only when every mesh drawing an image clips it at one cutoff do its
    /// mips keep that coverage.
    #[test]
    fn an_images_coverage_is_the_cutoff_all_its_meshes_clip_at() {
        let mask = |cutoff: f32, alpha: f32| crate::loader::GltfMaterial {
            base_color: [1.0, 1.0, 1.0, alpha],
            mask_cutoff: Some(cutoff),
            ..Default::default()
        };
        let opaque = crate::loader::GltfMaterial::default();
        let materials = [
            mask(0.5, 1.0),
            mask(0.4, 0.8),
            mask(0.25, 1.0),
            opaque.clone(),
            mask(0.5, 0.0),
        ];
        let of = |tex: &[Option<usize>]| image_alpha_coverage(0, tex, &materials);
        assert_eq!(of(&[Some(0)]), 0.5);
        assert_eq!(of(&[Some(0), Some(0)]), 0.5, "0.4 / 0.8 is the same cutoff");
        assert_eq!(of(&[Some(0), None, Some(0)]), 0.0, "0.5 and 0.25 differ");
        assert_eq!(of(&[Some(0), None, None, Some(0)]), 0.0, "one is opaque");
        assert_eq!(of(&[None, None, None, Some(0)]), 0.0, "only opaque");
        assert_eq!(of(&[Some(1)]), 0.0, "no mesh draws image 0");
        assert_eq!(
            of(&[None, None, None, None, Some(0)]),
            0.0,
            "a cutoff no texel passes keeps nothing"
        );
    }

    /// Through the real plugin: a `MASK` model's base colour image, which has
    /// no `.meta`, is uploaded keeping the coverage of its material's cutoff.
    #[test]
    fn a_mask_models_base_colour_image_keeps_its_coverage() {
        const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        let gltf = format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1}}, "material": 0}}]}}],
  "materials": [{{
    "alphaMode": "MASK",
    "alphaCutoff": 0.25,
    "pbrMetallicRoughness": {{"baseColorTexture": {{"index": 0}}}}
  }}],
  "textures": [{{"source": 0}}],
  "images": [{{"uri": "data:image/png;base64,{PNG_1X1}"}}],
  "buffers": [{{"byteLength": 60, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}}
  ]
}}"#,
            crate::loader::base64(&buffer)
        );
        let dir = std::env::temp_dir().join(format!("bsengine-gltf-mask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mask.gltf");
        std::fs::write(&file, gltf).unwrap();
        let path = file.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app.world_mut().spawn(GltfAsset::new(path)).id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfLoaded>(e).is_some() {
                break;
            }
        }
        let material = app
            .world()
            .get::<Material>(e)
            .expect("the triangle spawned");
        let id = material.texture_id.expect("textured");
        let registry = app.world().resource::<GpuTextureRegistry>();
        let settings = registry.get_settings(id).unwrap();
        assert_eq!(settings.alpha_coverage.0, 0.25);
        assert_eq!(material.alpha_cutoff, 0.25);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A glTF's embedded images reach the GPU outside the texture cache, so
    /// their mean colours are recorded with it: realtime GI then bounces the
    /// model with its base colour factor times its texture's mean -- here
    /// (0.5, 1, 1) times the image's sRGB (128, 128, 255), linear (0.216,
    /// 0.216, 1) -- and its emissive factor times its emissive image's.
    /// Without the record, both are the factors alone.
    #[test]
    fn realtime_gi_bounces_a_gltf_with_its_embedded_textures_colours() {
        // One texel, sRGB (128, 128, 255, 255).
        const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNoaPj/HwAGggL/s75RMwAAAABJRU5ErkJggg==";
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        let gltf = format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1}}, "material": 0}}]}}],
  "materials": [{{
    "pbrMetallicRoughness": {{"baseColorTexture": {{"index": 0}}, "baseColorFactor": [0.5, 1, 1, 1]}},
    "emissiveTexture": {{"index": 0}},
    "emissiveFactor": [1, 0.5, 1]
  }}],
  "textures": [{{"source": 0}}],
  "images": [{{"uri": "data:image/png;base64,{PNG_1X1}"}}],
  "buffers": [{{"byteLength": 60, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}}
  ]
}}"#,
            crate::loader::base64(&buffer)
        );
        let dir = std::env::temp_dir().join(format!("bsengine-gltf-gi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gi.gltf");
        std::fs::write(&file, gltf).unwrap();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.init_resource::<bsengine_render::texture_cache::TextureCache>();
        insert_headless_gpu_registries(&mut app);
        let e = app
            .world_mut()
            .spawn(GltfAsset::new(file.to_str().unwrap().to_owned()))
            .id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfLoaded>(e).is_some() {
                break;
            }
        }
        let material = app
            .world()
            .get::<Material>(e)
            .expect("the triangle spawned");
        assert!(
            material.texture_id.is_some(),
            "premise: a base colour texture"
        );
        assert!(
            !material.emissive_map.is_empty(),
            "premise: an emissive map"
        );

        let rows = bsengine_render::gi_scene::dynamic_rows(app.world_mut());
        assert_eq!(rows.len(), 1, "the one triangle");
        let texel = glam::Vec3::new(0.2158, 0.2158, 1.0);
        let (albedo, emissive) = (rows[0].albedo, rows[0].emissive);
        assert!(
            (albedo - glam::Vec3::new(0.5, 1.0, 1.0) * texel)
                .abs()
                .max_element()
                < 1e-3,
            "albedo {albedo}"
        );
        assert!(
            (emissive - glam::Vec3::new(1.0, 0.5, 1.0) * texel)
                .abs()
                .max_element()
                < 1e-3,
            "emissive {emissive}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn insert_headless_gpu_registries(app: &mut bevy_app::App) {
        // The renderer's instance and adapter choice, so a run pinned by
        // `WGPU_BACKEND` / `WGPU_ADAPTER_NAME` runs these tests there too.
        let instance = bsengine_rhi_wgpu::surface::new_instance();
        let adapter = pollster::block_on(bsengine_rhi_wgpu::surface::pick_adapter(&instance, None))
            .expect("a headless adapter; the rest of this suite already requires one");
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("bsengine-gltf test device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::downlevel_defaults(),
            memory_hints: wgpu::MemoryHints::default(),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            trace: wgpu::Trace::Off,
        }))
        .expect("headless device request");
        let device = std::sync::Arc::new(device);
        let queue = std::sync::Arc::new(queue);
        app.insert_resource(GpuMeshRegistry::new(device.clone()));
        app.insert_resource(GpuTextureRegistry::new(device, queue.clone()));
        app.insert_resource(bsengine_rhi_wgpu::GpuQueueResource(queue));
    }

    /// The compute pass is the CPU reference, vertex for vertex, on the real
    /// fox at a real pose -- the one assertion compute skinning has to pass.
    /// `blend_vertex_position`/`blend_vertex_normal` are what the shader was
    /// written to reproduce and are kept as its definition; this reads the
    /// vertex buffer the render passes bind and compares. The premises are
    /// asserted alongside: the palette is not the identity and the pose has
    /// actually moved the mesh, since at the bind pose a shader that wrote
    /// the rest vertices back unchanged would match the reference exactly.
    #[test]
    fn the_compute_pass_skins_the_fox_exactly_as_the_cpu_reference_does() {
        use crate::skinned_mesh::{blend_vertex_normal, blend_vertex_position, SkinnedMesh};
        use glam::{Mat4, Vec3};

        let (mut app, e, _) = load_skinned_fox();
        {
            let mut player = app.world_mut().get_mut::<AnimationPlayer>(e).unwrap();
            player.time = 0.4 * player.duration;
        }
        app.update();
        app.update();

        let skinned = app.world().get::<SkinnedMesh>(e).unwrap().clone();
        let joints = skinned.joint_matrices.clone();
        assert!(
            joints.iter().any(|m| !m.abs_diff_eq(Mat4::IDENTITY, 1e-4)),
            "premise: the palette must not be the identity ({} joints)",
            joints.len()
        );
        let expected: Vec<(Vec3, Vec3)> = skinned
            .rest_vertices
            .iter()
            .zip(&skinned.skin)
            .map(|(v, s)| {
                (
                    blend_vertex_position(Vec3::from(v.position), s, &joints),
                    blend_vertex_normal(Vec3::from(v.normal), s, &joints),
                )
            })
            .collect();

        let queue = app
            .world()
            .resource::<bsengine_rhi_wgpu::GpuQueueResource>()
            .0
            .clone();
        let mut registry = app.world_mut().resource_mut::<GpuMeshRegistry>();
        assert!(
            registry.is_skinned(skinned.mesh_id),
            "premise: the fox's mesh must have been registered as a skinned mesh"
        );
        // The read-back flushes on its own, so it cannot tell a system that
        // dispatched from one that only queued; this can.
        assert_eq!(
            registry.pending_skins(),
            0,
            "the skinning system must flush its dispatches every frame"
        );
        let got = registry
            .read_back_vertices(&queue, skinned.mesh_id)
            .expect("the fox's mesh is registered");
        assert_eq!(got.len(), expected.len());

        let extent = skinned
            .rest_vertices
            .iter()
            .map(|v| Vec3::from(v.position).abs().max_element())
            .fold(0.0_f32, f32::max);
        let moved = got
            .iter()
            .zip(&skinned.rest_vertices)
            .map(|(g, r)| (Vec3::from(g.position) - Vec3::from(r.position)).length())
            .fold(0.0_f32, f32::max);
        assert!(
            moved > 0.02 * extent,
            "premise: the pose must move the mesh off its rest pose (moved {moved}, extent {extent})"
        );

        let worst_position = got
            .iter()
            .zip(&expected)
            .map(|(g, (p, _))| (Vec3::from(g.position) - *p).length())
            .fold(0.0_f32, f32::max);
        let worst_normal = got
            .iter()
            .zip(&expected)
            .map(|(g, (_, n))| (Vec3::from(g.normal) - *n).length())
            .fold(0.0_f32, f32::max);
        assert!(
            worst_position <= 1e-4 * extent,
            "the GPU blend must be the CPU blend: worst vertex is off by {worst_position} \
             on a model {extent} across"
        );
        assert!(
            worst_normal <= 1e-3,
            "and so must the normals: worst is off by {worst_normal}"
        );
        // The tangents turn with the skin as the normals do -- the same
        // linear part, normalised, which is why the reference is the
        // normal's own blend -- and keep their handedness. Premise: they
        // were generated at all, or every one is a zero that "matches".
        let tangent =
            |v: &bsengine_rhi_wgpu::Vertex| Vec3::new(v.tangent[0], v.tangent[1], v.tangent[2]);
        assert!(
            skinned
                .rest_vertices
                .iter()
                .all(|v| v.tangent[3].abs() == 1.0),
            "premise: the rest pose has tangents"
        );
        let worst_tangent = got
            .iter()
            .zip(skinned.rest_vertices.iter().zip(&skinned.skin))
            .map(|(g, (r, s))| (tangent(g) - blend_vertex_normal(tangent(r), s, &joints)).length())
            .fold(0.0_f32, f32::max);
        assert!(
            worst_tangent <= 1e-3,
            "and so must the tangents: worst is off by {worst_tangent}"
        );
        let turned = got
            .iter()
            .zip(&skinned.rest_vertices)
            .map(|(g, r)| (tangent(g) - tangent(r)).length())
            .fold(0.0_f32, f32::max);
        assert!(
            turned > 0.05,
            "premise: the pose turns the tangents ({turned})"
        );
        for (g, r) in got.iter().zip(&skinned.rest_vertices) {
            assert_eq!(g.color, r.color, "colour passes through the blend");
            assert_eq!(g.uv, r.uv, "uv passes through the blend");
            assert_eq!(g.tangent[3], r.tangent[3], "the handedness passes through");
        }
    }

    /// The measurement behind the GPU-skinning decision: what CPU skinning
    /// actually costs per animated character, split into the two halves a
    /// GPU path would take over -- blending the vertices and uploading them
    /// -- and the half it would not, composing the joint matrices.
    ///
    /// Three apps per `N`, each with `N` skinned foxes playing a clip:
    /// **full** (joints + blend + upload), **joints only** (the queue resource
    /// removed after loading, which is what makes `update_skinned_meshes`
    /// skip the blend and the upload), and **none** (no `SkinnedMeshPlugin`).
    /// The differences are the costs; dividing by `N` gives them per fox.
    ///
    /// Prints a table and asserts nothing. `#[ignore]`d because it is a
    /// measurement for a human, and only meaningful in release:
    ///
    /// ```text
    /// cargo test --release -p bsengine-gltf skinning_cost_table -- --ignored --nocapture
    /// ```
    ///
    /// ⚠️ A debug-profile number here is roughly 7x the shipped cost (see the
    /// comparison document's "스케일 수치는 전부 디버그 빌드였다") and says
    /// nothing about whether GPU skinning is needed.
    #[test]
    #[ignore = "measurement, not a gate: run with --release --ignored --nocapture"]
    fn skinning_cost_table() {
        use crate::skinned_mesh::{SkinnedMesh, SkinnedMeshPlugin};
        use std::time::Instant;

        #[derive(Clone, Copy)]
        enum Variant {
            Full,
            JointsOnly,
            None,
        }

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        // Frames timed per variant, after a warm-up. Enough that the
        // per-frame mean is steady to two figures on a quiet machine.
        const WARM_UP: usize = 10;
        const FRAMES: usize = 120;

        let ms_per_frame = |n: usize, variant: Variant| -> f64 {
            let mut app = new_app();
            app.insert_resource(fox_project());
            app.add_plugins(bsengine_asset::AssetPlugin);
            app.add_plugins(WgpuRHIPlugin::windowed());
            app.add_plugins(GltfPlugin);
            if !matches!(variant, Variant::None) {
                app.add_plugins(SkinnedMeshPlugin);
            }
            insert_headless_gpu_registries(&mut app);
            let entities: Vec<Entity> = (0..n)
                .map(|_| app.world_mut().spawn(GltfAsset::new(path.clone())).id())
                .collect();
            for _ in 0..2000 {
                app.update();
                if entities
                    .iter()
                    .all(|e| app.world().get::<SkinnedMesh>(*e).is_some())
                {
                    break;
                }
            }
            assert!(
                entities
                    .iter()
                    .all(|e| app.world().get::<SkinnedMesh>(*e).is_some()),
                "premise: all {n} foxes must load and be skinned before timing"
            );
            // Every fox plays its clip from a different phase, so the poses
            // differ and nothing can be shared or cached away by accident.
            for (i, e) in entities.iter().enumerate() {
                if let Some(mut player) = app.world_mut().get_mut::<AnimationPlayer>(*e) {
                    player.time = 0.01 * i as f32;
                }
            }
            if matches!(variant, Variant::JointsOnly) {
                app.world_mut()
                    .remove_resource::<bsengine_rhi_wgpu::GpuQueueResource>();
            }
            for _ in 0..WARM_UP {
                app.update();
            }
            let start = Instant::now();
            for _ in 0..FRAMES {
                app.update();
            }
            start.elapsed().as_secs_f64() * 1000.0 / FRAMES as f64
        };

        let profile = if cfg!(debug_assertions) {
            "DEBUG (7x the shipped cost -- rerun with --release)"
        } else {
            "release"
        };
        println!("profile: {profile}; {FRAMES} frames per cell after {WARM_UP} warm-up");
        println!(
            "{:>5} {:>10} {:>12} {:>10} | {:>12} {:>12} {:>14}",
            "N", "full_ms", "joints_ms", "none_ms", "blend+up/fox", "joints/fox", "skinning/fox"
        );
        for n in [1usize, 20, 100, 300] {
            let full = ms_per_frame(n, Variant::Full);
            let joints = ms_per_frame(n, Variant::JointsOnly);
            let none = ms_per_frame(n, Variant::None);
            let blend_upload = (full - joints) / n as f64;
            let joints_only = (joints - none) / n as f64;
            println!(
                "{:>5} {:>10.3} {:>12.3} {:>10.3} | {:>12.4} {:>12.4} {:>14.4}",
                n,
                full,
                joints,
                none,
                blend_upload,
                joints_only,
                (full - none) / n as f64
            );
        }
    }

    #[test]
    fn a_loaded_gltf_keeps_its_handle_so_a_reload_can_reach_it() {
        use bevy_asset::{AssetEvent, AssetServer, Assets};
        use bevy_ecs::message::{MessageCursor, Messages};

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        insert_headless_gpu_registries(&mut app);
        let e = app.world_mut().spawn(GltfAsset::new(path.clone())).id();

        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfLoaded>(e).is_some() {
                break;
            }
        }

        let loaded = app.world().get::<GltfLoaded>(e).expect(
            "a resolved glTF must record what it created, or a reload \
             has nothing to rebuild",
        );
        assert!(
            !loaded.mesh_ids.is_empty(),
            "the recorded mesh ids are what hot reload replaces in place"
        );
        let asset_id = loaded.handle.id();
        let recorded_mesh_ids = loaded.mesh_ids.clone();
        let recorded_texture_ids = loaded.texture_ids.clone();
        assert_eq!(
            app.world().get::<MeshRenderer>(e).map(|m| m.mesh_id),
            recorded_mesh_ids.first().copied(),
            "GltfLoaded must sit on the same entity as MeshRenderer and record \
             the id that entity actually draws, or the rebuild would refresh \
             geometry nothing is rendering"
        );

        // The texture ids are stored flattened out of a `Vec<Option<u64>>`, so
        // a miscount here would silently misalign the rebuild's zip against
        // `LoadedGltf::images` and repaint meshes with the wrong image.
        let image_count = app
            .world()
            .resource::<Assets<LoadedGltf>>()
            .get(asset_id)
            .expect("the retained handle keeps the asset alive")
            .images
            .len();
        assert_eq!(
            recorded_texture_ids.len(),
            image_count,
            "every image the load uploaded must be recorded, in images order"
        );

        // Read Modified specifically, rather than `Events::len() > 0`: the
        // buffer still holds the events the *load* emitted, so a bare length
        // check would pass even if the reload reached nothing at all.
        let mut reader: MessageCursor<AssetEvent<LoadedGltf>> = app
            .world_mut()
            .resource_mut::<Messages<AssetEvent<LoadedGltf>>>()
            .get_cursor();
        {
            let events = app.world().resource::<Messages<AssetEvent<LoadedGltf>>>();
            let _ = reader.read(events).count();
        }

        // Registry ids are handed out sequentially, so a probe taken either
        // side of the reload detects any id allocated in between.
        let (probe_v, probe_i) = bsengine_rhi_wgpu::triangle_vertices();
        let probe_before = app
            .world_mut()
            .resource_mut::<GpuMeshRegistry>()
            .register(&probe_v, &probe_i);

        app.world()
            .resource::<AssetServer>()
            .reload(bsengine_asset::asset_key(&path).expect("a project path"));
        let mut saw_modified = false;
        for _ in 0..60 {
            app.update();
            let events = app.world().resource::<Messages<AssetEvent<LoadedGltf>>>();
            if reader
                .read(events)
                .any(|ev| matches!(ev, AssetEvent::Modified { id } if *id == asset_id))
            {
                saw_modified = true;
                break;
            }
        }
        assert!(
            saw_modified,
            "reloading a loaded glTF must emit AssetEvent::Modified for the \
             retained handle; none means the handle was dropped and hot reload \
             is impossible for glTF"
        );

        // The whole design in one assertion: the rebuild swaps buffer contents
        // under the ids the load already handed out, so nothing has to find the
        // entities -- including the extra ones a multi-mesh glTF spawns, which
        // are unreachable from here.
        let probe_after = app
            .world_mut()
            .resource_mut::<GpuMeshRegistry>()
            .register(&probe_v, &probe_i);
        assert_eq!(
            probe_after,
            probe_before + 1,
            "the reload allocated fresh mesh ids instead of replacing in place; \
             MeshRenderer.mesh_id would now point at the pre-reload geometry"
        );
        for id in &recorded_mesh_ids {
            assert!(
                app.world().resource::<GpuMeshRegistry>().get(*id).is_some(),
                "recorded mesh id {id} is gone from the registry after a reload"
            );
        }

        // Reloading the file reproduces identical geometry, so it cannot show
        // that the rebuild reached the GPU at all. Replacing the asset's data
        // -- which is what a changed file amounts to -- makes the effect
        // visible under the id recorded at load time.
        let bounds_before = app
            .world()
            .resource::<GpuMeshRegistry>()
            .get_bounds(recorded_mesh_ids[0])
            .expect("a recorded id must be live before the rebuild");
        {
            let mut assets = app.world_mut().resource_mut::<Assets<LoadedGltf>>();
            let mut data = assets
                .get_mut(asset_id)
                .expect("the retained handle keeps the asset mutable in place");
            for v in &mut data.meshes[0].vertices {
                v.position[0] *= 10.0;
            }
        }
        // `Assets::asset_events` flushes in PostUpdate, so the Modified event
        // lands in the *next* Update, where rebuild_modified_gltf reads it.
        for _ in 0..5 {
            app.update();
        }
        let bounds_after = app
            .world()
            .resource::<GpuMeshRegistry>()
            .get_bounds(recorded_mesh_ids[0])
            .expect("a recorded id must survive the rebuild");
        assert_ne!(
            bounds_before, bounds_after,
            "the id recorded at load time still holds the pre-reload geometry: \
             the rebuild never reached the GPU, so a hot reload would change \
             nothing on screen"
        );
    }

    /// Loads the fox, optionally with an `AnimationPlayer` already on the
    /// entity, and returns the player the loader left behind.
    fn load_fox_with_authored_player(authored: Option<AnimationPlayer>) -> AnimationPlayer {
        use crate::skinned_mesh::{SkinnedMesh, SkinnedMeshPlugin};

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.add_plugins(SkinnedMeshPlugin);
        insert_headless_gpu_registries(&mut app);

        let mut spawned = app.world_mut().spawn(GltfAsset::new(path));
        if let Some(p) = authored {
            spawned.insert(p);
        }
        let e = spawned.id();

        for _ in 0..200 {
            app.update();
            if app.world().get::<SkinnedMesh>(e).is_some() {
                break;
            }
        }
        app.world()
            .get::<AnimationPlayer>(e)
            .expect("the loader must leave a player on a skinned character")
            .clone()
    }

    #[test]
    fn a_scene_authored_clip_survives_the_gltf_load() {
        // The loader used to insert `AnimationPlayer::new(first_clip_name)`
        // unconditionally, so a skinned character's starting clip could not be
        // chosen in a scene at all -- an authored one survived or was clobbered
        // depending on when the load landed. That is exactly how it presented:
        // a test that passed standalone and failed under load.
        //
        // `Transform` two lines below the insert has always had this guard.
        let authored = AnimationPlayer {
            clip: "Run".to_string(),
            time: 0.0,
            speed: 2.0,
            duration: 0.0,
            looping: false,
            playing: true,
        };
        let got = load_fox_with_authored_player(Some(authored));

        assert_eq!(got.clip, "Run", "the authored clip must survive the load");
        assert_eq!(
            got.speed, 2.0,
            "and so must the rest of the authored player"
        );
        assert!(
            !got.looping,
            "including the fields the loader has no opinion on"
        );

        // Duration is the exception, and deliberately so: it comes out of the
        // file, an author cannot know it, and a wrong one silently either
        // freezes the animation (0.0, since `tick` is a no-op at <= 0.0) or
        // loops it early. It is refreshed even though the rest is preserved.
        assert!(
            got.duration > 0.0,
            "the duration must be refreshed from the clip, not left at the \
             authored 0.0 -- `tick` is a no-op at 0.0 and the character would \
             stand frozen"
        );
    }

    #[test]
    fn a_character_with_no_authored_player_still_gets_the_loaders_default() {
        // The opposite direction. Without this, a guard that simply skipped
        // insertion whenever anything looked present would leave unauthored
        // characters with no player at all -- and they are the common case.
        let got = load_fox_with_authored_player(None);
        assert!(
            !got.clip.is_empty(),
            "an unauthored character must still get a clip from the file"
        );
        assert!(
            got.duration > 0.0,
            "and a usable duration, or it stands frozen"
        );
    }

    #[test]
    fn an_authored_clip_the_file_lacks_falls_back_and_says_so() {
        // A typo in a scene must not present as "the character does not move".
        let authored = AnimationPlayer {
            clip: "NoSuchClip".to_string(),
            time: 0.0,
            speed: 1.0,
            duration: 0.0,
            looping: true,
            playing: true,
        };
        let got = load_fox_with_authored_player(Some(authored));
        assert_ne!(
            got.clip, "NoSuchClip",
            "a clip the file does not contain must fall back to one it does"
        );
        assert!(
            got.duration > 0.0,
            "and the fallback must be playable, not frozen at 0.0"
        );
    }

    /// Boots an app with *both* halves of the skinned-glTF pipeline —
    /// `GltfPlugin` (Update: load, then rebuild on `Modified`) and
    /// `SkinnedMeshPlugin` (PostUpdate: deform and re-upload) — loads `fox.glb`
    /// onto one entity, and runs until it resolves into `GltfLoaded` +
    /// `SkinnedMesh`.
    ///
    /// This is the shipping configuration, not a contrived one:
    /// `bsengine-runtime/src/main.rs` adds both plugins, and `fox.glb` — the
    /// only glTF `games/mini-arena/assets/scenes/main.ron` loads — is skinned
    /// (one skin, `JOINTS_0` on its primitive, three clips).
    ///
    /// Returns the app, the entity, and the asset id, and asserts on the way out
    /// that `update_skinned_meshes` cannot early-return or skip this entity —
    /// see the block at the end for why that matters.
    fn load_skinned_fox() -> (bevy_app::App, Entity, bevy_asset::AssetId<LoadedGltf>) {
        use crate::skinned_mesh::{AnimationClipLibrary, SkinnedMesh, SkinnedMeshPlugin};

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.add_plugins(SkinnedMeshPlugin);
        insert_headless_gpu_registries(&mut app);
        let e = app.world_mut().spawn(GltfAsset::new(path)).id();

        for _ in 0..200 {
            app.update();
            if app.world().get::<SkinnedMesh>(e).is_some() {
                break;
            }
        }
        let asset_id = app
            .world()
            .get::<GltfLoaded>(e)
            .expect("fox.glb must resolve into GltfLoaded within 200 frames")
            .handle
            .id();
        assert!(
            app.world().get::<SkinnedMesh>(e).is_some(),
            "fox.glb is skinned, so the import must attach SkinnedMesh -- without \
             it the reload-vs-skinning interaction under test cannot arise at all"
        );

        // `update_skinned_meshes` returns before touching anything unless both
        // GPU resources are present, and `continue`s past any entity whose
        // player names a clip its library lacks. Pinning all of that here is
        // what makes the tests below statements about the *interaction*: the
        // branch's original helper inserted only the two registries, so the
        // skinning system never ran under it and the buffer it stomps every
        // frame was invisible to every test built on it.
        assert!(
            app.world().get_resource::<GpuMeshRegistry>().is_some(),
            "update_skinned_meshes early-returns without GpuMeshRegistry"
        );
        assert!(
            app.world()
                .get_resource::<bsengine_rhi_wgpu::GpuQueueResource>()
                .is_some(),
            "update_skinned_meshes early-returns without GpuQueueResource -- \
             omitting it is what hid this whole class of defect"
        );
        let clip = app
            .world()
            .get::<AnimationPlayer>(e)
            .expect("a skinned glTF import attaches an AnimationPlayer")
            .clip
            .clone();
        assert!(
            app.world()
                .get::<AnimationClipLibrary>(e)
                .expect("a skinned glTF import attaches its clip library")
                .clips
                .contains_key(&clip),
            "the player's clip must resolve in the library, or update_skinned_meshes \
             skips this entity and never uploads"
        );

        (app, e, asset_id)
    }

    /// `rebuild_modified_gltf` (Update) and `update_skinned_meshes` (PostUpdate)
    /// both own the same GPU vertex buffer: the first replaces its contents from
    /// the reloaded asset, the second overwrites them every frame from
    /// `SkinnedMesh.rest_vertices` — a `clone()` taken at *load* time. So unless
    /// the rebuild also refreshes that CPU-side copy (and the skin, skeleton and
    /// clips beside it), PostUpdate stomps the fresh geometry with vertices
    /// derived from the pre-reload data in the very frame the reload landed, and
    /// hot reload is silently a no-op for every skinned glTF — which is every
    /// glTF the shipping game loads.
    #[test]
    fn reloading_a_skinned_gltf_refreshes_the_rest_pose_the_skinner_deforms_from() {
        use crate::skinned_mesh::{AnimationClipLibrary, SkinnedMesh};
        use bevy_asset::Assets;

        let (mut app, e, asset_id) = load_skinned_fox();

        // A re-export moves geometry, skin weights, skeleton and clip lengths
        // together, so all five are changed here. Mutating the asset in place is
        // how a changed file is expressed without a second .glb on disk:
        // `Assets::get_mut` is what queues `AssetEvent::Modified`, the only
        // trigger `rebuild_modified_gltf` has.
        {
            let mut assets = app.world_mut().resource_mut::<Assets<LoadedGltf>>();
            let mut data = assets
                .get_mut(asset_id)
                .expect("the retained handle keeps the asset mutable in place");
            for v in &mut data.meshes[0].vertices {
                v.position[1] += 100.0;
            }
            for s in data.meshes[0]
                .skin
                .as_mut()
                .expect("fox.glb's first primitive carries JOINTS_0/WEIGHTS_0")
            {
                // += rather than = : guaranteed different from whatever was
                // imported, so a stale copy cannot coincidentally match.
                s.weights[0] += 1.0;
            }
            data.nodes[0].position[0] += 7.0;
            data.skins[0].inverse_bind_matrices[0][3][0] += 5.0;
            for clip in &mut data.animations {
                clip.duration += 1.0;
            }
        }
        // `Assets::asset_events` flushes in PostUpdate, so the Modified event
        // lands in the *next* Update where rebuild_modified_gltf reads it; the
        // PostUpdate after that is where a stale rest pose would stomp it.
        for _ in 0..5 {
            app.update();
        }

        let (expected_positions, expected_skin, expected_nodes, expected_ibm, expected_clips) = {
            let assets = app.world().resource::<Assets<LoadedGltf>>();
            let data = assets.get(asset_id).expect("the asset outlives the reload");
            (
                data.meshes[0]
                    .vertices
                    .iter()
                    .map(|v| v.position)
                    .collect::<Vec<_>>(),
                data.meshes[0]
                    .skin
                    .as_ref()
                    .unwrap()
                    .iter()
                    .map(|s| (s.joints, s.weights))
                    .collect::<Vec<_>>(),
                data.nodes.clone(),
                data.skins[0].inverse_bind_matrices[0],
                data.animations
                    .iter()
                    .map(|c| (c.name.clone(), c.duration))
                    .collect::<Vec<_>>(),
            )
        };

        let skinned = app
            .world()
            .get::<SkinnedMesh>(e)
            .expect("the entity keeps its SkinnedMesh across a reload");
        // The GPU side must have been rebuilt *as a skinned mesh*: a plain
        // `replace` would keep the id drawing but drop the compute buffers,
        // and every later `skin` would be refused -- a character frozen at
        // its reloaded rest pose, with nothing but a return value to say so.
        assert!(
            app.world()
                .resource::<GpuMeshRegistry>()
                .is_skinned(skinned.mesh_id),
            "the reloaded mesh must still be registered as skinned"
        );
        assert_eq!(
            skinned
                .rest_vertices
                .iter()
                .map(|v| v.position)
                .collect::<Vec<_>>(),
            expected_positions,
            "rest_vertices still holds the pre-reload geometry, so \
             update_skinned_meshes re-derives from it every PostUpdate and \
             re-uploads into the very buffer rebuild_modified_gltf just replaced \
             -- the reload is discarded in the frame it landed"
        );
        assert_eq!(
            skinned
                .skin
                .iter()
                .map(|s| (s.joints, s.weights))
                .collect::<Vec<_>>(),
            expected_skin,
            "the per-vertex skin is stale: re-weighted vertices would deform \
             through the old bindings"
        );
        assert_eq!(
            skinned.nodes, expected_nodes,
            "the node hierarchy is stale: a re-exported skeleton would animate \
             from the old bind pose"
        );
        assert_eq!(
            skinned.skin_data.inverse_bind_matrices[0], expected_ibm,
            "the skin's inverse bind matrices are stale"
        );

        let library = app
            .world()
            .get::<AnimationClipLibrary>(e)
            .expect("the entity keeps its clip library across a reload");
        for (name, duration) in &expected_clips {
            assert_eq!(
                library.clips.get(name).map(|c| c.duration),
                Some(*duration),
                "clip '{name}' is stale: an edited animation would play at its \
                 pre-reload length"
            );
        }
        let player = app
            .world()
            .get::<AnimationPlayer>(e)
            .expect("the entity keeps its AnimationPlayer across a reload");
        assert_eq!(
            player.duration, library.clips[&player.clip].duration,
            "the player's duration must follow the reloaded clip: `tick` wraps on \
             it when looping and is a no-op at <= 0, so a stale duration keeps \
             playback on the old clip length"
        );
    }

    /// The case that kills the process rather than merely looking wrong: a
    /// reload that *shrinks* a skinned mesh. `replace` sizes the new vertex
    /// buffer to the new data, while `update_vertices` writes at offset 0, so a
    /// stale (longer) rest pose is a wgpu `BufferOverrun` — and since nothing in
    /// this codebase installs an error scope or `on_uncaptured_error`, that
    /// reaches wgpu's default handler, which panics.
    ///
    /// Reaching the assertions at all is therefore half of what this test
    /// measures; the other half is that the two halves of `SkinnedMesh` stay the
    /// same length, since `update_skinned_meshes` zips them and a half-refreshed
    /// pair would silently upload a truncated mesh.
    #[test]
    fn a_skinned_gltf_that_loses_vertices_on_reload_neither_panics_nor_desyncs() {
        use crate::skinned_mesh::SkinnedMesh;
        use bevy_asset::Assets;

        let (mut app, e, asset_id) = load_skinned_fox();

        let before = app
            .world()
            .get::<SkinnedMesh>(e)
            .expect("loaded above")
            .rest_vertices
            .len();
        assert!(
            before > 3,
            "the fixture must start with more vertices than the reload leaves, \
             or nothing shrinks and this test proves nothing (was {before})"
        );

        {
            let mut assets = app.world_mut().resource_mut::<Assets<LoadedGltf>>();
            let mut data = assets
                .get_mut(asset_id)
                .expect("the retained handle keeps the asset mutable in place");
            data.meshes[0].vertices.truncate(3);
            data.meshes[0]
                .skin
                .as_mut()
                .expect("fox.glb's first primitive is skinned")
                .truncate(3);
            data.meshes[0].indices = vec![0, 1, 2];
        }
        for _ in 0..5 {
            app.update();
        }

        let skinned = app
            .world()
            .get::<SkinnedMesh>(e)
            .expect("the entity keeps its SkinnedMesh across a reload");
        assert_eq!(
            skinned.rest_vertices.len(),
            3,
            "the rest pose must shrink with the asset; a longer one is written \
             straight past the end of the buffer replace just rebuilt"
        );
        assert_eq!(
            skinned.skin.len(),
            skinned.rest_vertices.len(),
            "rest_vertices and skin are zipped every frame -- refreshing one \
             without the other silently uploads the shorter of the two"
        );
    }

    // The hazard that makes LoadMode::Async different from Sync: `load`
    // hands back a Handle unconditionally, so a missing file is
    // indistinguishable from a slow one at the call site. `load_gltf_assets`
    // therefore has to ask the AssetServer whether the load *failed*, or a
    // bad path would retry silently forever. This pins down that the failure
    // really does surface as `LoadState::Failed`, and pins the exact
    // accessor form the system uses.
    //
    // It exercises the dispatcher directly rather than through
    // `load_gltf_assets`, because that system early-returns without a
    // `GpuMeshRegistry`, which needs a real window (see
    // `with_rhi_plugin_but_no_window_gltf_asset_stays`).
    #[test]
    fn async_load_of_a_missing_path_reaches_load_state_failed() {
        use bevy_asset::{AssetServer, Assets, LoadState};

        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(GltfPlugin);

        let handle = {
            let server = app.world().resource::<AssetServer>().clone();
            let mut assets = app.world_mut().resource_mut::<Assets<LoadedGltf>>();
            bsengine_asset::load(
                bsengine_asset::LoadMode::Async,
                &server,
                &mut assets,
                "definitely/not/a/real/file.glb",
                GltfLoader::load_full,
            )
            .expect("Async load always returns a handle, even for a bad path")
        };

        let mut failed = false;
        for _ in 0..200 {
            app.update();
            let server = app.world().resource::<AssetServer>();
            if matches!(server.load_state(&handle), LoadState::Failed(_)) {
                failed = true;
                break;
            }
        }
        assert!(
            failed,
            "a missing path must surface as LoadState::Failed, otherwise the \
             not-ready branch would retry it forever"
        );
        // The asset must never appear in Assets<T>, which is exactly why the
        // `gltf_assets.get(&handle)` miss cannot be treated as "still loading".
        assert!(
            app.world()
                .resource::<Assets<LoadedGltf>>()
                .get(&handle)
                .is_none(),
            "a failed load must never resolve into Assets<LoadedGltf>"
        );
    }

    // Drives the real system, which is the only way to catch the failure
    // mode the test above cannot see: re-calling `AssetServer::load` for a
    // path whose state is already `Failed` resets it to `Loading` and
    // restarts the load (bevy_asset 0.14.2, server/info.rs:216-221). Since
    // `LoadState::Failed` is set in PreUpdate and this system runs in Update,
    // a loop that re-requests every frame erases the failure before it can
    // ever observe it -- retrying a missing file forever and spawning a fresh
    // filesystem task each frame, which is strictly worse than the blocking
    // path that warned once and stopped.
    #[test]
    fn missing_gltf_is_given_up_on_instead_of_retried_forever() {
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        let e = app
            .world_mut()
            .spawn(GltfAsset::new("definitely/not/a/real/file.glb"))
            .id();

        let mut gave_up = false;
        for _ in 0..200 {
            app.update();
            if app.world().get::<GltfAsset>(e).is_none() {
                gave_up = true;
                break;
            }
        }
        assert!(
            gave_up,
            "a GltfAsset with an unloadable path must be given up on, not \
             retried on every frame forever"
        );
    }

    /// Drives `load_lod_assets` end to end: a `LodRequest` naming two files
    /// becomes `LodLevels` once both have loaded, chained strictly after
    /// `load_gltf_assets` resolves the base `MeshRenderer`.
    ///
    /// Reuses `fox.glb` -- the one committed `.glb`/`.gltf` fixture anywhere
    /// in this repository (outside `target/`), already the fixture every
    /// other loading test in this file resolves via `CARGO_MANIFEST_DIR` --
    /// for the base mesh *and* both LOD levels, rather than hand-authoring a
    /// new binary glTF fixture. `load_lod_assets` doesn't care whether a LOD
    /// level is literally lower-poly than LOD 0; it only needs a real,
    /// independently loadable glTF per path, and `GpuMeshRegistry::register`
    /// hands out a fresh id on every call regardless of whether the source
    /// data is identical, so reusing one file still exercises "N requested
    /// paths become N distinct registered mesh ids."
    #[test]
    fn lod_request_becomes_lod_levels_once_every_file_loads() {
        use bsengine_render::components::LodLevels;

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb");
        let path = fixture.to_str().unwrap().to_owned();

        let mut app = new_app();
        app.insert_resource(fox_project());
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        insert_headless_gpu_registries(&mut app);

        let e = app
            .world_mut()
            .spawn((
                GltfAsset::new(path.clone()),
                LodRequest {
                    paths: vec![path.clone(), path.clone()],
                    switch_distances: vec![10.0, 30.0],
                    hysteresis_band: 2.0,
                },
            ))
            .id();

        let mut ready = false;
        for _ in 0..200 {
            app.update();
            if app.world().get::<MeshRenderer>(e).is_some()
                && app.world().get::<LodLevels>(e).is_some()
            {
                ready = true;
                break;
            }
        }
        assert!(
            ready,
            "MeshRenderer (from GltfAsset) and LodLevels (from LodRequest) must \
             both appear within 200 frames"
        );

        let mesh_id = app
            .world()
            .get::<MeshRenderer>(e)
            .expect("checked above")
            .mesh_id;
        let lod_levels = app
            .world()
            .get::<LodLevels>(e)
            .expect("checked above")
            .clone();

        assert_eq!(
            lod_levels.mesh_ids.len(),
            2,
            "one registered mesh id per requested LOD path, got {:?}",
            lod_levels.mesh_ids
        );
        assert!(
            lod_levels.mesh_ids.iter().all(|id| *id > 0),
            "GpuMeshRegistry ids start at 1 and are never 0: {:?}",
            lod_levels.mesh_ids
        );
        assert_ne!(
            lod_levels.mesh_ids[0], lod_levels.mesh_ids[1],
            "each requested LOD level must register as its own mesh, even when \
             both paths name the same source file"
        );
        assert!(
            !lod_levels.mesh_ids.contains(&mesh_id),
            "LOD mesh ids ({:?}) must be distinct from the base MeshRenderer's \
             mesh id ({mesh_id}) -- LOD 0 is that id already and must not be \
             duplicated into mesh_ids",
            lod_levels.mesh_ids
        );

        assert!(
            app.world().get::<LodRequest>(e).is_none(),
            "LodRequest must be removed once LodLevels attaches, or the request \
             would be reprocessed forever"
        );
        assert!(
            app.world().get::<PendingLod>(e).is_none(),
            "PendingLod must be removed alongside LodRequest"
        );
    }

    /// A glTF with morph targets, through the real import: the entity gets
    /// `MorphWeights` with the file's target name and default weight, the
    /// mesh -- which has no skin -- is registered on the skinning path anyway,
    /// the default weight is on the GPU after the first frames, and changing
    /// the weight moves the vertex. The GPU buffer is what is read, since it
    /// is what every render pass binds.
    #[test]
    fn a_morphed_gltf_gets_weights_that_move_its_vertices_on_the_gpu() {
        let dir = std::env::temp_dir().join(format!("bsengine_morph_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("face.gltf");
        std::fs::write(&path, crate::loader::morph_triangle_gltf()).unwrap();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.add_plugins(crate::skinned_mesh::SkinnedMeshPlugin);
        insert_headless_gpu_registries(&mut app);
        let e = app
            .world_mut()
            .spawn(GltfAsset::new(path.to_string_lossy().to_string()))
            .id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<bsengine_core::MorphWeights>(e).is_some() {
                break;
            }
        }
        let weights = app
            .world()
            .get::<bsengine_core::MorphWeights>(e)
            .expect("a model with morph targets gets MorphWeights")
            .clone();
        assert_eq!(weights.names, vec!["smile".to_string()]);
        assert_eq!(weights.weights, vec![0.25]);
        app.update();

        let mesh_id = app.world().get::<MeshRenderer>(e).unwrap().mesh_id;
        let queue = app
            .world()
            .resource::<bsengine_rhi_wgpu::GpuQueueResource>()
            .0
            .clone();
        let z_of_vertex_0 = |app: &mut bevy_app::App| {
            let mut registry = app.world_mut().resource_mut::<GpuMeshRegistry>();
            assert!(
                registry.is_skinned(mesh_id),
                "premise: a morphed mesh rides the skinning compute path"
            );
            registry.read_back_vertices(&queue, mesh_id).unwrap()[0].position[2]
        };
        assert!(
            (z_of_vertex_0(&mut app) - 0.25).abs() < 1e-5,
            "the file's default weight is applied"
        );

        app.world_mut()
            .get_mut::<bsengine_core::MorphWeights>(e)
            .unwrap()
            .weights[0] = 1.0;
        app.update();
        assert!(
            (z_of_vertex_0(&mut app) - 1.0).abs() < 1e-5,
            "a changed weight reaches the vertex buffer"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A morphed glTF with no skeleton but a clip animating its weights: the
    /// import gives it the clip library, a player and the node the channel
    /// names, and the clip drives the weight -- halfway through the 0 -> 1
    /// ramp it is 0.5, on the component and on the GPU. 0.5 is neither the
    /// file's default weight (0.25) nor either key, so only sampling at the
    /// player's time produces it.
    #[test]
    fn a_morph_only_gltf_plays_its_weight_track() {
        let dir = std::env::temp_dir().join(format!("bsengine_morph_anim_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("face.gltf");
        std::fs::write(&path, crate::loader::morph_triangle_gltf_with(true)).unwrap();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            dir.to_string_lossy().into_owned(),
        ));
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(WgpuRHIPlugin::windowed());
        app.add_plugins(GltfPlugin);
        app.add_plugins(crate::skinned_mesh::SkinnedMeshPlugin);
        insert_headless_gpu_registries(&mut app);
        let e = app
            .world_mut()
            .spawn(GltfAsset::new(path.to_string_lossy().to_string()))
            .id();
        for _ in 0..200 {
            app.update();
            if app.world().get::<bsengine_core::MorphWeights>(e).is_some() {
                break;
            }
        }
        assert!(
            app.world().get::<AnimationClipLibrary>(e).is_some(),
            "a morph-only model with clips gets the clip library"
        );
        assert_eq!(
            app.world().get::<crate::skinned_mesh::MorphSource>(e),
            Some(&crate::skinned_mesh::MorphSource { node: 0 })
        );
        {
            let mut player = app
                .world_mut()
                .get_mut::<bsengine_core::AnimationPlayer>(e)
                .expect("and a player");
            assert_eq!(player.clip, "smile_anim");
            player.playing = false;
            player.time = 0.5;
        }
        app.update();
        app.update();
        let weight = app
            .world()
            .get::<bsengine_core::MorphWeights>(e)
            .unwrap()
            .weights[0];
        assert!(
            (weight - 0.5).abs() < 1e-5,
            "the clip sets the weight: {weight}"
        );

        let mesh_id = app.world().get::<MeshRenderer>(e).unwrap().mesh_id;
        let queue = app
            .world()
            .resource::<bsengine_rhi_wgpu::GpuQueueResource>()
            .0
            .clone();
        let z = app
            .world_mut()
            .resource_mut::<GpuMeshRegistry>()
            .read_back_vertices(&queue, mesh_id)
            .unwrap()[0]
            .position[2];
        assert!((z - 0.5).abs() < 1e-5, "and it reaches the vertex: {z}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
