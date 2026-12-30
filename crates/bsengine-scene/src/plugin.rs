use crate::types::{
    AssetRef, EntityDescriptor, PhysicsBodyDesc, PrimitiveMesh, SceneDescriptor, ScriptPath,
    TransformDescriptor,
};
use bevy_app::{App, Plugin, Startup};
use bevy_ecs::prelude::{Component, Entity, IntoScheduleConfigs, ReflectComponent, World};
use bevy_reflect::prelude::ReflectDefault;
use bevy_reflect::Reflect;
use bsengine_asset::{AssetGuid, AssetIndex};
use bsengine_core::{
    Camera, DirectionalLight, Material, PointLight, ProjectDir, SkyboxPath, SpotLight, Transform,
};
use bsengine_gltf::GltfAsset;
use glam::{Quat, Vec3};

/// Human-readable name assigned to a spawned scene entity, taken from `EntityDescriptor::name`.
///
/// This is the engine's only `Name`. An identical `bsengine_core::Name(pub String)` existed
/// alongside it with zero uses and was removed — registering both would have put two
/// indistinguishable `Name` rows in the Inspector, which displays short type names. If you
/// find yourself wanting an entity label in another crate, use this one.
#[derive(Component, Debug, Clone, Default, Reflect)]
#[reflect(Component, Default)]
pub struct Name(pub String);

/// Bevy plugin that loads a scene file at startup and spawns its entities into the world.
pub struct ScenePlugin {
    path: String,
}

impl ScenePlugin {
    /// Creates a plugin that will load and spawn the scene at `path` when added to an `App`.
    pub fn from_file(path: &str) -> Self {
        Self {
            path: path.to_string(),
        }
    }
}

/// Fills in each [`RetargetSource`](bsengine_gltf::RetargetSource)'s `resolved`
/// entity from the name a scene authored.
///
/// Lives here rather than in `bsengine-gltf` because only this crate can see
/// both: `Name` is this crate's, and `bsengine-scene` depends on
/// `bsengine-gltf`, so the reverse lookup there would be a dependency cycle.
/// Same split as `Joint.body_b`, which a scene also authors by name.
///
/// Runs every frame rather than once at startup: a retargeting character can be
/// spawned at any time, and its source may spawn after it. Already-resolved
/// components are skipped, so the cost is a query over a usually-empty set.
pub fn resolve_retarget_sources(
    mut targets: bevy_ecs::prelude::Query<(&Name, &mut bsengine_gltf::RetargetSource)>,
    named: bevy_ecs::prelude::Query<(bevy_ecs::prelude::Entity, &Name)>,
) {
    for (target_name, mut retarget) in targets.iter_mut() {
        if retarget.resolved.is_some() {
            continue;
        }
        let found = named
            .iter()
            .find(|(_, n)| n.0 == retarget.source)
            .map(|(e, _)| e);
        match found {
            Some(e) => retarget.resolved = Some(e),
            None => {
                // Not warned every frame: the source may simply not have
                // spawned yet, and a scene that loads its characters in any
                // order would otherwise fill the log before settling.
            }
        }
        // A character retargeting from itself is always a mistake, and the
        // result -- an identity delta, so no visible effect -- looks exactly
        // like retargeting that silently did not run.
        if retarget.resolved.is_some() && retarget.source == target_name.0 {
            tracing::warn!(
                "[retarget] {:?} names itself as its retarget source; the pose \
                 will not change",
                target_name.0
            );
        }
    }
}

impl Plugin for ScenePlugin {
    fn build(&self, app: &mut App) {
        let path = self.path.clone();
        // The scene's `components:` entries are found by type path in this
        // registry; without it each one is dropped with a warning and the
        // scene still loads. Here, not in each host -- the browser build has
        // no `EditorPlugin`, which is where it used to be done, and lost
        // every one. Registering a type twice is a no-op.
        register_gameplay_reflect_types(app);
        app.add_systems(bevy_app::Update, resolve_retarget_sources);
        app.add_systems(
            Startup,
            (move |world: &mut World| {
                let content = bsengine_asset::pak_source::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("Failed to read scene {path}: {e}"));
                let scene: SceneDescriptor = crate::parse::parse_descriptor(&path, &content)
                    .unwrap_or_else(|e| panic!("Failed to parse scene {path}: {e}"));
                spawn_scene_entities(world, &scene.entities);
                // After the spawn: the data names entities that now exist.
                crate::lightmaps::apply(world, &path, &content);
                if let Some(skybox_rel) = &scene.skybox {
                    let scene_dir = std::path::Path::new(&path)
                        .parent()
                        .unwrap_or(std::path::Path::new("."));
                    let skybox_full = scene_dir.join(skybox_rel).to_string_lossy().into_owned();
                    world.insert_resource(SkyboxPath(Some(skybox_full)));
                }
            })
            // The edge that makes resolution by identity actually happen.
            // `AssetIdentityPlugin` publishes `AssetIndex` from `Startup` too,
            // and two systems in one schedule are not ordered by being in it.
            // Getting this wrong is silent by construction: a spawn that finds
            // no index falls back to the path the scene stores (see
            // `resolve_asset_ref`), so the scene loads, the game runs, nothing
            // warns, and identity simply never resolves anything.
            //
            // Adding the plugins in the right order is not a substitute, and
            // not because it is fragile — because it does not work. With this
            // edge deleted,
            // `a_scene_resolves_against_the_index_the_identity_plugin_publishes`
            // fails in *both* registration orders, this spawn included when
            // the identity plugin was added first: an unconstrained schedule
            // sorts its systems, it does not replay `add_plugins` calls.
            //
            // Free in an app that never adds that plugin — the constraint
            // names a system type with no instance in the schedule, so there
            // is nothing to order against. Most of this module's own tests,
            // and every other caller of `ScenePlugin` outside the three
            // hosts, are such apps.
            .after(bsengine_asset::identity::build_asset_index),
        );
    }
}

thread_local! {
    /// Paths of prefab files currently being resolved, on this call stack.
    /// Threaded through nested `instantiate_prefab` → `spawn_scene_entities`
    /// → `instantiate_prefab` recursion without changing either function's
    /// public signature. Cleared entry-by-entry as each recursive call
    /// returns, so a sibling prefab reference at the same level is never
    /// mistaken for a cycle.
    static RESOLVING_PREFABS: std::cell::RefCell<std::collections::HashSet<String>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

/// Removes one path from [`RESOLVING_PREFABS`] on drop, unconditionally --
/// including on an unwinding panic partway through resolving this prefab.
///
/// Nothing in the reachable call graph (`spawn_scene_entities`, reflected
/// component deserialization of scene-author-controlled data, ...) panics
/// today, so a plain insert-call-remove sequence has never actually leaked
/// in practice. But `RESOLVING_PREFABS` only ever clears entries one at a
/// time -- it has no other expiry -- so the day something downstream does
/// panic, a bare `remove(...)` statement placed after the call it guards
/// would simply never run, permanently marking that one prefab path as
/// "still resolving" for the rest of the process's life and turning every
/// future legitimate reference to it into a false-positive cycle warning.
/// An RAII guard makes the removal run on every exit path, not just the
/// non-panicking one.
struct ResolvingGuard(String);

impl Drop for ResolvingGuard {
    fn drop(&mut self) {
        RESOLVING_PREFABS.with(|r| {
            r.borrow_mut().remove(&self.0);
        });
    }
}

/// Reverses `resolve_project_path`: strips a `<ProjectDir>/` prefix back off
/// `prefab_path`, recovering the project-relative spelling
/// `PrefabInstance::source_path` is documented to hold. A no-op when no
/// `ProjectDir` is set or it's empty (every call site already passes the
/// project-relative form as-is in that case, since `resolve_project_path`
/// itself is a no-op then) or when `prefab_path` doesn't start with the
/// project dir's own prefix (defensive; shouldn't happen given every real
/// call site resolves through `resolve_project_path` first).
fn project_relative_prefab_path(world: &World, prefab_path: &str) -> String {
    let Some(project_dir) = world.get_resource::<bsengine_core::ProjectDir>() else {
        return prefab_path.to_string();
    };
    if project_dir.0.is_empty() {
        return prefab_path.to_string();
    }
    let prefix = format!("{}/", project_dir.0);
    prefab_path
        .strip_prefix(prefix.as_str())
        .unwrap_or(prefab_path)
        .to_string()
}

/// Instantiates the prefab at `prefab_path` into `world`, guarded against
/// cyclic prefab references via [`RESOLVING_PREFABS`]/[`ResolvingGuard`].
///
/// This is the one choke point every prefab-instantiation entry point --
/// the scene-file `prefab:` field (via [`resolve_prefab_reference`] below),
/// `Bsengine.instantiatePrefab` (`bsengine-scripting`), and the editor's
/// drag-and-drop (`bsengine-editor`) -- must route its *top-level* call
/// through, precisely so that call gets registered into
/// [`RESOLVING_PREFABS`] before anything inside the prefab can recurse.
///
/// That used to only be true for the scene-file path: the other two called
/// [`crate::prefab::instantiate_prefab`] directly with an already-parsed
/// descriptor, which never touches `RESOLVING_PREFABS` at all (nor should
/// it -- it has no path to key on). A prefab whose non-root child names its
/// own containing file was still caught -- `instantiate_prefab` delegates
/// to `spawn_scene_entities`, and a nested `prefab:` field there always
/// comes back through `resolve_prefab_reference` -> here -- but only on the
/// *second* encounter, since the first (top-level) call was never
/// registered. That let the prefab's real content silently spawn twice (one
/// extra recursion level) via those two paths, instead of once with a
/// warning like the identical file gets via a scene file. Routing all three
/// entry points through this function closes that gap by construction
/// rather than by each caller remembering to register itself.
///
/// Returns an error (never a warning of its own -- that's each caller's
/// job, matching how each already logs) on any failure: an unreadable file,
/// a parse error, or a cycle.
pub fn instantiate_prefab_from_path(
    world: &mut World,
    prefab_path: &str,
    root_name: Option<&str>,
    root_transform: Option<TransformDescriptor>,
    parent: Option<Entity>,
) -> Result<Entity, String> {
    let already_resolving = RESOLVING_PREFABS.with(|r| r.borrow().contains(prefab_path));
    if already_resolving {
        return Err(format!(
            "prefab '{prefab_path}' is already being resolved earlier in this same \
             instantiation chain -- skipping to avoid infinite recursion (cyclic prefab \
             reference)"
        ));
    }

    // Through the archive when this is a packaged build, from disk otherwise;
    // `pak_source` documents why that is one function rather than two paths.
    let content = bsengine_asset::pak_source::read_to_string(prefab_path)
        .map_err(|e| format!("prefab '{prefab_path}' could not be read: {e}"))?;
    let prefab: crate::types::PrefabDescriptor =
        crate::parse::parse_descriptor(prefab_path, &content)
            .map_err(|e| format!("prefab '{prefab_path}' failed to parse: {e}"))?;

    RESOLVING_PREFABS.with(|r| r.borrow_mut().insert(prefab_path.to_string()));
    // Guarantees the entry above is removed on every exit from this point on
    // -- including an unwinding panic from `instantiate_prefab` or anything
    // it calls -- rather than only on the path that reaches a plain
    // `remove(...)` statement after it. See `ResolvingGuard`'s own doc for
    // why a missed removal would be a silent, permanent, process-lifetime
    // false positive rather than a one-off glitch.
    let _guard = ResolvingGuard(prefab_path.to_string());
    let source_path = project_relative_prefab_path(world, prefab_path);
    let root = crate::prefab::instantiate_prefab(
        world,
        &prefab,
        &source_path,
        root_name,
        root_transform,
        parent,
    )?;
    world
        .entity_mut(root)
        .insert(bsengine_core::PrefabInstanceBaseline {
            synced_ron: content.clone(),
        });
    Ok(root)
}

/// Resolves one `entity.prefab` reference: instantiates the file in the
/// entity's place via [`instantiate_prefab_from_path`]. Returns `None`
/// (after logging a warning) on any failure -- missing file, parse error,
/// bad root count, or a cycle -- so the caller can keep `spawned`'s length
/// in lockstep with `entities` even when this entity contributes no real
/// `Entity`.
fn resolve_prefab_reference(
    world: &mut World,
    entity_name: &str,
    prefab_path: &str,
    transform: Option<TransformDescriptor>,
) -> Option<Entity> {
    match instantiate_prefab_from_path(world, prefab_path, Some(entity_name), transform, None) {
        Ok(root) => Some(root),
        Err(e) => {
            tracing::warn!(
                "scene: entity '{entity_name}' references prefab '{prefab_path}', which \
                 failed to instantiate: {e}"
            );
            None
        }
    }
}

/// Turns one scene reference into the path the loader should actually open.
///
/// # The order, and why it is this one
///
/// **A known identity, then the stored path, then a path the project remembers
/// the asset leaving, then nothing.** The identity is
/// tried first because it is the only part of a reference that survives a
/// rename — that is the whole of roadmap item 30. Trying the path first and the
/// GUID only as a fallback would look equivalent and is not: a path that still
/// *exists*, because some other file moved into it, would resolve happily to
/// the wrong asset, and nothing would ever say so. The identity is the
/// narrower, more specific claim, so it goes first.
///
/// A GUID the index does not know falls back to the stored path rather than
/// failing: the identity being stale says nothing about the path, which may
/// well still name the right file. Losing the asset because the *label* went
/// missing would be a worse trade than the one before item 30.
///
/// The former-path lookup is genuinely last, after both. It answers a question
/// the other two cannot even be asked — "nothing has this identity and nothing
/// is at this path; did anything *used* to be?" — and answering it earlier
/// would let the memory of a move outrank an asset that is right there. See
/// [`recovered_from_a_former_path`] for the same order stated as code, and for
/// why the filesystem, not the index, has the final say.
///
/// This is deliberately the same order [`bsengine_asset::load_async`] uses for
/// the paths that live in JavaScript string literals, minus the identity step
/// no string literal can carry. Two surfaces resolving in two orders would mean
/// a scene and a script that name the same file could load different ones.
///
/// # When it is silent
///
/// A bare path — no identity recorded — resolves to itself with no diagnostic
/// at all. Sub-item B migrated every scene in `games/` to the `(guid, path)`
/// spelling, but a bare path stays valid on purpose: `AssetRef` accepts both so
/// that a hand-written scene, or a project with no sidecars at all, behaves
/// exactly as it did before item 30. Warning on each would make that supported
/// case look broken.
///
/// A bare path is still *recovered* if it names somewhere an asset has moved
/// away from, and that is not a leftover — it is the point. A path inside a
/// JavaScript string literal (`playSound("assets/sounds/hit.wav")`) can never
/// carry an identity, so recovery restricted to identified references would
/// miss the entire class of reference sub-item D exists for. What is silent is
/// a bare path that resolves; a bare path that only resolves because of a move
/// is not silent, because it is not resolving to what it says.
///
/// So is the absence of an index. All three hosts register
/// `AssetIdentityPlugin` now, but plenty of apps do not — most of this
/// module's own tests, `bsengine-app`'s and `bsengine-scripting`'s, anything
/// that adds `ScenePlugin` on its own — and with no index there is nothing to
/// resolve *against*, so an identified reference falls back to its stored path
/// in silence.
///
/// That silence is deliberate and it is also this function's sharpest edge:
/// **a missing index is indistinguishable, from the outside, from an index
/// that had not been published yet when the spawn ran.** Both load the game
/// perfectly. `ScenePlugin::build` is where that is prevented, with an
/// ordering edge rather than a hope; see the comment there.
///
/// # Cost
///
/// Two `BTreeMap` lookups at worst per identified reference, and one that
/// misses for a bare one — no scan of the index. A reference that resolves
/// normally never touches the disk: the `exists` check is behind the index
/// having said the stored path is one an asset left. The caller runs this once
/// per reference, before spawning, so a scene of tens of entities pays tens of
/// lookups once per load rather than per frame.
fn resolve_asset_ref(
    index: Option<&AssetIndex>,
    project_dir: Option<&ProjectDir>,
    entity_name: &str,
    field: &str,
    asset_ref: &AssetRef,
) -> String {
    let stored_path = asset_ref.path();
    // With no index there is nothing to resolve *against* at all — neither an
    // identity nor a former path — so both spellings are the path they store.
    let Some(index) = index else {
        return stored_path.to_string();
    };

    if let Some(guid_text) = asset_ref.guid() {
        // A hand-edited scene file is the expected source of this, and it is
        // reported separately from an identity nobody claims because the two
        // call for different fixes: this one is a spelling to correct, that one
        // is an asset to go find. Either way what is left to go on is the
        // stored path, so both fall through to the same last resort below.
        let Ok(guid) = guid_text.parse::<AssetGuid>() else {
            tracing::warn!(
                "scene: entity '{entity_name}' {field} '{stored_path}' has `{guid_text}` where an \
                 asset GUID should be; falling back to the stored path"
            );
            return recovered_from_a_former_path(
                index,
                project_dir,
                entity_name,
                field,
                stored_path,
            )
            .unwrap_or_else(|| stored_path.to_string());
        };

        match index.path_for_guid(guid) {
            // The rename item 30 exists to survive. Both paths are named
            // because a warning that reports only one leaves the developer
            // unable to tell which reference to fix or whether the file it
            // found is the right one.
            Some(current_path) if current_path != stored_path => {
                tracing::warn!(
                    "scene: entity '{entity_name}' {field} names '{stored_path}', but asset \
                     {guid} now lives at '{current_path}'; loading '{current_path}'. Re-save the \
                     scene to update the stored path"
                );
                return current_path.to_string();
            }
            Some(current_path) => return current_path.to_string(),
            None => {
                // The identity is stale. Before saying the stored path is all
                // that is left, ask whether the *path* is stale too — an asset
                // deleted and its replacement moved into place produces exactly
                // this pair, and reporting "nothing left to go on" while the
                // project remembers where the asset went would be a diagnostic
                // that stops one step short of the answer.
                if let Some(recovered) = recovered_from_a_former_path(
                    index,
                    project_dir,
                    entity_name,
                    field,
                    stored_path,
                ) {
                    return recovered;
                }
                tracing::warn!(
                    "scene: entity '{entity_name}' {field} '{stored_path}' carries identity \
                     {guid}, which no asset in this project has; the identity is stale, so the \
                     stored path is all that is left to go on"
                );
                return stored_path.to_string();
            }
        }
    }

    // A bare path: the pre-item-30 form, and what every scene in `games/` is
    // still written in. It has no identity to try, so the former-path lookup is
    // the only thing standing between a rename and a reference that loads
    // nothing.
    recovered_from_a_former_path(index, project_dir, entity_name, field, stored_path)
        .unwrap_or_else(|| stored_path.to_string())
}

/// Where a reference should load from when the path it stores is one an asset
/// has moved away from — and `None`, silently, in every other case.
///
/// # The order, which is [`bsengine_asset::load_async`]'s
///
/// 1. **Ask the index.** `AssetIndex::guid_for_former_path` already refuses a
///    path some asset currently occupies, so a reference that resolves normally
///    is not a former path and never reaches step 2.
/// 2. **Ask the filesystem.** A file at the stored path wins over the memory of
///    the one that left it. The index is a snapshot taken at `Startup`, so an
///    asset dropped into the vacated name after the scan is invisible to step 1;
///    redirecting away from a file that is right there, because of a move
///    recorded before it existed, is exactly the silent-wrong-asset failure
///    item 30 exists to end. The path is resolved through `ProjectDir` first,
///    because that is the spelling the loader will actually open.
/// 3. Otherwise: where the asset went, and a warning.
///
/// # It never recovers quietly
///
/// A reference that resolves somewhere other than what it spells has to say so.
/// The scene file still names the old path, so the next person to read it
/// learns nothing from the file itself — and a recovery nobody is told about
/// turns a broken reference into a permanent, invisible indirection layer,
/// which is the accumulated-forwarding pain Unreal documents rather than a
/// feature. This is a development-time affordance with an expiry; the warning
/// is what makes somebody spend it.
///
/// Unlike the load funnel's, this warning is *not* suppressed after the first
/// time, and the difference is the call frequency rather than a difference of
/// opinion: `load_async` is reachable from a script command that can fire every
/// frame, whereas this runs once per reference per scene load. Suppressing here
/// would mean a scene transition back to a scene loaded earlier reported
/// nothing.
fn recovered_from_a_former_path(
    index: &AssetIndex,
    project_dir: Option<&ProjectDir>,
    entity_name: &str,
    field: &str,
    stored_path: &str,
) -> Option<String> {
    let guid = index.guid_for_former_path(stored_path)?;
    let current_path = index.path_for_guid(guid)?;

    if std::path::Path::new(&bsengine_core::resolve_project_path(
        project_dir,
        stored_path,
    ))
    .exists()
    {
        return None;
    }

    tracing::warn!(
        "scene: entity '{entity_name}' {field} '{stored_path}' names a path no asset occupies — \
         asset {guid} used to live there and is now at '{current_path}', so that is what will \
         load. Re-save the scene to update the stored path: recovering through a former path is \
         a development-time convenience, not a permanent redirect"
    );
    Some(current_path.to_string())
}

/// Resolves `asset_ref` to the exact live path `spawn_scene_entities` would
/// store on the entity right now, given the current `AssetIndex`/
/// `ProjectDir` -- the same guid-based self-healing every asset reference
/// gets, plus (for `field == "gltf"` only, matching `spawn_scene_entities`'
/// own asymmetric behavior -- see its `resolved_refs` construction and the
/// separate `resolve_project_path` call in its `gltf_path` branch) a
/// `ProjectDir` prefix.
///
/// Exposed for prefab override tracking (`bsengine-editor`), which needs to
/// compare a live entity's already-resolved path against what re-resolving
/// the prefab file's raw reference would produce right now, without
/// depending on `bsengine-asset` directly -- `bsengine-editor` already
/// depends on `bsengine-scene`, so routing the resolution through here
/// avoids a new cross-crate dependency just to read `AssetIndex` off the
/// world.
pub fn resolve_asset_ref_for_field(
    world: &World,
    entity_name: &str,
    field: &str,
    asset_ref: &AssetRef,
) -> String {
    let index = world.get_resource::<AssetIndex>();
    let project_dir = world.get_resource::<ProjectDir>();
    let resolved = resolve_asset_ref(index, project_dir, entity_name, field, asset_ref);
    if field == "gltf" {
        bsengine_core::resolve_project_path(project_dir, &resolved)
    } else {
        resolved
    }
}

/// Spawn entities from a list of descriptors into the given world.
/// Called at startup by ScenePlugin and at runtime for scene transitions.
pub fn spawn_scene_entities(world: &mut World, entities: &[EntityDescriptor]) {
    // Cloned once up front (cheap Arc clone) rather than re-fetched per
    // entity, since `world.spawn(..)` below holds an exclusive sub-borrow of
    // `world` for the rest of the loop body and a `Res`/`world.resource()`
    // call can't be interleaved with it.
    let app_registry = world
        .get_resource::<bevy_ecs::reflect::AppTypeRegistry>()
        .cloned();
    let project_dir = world.get_resource::<bsengine_core::ProjectDir>().cloned();

    // Every asset reference is resolved here, in one pass, before anything is
    // spawned. The borrow of `AssetIndex` has to end before the loop below
    // takes `world` mutably, and the alternative — cloning the whole index —
    // would copy a string per identified asset in the project to answer at most
    // two questions per entity. This borrows it, answers, and drops it.
    let resolved_refs: Vec<(Option<String>, Option<String>, Option<String>)> = {
        let index = world.get_resource::<AssetIndex>();
        entities
            .iter()
            .map(|entity| {
                let resolve = |field, asset_ref| {
                    resolve_asset_ref(index, project_dir.as_ref(), &entity.name, field, asset_ref)
                };
                (
                    entity.gltf.as_ref().map(|r| resolve("gltf", r)),
                    entity.script.as_ref().map(|r| resolve("script", r)),
                    entity.texture.as_ref().map(|r| resolve("texture", r)),
                )
            })
            .collect()
    };

    let mut spawned: Vec<Option<Entity>> = Vec::with_capacity(entities.len());

    for (entity, (gltf_path, script_path, texture_path)) in entities.iter().zip(&resolved_refs) {
        if let Some(prefab_ref) = &entity.prefab {
            // `resolve_asset_ref` only ever returns the path a scene *stores*
            // (identity-resolved or not) -- exactly like it does for
            // `gltf_path` below, which is why that branch separately joins
            // its result with `ProjectDir` before touching the filesystem.
            // Skipping this step here meant every project-relative
            // `prefab:` reference (the realistic case every game under
            // `games/*` actually uses) tried to open a path relative to
            // wherever the process happened to be running from and failed
            // with a plain "could not be read" I/O error.
            let prefab_path = resolve_asset_ref(
                world.get_resource::<AssetIndex>(),
                project_dir.as_ref(),
                &entity.name,
                "prefab",
                prefab_ref,
            );
            let prefab_path =
                bsengine_core::resolve_project_path(project_dir.as_ref(), &prefab_path);
            spawned.push(resolve_prefab_reference(
                world,
                &entity.name,
                &prefab_path,
                entity.transform.clone(),
            ));
            continue;
        }

        let mut builder = world.spawn(Name(entity.name.clone()));
        spawned.push(Some(builder.id()));

        if let Some(t) = &entity.transform {
            let mut rotation =
                Quat::from_xyzw(t.rotation[0], t.rotation[1], t.rotation[2], t.rotation[3]);
            if entity.camera {
                if let Some(target) = entity.look_at {
                    let pos = Vec3::from(t.position);
                    let dir = Vec3::from(target) - pos;
                    if dir.length_squared() > 1e-10 {
                        rotation = Quat::from_rotation_arc(Vec3::NEG_Z, dir.normalize());
                    }
                }
            }
            let transform = Transform {
                position: Vec3::from(t.position).into(),
                rotation: rotation.into(),
                scale: Vec3::from(t.scale).into(),
            };
            builder.insert(transform);
        }

        if let Some(gltf_path) = gltf_path {
            builder.insert(GltfAsset::new(bsengine_core::resolve_project_path(
                project_dir.as_ref(),
                gltf_path,
            )));
        }

        if let Some(lod_desc) = &entity.lod {
            let paths: Vec<String> = lod_desc
                .levels
                .iter()
                .map(|asset_ref| {
                    bsengine_core::resolve_project_path(project_dir.as_ref(), asset_ref.path())
                })
                .collect();
            builder.insert(bsengine_gltf::LodRequest {
                paths,
                switch_distances: lod_desc.distances.clone(),
                hysteresis_band: lod_desc.hysteresis_band,
            });
        }

        if entity.camera {
            match entity.camera_fov {
                Some(fov) => {
                    builder.insert(Camera::perspective(fov, 16.0 / 9.0));
                }
                None => {
                    builder.insert(Camera::default());
                }
            }
        }

        if let Some(dl) = &entity.directional_light {
            builder.insert(DirectionalLight {
                color: Vec3::from(dl.color).into(),
                ambient: Vec3::from(dl.ambient).into(),
                bake_mode: dl.bake_mode,
            });
            // Direction lives on Transform.rotation (rotation * -Z), same as
            // SpotLight; reuse any explicit translation/scale from the scene
            // file's own `transform:` block if one was given.
            let dir = Vec3::from(dl.direction).normalize_or(Vec3::NEG_Z);
            let rotation = Quat::from_rotation_arc(Vec3::NEG_Z, dir);
            let (translation, scale) = entity
                .transform
                .as_ref()
                .map(|t| (Vec3::from(t.position), Vec3::from(t.scale)))
                .unwrap_or((Vec3::ZERO, Vec3::ONE));
            builder.insert((Transform {
                position: translation.into(),
                rotation: rotation.into(),
                scale: scale.into(),
            },));
        }

        if let Some(pl) = &entity.point_light {
            builder.insert(PointLight {
                color: Vec3::from(pl.color).into(),
                intensity: pl.intensity,
                range: pl.range,
                cookie: pl.cookie.clone(),
                bake_mode: pl.bake_mode,
            });
        }

        if let Some(sl) = &entity.spot_light {
            builder.insert(SpotLight {
                color: Vec3::from(sl.color).into(),
                intensity: sl.intensity,
                range: sl.range,
                inner_angle_degrees: sl.inner_angle_degrees.into(),
                outer_angle_degrees: sl.outer_angle_degrees.into(),
                cookie: sl.cookie.clone(),
                shadows: sl.shadows,
                bake_mode: sl.bake_mode,
            });
        }

        if let Some(prim) = &entity.primitive {
            builder.insert(PrimitiveMesh(prim.clone()));
        }

        if let Some(script_path) = script_path {
            builder.insert(ScriptPath(script_path.clone()));
        }

        if let Some(texture_path) = texture_path {
            builder.insert(bsengine_core::TexturePath(texture_path.clone()));
        }

        // `texture` counts here too: an entity that names only a texture still
        // needs a Material, because the id the loader produces has nowhere else
        // to go and the texture would silently never appear.
        if entity.emissive.is_some() || entity.color.is_some() || entity.texture.is_some() {
            builder.insert(Material {
                emissive: entity.emissive.map(Vec3::from).unwrap_or(Vec3::ZERO).into(),
                base_color: entity.color.map(Vec3::from).unwrap_or(Vec3::ONE).into(),
                opacity: entity.opacity.unwrap_or(1.0),
                ..Default::default()
            });
        }

        if let (Some(rb), Some(col)) = (&entity.rigidbody, &entity.collider) {
            builder.insert(PhysicsBodyDesc {
                rigidbody: rb.clone(),
                collider: col.clone(),
                linear_damping: entity.linear_damping,
                angular_damping: entity.angular_damping,
            });
        }

        if !entity.components.is_empty() {
            if let Some(app_registry) = &app_registry {
                let registry = app_registry.read();
                for (type_path, value_ron) in &entity.components {
                    let Some(registration) = registry.get_with_type_path(type_path) else {
                        tracing::warn!(
                            "scene: entity '{}' references unknown reflected type path '{type_path}'",
                            entity.name
                        );
                        continue;
                    };
                    let Some(reflect_component) =
                        registration.data::<bevy_ecs::reflect::ReflectComponent>()
                    else {
                        tracing::warn!(
                            "scene: entity '{}' type path '{type_path}' is not a registered Component",
                            entity.name
                        );
                        continue;
                    };
                    let de =
                        bevy_reflect::serde::TypedReflectDeserializer::new(registration, &registry);
                    match ron::de::Deserializer::from_str(value_ron) {
                        Ok(mut deserializer) => {
                            match serde::de::DeserializeSeed::deserialize(de, &mut deserializer) {
                                Ok(mut value) => {
                                    // `Terrain.heightmap_path` is a plain `String`, not an
                                    // `AssetRef` field like `gltf`/`script`/`texture`/`prefab`
                                    // above -- so it never passes through
                                    // `resolve_asset_ref`/`resolve_project_path`, and a scene
                                    // authoring `Terrain` here with a project-relative path
                                    // (the same convention every other asset-bearing field
                                    // uses, e.g. `texture: Some("assets/textures/checker.png")`)
                                    // would hand `generate_terrain_chunks` a path that only
                                    // resolves correctly if the process's CWD happens to equal
                                    // this project's own directory. Every component holds the
                                    // engine form, `<ProjectDir>/...` relative to the process
                                    // CWD, which the loads convert to a project path
                                    // (`bsengine_asset::asset_key`) -- a bare project-relative
                                    // string would be read as relative to the CWD instead.
                                    // Every other loader gets there via a resolved field, and
                                    // this is Terrain's. `terrain_write` (`bsengine-editor`) already
                                    // does the same join before constructing a `Terrain`
                                    // directly; this is the missing counterpart for one
                                    // authored through a scene file's generic `components:`
                                    // list, which no earlier task's tests exercised because
                                    // they always built `Terrain` in code with an
                                    // already-absolute test-fixture path.
                                    // `value` is not necessarily a real `Terrain` at the
                                    // concrete Rust type level -- `TypedReflectDeserializer`
                                    // builds a `DynamicStruct` proxy for struct-shaped types
                                    // (only true "value" kinds like `String`/`u32`/`Entity`
                                    // deserialize into their own concrete type directly), so
                                    // `value.downcast_mut::<Terrain>()` always misses. Reach the
                                    // field through the `Struct` reflect API instead, the same
                                    // way `bsengine-editor`'s `fixup_entity_fields` and
                                    // `reflect_ui.rs` walk a `dyn Reflect` value generically.
                                    if type_path.as_str()
                                        == <crate::types::Terrain as bevy_reflect::TypePath>::type_path()
                                    {
                                        if let bevy_reflect::ReflectMut::Struct(s) =
                                            value.reflect_mut()
                                        {
                                            for field_name in [
                                                "heightmap_path",
                                                "layer0_texture_path",
                                                "layer1_texture_path",
                                                "layer2_texture_path",
                                                "layer3_texture_path",
                                            ] {
                                                if let Some(field) = s.field_mut(field_name) {
                                                    if let Some(path) =
                                                        field.try_downcast_mut::<String>()
                                                    {
                                                        *path = bsengine_core::resolve_project_path(
                                                            project_dir.as_ref(),
                                                            path,
                                                        );
                                                    }
                                                }
                                            }
                                            // The layers' normal and ORM maps are paths
                                            // the same way, but optional. A scene that
                                            // leaves them out has no such field in
                                            // the proxy at all; the component's
                                            // `#[reflect(default)]` fills it in later.
                                            // An `Option` in the proxy is a
                                            // `DynamicEnum`, not an `Option<String>`
                                            // (the same proxying as above, one level
                                            // down), so the path is `Some`'s field 0.
                                            for field_name in [
                                                "layer0_normal_path",
                                                "layer1_normal_path",
                                                "layer2_normal_path",
                                                "layer3_normal_path",
                                                "layer0_orm_path",
                                                "layer1_orm_path",
                                                "layer2_orm_path",
                                                "layer3_orm_path",
                                            ] {
                                                let Some(field) = s.field_mut(field_name) else {
                                                    continue;
                                                };
                                                let path = match field.reflect_mut() {
                                                    bevy_reflect::ReflectMut::Enum(e) => e
                                                        .field_at_mut(0)
                                                        .and_then(|p| p.try_downcast_mut::<String>()),
                                                    _ => None,
                                                };
                                                if let Some(path) = path {
                                                    *path = bsengine_core::resolve_project_path(
                                                        project_dir.as_ref(),
                                                        path,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    reflect_component.apply_or_insert_mapped(
&mut builder,
value.as_ref(),
&registry,
&mut (),
bevy_ecs::relationship::RelationshipHookMode::Run,
);
                                }
                                Err(e) => tracing::warn!(
                                    "scene: entity '{}' component '{type_path}' RON value doesn't match its shape: {e}",
                                    entity.name
                                ),
                            }
                        }
                        Err(e) => tracing::warn!(
                            "scene: entity '{}' component '{type_path}' RON parse error: {e}",
                            entity.name
                        ),
                    }
                }
            }
        }
    }

    // Pass 3: resolve every field that names *another entity* -- `parent:` and
    // `joint:` -- now that every entity in this call has spawned. A name map
    // built only from entities spawned *by this call* -- an entity left over
    // from a previous scene is never a valid target.
    //
    // Both fields share this one pass and this one map on purpose. `parent:`
    // established the mechanism (a name in a file, an `Entity` at runtime, a
    // warning when the two don't meet) and `joint:` has exactly the same
    // problem, so it takes the same path rather than a second, parallel one
    // that could resolve names by a subtly different rule.
    let name_to_entity: std::collections::HashMap<&str, Entity> = entities
        .iter()
        .zip(spawned.iter().copied())
        .filter_map(|(e, s)| s.map(|entity| (e.name.as_str(), entity)))
        .collect();
    for (entity, &spawned_entity) in entities.iter().zip(&spawned) {
        let Some(spawned_entity) = spawned_entity else {
            continue; // a prefab reference that failed to instantiate -- nothing to resolve
        };

        if let Some(parent_name) = &entity.parent {
            if parent_name == &entity.name {
                tracing::warn!(
                    "scene: entity '{}' names itself as its own parent; leaving it a root",
                    entity.name
                );
            } else {
                match name_to_entity.get(parent_name.as_str()) {
                    Some(&parent_entity) => {
                        world
                            .entity_mut(spawned_entity)
                            .insert(bsengine_core::ChildOf(parent_entity));
                    }
                    None => {
                        tracing::warn!(
                            "scene: entity '{}' names parent '{parent_name}', which does not exist \
                             in this scene; leaving it a root",
                            entity.name
                        );
                    }
                }
            }
        }

        if let Some(joint) = &entity.joint {
            let target = &joint.body_b;
            if target == &entity.name {
                // A body jointed to itself is not a constraint Rapier can
                // solve, and it is always a typo rather than an intent.
                tracing::warn!(
                    "scene: entity '{}' joints itself to itself; skipping the joint",
                    entity.name
                );
            } else {
                match name_to_entity.get(target.as_str()) {
                    Some(&body_b) => {
                        world
                            .entity_mut(spawned_entity)
                            .insert(joint.to_joint(body_b));
                    }
                    // A typo in a scene file degrades to a missing joint and a
                    // warning, exactly as an unresolvable `parent:` does. A
                    // game must not fail to start over one.
                    None => {
                        tracing::warn!(
                            "scene: entity '{}' joints to '{target}', which does not exist in \
                             this scene; skipping the joint",
                            entity.name
                        );
                    }
                }
            }
        }
    }
}

/// Resolves `prefab_ref` (an asset-identity-aware or bare-path prefab
/// reference, exactly as `EntityDescriptor::prefab` stores it) against the
/// current `AssetIndex`/`ProjectDir`, then instantiates it. This is the same
/// two-step resolution `spawn_scene_entities`'s own `entity.prefab` branch
/// performs (`resolve_asset_ref` then `resolve_project_path`) before calling
/// `instantiate_prefab_from_path` -- both steps are required, not optional:
/// skipping `resolve_asset_ref` breaks a GUID-identified reference surviving
/// a rename, and skipping `resolve_project_path` means a project-relative
/// path (the common case for every real `games/*` prefab) is opened relative
/// to the process's CWD instead and fails to read at all (see
/// `spawn_scene_entities`'s own comment on this exact failure mode). Exposed
/// as a public function because `bsengine-editor`'s prefab-merge resync
/// needs to resolve a single nested reference on demand, outside of spawning
/// a whole entity list via `spawn_scene_entities`.
pub fn instantiate_prefab_reference(
    world: &mut World,
    entity_name: &str,
    prefab_ref: &AssetRef,
    root_transform: Option<TransformDescriptor>,
) -> Result<Entity, String> {
    let project_dir = world.get_resource::<bsengine_core::ProjectDir>().cloned();
    let prefab_path = resolve_asset_ref(
        world.get_resource::<AssetIndex>(),
        project_dir.as_ref(),
        entity_name,
        "prefab",
        prefab_ref,
    );
    let prefab_path = bsengine_core::resolve_project_path(project_dir.as_ref(), &prefab_path);
    instantiate_prefab_from_path(world, &prefab_path, Some(entity_name), root_transform, None)
}

/// Registers every `bsengine_core` component type an `EntityDescriptor`'s
/// `components:` field (arbitrary reflected components, e.g. `Shield`,
/// `SaveData`, `AnimationStateMachine`, `NavMeshAgent`, `Bloom`, `ToneMap`)
/// may reference, so [`spawn_scene_entities`]'s reflection-based
/// deserialization above can actually find and attach them.
///
/// Previously these registrations lived only inline in `EditorPlugin::build`
/// (`bsengine-editor`), which the headless test runtime
/// (`bsengine-runtime --test`'s `build_test_app`) never adds -- it can't,
/// since `EditorPlugin` requires the render/window stack a headless app
/// doesn't have. That meant every reflected `components:` entry was silently
/// dropped in headless test mode (logged only as a `tracing::warn!`
/// "unknown reflected type path", easy to miss), so any gameplay gated on
/// one of these components -- e.g. a `Shield`-based death check -- was
/// unexercisable via `bsengine-runtime --test`, even though the identical
/// scene loaded and played correctly in the windowed editor runtime. Call
/// this from both `EditorPlugin::build` and the headless test app's setup so
/// the two stay in parity.
///
/// A third host repeated the same mistake: the browser build has no
/// `EditorPlugin` (`cfg(not(target_arch = "wasm32"))` in the runtime), so
/// on the web every `components:` entry -- every scene's `Material`, a
/// realtime `LightProbeVolume`, mini-arena's `NavMeshAgent` -- was dropped
/// with the same warning, and `web_smoke.mjs` passed because the game still
/// drew. [`ScenePlugin::build`] now calls this itself, so any host that
/// loads a scene can read one; the other two calls are kept for the apps
/// that spawn scenes without the plugin (`spawn_scene_entities` directly).
pub fn register_gameplay_reflect_types(app: &mut bevy_app::App) {
    app.register_type::<bsengine_core::Camera>();
    app.register_type::<bsengine_core::PointLight>();
    app.register_type::<bsengine_core::DirectionalLight>();
    app.register_type::<bsengine_core::SpotLight>();
    app.register_type::<bsengine_core::RectLight>();
    app.register_type::<bsengine_core::LightBakeMode>();
    app.register_type::<bsengine_core::AreaLightShape>();
    app.register_type::<bsengine_core::LightmapStatic>();
    app.register_type::<bsengine_core::ExcludeFromGi>();
    app.register_type::<bsengine_core::Material>();
    app.register_type::<bsengine_core::TexturePath>();
    app.register_type::<bsengine_core::ParticleEmitter>();
    app.register_type::<bsengine_core::AmbientOcclusion>();
    app.register_type::<bsengine_core::AnimationPlayer>();
    app.register_type::<bsengine_core::AnimationEvents>();
    app.register_type::<bsengine_core::RootMotion>();
    app.register_type::<bsengine_core::MorphWeights>();
    app.register_type::<bsengine_core::AnimationEvent>();
    app.register_type::<bsengine_core::Bloom>();
    app.register_type::<bsengine_core::CustomShader>();
    app.register_type::<bsengine_core::Lifetime>();
    app.register_type::<bsengine_core::LightProbeVolume>();
    app.register_type::<bsengine_core::ProbeUpdate>();
    app.register_type::<bsengine_core::ProbePlacement>();
    app.register_type::<bsengine_core::BakedLightProbes>();
    app.register_type::<bsengine_core::ReflectionProbe>();
    app.register_type::<bsengine_core::NetworkId>();
    app.register_type::<bsengine_core::TimelinePlayer>();
    app.register_type::<bsengine_core::BehaviorTree>();
    app.register_type::<bsengine_core::Blackboard>();
    app.register_type::<bsengine_core::BbValue>();
    app.register_type::<bsengine_core::PrefabInstance>();
    app.register_type::<bsengine_core::PrefabInstanceBaseline>();
    app.register_type::<bsengine_core::SaveData>();
    app.register_type::<bsengine_core::Shield>();
    app.register_type::<bsengine_core::Skybox>();
    app.register_type::<bsengine_core::Taa>();
    app.register_type::<bsengine_core::Timer>();
    app.register_type::<bsengine_core::ToneMap>();
    app.register_type::<bsengine_core::ColorGrading>();
    app.register_type::<bsengine_core::Vignette>();
    app.register_type::<bsengine_core::DepthOfField>();
    app.register_type::<bsengine_core::MotionBlur>();
    app.register_type::<bsengine_core::Fxaa>();
    app.register_type::<bsengine_core::Smaa>();
    app.register_type::<bsengine_core::SmaaQuality>();
    app.register_type::<bsengine_core::Visible>();
    app.register_type::<bsengine_core::VolumetricFog>();
    app.register_type::<bsengine_core::Follow>();
    app.register_type::<bsengine_core::LookAt>();
    app.register_type::<bsengine_core::NavMeshAgent>();
    app.register_type::<bsengine_core::NavMeshSurface>();
    // `NavMeshSurface::floor_y` -- registered explicitly for the reason the
    // `Option<BlendTree1D>` line below gives: a field type the registry does
    // not know does not fail loudly.
    app.register_type::<Option<f32>>();
    app.register_type::<bsengine_core::Transform>();
    app.register_type::<bsengine_core::GlobalTransform>();
    app.register_type::<bsengine_core::ChildOf>();
    app.register_type::<bsengine_core::AnimationStateMachine>();
    // `AsmState` holds an `Option<BlendTree1D>`, and a field type the registry
    // does not know does not make deserialization *fail* — the containing map
    // comes back empty and nothing warns. A state machine whose `states` is
    // silently `{}` still loads, still runs, and simply never animates, which
    // is why `a_state_machine_written_before_blend_trees_still_parses` asserts
    // on the states rather than on the component being present.
    app.register_type::<bsengine_core::BlendTree1D>();
    app.register_type::<bsengine_core::BlendClip>();
    app.register_type::<Option<bsengine_core::BlendTree1D>>();
    // AnimationStateMachine::triggers is a HashSet<String>; unlike Map/List/Struct
    // fields, HashSet isn't structurally recursed by TypedReflectDeserializer and
    // needs its value-kind ReflectDeserialize registered explicitly, or JSON/RON
    // authoring fails with "doesn't have ReflectDeserialize" even for an empty
    // `[]`. Same story for ReflectSerialize on the save side. See
    // `bsengine-editor`'s prior inline copy of this registration for the fuller
    // history (design-research probe that found this).
    app.register_type_data::<std::collections::HashSet<String>, bevy_reflect::ReflectDeserialize>();
    app.register_type_data::<std::collections::HashSet<String>, bevy_reflect::ReflectSerialize>();
    // `AsmState` goes through serde rather than being structurally recursed,
    // which is what makes `#[serde(default)]` on its fields mean anything at
    // all. Without this, adding a field to `AsmState` silently empties the
    // `states` map of every scene that predates it -- the character keeps
    // loading and simply stops animating, with nothing logged. That is not
    // hypothetical: `blend` did it to mini-arena, and `ragdoll` would have
    // done it again. Registering it here fixes both, and the fix is only
    // load-bearing because `a_state_machines_states_survive_deserialization`
    // omits a defaulted field from its RON.
    app.register_type_data::<bsengine_core::AsmState, bevy_reflect::ReflectDeserialize>();
    // `Cloth` here as well as in `ClothPlugin`, so the scene tests in this file
    // -- and anything else that reaches for the shared registration rather than
    // the plugin -- can read one out of a RON file. Its tolerance of a field it
    // predates comes from `#[reflect(Default)]` on the type itself, not from
    // anything registered here; see its doc comment.
    app.register_type::<crate::types::Cloth>();
    // R1: every public component must be registered, and this one is authored
    // in a scene like any other -- the anchor lives in the persistent level and
    // names the chunk it guards.
    app.register_type::<crate::types::StreamedScene>();
    app.register_type_data::<bsengine_core::AsmState, bevy_reflect::ReflectSerialize>();
    // `AnimationStateMachine::transitions` is `Vec<AsmTransition>`, and each
    // `AsmTransition` holds a `TransitionCondition` enum. Neither was ever
    // registered because every scene in the project was authored with
    // `transitions: []` — an empty `Vec` is structurally recursed by
    // `TypedReflectDeserializer` without ever asking what its element type is,
    // so the missing registrations went unnoticed. A non-empty transitions list
    // (such as the "die" transition on the Player in mini-arena) silently
    // deserializes as `[]` without them — the transition never fires and the
    // "die" trigger has no effect. Registering both types fixes that, and the
    // `a_character_collapses_when_its_death_trigger_fires` runtime test in
    // `bsengine-runtime` fails without this registration and passes with it,
    // which is exactly the guard this registration needs.
    app.register_type::<bsengine_core::AsmTransition>();
    app.register_type::<bsengine_core::TransitionCondition>();
    app.register_type::<bsengine_core::Tween>();

    // Two types that are not `bsengine_core`'s, registered here anyway, each
    // for its own reason.
    //
    // `PhysicsBodyDesc` is this crate's own -- `spawn_scene_entities` inserts
    // it from an entity's `rigidbody:`/`collider:` fields -- so this is simply
    // where it lives. Its three field types go with it: a `Reflect` field must
    // itself be reflectable, and naming them keeps that true independently of
    // `register_type`'s dependency walk.
    //
    // `GltfAsset` belongs to `bsengine-gltf`, and the obvious home would be
    // `GltfPlugin::build`. That home is wrong: `GltfPlugin` is absent from the
    // headless `bsengine-runtime --test` app (it needs the GPU registries
    // `WgpuRHIPlugin` publishes), so a registration made there would be
    // missing from exactly the host the E2E replays run in -- the same silent
    // divergence between the editor and the test runtime this whole function
    // was written to end. Both hosts call this, and the scene -> gltf edge
    // already exists.
    //
    // `SkinnedMesh` and `AnimationClipLibrary` are `bsengine-gltf`'s for the
    // same reason and land here for the same one. Both are attached by
    // `GltfPlugin` at import time, and both reflect only their identifying
    // data -- their bulk per-vertex and per-keyframe fields are
    // `#[reflect(ignore)]`; see each type's own note for what is hidden and
    // why.
    // `Joint` is `bsengine-physics`'s, and lands here for the same reason
    // `GltfAsset` does: the plugin that would otherwise own the registration
    // (`PhysicsPlugin`) is not what every host adds, and this function is. Its
    // `JointKind` goes with it, for the same reason `PhysicsBodyDesc`'s field
    // types are named below.
    app.register_type::<bsengine_physics::Joint>();
    app.register_type::<bsengine_physics::JointKind>();
    // `Ragdoll` is `bsengine-physics`'s too, and here for the same reason as
    // `Joint`. Its `joint_overrides` is a `HashMap<String, JointKind>`, which
    // needs no extra `register_type_data` the way `AnimationStateMachine`'s
    // `HashSet<String>` did: a `Map` field *is* structurally recursed by
    // `TypedReflectDeserializer`, so registering `JointKind` above is enough
    // for a scene to author an override. There is a test below that fails if
    // that ever stops being true.
    app.register_type::<bsengine_physics::Ragdoll>();
    // `FootIkGround` is scene-authored on a character alongside its
    // `IkChains`, so it needs registering for the same reason.
    app.register_type::<bsengine_physics::FootIkGround>();
    // `Vehicle` is `bsengine-physics`'s, and here for the same reason as
    // `Joint`/`Ragdoll`.
    //
    // `WheelConfig` is named for the same reason `RigidBodyType` is, and with
    // the same caveat: `register_type` already walks type dependencies, so
    // registering `Vehicle` brings its `Vec<WheelConfig>` element type along.
    // Naming it is what keeps that true if `Vehicle` ever stops being the only
    // thing referring to it -- it is NOT what makes the wheel list survive
    // today. That was measured, not assumed: deleting the `WheelConfig` line
    // alone leaves `a_vehicle_with_wheels_survives_scene_deserialization`
    // passing, while deleting the `Vehicle` line makes it fail.
    //
    // The failure that test really guards is the unregistered-component one:
    // the scene parses, the entity spawns, and the component is silently
    // absent. It authors two wheels rather than `[]` because an empty Vec
    // round-trips even when nothing about the element type is known.
    app.register_type::<bsengine_physics::Vehicle>();
    app.register_type::<bsengine_physics::WheelConfig>();
    // `WheelIndex` is authored in scenes on each wheel child, so it needs
    // registering for the same reason `Vehicle` does: an unregistered
    // component does not error, it is silently absent, and a wheel visual
    // without one simply never moves.
    app.register_type::<bsengine_physics::WheelIndex>();
    app.register_type::<PhysicsBodyDesc>();
    app.register_type::<crate::types::RigidBodyDesc>();
    app.register_type::<crate::types::ColliderDesc>();
    app.register_type::<crate::types::ColliderShapeDesc>();
    app.register_type::<bsengine_gltf::GltfAsset>();
    app.register_type::<bsengine_gltf::LodRequest>();
    app.register_type::<bsengine_gltf::SkinnedMesh>();
    app.register_type::<bsengine_gltf::AnimationClipLibrary>();
    // `IkChain` is `bsengine-gltf`'s and scene-authored, so it lands here with
    // the rest. An unregistered component is not an error -- it is silently
    // absent, and a leg that simply never reaches for the ground looks like a
    // solver problem rather than a missing registration.
    app.register_type::<bsengine_gltf::IkChains>();
    app.register_type::<bsengine_gltf::IkGoals>();
    app.register_type::<bsengine_gltf::RetargetSource>();
    app.register_type::<bsengine_gltf::IkChain>();

    // `Name` is this crate's own, attached by `spawn_scene_entities` to every
    // entity a scene declares. It was unregistered until now because a second
    // `Name` in `bsengine-core` -- structurally identical, zero uses -- made it
    // ambiguous which one the Inspector's short-name list would be showing.
    // That one is gone; this is the only `Name`.
    app.register_type::<Name>();
}

#[cfg(test)]
mod tests {
    use super::{Name, ScenePlugin};
    use bsengine_app::new_app;
    use bsengine_asset::test_support::{unique, ProbeDir};
    use bsengine_core::{Camera, DirectionalLight, GlobalTransform, Transform};
    use glam::Vec3;

    fn write_temp_scene(filename: &str, content: &str) -> String {
        let path = std::env::temp_dir().join(filename);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// A scene loaded by `ScenePlugin` -- how a game starts -- says which of
    /// its keys were ignored, naming the file and the key; a clean scene says
    /// nothing. The reporter itself is tested in `parse`; this is the claim
    /// that the loader goes through it.
    #[test]
    fn loading_a_scene_warns_about_keys_it_ignores() {
        let load = |file: &str, spot: &str| {
            let path = write_temp_scene(
                file,
                &format!(
                    r#"SceneDescriptor(entities: [EntityDescriptor(name: "S", spot_light: Some(({spot})))])"#
                ),
            );
            let mut app = new_app();
            app.add_plugins(ScenePlugin::from_file(&path));
            let (_, logs) = bsengine_asset::test_support::capture_warnings(|| app.update());
            (path, logs)
        };
        let (path, logs) = load("bsengine_unknown_key.ron", "inner_angle: 18.0");
        assert!(
            logs.contains("spot_light.?.inner_angle") && logs.contains(path.as_str()),
            "the file and the key should be named: {logs}"
        );
        let (_, clean) = load("bsengine_known_key.ron", "inner_angle_degrees: 18.0");
        assert!(
            !clean.contains("not a field"),
            "a clean scene warned: {clean}"
        );
    }

    /// `ScenePlugin` alone -- nothing calling `register_gameplay_reflect_types`
    /// first -- reads a scene's reflected `components:`. The browser build is
    /// such a host: it has no `EditorPlugin`, which was the only thing that
    /// registered them in a game, so every `Material` in every scene was
    /// dropped on the web while the page went on drawing. The premise is in
    /// the same scene: the entity itself spawns either way, so it is the
    /// component, not the entity, that the registration decides.
    #[test]
    fn a_scene_plugin_alone_reads_reflected_components() {
        let path = write_temp_scene(
            "bsengine_reflected_component.ron",
            r#"SceneDescriptor(entities: [EntityDescriptor(name: "Painted", components: [
                ("bsengine_core::material::Material", "(base_color: (0.8, 0.1, 0.1), metallic: 0.0, roughness: 0.9, emissive: (0.0, 0.0, 0.0), opacity: 1.0)"),
            ])])"#,
        );
        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        let (_, logs) = bsengine_asset::test_support::capture_warnings(|| app.update());
        let world = app.world_mut();
        let found: Vec<(String, Option<bsengine_core::Material>)> = world
            .query::<(bevy_ecs::entity::Entity, &Name)>()
            .iter(world)
            .map(|(e, n)| {
                (
                    n.0.clone(),
                    world.get::<bsengine_core::Material>(e).cloned(),
                )
            })
            .collect();
        assert_eq!(found.len(), 1, "the entity should spawn: {found:?}");
        let material = found[0]
            .1
            .as_ref()
            .unwrap_or_else(|| panic!("the entity spawned without its Material; warnings: {logs}"));
        assert_eq!(material.base_color.0, glam::Vec3::new(0.8, 0.1, 0.1));
        assert!(
            !logs.contains("unknown reflected type path"),
            "warned: {logs}"
        );
    }

    #[test]
    fn resolve_asset_ref_for_field_prefixes_project_dir_for_gltf_only() {
        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));

        let gltf_ref = crate::types::AssetRef::Path("assets/models/a.glb".to_string());
        let script_ref = crate::types::AssetRef::Path("assets/scripts/a.js".to_string());
        let texture_ref = crate::types::AssetRef::Path("assets/textures/a.png".to_string());

        assert_eq!(
            super::resolve_asset_ref_for_field(app.world(), "Thing", "gltf", &gltf_ref),
            "games/demo/assets/models/a.glb",
            "gltf must get the ProjectDir prefix, matching spawn_scene_entities"
        );
        assert_eq!(
            super::resolve_asset_ref_for_field(app.world(), "Thing", "script", &script_ref),
            "assets/scripts/a.js",
            "script must NOT get the ProjectDir prefix, matching spawn_scene_entities"
        );
        assert_eq!(
            super::resolve_asset_ref_for_field(app.world(), "Thing", "texture", &texture_ref),
            "assets/textures/a.png",
            "texture must NOT get the ProjectDir prefix, matching spawn_scene_entities"
        );
    }

    #[test]
    fn resolve_asset_ref_for_field_passes_through_unchanged_with_no_resources_registered() {
        let app = new_app();
        let gltf_ref = crate::types::AssetRef::Path("assets/models/a.glb".to_string());
        assert_eq!(
            super::resolve_asset_ref_for_field(app.world(), "Thing", "gltf", &gltf_ref),
            "assets/models/a.glb",
            "with no ProjectDir resource, the path must pass through unchanged"
        );
    }

    #[test]
    fn instantiate_prefab_reference_resolves_a_project_relative_path_against_project_dir() {
        let mut app = bsengine_app::new_app();
        let dir = tempfile::tempdir().unwrap();
        let project_dir = bsengine_core::ProjectDir(dir.path().to_string_lossy().to_string());
        app.insert_resource(project_dir.clone());
        let prefabs_dir = dir.path().join("assets").join("prefabs");
        std::fs::create_dir_all(&prefabs_dir).unwrap();
        std::fs::write(
            prefabs_dir.join("nested.ron"),
            r#"PrefabDescriptor(entities: [
                EntityDescriptor(name: "NestedRoot", primitive: Some(Cube)),
            ])"#,
        )
        .unwrap();

        let prefab_ref = crate::types::AssetRef::Path("assets/prefabs/nested.ron".to_string());
        let root =
            super::instantiate_prefab_reference(app.world_mut(), "NestedRef", &prefab_ref, None)
                .expect("a project-relative bare-path reference must resolve against ProjectDir");

        assert!(app
            .world()
            .get::<bsengine_core::PrefabInstance>(root)
            .is_some());
    }

    #[test]
    fn instantiate_prefab_from_path_attaches_a_baseline_with_the_exact_file_content() {
        let mut app = bsengine_app::new_app();
        let dir = tempfile::tempdir().unwrap();
        let content = r#"PrefabDescriptor(entities: [
            EntityDescriptor(name: "Body", primitive: Some(Cube)),
        ])"#;
        let path = dir.path().join("turret.ron");
        std::fs::write(&path, content).unwrap();

        let root = super::instantiate_prefab_from_path(
            app.world_mut(),
            path.to_str().unwrap(),
            Some("MyTurret"),
            None,
            None,
        )
        .expect("a well-formed prefab should instantiate");

        let baseline = app
            .world()
            .get::<bsengine_core::PrefabInstanceBaseline>(root)
            .expect("the instantiated root must carry a PrefabInstanceBaseline");
        assert_eq!(
            baseline.synced_ron, content,
            "the baseline must be the exact file text read at instantiation time"
        );
    }

    /// A game's scene file names a spot light's cookie in the light's own
    /// block, and the light the runtime spawns carries it -- the path a
    /// shipped game loads through, which the editor's save/load test does
    /// not take.
    /// The point light's cookie, from the light's own block in a game's scene.
    #[test]
    fn a_point_lights_cookie_is_spawned_from_the_scene() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [EntityDescriptor(
                name: "Lamp",
                point_light: Some((cookie: "textures/cage.png")),
            )])"#,
        )
        .expect("the scene should parse");
        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
        let mut q = app.world_mut().query::<&bsengine_core::PointLight>();
        let lights: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(lights.len(), 1, "premise: the light was spawned");
        assert_eq!(lights[0].cookie, "textures/cage.png");
    }

    /// Each light kind is spawned with the mode its descriptor names -- not
    /// the default, which a loader that forgot the field would give.
    #[test]
    fn a_lights_bake_mode_is_spawned_from_the_scene() {
        use bsengine_core::LightBakeMode;
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Sun", directional_light: Some((direction: (0.0, -1.0, 0.0), bake_mode: Baked))),
                EntityDescriptor(name: "Lamp", point_light: Some((bake_mode: Realtime))),
                EntityDescriptor(name: "Spot", spot_light: Some((bake_mode: Baked))),
            ])"#,
        )
        .expect("the scene should parse");
        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
        let world = app.world_mut();
        let sun: Vec<_> = world
            .query::<&bsengine_core::DirectionalLight>()
            .iter(world)
            .map(|l| l.bake_mode)
            .collect();
        let lamp: Vec<_> = world
            .query::<&bsengine_core::PointLight>()
            .iter(world)
            .map(|l| l.bake_mode)
            .collect();
        let spot: Vec<_> = world
            .query::<&bsengine_core::SpotLight>()
            .iter(world)
            .map(|l| l.bake_mode)
            .collect();
        assert_eq!(sun, vec![LightBakeMode::Baked]);
        assert_eq!(lamp, vec![LightBakeMode::Realtime]);
        assert_eq!(spot, vec![LightBakeMode::Baked]);
    }

    #[test]
    fn a_spot_lights_cookie_is_spawned_from_the_scene() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [EntityDescriptor(
                name: "Spot",
                spot_light: Some((cookie: "textures/window.png", shadows: false)),
            )])"#,
        )
        .expect("the scene should parse");
        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
        let mut q = app.world_mut().query::<&bsengine_core::SpotLight>();
        let lights: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(lights.len(), 1, "premise: the light was spawned");
        assert_eq!(lights[0].cookie, "textures/window.png");
        assert!(!lights[0].shadows, "and so is its shadow setting");
    }

    #[test]
    fn every_reflect_wrapper_can_be_authored_in_a_scene() {
        // `impl_reflect_opaque!` makes these opaque leaf types, and an opaque
        // type can only be deserialized through `ReflectDeserialize`. Without
        // it the whole *containing component* comes back absent -- a warning in
        // the log, no error, and an entity quietly missing what the scene said
        // it had. `ReflectColor` had exactly that until item 28 tripped over
        // it; this covers the siblings so the next one is caught here rather
        // than in a game.
        //
        // Driven through real components, because the wrappers are only
        // reachable that way: Transform holds two ReflectVec3s and a
        // ReflectQuat, SpotLight a ReflectDegrees.
        //
        // ReflectVec2, ReflectVec4 and ReflectMat4 are fixed the same way but
        // cannot be covered here: no component has a field of those types, so
        // there is nothing to author. They are done for uniformity -- six
        // near-identical wrappers where three behave differently is its own
        // trap.
        // `Follow` is deliberately not in this list even though it holds a
        // ReflectVec3: its other field is a `bevy_ecs::entity::Entity`, which
        // has no ReflectDeserialize either -- and should not. An entity id is a
        // runtime handle, so a scene naming one would be pointing at whichever
        // entity happened to land in that slot. Not authorable is the right
        // answer there, and it is a different fact from the one this test is
        // about.
        let cases: [(&str, &str); 2] = [
            (
                "bsengine_core::transform::Transform",
                "(position: (1.0, 2.0, 3.0), rotation: (0.0, 0.0, 0.0, 1.0), scale: (1.0, 1.0, 1.0))",
            ),
            (
                "bsengine_core::light::SpotLight",
                "(color: (1.0, 1.0, 1.0), intensity: 1.0, range: 10.0, inner_angle_degrees: 15.0, outer_angle_degrees: 30.0)",
            ),
        ];

        for (path, value) in cases {
            // Built rather than parsed: nesting a RON value inside a RON
            // string inside a Rust raw string is three levels of quoting for
            // no gain.
            let mut scene: crate::types::SceneDescriptor =
                ron::from_str(r#"SceneDescriptor(entities: [EntityDescriptor(name: "E")])"#)
                    .expect("the base scene should parse");
            scene.entities[0].components = vec![(path.to_string(), value.to_string())];

            let mut app = new_app();
            super::register_gameplay_reflect_types(&mut app);
            super::spawn_scene_entities(app.world_mut(), &scene.entities);

            let entity = app
                .world_mut()
                .query_filtered::<bevy_ecs::world::EntityRef, bevy_ecs::query::Without<bevy_ecs::resource::IsResource>>()
                .iter(app.world())
                .next()
                .expect("the entity should exist")
                .id();
            let registry = app
                .world()
                .resource::<bevy_ecs::reflect::AppTypeRegistry>()
                .clone();
            let registry = registry.read();
            let registration = registry
                .get_with_type_path(path)
                .unwrap_or_else(|| panic!("{path} is not registered for reflection"));
            let reflect_component = registration
                .data::<bevy_ecs::reflect::ReflectComponent>()
                .unwrap_or_else(|| panic!("{path} has no ReflectComponent"));
            assert!(
                reflect_component
                    .reflect(app.world().entity(entity))
                    .is_some(),
                "{path} did not survive deserialization -- one of its fields is an                  opaque wrapper with no ReflectDeserialize"
            );
        }
    }

    #[test]
    fn every_reflected_component_in_a_checked_in_scene_round_trips() {
        // A reflected value that fails to deserialize is a warning and a
        // missing component, never an error (see `spawn_scene_entities`), and
        // a field the registry cannot place can come back *defaulted* rather
        // than failed -- `AsmState.states` was silently emptied that way twice.
        // So "the scene loads" is the easy side. The hard side is that
        // everything a shipped file wrote is still there after deserialize ->
        // insert -> reflect -> serialize, which is the path the engine loads
        // through and the editor saves through.
        //
        // Written before the Bevy 0.15 upgrade, whose reflection changes how a
        // single-field tuple struct is serialized and splits `Reflect` from
        // `PartialReflect`: either can turn a value the files hold into one the
        // registry no longer reads, with only a log line to say so.
        use bevy_reflect::serde::{TypedReflectDeserializer, TypedReflectSerializer};
        use serde::de::DeserializeSeed;

        // `original` is contained in `round`: a key the file omitted may come
        // back as its default; a key the file wrote must come back with the
        // value it wrote. RON's `Value` drops enum variant names, which is
        // why `NetworkId`'s three authorities are also covered by their own
        // tests rather than only here.
        fn contained(original: &ron::Value, round: &ron::Value, at: &str, out: &mut Vec<String>) {
            match (original, round) {
                (ron::Value::Map(a), ron::Value::Map(b)) => {
                    for (k, v) in a.iter() {
                        match b.iter().find(|(kb, _)| *kb == k) {
                            Some((_, w)) => contained(v, w, &format!("{at}.{k:?}"), out),
                            None => out.push(format!("{at}.{k:?} missing after the round trip")),
                        }
                    }
                }
                (ron::Value::Seq(a), ron::Value::Seq(b)) if a.len() == b.len() => {
                    for (i, (v, w)) in a.iter().zip(b).enumerate() {
                        contained(v, w, &format!("{at}[{i}]"), out);
                    }
                }
                (ron::Value::Option(Some(a)), ron::Value::Option(Some(b))) => {
                    contained(a, b, at, out)
                }
                (ron::Value::Number(a), ron::Value::Number(b)) => {
                    if (a.into_f64() - b.into_f64()).abs() > 1e-6 {
                        out.push(format!("{at}: {a:?} came back as {b:?}"));
                    }
                }
                (a, b) if a == b => {}
                (a, b) => out.push(format!("{at}: {a:?} came back as {b:?}")),
            }
        }

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        // What the runtime's plugins register beyond the shared list --
        // `TerrainPlugin`, `PhysicsPlugin`, `AudioPlugin`, `RenderPlugin` -- without building
        // the plugins themselves, which want a renderer and an audio device.
        // A shipped scene that names a type missing here fails below as "not
        // registered", loudly, so this list cannot go stale quietly.
        app.register_type::<crate::types::Terrain>();
        app.register_type::<bsengine_physics::CharacterBody>();
        app.register_type::<bsengine_audio::AudioListener>();
        app.register_type::<bsengine_audio::AudioEmitter>();
        app.register_type::<bsengine_audio::AudioOcclusion>();
        // `RenderPlugin`'s, for games/gi-demo's camera (the type lives in
        // `bsengine_core`; the plugin registers it with the other camera
        // effects it feeds the renderer).
        app.register_type::<bsengine_core::RayTracedReflections>();
        let registry = app
            .world()
            .resource::<bevy_ecs::reflect::AppTypeRegistry>()
            .clone();
        let registry = registry.read();

        let mut checked = 0;
        let mut problems = Vec::new();
        for (file, text) in crate::parse::checked_in_scene_files() {
            let shown = file.display().to_string();
            let entities = if shown.contains("prefab") {
                ron::from_str::<crate::types::PrefabDescriptor>(&text).map(|p| p.entities)
            } else {
                ron::from_str::<crate::types::SceneDescriptor>(&text).map(|s| s.entities)
            }
            .unwrap_or_else(|e| panic!("{shown} does not parse: {e}"));
            for entity in &entities {
                for (path, value) in &entity.components {
                    // Counted on the way in, so a value that fails below shows
                    // up as the problem it is rather than as a short premise.
                    checked += 1;
                    let at = format!("{shown}: '{}' {path}", entity.name);
                    let Some(registration) = registry.get_with_type_path(path) else {
                        problems.push(format!("{at}: not registered for reflection"));
                        continue;
                    };
                    let reflect_component = registration
                        .data::<bevy_ecs::reflect::ReflectComponent>()
                        .unwrap_or_else(|| panic!("{at}: no ReflectComponent"));
                    let mut de = ron::de::Deserializer::from_str(value)
                        .unwrap_or_else(|e| panic!("{at}: not RON: {e}"));
                    let parsed = match TypedReflectDeserializer::new(registration, &registry)
                        .deserialize(&mut de)
                    {
                        Ok(parsed) => parsed,
                        Err(e) => {
                            problems.push(format!("{at}: {e}"));
                            continue;
                        }
                    };
                    let world = app.world_mut();
                    let id = world.spawn_empty().id();
                    reflect_component.insert(&mut world.entity_mut(id), parsed.as_ref(), &registry);
                    let back = reflect_component
                        .reflect(world.entity(id))
                        .unwrap_or_else(|| panic!("{at}: absent right after insert"));
                    let written = ron::to_string(&TypedReflectSerializer::new(back, &registry))
                        .unwrap_or_else(|e| panic!("{at}: does not serialize back: {e}"));
                    world.despawn(id);
                    let original: ron::Value = ron::from_str(value).unwrap();
                    let round: ron::Value = ron::from_str(&written).unwrap_or_else(|e| {
                        panic!("{at}: wrote RON it cannot read: {e}\n{written}")
                    });
                    contained(&original, &round, &at, &mut problems);
                }
            }
        }
        // 1,249 on 2026-10-28, across the shipped scenes and prefabs. Fewer
        // means the walk or a descriptor lost them, and the empty problem list
        // below would mean nothing.
        assert!(
            checked >= 1249,
            "premise: only {checked} reflected values found"
        );
        assert!(
            problems.is_empty(),
            "reflected values a shipped scene writes that did not survive:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn a_ragdoll_with_joint_overrides_survives_scene_deserialization() {
        // `Ragdoll::joint_overrides` is a `HashMap<String, JointKind>`, and
        // whether that reflects was the one open question about the component's
        // shape -- the alternative being a `Vec<(String, JointKind)>`. A map
        // that does not reflect fails the way `ReflectColor` did: the scene
        // parses, the entity spawns, one warning goes to the log, and the whole
        // *containing component* is quietly absent.
        //
        // A non-empty map with a struct-variant value is the case that decides
        // it: an empty `{}` would pass even if the value type were opaque.
        let mut scene: crate::types::SceneDescriptor =
            ron::from_str(r#"SceneDescriptor(entities: [EntityDescriptor(name: "E")])"#)
                .expect("the base scene should parse");
        scene.entities[0].components = vec![(
            "bsengine_physics::components::Ragdoll".to_string(),
            r#"(active: true, joint_overrides: {"LeftLeg": Revolute(axis: (1.0, 0.0, 0.0), limits: Some((0.0, 2.2)))}, bone_radius: 0.08, total_mass: 70.0)"#
                .to_string(),
        )];

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let entity = app
            .world_mut()
            .query_filtered::<bevy_ecs::world::EntityRef, bevy_ecs::query::Without<bevy_ecs::resource::IsResource>>()
            .iter(app.world())
            .next()
            .expect("the entity should exist")
            .id();
        let ragdoll = app.world().get::<bsengine_physics::Ragdoll>(entity).expect(
            "the Ragdoll component must survive deserialization -- if it is \
                 absent, HashMap<String, JointKind> is not reflecting and the \
                 field has to become a Vec of pairs",
        );
        assert!(ragdoll.active, "the authored `active: true` must come back");
        assert!(
            matches!(
                ragdoll.joint_for_bone("LeftLeg"),
                bsengine_physics::JointKind::Revolute { .. }
            ),
            "the authored override must come back through the map, not just the \
             component's presence; got {:?}",
            ragdoll.joint_for_bone("LeftLeg")
        );
        assert!(
            matches!(
                ragdoll.joint_for_bone("RightLeg"),
                bsengine_physics::JointKind::Spherical
            ),
            "a bone the scene said nothing about keeps the Spherical default"
        );
    }

    #[test]
    fn a_vehicle_with_wheels_survives_scene_deserialization() {
        // The wheel list must be NON-EMPTY. An empty `Vec` round-trips
        // successfully even when nothing is known about its element type, so a
        // test authoring `wheels: []` proves nothing about the wheels.
        //
        // What this actually catches, measured by deleting each registration in
        // turn: dropping `register_type::<Vehicle>()` makes it fail, and that
        // failure is the silent one -- the scene parses, the entity spawns, and
        // the component is simply absent. Dropping the `WheelConfig` line alone
        // does not, because `register_type` walks type dependencies.
        let mut scene: crate::types::SceneDescriptor =
            ron::from_str(r#"SceneDescriptor(entities: [EntityDescriptor(name: "Car")])"#)
                .expect("the base scene should parse");
        scene.entities[0].components = vec![(
            "bsengine_physics::components::Vehicle".to_string(),
            concat!(
                "(wheels: [",
                "(connection: (1.0, -0.5, 1.5), radius: 0.35, suspension_rest_length: 0.3,",
                " steers: true, drives: true, suspension_stiffness: 30.0,",
                " damping_compression: 0.4, damping_relaxation: 0.6,",
                " friction_slip: 2.0, max_suspension_travel: 0.4),",
                "(connection: (-1.0, -0.5, 1.5), radius: 0.4, suspension_rest_length: 0.3,",
                " steers: false, drives: true, suspension_stiffness: 30.0,",
                " damping_compression: 0.4, damping_relaxation: 0.6,",
                " friction_slip: 2.0, max_suspension_travel: 0.4)",
                "], throttle: 0.0, steering: 0.0, brake: 0.0)"
            )
            .to_string(),
        )];

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let entity = app
            .world_mut()
            .query_filtered::<bevy_ecs::world::EntityRef, bevy_ecs::query::Without<bevy_ecs::resource::IsResource>>()
            .iter(app.world())
            .next()
            .expect("the entity should exist")
            .id();
        let vehicle = app.world().get::<bsengine_physics::Vehicle>(entity).expect(
            "the Vehicle component must survive deserialization -- if it is \
                 absent, Vehicle is not registered for reflection",
        );
        assert_eq!(
            vehicle.wheels.len(),
            2,
            "both authored wheels must come back; a 0 here means the element \
             type could not be deserialized and TypedReflectDeserializer \
             silently emptied the Vec rather than erroring"
        );
        assert!(
            (vehicle.wheels[0].radius - 0.35).abs() < 1e-6,
            "the first wheel's radius must survive round-trip, got {}",
            vehicle.wheels[0].radius
        );
        assert!(
            vehicle.wheels[0].steers,
            "the first wheel's steers flag must survive round-trip"
        );
    }

    #[test]
    fn mini_arenas_hit_spark_emitter_survives_deserialization() {
        // A reflected component can fail to deserialize *silently*: the scene
        // parses, the entity spawns, a warning goes to the log and the
        // component is simply not there. This one did exactly that until
        // `ReflectColor` was given `ReflectDeserialize` -- an opaque type
        // without it takes the whole containing component down with it.
        //
        // Missing *fields* are tolerated, which is worth knowing and is not
        // what item 29 was about: the value is applied over a Default, so a
        // field left out of the RON keeps its default rather than voiding the
        // component. Item 29's silent emptying was a collection whose element
        // type had gained a field, which is a different failure.
        //
        // Reads the real scene rather than a fixture, because the point is to
        // fail when someone edits that file.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root is two levels above crates/bsengine-scene");
        let text = std::fs::read_to_string(root.join("games/mini-arena/assets/scenes/main.ron"))
            .expect("mini-arena's scene should be readable");
        let scene: crate::types::SceneDescriptor =
            ron::from_str(&text).expect("mini-arena's scene should parse");

        // The reflect registry is what reflected components deserialize
        // against; without it every one of them comes back absent, which is
        // the very failure this test exists to detect.
        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app.world_mut().query::<&bsengine_core::ParticleEmitter>();
        assert_eq!(
            query.iter(app.world()).count(),
            1,
            "the emitter did not survive deserialization. Run with RUST_LOG=warn:              the scene loader logs why, and the usual cause is a field whose              type is opaque to reflection and has no ReflectDeserialize"
        );
    }

    #[test]
    fn net_2p_demos_players_are_actually_replicated() {
        // Until this scene authored `NetworkId`, the send system's
        // `(&NetworkId, &Transform)` query matched nothing and the networking
        // demo replicated **nothing** -- both players moved on their own local
        // clock and it would have looked identical with the network unplugged.
        //
        // `NetworkId` goes in through the generic reflected `components:` list,
        // which is the path that fails *silently*: the scene parses, the entity
        // spawns, and the component is simply absent. So this asserts the
        // component is there and carries the authority the file says, not just
        // that the file parses.
        //
        // Reads the real scene, because the point is to fail when someone edits
        // it.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root is two levels above crates/bsengine-scene");
        let text = std::fs::read_to_string(root.join("games/net-2p-demo/server/scene.ron"))
            .expect("net-2p-demo's server scene should be readable");
        let scene: crate::types::SceneDescriptor =
            ron::from_str(&text).expect("net-2p-demo's server scene should parse");

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app
            .world_mut()
            .query::<(&crate::Name, &bsengine_core::NetworkId)>();
        let found: Vec<(String, bsengine_core::NetworkAuthority)> = query
            .iter(app.world())
            .map(|(name, nid)| (name.0.clone(), nid.authority))
            .collect();

        assert_eq!(
            found.len(),
            3,
            "all three players must carry a NetworkId; without it the demo              replicates nothing. Found {found:?}"
        );
        assert!(
            found.iter().any(|(name, authority)| name == "PredictedPlayer"
                && matches!(
                    authority,
                    bsengine_core::NetworkAuthority::Predicted { peer_id: 1 }
                )),
            "the predicted player must be server-simulated from peer 1's input;              a Client authority here would mean nothing to reconcile. Found {found:?}"
        );
    }

    #[test]
    fn a_scene_texture_reference_becomes_a_texture_path_component() {
        // Parsing the field proves nothing on its own: the resolved path has to
        // reach the entity, because that component is the only thing the loader
        // downstream can see.
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Floor", texture: Some("assets/textures/checker.png")),
        ])"#;
        let scene: crate::types::SceneDescriptor = ron::from_str(ron).expect("scene should parse");

        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app.world_mut().query::<&bsengine_core::TexturePath>();
        let paths: Vec<String> = query.iter(app.world()).map(|p| p.0.clone()).collect();
        assert_eq!(paths, vec!["assets/textures/checker.png".to_string()]);
    }

    #[test]
    fn an_entity_with_only_a_texture_still_gets_a_material() {
        // The id the loader produces is written onto Material. An entity naming
        // a texture but no colour used to get no Material at all, which would
        // have left the texture nowhere to land.
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Floor", texture: Some("t.png")),
        ])"#;
        let scene: crate::types::SceneDescriptor = ron::from_str(ron).expect("scene should parse");

        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app.world_mut().query::<&bsengine_core::Material>();
        assert_eq!(query.iter(app.world()).count(), 1);
    }

    #[test]
    fn parent_field_resolves_to_a_real_parent_component() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Body"),
                EntityDescriptor(name: "Wheel", parent: Some("Body")),
            ])"#,
        )
        .expect("a scene entity naming its parent should parse");

        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app.world_mut().query::<(
            bevy_ecs::prelude::Entity,
            &Name,
            Option<&bsengine_core::ChildOf>,
        )>();
        let rows: Vec<(
            bevy_ecs::prelude::Entity,
            String,
            Option<bevy_ecs::prelude::Entity>,
        )> = query
            .iter(app.world())
            .map(|(e, n, p)| (e, n.0.clone(), p.map(|p| p.0)))
            .collect();

        let body_entity = rows
            .iter()
            .find(|(_, name, _)| name == "Body")
            .map(|(e, _, _)| *e)
            .expect("Body should have spawned");
        let wheel_parent = rows
            .iter()
            .find(|(_, name, _)| name == "Wheel")
            .and_then(|(_, _, p)| *p)
            .expect("Wheel should have a Parent component");
        assert_eq!(
            wheel_parent, body_entity,
            "Wheel's parent should be the Body entity"
        );
    }

    /// Every spawned entity's name paired with the `Joint` it ended up with,
    /// if any. Written once because both joint tests below need exactly this
    /// and neither can name an entity id up front -- an id is precisely the
    /// thing a scene file cannot contain, which is the whole reason the
    /// `body_b:` field is a name.
    fn spawned_joints(
        app: &mut bevy_app::App,
    ) -> Vec<(
        bevy_ecs::prelude::Entity,
        String,
        Option<bsengine_physics::Joint>,
    )> {
        let mut query = app.world_mut().query::<(
            bevy_ecs::prelude::Entity,
            &Name,
            Option<&bsengine_physics::Joint>,
        )>();
        query
            .iter(app.world())
            .map(|(e, n, j)| (e, n.0.clone(), j.copied()))
            .collect()
    }

    #[test]
    fn a_scene_joint_resolves_its_target_by_name() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Anchor"),
                EntityDescriptor(
                    name: "Door",
                    joint: Some((
                        body_b: "Anchor",
                        kind: Revolute(axis: (0.0, 1.0, 0.0), limits: Some((-1.5, 1.5))),
                        anchor_a: (-0.5, 0.0, 0.0),
                        anchor_b: (0.5, 0.0, 0.0),
                    )),
                ),
            ])"#,
        )
        .expect("a scene entity naming its joint target should parse");

        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
        let rows = spawned_joints(&mut app);

        let anchor = rows
            .iter()
            .find(|(_, name, _)| name == "Anchor")
            .map(|(e, _, _)| *e)
            .expect("Anchor should have spawned");
        let joint = rows
            .iter()
            .find(|(_, name, _)| name == "Door")
            .and_then(|(_, _, j)| *j)
            .expect("Door should have a Joint component");

        assert_eq!(
            joint.body_b, anchor,
            "the joint's body_b must be the real entity id the name 'Anchor' \
             resolved to -- a scene file can only spell the name"
        );
        assert_eq!(
            joint.kind,
            bsengine_physics::JointKind::Revolute {
                axis: glam::Vec3::Y.into(),
                limits: Some([-1.5, 1.5]),
            },
            "the kind and its per-kind parameters must survive the descriptor"
        );
        assert_eq!(joint.anchor_a.0, Vec3::new(-0.5, 0.0, 0.0));
        assert_eq!(joint.anchor_b.0, Vec3::new(0.5, 0.0, 0.0));
    }

    #[test]
    fn a_joint_naming_a_nonexistent_entity_is_skipped_not_panicked() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Typo", joint: Some((body_b: "Doesnt Exist"))),
                EntityDescriptor(name: "SelfRef", joint: Some((body_b: "SelfRef"))),
                EntityDescriptor(name: "Bystander"),
            ])"#,
        )
        .expect("a scene should parse even with an unresolvable joint target");

        let mut app = new_app();
        // The claim starts here: this call must return at all. A typo in a
        // scene file has to degrade to a warning and a missing joint, the same
        // way an unresolvable `parent:` does -- a game must not fail to start
        // over one.
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
        let rows = spawned_joints(&mut app);

        assert_eq!(
            rows.len(),
            3,
            "every entity must still spawn; only the joint is skipped"
        );
        for (_, name, joint) in &rows {
            assert!(
                joint.is_none(),
                "'{name}' should have no Joint: one names a target that does not \
                 exist and one names itself, and neither is a constraint that \
                 could be built"
            );
        }
    }

    #[test]
    fn scene_file_prefab_reference_instantiates_the_prefab() {
        // `ProbeDir`/`unique` (not `tempfile`, which this crate does not
        // depend on) are the exact real-filesystem-fixture pattern the
        // `identity` submodule below already uses for a real `AssetIndex`
        // scan; borrowed here for the same reason -- a prefab reference has
        // to name a real file on disk, and there is no way to fake that.
        let dir = ProbeDir(std::env::temp_dir().join(unique("scene-prefab-basic")));
        let root = &dir.0;
        std::fs::create_dir_all(root.join("assets/prefabs")).unwrap();
        std::fs::write(
            root.join("assets/prefabs/enemy.ron"),
            r#"PrefabDescriptor(entities: [
                EntityDescriptor(name: "Body", primitive: Some(Cube)),
                EntityDescriptor(name: "Gun", parent: Some("Body"), primitive: Some(Cube)),
            ])"#,
        )
        .unwrap();

        let scene: crate::types::SceneDescriptor = ron::from_str(&format!(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(
                    name: "Spawn1",
                    prefab: Some("{}"),
                    transform: Some((position: (5.0, 0.0, 0.0))),
                ),
            ])"#,
            root.join("assets/prefabs/enemy.ron")
                .to_str()
                .unwrap()
                .replace('\\', "/")
        ))
        .unwrap();

        // No `ProjectDir` here on purpose -- the prefab reference above is
        // already the temp directory's absolute path, and `ProjectDir`
        // resolution (see the dedicated test right below this one) would
        // join it onto that absolute path rather than leave it alone.
        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut q = app.world_mut().query::<&Name>();
        let names: Vec<String> = q.iter(app.world()).map(|n| n.0.clone()).collect();
        // The prefab's root always takes over the instantiation point's own
        // name verbatim (no suffix) -- that's what "Spawn1: prefab: Some(...)"
        // means: "instantiate this prefab and call the result Spawn1", not
        // "spawn a separate Spawn1 next to an auto-named prefab root". Only
        // *non-root* entities inside the prefab (here, "Gun") get the shared
        // instance suffix, since only those need in-file uniqueness, not a
        // caller-meaningful name.
        assert_eq!(
            names.iter().filter(|n| n.as_str() == "Spawn1").count(),
            1,
            "the prefab's root should be named exactly 'Spawn1' -- the \
             instantiation point's own name, taken over verbatim -- and only \
             once (not left behind as a separate stray entity), names: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.starts_with("Gun#")),
            "the prefab's non-root child should have been instantiated with a \
             shared-suffix name, names: {names:?}"
        );
        assert_eq!(
            names.len(),
            2,
            "exactly two entities should exist: the renamed root and the child, names: {names:?}"
        );
    }

    #[test]
    fn scene_file_prefab_reference_resolves_against_project_dir() {
        // The realistic case every game under `games/*` actually uses:
        // `prefab:` written as a path relative to the project root, exactly
        // like every other asset reference (`gltf:`, `script:`, `texture:`)
        // already resolves against `ProjectDir` before touching the
        // filesystem (see the `gltf_path` branch right below the prefab
        // branch in `spawn_scene_entities`). The test above this one
        // deliberately does not cover this: it writes the temp directory's
        // own *absolute* path straight into `prefab: Some(...)`, so a
        // regression that resolved `prefab:` against the process's working
        // directory instead of `ProjectDir` would have passed that test
        // while failing every real project's scene file.
        let dir = ProbeDir(std::env::temp_dir().join(unique("scene-prefab-project-relative")));
        let root = &dir.0;
        std::fs::create_dir_all(root.join("assets/prefabs")).unwrap();
        std::fs::write(
            root.join("assets/prefabs/enemy.ron"),
            r#"PrefabDescriptor(entities: [
                EntityDescriptor(name: "Body", primitive: Some(Cube)),
                EntityDescriptor(name: "Gun", parent: Some("Body"), primitive: Some(Cube)),
            ])"#,
        )
        .unwrap();

        // Project-relative, not the temp dir's absolute path -- the whole
        // point of this test.
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(
                    name: "Spawn1",
                    prefab: Some("assets/prefabs/enemy.ron"),
                ),
            ])"#,
        )
        .unwrap();

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(
            root.to_str().unwrap().to_string(),
        ));
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut q = app.world_mut().query::<&Name>();
        let names: Vec<String> = q.iter(app.world()).map(|n| n.0.clone()).collect();
        assert_eq!(
            names.iter().filter(|n| n.as_str() == "Spawn1").count(),
            1,
            "a project-relative prefab reference must resolve against ProjectDir and \
             actually instantiate -- it must not silently fail to read the file just \
             because it isn't already an absolute path, names: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.starts_with("Gun#")),
            "the prefab's non-root child should have instantiated too, names: {names:?}"
        );
        assert_eq!(
            names.len(),
            2,
            "exactly two entities should exist: the renamed root and the child, names: {names:?}"
        );
    }

    #[test]
    fn nested_prefab_reference_instantiates_recursively() {
        let dir = ProbeDir(std::env::temp_dir().join(unique("scene-prefab-nested")));
        let root = &dir.0;
        std::fs::create_dir_all(root.join("assets/prefabs")).unwrap();
        std::fs::write(
            root.join("assets/prefabs/wheel.ron"),
            r#"PrefabDescriptor(entities: [EntityDescriptor(name: "WheelRoot", primitive: Some(Cube))])"#,
        )
        .unwrap();
        std::fs::write(
            root.join("assets/prefabs/car.ron"),
            format!(
                r#"PrefabDescriptor(entities: [
                    EntityDescriptor(name: "Body", primitive: Some(Cube)),
                    EntityDescriptor(name: "WheelSlot", parent: Some("Body"), prefab: Some("{}")),
                ])"#,
                root.join("assets/prefabs/wheel.ron")
                    .to_str()
                    .unwrap()
                    .replace('\\', "/")
            ),
        )
        .unwrap();

        let scene: crate::types::SceneDescriptor = ron::from_str(&format!(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Spawn1", prefab: Some("{}")),
            ])"#,
            root.join("assets/prefabs/car.ron")
                .to_str()
                .unwrap()
                .replace('\\', "/")
        ))
        .unwrap();

        // No `ProjectDir` here either, for the same reason as the top-level
        // test above: both prefab references (`car.ron` and, inside it,
        // `wheel.ron`) are already absolute temp-directory paths.
        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut q = app.world_mut().query::<&Name>();
        let names: Vec<String> = q.iter(app.world()).map(|n| n.0.clone()).collect();
        // Car's root ("Body") takes over the scene's instantiation point
        // name "Spawn1" verbatim. Car's non-root "WheelSlot" (itself a
        // nested prefab reference) gets the shared suffix like any other
        // non-root entity -- "WheelSlot#N". Wheel's own root ("WheelRoot")
        // then takes over *that* name in turn, the same rule applied one
        // level deeper: nesting is just this same rule recursing, so the
        // wheel's actual spawned name is "WheelSlot#N", not "WheelRoot#N".
        assert_eq!(
            names.iter().filter(|n| n.as_str() == "Spawn1").count(),
            1,
            "car's root should be renamed to the scene's instantiation point name, \
             names: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.starts_with("WheelSlot#")),
            "the nested prefab's root should take over its own referencing entity's \
             (already-suffixed) name, not keep its own original name, names: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("WheelRoot")),
            "the wheel prefab's original entity name should not survive instantiation \
             at all, names: {names:?}"
        );
    }

    #[test]
    fn cyclic_prefab_reference_fails_loudly_instead_of_recursing_forever() {
        let dir = ProbeDir(std::env::temp_dir().join(unique("scene-prefab-cycle")));
        let root = &dir.0;
        std::fs::create_dir_all(root.join("assets/prefabs")).unwrap();
        let a_path = root.join("assets/prefabs/a.ron");
        let b_path = root.join("assets/prefabs/b.ron");
        std::fs::write(
            &a_path,
            format!(
                r#"PrefabDescriptor(entities: [EntityDescriptor(name: "A", prefab: Some("{}"))])"#,
                b_path.to_str().unwrap().replace('\\', "/")
            ),
        )
        .unwrap();
        std::fs::write(
            &b_path,
            format!(
                r#"PrefabDescriptor(entities: [EntityDescriptor(name: "B", prefab: Some("{}"))])"#,
                a_path.to_str().unwrap().replace('\\', "/")
            ),
        )
        .unwrap();

        let scene: crate::types::SceneDescriptor = ron::from_str(&format!(
            r#"SceneDescriptor(entities: [EntityDescriptor(name: "Spawn1", prefab: Some("{}"))])"#,
            a_path.to_str().unwrap().replace('\\', "/")
        ))
        .unwrap();

        // No `ProjectDir` here either -- same reason as the other two tests
        // above that write an absolute prefab path straight into the RON.
        let mut app = new_app();
        // Must not hang/stack-overflow. spawn_scene_entities itself doesn't
        // return a Result, so the observable contract is: it returns at
        // all (this test having a timeout via the test harness itself is
        // the real safety net) and logs a warning rather than crashing.
        super::spawn_scene_entities(app.world_mut(), &scene.entities);
    }

    #[test]
    fn unresolvable_or_self_named_parent_leaves_the_entity_a_root() {
        let scene: crate::types::SceneDescriptor = ron::from_str(
            r#"SceneDescriptor(entities: [
                EntityDescriptor(name: "Typo", parent: Some("Doesnt Exist")),
                EntityDescriptor(name: "SelfRef", parent: Some("SelfRef")),
            ])"#,
        )
        .expect("a scene should parse even with an unresolvable parent name");

        let mut app = new_app();
        super::spawn_scene_entities(app.world_mut(), &scene.entities);

        let mut query = app
            .world_mut()
            .query::<(&Name, Option<&bsengine_core::ChildOf>)>();
        for (name, parent) in query.iter(app.world()) {
            assert!(
                parent.is_none(),
                "{} should have no Parent component (unresolvable or self-referential), got {:?}",
                name.0,
                parent.map(|p| p.0)
            );
        }
    }

    #[test]
    fn scene_plugin_spawns_entities() {
        let ron = r#"SceneDescriptor(entities: [EntityDescriptor(name: "Player", components: []), EntityDescriptor(name: "Camera", components: [])])"#;
        let path = write_temp_scene("test_spawn.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&Name>();
        let names: Vec<String> = q.iter(app.world()).map(|n| n.0.clone()).collect();
        assert!(
            names.contains(&"Player".to_string()),
            "Player missing: {:?}",
            names
        );
        assert!(
            names.contains(&"Camera".to_string()),
            "Camera missing: {:?}",
            names
        );
    }

    #[test]
    fn scene_plugin_empty_scene() {
        let ron = r#"SceneDescriptor(entities: [])"#;
        let path = write_temp_scene("test_empty.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&Name>();
        assert_eq!(q.iter(app.world()).count(), 0);
    }

    #[test]
    fn scene_plugin_spawns_transform() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Cube",
                transform: Some((position: (1.0, 2.0, 3.0))),
            )
        ])"#;
        let path = write_temp_scene("test_transform.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &Transform, &GlobalTransform)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        let (name, t, _) = &results[0];
        assert_eq!(name.0, "Cube");
        assert!((t.position.x - 1.0).abs() < 1e-5);
        assert!((t.position.y - 2.0).abs() < 1e-5);
        assert!((t.position.z - 3.0).abs() < 1e-5);
    }

    #[test]
    fn scene_plugin_spawns_camera() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "MainCam", camera: true)
        ])"#;
        let path = write_temp_scene("test_camera.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(&Name, &Camera)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "MainCam");
    }

    #[test]
    fn scene_plugin_spawns_directional_light() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Sun",
                directional_light: Some((direction: (0.0, -1.0, 0.0))),
            )
        ])"#;
        let path = write_temp_scene("test_light.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &DirectionalLight, &Transform)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        let (name, _light, transform) = &results[0];
        assert_eq!(name.0, "Sun");
        let derived_dir = transform.rotation.0 * Vec3::NEG_Z;
        assert!((derived_dir.y - (-1.0)).abs() < 1e-5);
    }

    #[test]
    fn scene_plugin_applies_reflected_component_from_ron_value() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Enemy",
                components: [
                    ("bsengine_core::nav_mesh_agent::NavMeshAgent", "(destination: None, speed: 3.5, angular_speed: 2.0, acceleration: 8.0, stopping_distance: 0.1, radius: 0.3, height: 1.8, state: Idle, enabled: true)"),
                ],
            )
        ])"#;
        let path = write_temp_scene("test_reflected_component.ron", ron);

        let mut app = new_app();
        app.register_type::<bsengine_core::NavMeshAgent>();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_core::NavMeshAgent)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "Enemy");
        assert!((results[0].1.speed - 3.5).abs() < 1e-5);
        assert!(results[0].1.enabled);
    }

    /// A behaviour tree and its blackboard authored in a scene, as the README
    /// shows them: the map of typed values (a `Vec3` among them) and the
    /// tree path come through, and the tree's runtime state -- not
    /// serialized -- starts empty.
    #[test]
    fn a_behaviour_tree_and_its_blackboard_are_authored_in_a_scene() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Guard",
                components: [
                    ("bsengine_core::behavior_tree::BehaviorTree", "(tree: \"assets/ai/guard.bt.ron\", enabled: true, last_status: Running)"),
                    ("bsengine_core::behavior_tree::Blackboard", "(values: {\"post\": Vec3((0.0, 0.0, 5.0)), \"alert\": Bool(true), \"target\": Entity(\"Player\")})"),
                ],
            )
        ])"#;
        let path = write_temp_scene("test_behavior_tree_components.ron", ron);

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(
            &Name,
            &bsengine_core::BehaviorTree,
            &bsengine_core::Blackboard,
        )>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1, "both components applied to the Guard");
        let (name, tree, bb) = results[0];
        assert_eq!(name.0, "Guard");
        assert_eq!(tree.tree, "assets/ai/guard.bt.ron");
        assert!(tree.runtime.is_none());
        assert_eq!(
            bb.get("post"),
            Some(&bsengine_core::BbValue::Vec3(
                Vec3::new(0.0, 0.0, 5.0).into()
            ))
        );
        assert_eq!(bb.get("alert"), Some(&bsengine_core::BbValue::Bool(true)));
        assert_eq!(
            bb.get("target"),
            Some(&bsengine_core::BbValue::Entity("Player".to_string()))
        );
    }

    #[test]
    fn scene_plugin_applies_prefab_instance_from_ron_value() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Turret",
                components: [
                    ("bsengine_core::prefab_instance::PrefabInstance", "(source_path: \"assets/prefabs/turret.ron\")"),
                ],
            )
        ])"#;
        let path = write_temp_scene("test_prefab_instance_component.ron", ron);

        let mut app = new_app();
        app.register_type::<bsengine_core::PrefabInstance>();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_core::PrefabInstance)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "Turret");
        assert_eq!(results[0].1.source_path, "assets/prefabs/turret.ron");
    }

    #[test]
    fn a_state_machines_states_survive_deserialization() {
        // Guards a failure mode with no diagnostic at all.
        //
        // Structural reflected deserialization requires every field of a
        // struct to be present in the RON. When one is missing the
        // *containing collection* comes back empty rather than erroring, so a
        // state machine whose `states` silently became `{}` still loads, still
        // runs, and simply never animates. Adding `AsmState::blend` did
        // exactly that to mini-arena until its scene was updated, and no
        // warning was printed.
        //
        // `AsmState` no longer deserializes structurally -- it has
        // `ReflectDeserialize` registered, so it goes through serde and honours
        // `#[serde(default)]`. That is what lets the RON below omit `ragdoll`
        // entirely. This test is the thing that fails if that registration is
        // ever dropped, so keep the omission: writing the field out here would
        // make the test pass either way and hand the next field-adder the same
        // silent break.
        //
        // So this asserts on the states, not on the component being present:
        // the component is always present, which is the whole problem.
        let ron = r##"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Player",
                components: [
                    ("bsengine_core::animation_state_machine::AnimationStateMachine", r#"(
                        states: {
                            "idle": (clip: "Survey", blend: None, looping: true, speed: 1.0, duration: 1.0),
                            "walk": (clip: "Walk", blend: None, looping: true, speed: 1.0, duration: 1.0),
                        },
                        transitions: [
                            (from: "idle", to: "walk", condition: FloatGreater(param: "speed", threshold: 0.1), blend_duration: 0.15),
                        ],
                        current_state: "idle",
                        params_float: {"speed": 0.0},
                        params_bool: {},
                        triggers: [],
                        blend_from: None,
                        blend_weight: 1.0,
                        blend_duration: 0.0,
                        blend_elapsed: 0.0,
                    )"#),
                ],
            )
        ])"##;
        let path = write_temp_scene("test_asm_without_blend_field.ron", ron);

        let mut app = new_app();
        // The whole function, not a bare `register_type`: this component's
        // `triggers` is a `HashSet<String>`, which `TypedReflectDeserializer`
        // does not structurally recurse, so it needs the extra registration
        // that lives in there. Registering only the component itself fails with
        // "doesn't have ReflectDeserialize" — which reads exactly like the
        // field this test is about having broken something, and does not.
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<&bsengine_core::AnimationStateMachine>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1, "the state machine must survive the load");
        assert_eq!(results[0].current_state, "idle");
        assert_eq!(results[0].states.len(), 2);
        assert!(
            results[0].states["idle"].blend.is_none(),
            "a state that names no blend tree has none"
        );
        assert!(
            !results[0].states["idle"].ragdoll,
            "a state written before ragdolls existed is not a ragdoll state"
        );
    }

    #[test]
    fn a_blend_tree_authored_in_a_scene_arrives_intact() {
        // mini-arena's spelling. Worth its own test for the same reason as the
        // one above: a blend tree that failed to deserialize would leave the
        // state's `blend` as None, the character would animate from the single
        // `clip` instead, and nothing anywhere would say so — it would just
        // stop blending.
        let ron = r##"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Player",
                components: [
                    ("bsengine_core::animation_state_machine::AnimationStateMachine", r#"(
                        states: {
                            "locomotion": (clip: "Survey", blend: Some((
                                param: "speed",
                                clips: [
                                    (clip: "Survey", threshold: 0.0),
                                    (clip: "Walk", threshold: 4.5),
                                    (clip: "Run", threshold: 8.1),
                                ],
                            )), looping: true, speed: 1.0, duration: 1.0),
                        },
                        transitions: [],
                        current_state: "locomotion",
                        params_float: {"speed": 0.0},
                        params_bool: {},
                        triggers: [],
                        blend_from: None,
                        blend_weight: 1.0,
                        blend_duration: 0.0,
                        blend_elapsed: 0.0,
                    )"#),
                ],
            )
        ])"##;
        let path = write_temp_scene("test_blend_tree_scene.ron", ron);

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<&bsengine_core::AnimationStateMachine>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        let tree = results[0].states["locomotion"]
            .blend
            .as_ref()
            .expect("the blend tree must survive the load");
        assert_eq!(tree.param, "speed");
        assert_eq!(tree.clips.len(), 3);
        assert_eq!(tree.clips[2].clip, "Run");
        assert!((tree.clips[2].threshold - 8.1).abs() < 1e-5);
    }

    #[test]
    fn scene_plugin_unknown_reflected_type_path_is_skipped_not_fatal() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Ghost",
                components: [("not::a::real::Type", "()")],
            )
        ])"#;
        let path = write_temp_scene("test_unknown_type.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&Name>();
        let names: Vec<String> = q.iter(app.world()).map(|n| n.0.clone()).collect();
        assert!(names.contains(&"Ghost".to_string()));
    }

    #[test]
    fn scene_plugin_gltf_path_resolves_against_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Player", gltf: Some("models/hero.glb")),
        ])"#;
        let path = write_temp_scene("test_gltf_project_dir.ron", ron);

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_gltf::GltfAsset)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "Player");
        assert_eq!(results[0].1.path, "games/demo/models/hero.glb");
    }

    #[test]
    fn scene_plugin_gltf_path_unchanged_without_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Player", gltf: Some("models/hero.glb")),
        ])"#;
        let path = write_temp_scene("test_gltf_no_project_dir.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_gltf::GltfAsset)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1.path, "models/hero.glb");
    }

    #[test]
    fn scene_plugin_lod_paths_resolve_against_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(
                name: "Tree",
                gltf: Some("models/tree_lod0.glb"),
                lod: Some((
                    levels: ["models/tree_lod1.glb", "models/tree_lod2.glb"],
                    distances: [20.0, 60.0],
                )),
            ),
        ])"#;
        let path = write_temp_scene("test_lod_project_dir.ron", ron);

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_gltf::LodRequest)>();
        let (name, request) = q
            .iter(app.world())
            .next()
            .expect("Tree should have a LodRequest");
        assert_eq!(name.0, "Tree");
        assert_eq!(
            request.paths,
            vec![
                "games/demo/models/tree_lod1.glb".to_string(),
                "games/demo/models/tree_lod2.glb".to_string(),
            ]
        );
        assert_eq!(request.switch_distances, vec![20.0, 60.0]);
    }

    /// `Terrain.heightmap_path` is authored through the generic `components:`
    /// list (it isn't one of `EntityDescriptor`'s own typed fields, unlike
    /// `gltf`/`script`/`texture`), so it never passes through
    /// `resolve_asset_ref` -- this is the counterpart of
    /// `scene_plugin_gltf_path_resolves_against_project_dir` above, proving
    /// the same join happens for `Terrain` via the `Struct` reflect API
    /// instead. Regression coverage for the bug roadmap item 44's own demo
    /// project (`games/terrain-demo`) surfaced: a scene-authored `Terrain`
    /// with a project-relative `heightmap_path` (the same convention every
    /// other asset-bearing field uses) loaded `AssetServer::load` against the
    /// raw, unresolved string, which only happens to work if the process's
    /// CWD is the project's own directory -- true under
    /// `cargo run -p bsengine-runtime -- games/<name>` from the repo root,
    /// false under `cargo test`.
    #[test]
    fn a_cloths_pinned_vertices_and_gravity_survive_deserialization() {
        // ⚠️ Asserts on the field *contents*, not on the component's presence.
        //
        // `pinned` is a `Vec<u32>` and `gravity` a `[f32; 3]`, and a collection
        // this deserializer cannot reconstruct comes back *empty* rather than
        // failing -- see `a_state_machines_states_survive_deserialization` for
        // the same trap costing mini-arena its animation with nothing logged.
        // A `Cloth` whose `pinned` silently became `[]` still loads, still
        // simulates, and drops out of the world on the first second, which
        // looks like a solver bug rather than a parsing one.
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Curtain", components: [
                ("bsengine_scene::types::Cloth", "(columns: 8, rows: 6, spacing: 0.25, pinned: [0, 3, 7], gravity: (0.0, -9.81, 0.0), stiffness: 0.8, damping: 0.05, iterations: 12)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_cloth_component.ron", ron);

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(&Name, &crate::types::Cloth)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "Curtain");
        let cloth = results[0].1;
        assert_eq!(cloth.pinned, vec![0, 3, 7], "the pinned vertices");
        assert_eq!(cloth.gravity, [0.0, -9.81, 0.0], "the gravity vector");
        assert_eq!((cloth.columns, cloth.rows), (8, 6));
        assert_eq!(cloth.spacing, 0.25);
        assert_eq!(cloth.stiffness, 0.8);
        assert_eq!(cloth.damping, 0.05);
        assert_eq!(cloth.iterations, 12);
        // ⚠️ The RON above deliberately omits `collision_thickness`. Keep it
        // omitted: writing it out would make this test pass whether or not
        // `Cloth` goes through serde, and hand the next field-adder the silent
        // break this registration exists to prevent.
        assert_eq!(
            cloth.collision_thickness,
            crate::types::Cloth::default().collision_thickness,
            "a field the scene predates has to arrive as its default"
        );
    }

    #[test]
    fn a_cloth_written_before_collision_still_loads() {
        // The other half of the same guarantee, stated on the fields the scene
        // *did* write: a structurally-deserialized `Cloth` missing a field does
        // not fail, it comes back empty with nothing logged. So this asserts
        // the authored values survived, not that the component is present --
        // the component is always present, which is the whole problem.
        //
        // Named for the field that was added, so when this fails the next
        // person knows it is about field addition rather than about cloth.
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Banner", components: [
                ("bsengine_scene::types::Cloth", "(columns: 5, rows: 9, spacing: 0.4, pinned: [0, 4], gravity: (1.0, -9.81, -2.0), stiffness: 0.55, damping: 0.11, iterations: 3)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_cloth_without_collision_field.ron", ron);

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&crate::types::Cloth>();
        let cloth = q.iter(app.world()).next().expect("the Cloth component");
        assert_eq!((cloth.columns, cloth.rows), (5, 9));
        assert_eq!(cloth.spacing, 0.4);
        assert_eq!(cloth.pinned, vec![0, 4]);
        assert_eq!(cloth.gravity, [1.0, -9.81, -2.0]);
        assert_eq!(cloth.stiffness, 0.55);
        assert_eq!(cloth.damping, 0.11);
        assert_eq!(cloth.iterations, 3);
    }

    #[test]
    fn a_misspelled_cloth_field_is_refused_rather_than_defaulted() {
        // The other side of the tolerance above, and the reason it is safe:
        // filling in a field the scene never mentioned is right, and filling in
        // one it *misspelled* would be a sheet silently loading at the wrong
        // size with nothing to read. The deserializer refuses the whole
        // component instead, and the loader logs it.
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Typo", components: [
                ("bsengine_scene::types::Cloth", "(columns: 5, rows: 9, spaceing: 0.4)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_cloth_misspelled_field.ron", ron);

        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&crate::types::Cloth>();
        assert!(
            q.iter(app.world()).next().is_none(),
            "a component with an unknown field must be skipped, not silently \
             filled in with defaults"
        );
    }

    #[test]
    fn scene_plugin_terrain_heightmap_path_resolves_against_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Ground", components: [
                ("bsengine_scene::types::Terrain", "(heightmap_path: \"terrain/hills.png\", chunk_count: (1, 1), chunk_size: 10.0, height_scale: 1.0, layer0_texture_path: \"terrain/grass.png\", layer1_texture_path: \"terrain/rock.png\", layer2_texture_path: \"terrain/dirt.png\", layer3_texture_path: \"terrain/snow.png\", splatmap_path: None)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_terrain_project_dir.ron", ron);

        let mut app = new_app();
        app.register_type::<crate::types::Terrain>();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(&Name, &crate::types::Terrain)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0 .0, "Ground");
        assert_eq!(results[0].1.heightmap_path, "games/demo/terrain/hills.png");
        // Every other field must survive untouched -- this join must not
        // reach past the one field that actually names a filesystem path.
        assert_eq!(results[0].1.chunk_count, (1, 1));
        assert_eq!(results[0].1.chunk_size, 10.0);
        assert_eq!(results[0].1.height_scale, 1.0);
    }

    #[test]
    fn scene_plugin_terrain_heightmap_path_unchanged_without_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Ground", components: [
                ("bsengine_scene::types::Terrain", "(heightmap_path: \"terrain/hills.png\", chunk_count: (1, 1), chunk_size: 10.0, height_scale: 1.0, layer0_texture_path: \"terrain/grass.png\", layer1_texture_path: \"terrain/rock.png\", layer2_texture_path: \"terrain/dirt.png\", layer3_texture_path: \"terrain/snow.png\", splatmap_path: None)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_terrain_no_project_dir.ron", ron);

        let mut app = new_app();
        app.register_type::<crate::types::Terrain>();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(&Name, &crate::types::Terrain)>();
        let results: Vec<_> = q.iter(app.world()).collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].1.heightmap_path, "terrain/hills.png");
    }

    #[test]
    fn scene_plugin_terrain_layer_texture_paths_resolve_against_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Ground", components: [
                ("bsengine_scene::types::Terrain", "(heightmap_path: \"terrain/hills.png\", chunk_count: (1, 1), chunk_size: 10.0, height_scale: 1.0, layer0_texture_path: \"terrain/grass.png\", layer1_texture_path: \"terrain/rock.png\", layer2_texture_path: \"terrain/dirt.png\", layer3_texture_path: \"terrain/snow.png\", splatmap_path: None)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_terrain_layer_paths.ron", ron);

        let mut app = new_app();
        app.register_type::<crate::types::Terrain>();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&crate::types::Terrain>();
        let terrain = q.iter(app.world()).next().expect("Terrain should spawn");
        assert_eq!(terrain.heightmap_path, "games/demo/terrain/hills.png");
        assert_eq!(terrain.layer0_texture_path, "games/demo/terrain/grass.png");
        assert_eq!(terrain.layer1_texture_path, "games/demo/terrain/rock.png");
        assert_eq!(terrain.layer2_texture_path, "games/demo/terrain/dirt.png");
        assert_eq!(terrain.layer3_texture_path, "games/demo/terrain/snow.png");
        // Written before the layers had normal maps, and so naming none: the
        // scene still loads (`#[reflect(default)]`), as four flat layers.
        assert!(
            !ron.contains("normal_path"),
            "premise: this scene predates the field"
        );
        assert_eq!(terrain.layer0_normal_path, None);
        assert_eq!(terrain.layer3_normal_path, None);
        // Nor ORM maps, which came later still.
        assert_eq!(terrain.layer0_orm_path, None);
        assert_eq!(terrain.layer3_orm_path, None);
    }

    #[test]
    fn scene_plugin_terrain_layer_normal_paths_resolve_against_project_dir() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Ground", components: [
                ("bsengine_scene::types::Terrain", "(heightmap_path: \"terrain/hills.png\", chunk_count: (1, 1), chunk_size: 10.0, height_scale: 1.0, layer0_texture_path: \"terrain/grass.png\", layer1_texture_path: \"terrain/rock.png\", layer2_texture_path: \"terrain/dirt.png\", layer3_texture_path: \"terrain/snow.png\", splatmap_path: None, layer1_normal_path: Some(\"terrain/rock_n.png\"), layer2_normal_path: None, layer2_orm_path: Some(\"terrain/dirt_orm.png\"))"),
            ]),
        ])"#;
        let path = write_temp_scene("test_terrain_layer_normal_paths.ron", ron);

        let mut app = new_app();
        app.register_type::<crate::types::Terrain>();
        app.insert_resource(bsengine_core::ProjectDir("games/demo".to_string()));
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<&crate::types::Terrain>();
        let terrain = q.iter(app.world()).next().expect("Terrain should spawn");
        assert_eq!(
            terrain.layer1_normal_path.as_deref(),
            Some("games/demo/terrain/rock_n.png"),
            "a layer's normal map is a path like its diffuse texture, and resolves the same way"
        );
        // Named as None, and left out altogether: both flat.
        assert_eq!(terrain.layer2_normal_path, None);
        assert_eq!(terrain.layer0_normal_path, None);
        // An ORM map the same way: a path like the others.
        assert_eq!(
            terrain.layer2_orm_path.as_deref(),
            Some("games/demo/terrain/dirt_orm.png"),
            "a layer's ORM map resolves like its diffuse texture"
        );
        assert_eq!(terrain.layer1_orm_path, None);
    }

    /// A rect light's shape is read from the scene, and a scene written
    /// before rect lights had shapes -- naming none -- still loads, as the
    /// panel every rect light was then (`#[reflect(default)]`).
    #[test]
    fn scene_plugin_rect_light_shape_loads_and_defaults_to_a_panel() {
        let ron = r#"SceneDescriptor(entities: [
            EntityDescriptor(name: "Old", components: [
                ("bsengine_core::light::RectLight", "(color: (1.0, 1.0, 1.0), intensity: 2.0, width: 1.0, height: 0.5, range: 10.0, shadows: false, bake_mode: Indirect)"),
            ]),
            EntityDescriptor(name: "Neon", components: [
                ("bsengine_core::light::RectLight", "(color: (1.0, 1.0, 1.0), intensity: 2.0, width: 1.0, height: 0.5, range: 10.0, shadows: false, bake_mode: Indirect, shape: Tube)"),
            ]),
        ])"#;
        let path = write_temp_scene("test_rect_light_shape.ron", ron);
        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app
            .world_mut()
            .query::<(&Name, &bsengine_core::RectLight)>();
        let shapes: std::collections::HashMap<String, bsengine_core::AreaLightShape> = q
            .iter(app.world())
            .map(|(n, l)| (n.0.clone(), l.shape))
            .collect();
        assert_eq!(shapes.len(), 2, "premise: both lights spawn: {shapes:?}");
        assert_eq!(shapes["Old"], bsengine_core::AreaLightShape::Rectangle);
        assert_eq!(shapes["Neon"], bsengine_core::AreaLightShape::Tube);
    }

    // ---- resolution by identity (roadmap item 30, sub-item C) -------------
    //
    // Every test below drives the real spawn path — a scene file on disk, a
    // real `ScenePlugin`, a real `AssetIndex` built by `bsengine-asset`'s real
    // scan of a real directory — because the thing being measured is what an
    // entity ends up pointing at, and an index assembled by hand would prove
    // only that this module agrees with itself about map lookups.
    //
    // The warnings are asserted as text rather than as "some warning
    // happened". A scene that silently resolved to a different file than it
    // names is precisely the failure item 30 exists to end, and a diagnostic
    // that does not say *which* file is a diagnostic that leaves the developer
    // exactly where they started.
    mod identity {
        use super::super::{Name, ScenePlugin};
        use super::write_temp_scene;
        use crate::types::ScriptPath;
        use bsengine_app::new_app;
        use bsengine_asset::identity::scan;
        use bsengine_asset::test_support::{capture_warnings, unique, ProbeDir};
        use bsengine_asset::{AssetGuid, AssetIdentityPlugin, AssetIndex};

        /// Where the probe asset really is, and the stale path a scene written
        /// before it moved would still name.
        ///
        /// The two share no substring, so an assertion that the warning names
        /// one cannot be satisfied by the other.
        const CURRENT_PATH: &str = "assets/models/fox.glb";
        const STALE_PATH: &str = "assets/models/vulpes.glb";

        /// A throwaway project holding one real asset, and the index a real
        /// scan built from it.
        ///
        /// The GUID is read back out of the index rather than minted here: the
        /// spelling resolution has to read is the spelling a scan writes into a
        /// `.meta`, and a hand-made one would not prove those agree.
        struct Probe {
            /// Kept alive so the directory (and the sidecar the scan wrote into
            /// it) outlives the test that is using it.
            _dir: ProbeDir,
            index: AssetIndex,
            guid: String,
        }

        fn probe(tag: &str) -> Probe {
            let dir = ProbeDir(std::env::temp_dir().join(unique(tag)));
            let asset = dir.0.join(CURRENT_PATH);
            std::fs::create_dir_all(asset.parent().expect("probe asset has a parent"))
                .expect("create probe directories");
            std::fs::write(&asset, b"fake glb").expect("write probe asset");

            let index = scan(&dir.0).expect("scan the probe project");
            let guid = index
                .guid_for_path(CURRENT_PATH)
                .expect("the scan must give the probe asset an identity")
                .to_string();
            Probe {
                _dir: dir,
                index,
                guid,
            }
        }

        /// Spawns a one-entity scene whose `gltf:` is spelled `gltf_ron`, with
        /// `index` published or not, and reports where it ended up plus every
        /// warning that reached the developer.
        fn spawn(file: &str, gltf_ron: &str, index: Option<AssetIndex>) -> (Vec<String>, String) {
            let scene = format!(
                r#"SceneDescriptor(entities: [EntityDescriptor(name: "Fox", gltf: Some({gltf_ron}))])"#
            );
            let path = write_temp_scene(file, &scene);

            let mut app = new_app();
            if let Some(index) = index {
                app.insert_resource(index);
            }
            app.add_plugins(ScenePlugin::from_file(&path));
            let (_, logs) = capture_warnings(|| app.update());

            let mut q = app.world_mut().query::<&bsengine_gltf::GltfAsset>();
            let resolved = q.iter(app.world()).map(|g| g.path.clone()).collect();
            (resolved, logs)
        }

        // Case 1. The whole point of item 30: the asset was renamed, the scene
        // still names the old path, and the identity is what bridges them.
        #[test]
        fn a_known_identity_wins_over_the_path_stored_beside_it() {
            let probe = probe("scene-identity-moved");
            let (resolved, logs) = spawn(
                "test_identity_stale_path.ron",
                &format!(r#"(guid: "{}", path: "{STALE_PATH}")"#, probe.guid),
                Some(probe.index.clone()),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "the index knows where this identity lives now; the stored path \
                 is what renaming broke"
            );
            assert!(
                logs.contains(STALE_PATH),
                "a scene that resolved somewhere other than what it says must \
                 name what it said, or the developer cannot find the reference \
                 to fix. Got: {logs}"
            );
            assert!(
                logs.contains(CURRENT_PATH),
                "and must name what it loaded instead, or the warning reports a \
                 problem with no way to check it. Got: {logs}"
            );
        }

        // The case that makes the *order* load-bearing rather than a
        // preference. Above, the stale path simply is not in the index, so
        // consulting it first and the identity second would reach the same
        // answer. Here another asset has moved into the path the scene names —
        // one rename and one file added, which is an afternoon's work in any
        // project — and the two orders disagree: the identity finds the asset
        // the scene meant, the path finds a different file that resolves
        // perfectly and silently.
        #[test]
        fn an_identity_beats_a_stored_path_that_another_asset_now_occupies() {
            let dir = ProbeDir(std::env::temp_dir().join(unique("scene-identity-occupied")));
            for name in [CURRENT_PATH, STALE_PATH] {
                let file = dir.0.join(name);
                std::fs::create_dir_all(file.parent().expect("parent")).expect("create dirs");
                // Distinct contents, or the scan's orphan recovery would have
                // two indistinguishable files to tell apart.
                std::fs::write(&file, name.as_bytes()).expect("write probe asset");
            }
            let index = scan(&dir.0).expect("scan the probe project");
            let wanted = index
                .guid_for_path(CURRENT_PATH)
                .expect("the scan must identify the asset the scene means");
            assert!(
                index.guid_for_path(STALE_PATH).is_some_and(|g| g != wanted),
                "the point of this test is that the stored path resolves — to \
                 somebody else"
            );

            let (resolved, logs) = spawn(
                "test_identity_occupied_path.ron",
                &format!(r#"(guid: "{wanted}", path: "{STALE_PATH}")"#),
                Some(index),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "resolving the stored path first would load a real, existing, \
                 wrong asset and never say a word about it"
            );
            assert!(
                logs.contains(STALE_PATH) && logs.contains(CURRENT_PATH),
                "and the developer has to be told the scene no longer means \
                 what it says. Got: {logs}"
            );
        }

        // Case 2. The identity is real but nothing in the project carries it —
        // the asset was deleted, or lives somewhere the scan does not look. The
        // stored path is all that is left, and it may well still work.
        #[test]
        fn an_unknown_identity_falls_back_to_the_stored_path_and_says_so() {
            let probe = probe("scene-identity-unknown");
            let orphaned = AssetGuid::new();
            let (resolved, logs) = spawn(
                "test_identity_unknown.ron",
                &format!(r#"(guid: "{orphaned}", path: "{CURRENT_PATH}")"#),
                Some(probe.index.clone()),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "an identity nobody claims must not cost the scene the path it \
                 still has"
            );
            assert!(
                logs.contains(&orphaned.to_string()),
                "the stale identity is the thing to go looking for. Got: {logs}"
            );
            assert!(
                logs.contains(CURRENT_PATH),
                "and the reference it is attached to. Got: {logs}"
            );
        }

        // Case 3. The pre-item-30 form. All ten scenes in `games/` are still
        // spelled this way, so a warning here would fire on every reference of
        // every scene the engine loads and teach everyone to ignore the log.
        #[test]
        fn a_bare_path_resolves_to_itself_without_a_word() {
            let probe = probe("scene-identity-bare");
            let (resolved, logs) = spawn(
                "test_identity_bare_path.ron",
                &format!(r#""{CURRENT_PATH}""#),
                Some(probe.index.clone()),
            );

            assert_eq!(resolved, vec![CURRENT_PATH.to_string()]);
            assert!(
                !logs.contains("Fox"),
                "a bare path is not a problem — it is what every scene in \
                 games/ still contains. Got: {logs}"
            );
        }

        // Case 4. No index at all. The three hosts publish one now, but any
        // app that adds `ScenePlugin` without `AssetIdentityPlugin` does not —
        // most of this module's own tests, `bsengine-app`'s, every other
        // caller — and a scene has to load identically either way. It is also,
        // exactly, the shape the *bug* takes when a host does register the
        // plugin but the two run unordered — hence
        // `a_scene_resolves_against_the_index_the_identity_plugin_publishes`
        // at the end of this module.
        #[test]
        fn without_an_index_both_forms_behave_exactly_like_a_bare_path() {
            let probe = probe("scene-identity-absent");
            for (form, spelling, expected) in [
                ("bare path", format!(r#""{CURRENT_PATH}""#), CURRENT_PATH),
                (
                    "guid pair",
                    // The GUID this index *would* have resolved, so this test
                    // fails rather than passes by accident if the index is
                    // consulted when it should not be.
                    format!(r#"(guid: "{}", path: "{STALE_PATH}")"#, probe.guid),
                    STALE_PATH,
                ),
            ] {
                let (resolved, logs) = spawn(
                    &format!("test_identity_no_index_{}.ron", form.replace(' ', "_")),
                    &spelling,
                    None,
                );

                assert_eq!(
                    resolved,
                    vec![expected.to_string()],
                    "{form}: with no index there is nothing to resolve against, \
                     so the stored path is the answer"
                );
                assert!(
                    !logs.contains("Fox"),
                    "{form}: an index nobody published is the normal state \
                     today, not a fault to report. Got: {logs}"
                );
            }
        }

        // A hand-edited scene file. Distinguished from case 2 because the fixes
        // differ: this one is a typo to correct, that one is an asset to find.
        #[test]
        fn an_identity_that_is_not_a_guid_is_reported_rather_than_swallowed() {
            let probe = probe("scene-identity-malformed");
            let (resolved, logs) = spawn(
                "test_identity_malformed.ron",
                &format!(r#"(guid: "not-a-guid", path: "{CURRENT_PATH}")"#),
                Some(probe.index.clone()),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "a typo in an identity must not cost the scene its path"
            );
            assert!(
                logs.contains("not-a-guid"),
                "the rejected spelling is the thing to correct. Got: {logs}"
            );
        }

        // `script:` is an `AssetRef` too, and a JS file gets a sidecar for the
        // same reason a mesh does — `goal_level1.js` names the next scene by
        // path. A resolution that only reached `gltf:` would leave half of item
        // 30 undone in a way no glTF test could see.
        #[test]
        fn a_script_reference_resolves_by_identity_as_well() {
            let dir = ProbeDir(std::env::temp_dir().join(unique("scene-identity-script")));
            let script = dir.0.join("assets/scripts/player.js");
            std::fs::create_dir_all(script.parent().expect("parent")).expect("create dirs");
            std::fs::write(&script, b"// player").expect("write script");
            let index = scan(&dir.0).expect("scan");
            let guid = index
                .guid_for_path("assets/scripts/player.js")
                .expect("the scan must identify a script")
                .to_string();

            let scene = format!(
                r#"SceneDescriptor(entities: [EntityDescriptor(name: "Player", script: Some((guid: "{guid}", path: "assets/scripts/hero.js")))])"#
            );
            let path = write_temp_scene("test_identity_script.ron", &scene);

            let mut app = new_app();
            app.insert_resource(index);
            app.add_plugins(ScenePlugin::from_file(&path));
            let (_, logs) = capture_warnings(|| app.update());

            let mut q = app.world_mut().query::<(&Name, &ScriptPath)>();
            let found: Vec<_> = q
                .iter(app.world())
                .map(|(n, s)| (n.0.clone(), s.0.clone()))
                .collect();
            assert_eq!(
                found,
                vec![("Player".to_string(), "assets/scripts/player.js".to_string())],
                "a renamed script must follow its identity like a mesh does"
            );
            assert!(
                logs.contains("assets/scripts/hero.js")
                    && logs.contains("assets/scripts/player.js"),
                "and the rename must be reported with both spellings. Got: {logs}"
            );
        }

        // Resolution reads the index once per reference, not once per frame:
        // scene spawn is a `Startup` system, and a warning that repeated every
        // frame would bury the log it exists to appear in.
        #[test]
        fn a_stale_reference_warns_once_rather_than_every_frame() {
            let probe = probe("scene-identity-once");
            let scene = format!(
                r#"SceneDescriptor(entities: [EntityDescriptor(name: "Fox", gltf: Some((guid: "{}", path: "{STALE_PATH}")))])"#,
                probe.guid
            );
            let path = write_temp_scene("test_identity_once.ron", &scene);

            let mut app = new_app();
            app.insert_resource(probe.index.clone());
            app.add_plugins(ScenePlugin::from_file(&path));
            let (_, logs) = capture_warnings(|| {
                for _ in 0..5 {
                    app.update();
                }
            });

            assert_eq!(
                logs.matches(STALE_PATH).count(),
                1,
                "five frames produced more than one warning. Got: {logs}"
            );
        }

        // ---- recovery through a former path (sub-item D) -----------------
        //
        // The last resort, after the identity and after the stored path: a
        // reference naming somewhere an asset used to be, when nothing is
        // there now. Sub-item B can rewrite an identified reference; nothing
        // can rewrite the ten scenes in `games/` that store bare paths, or the
        // paths spelled inside JavaScript string literals, so remembering the
        // move is what reaches them.
        //
        // The move is always made the way a person makes one — rename the file
        // and leave the `.meta` behind, which is what `git mv` and Explorer do
        // — so the scan's own orphan recovery is what writes `former_paths`.
        // A hand-written sidecar would prove only that this module agrees with
        // itself about a field name.

        /// The phrase only a former-path recovery emits, so an assertion that
        /// one did *not* happen cannot be satisfied by some other warning that
        /// happens to name the same file.
        const RECOVERY_PHRASE: &str = "used to live there";

        /// A project whose one asset has been renamed with its sidecar left
        /// behind, then rescanned. `Probe::guid` is the surviving asset's, and
        /// [`STALE_PATH`] is where it used to be.
        fn moved_asset_probe(tag: &str) -> Probe {
            let dir = ProbeDir(std::env::temp_dir().join(unique(tag)));
            let asset = dir.0.join(STALE_PATH);
            std::fs::create_dir_all(asset.parent().expect("probe asset has a parent"))
                .expect("create probe directories");
            std::fs::write(&asset, b"fake glb").expect("write probe asset");
            // Mints `vulpes.glb.meta` where the asset started.
            scan(&dir.0).expect("scan the probe project");
            std::fs::rename(&asset, dir.0.join(CURRENT_PATH)).expect("rename the probe asset");

            let index = scan(&dir.0).expect("rescan the probe project");
            let guid = index
                .guid_for_path(CURRENT_PATH)
                .expect("orphan recovery must have carried the identity across")
                .to_string();
            Probe {
                _dir: dir,
                index,
                guid,
            }
        }

        // The case sub-item C stops one step short of: the identity is stale
        // *and* so is the path. Before this, the warning said "the stored path
        // is all that is left to go on" while the project knew exactly where
        // the asset had gone.
        #[test]
        fn an_unknown_identity_whose_stored_path_was_left_behind_recovers_and_says_so() {
            let probe = moved_asset_probe("scene-former-unknown-guid");
            assert!(
                probe.index.guid_for_former_path(STALE_PATH).is_some(),
                "precondition: the rescan's orphan recovery must have recorded \
                 the move, or this test measures nothing"
            );

            let orphaned = AssetGuid::new();
            let (resolved, logs) = spawn(
                "test_former_unknown_guid.ron",
                &format!(r#"(guid: "{orphaned}", path: "{STALE_PATH}")"#),
                Some(probe.index.clone()),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "neither the identity nor the path answers any more, but the \
                 project remembers the asset leaving that path — falling back to \
                 a path that loads nothing throws that away"
            );
            assert!(
                logs.contains(RECOVERY_PHRASE),
                "recovering through a former path must never be silent: the scene \
                 file still says the old path, so nothing else will ever tell the \
                 developer. Got: {logs}"
            );
            assert!(
                logs.contains(STALE_PATH),
                "the warning must name the reference to fix. Got: {logs}"
            );
            assert!(
                logs.contains(CURRENT_PATH),
                "and where it actually went, or there is no way to check it. \
                 Got: {logs}"
            );
        }

        // The form that matters most in this repository: all ten scenes in
        // `games/` store bare paths, so a recovery reserved for identified
        // references would reach almost nothing that is actually written down.
        #[test]
        fn a_bare_path_the_project_remembers_being_left_recovers_as_well() {
            let probe = moved_asset_probe("scene-former-bare");
            let (resolved, logs) = spawn(
                "test_former_bare.ron",
                &format!(r#""{STALE_PATH}""#),
                Some(probe.index.clone()),
            );

            assert_eq!(
                resolved,
                vec![CURRENT_PATH.to_string()],
                "a bare path has no identity to fall back on, so the former path \
                 is the only thing between a rename and a reference that loads \
                 nothing"
            );
            assert!(
                logs.contains(STALE_PATH) && logs.contains(CURRENT_PATH),
                "and it is still a reference that no longer means what it says. \
                 Got: {logs}"
            );
        }

        // The collision, and the one direction that must never be got wrong: an
        // asset is renamed away, and then something new is created at the name
        // it left. The file that is *there* wins over the memory of the one
        // that left, silently, because nothing is stale about a path that
        // resolves.
        //
        // The newcomer is created after the scan on purpose. `AssetIndex`
        // already refuses a former path an *indexed* asset occupies, so a
        // newcomer the scan saw would be caught a layer up and prove nothing
        // about the layer that has to catch the rest: the index is a `Startup`
        // snapshot, and files appear after it.
        #[test]
        fn a_file_at_the_stored_path_beats_the_memory_of_the_asset_that_left_it() {
            let probe = moved_asset_probe("scene-former-collision");
            let project_dir = probe._dir.0.display().to_string();
            std::fs::write(probe._dir.0.join(STALE_PATH), b"a different glb")
                .expect("write the newcomer");

            let scene = format!(
                r#"SceneDescriptor(entities: [EntityDescriptor(name: "Fox", gltf: Some("{STALE_PATH}"))])"#
            );
            let path = write_temp_scene("test_former_collision.ron", &scene);

            let mut app = new_app();
            app.insert_resource(bsengine_core::ProjectDir(project_dir.clone()));
            app.insert_resource(probe.index.clone());
            app.add_plugins(ScenePlugin::from_file(&path));
            let (_, logs) = capture_warnings(|| app.update());

            let mut q = app.world_mut().query::<&bsengine_gltf::GltfAsset>();
            let resolved: Vec<String> = q.iter(app.world()).map(|g| g.path.clone()).collect();
            assert_eq!(
                resolved,
                vec![format!("{project_dir}/{STALE_PATH}")],
                "a file that exists at the stored path is the asset the scene \
                 asked for; redirecting away from it because of a move recorded \
                 before it existed would load a real, wrong file and say nothing \
                 useful about it"
            );
            assert!(
                !logs.contains(RECOVERY_PHRASE),
                "and nothing is stale here, so there is nothing to report. \
                 Got: {logs}"
            );
        }

        // ---- the ordering everything above rests on ----------------------
        //
        // Every test above hands the index to the app ready-made. No host
        // does that: `AssetIdentityPlugin` publishes it, from the same
        // `Startup` schedule `ScenePlugin` spawns from. "Both in `Startup`"
        // is not an order, and getting it wrong has no symptom — a spawn that
        // finds no index falls back to the stored path and loads perfectly,
        // so every game still runs, no warning fires, and the feature simply
        // never happens. This is the one test that would notice.
        //
        // Both registration orders are exercised because a host is free to
        // add its plugins in either, and three hosts do. The guarantee has to
        // come from the schedule rather than from the order somebody happened
        // to type into a `main.rs`.
        #[test]
        fn a_scene_resolves_against_the_index_the_identity_plugin_publishes() {
            for identity_first in [true, false] {
                let order = if identity_first {
                    "identity plugin added first"
                } else {
                    "scene plugin added first"
                };

                let dir = ProbeDir(std::env::temp_dir().join(unique("scene-identity-order")));
                let asset = dir.0.join(CURRENT_PATH);
                std::fs::create_dir_all(asset.parent().expect("parent")).expect("create dirs");
                std::fs::write(&asset, b"fake glb").expect("write probe asset");
                // Mint the sidecar first, the way a project that has been
                // scanned once already carries it, and read the identity back
                // out of it: the app below has to reach the same one from the
                // same `.meta` on disk.
                let guid = scan(&dir.0)
                    .expect("scan the probe project")
                    .guid_for_path(CURRENT_PATH)
                    .expect("the scan must identify the probe asset");

                let scene_path = dir.0.join("assets/scenes/main.ron");
                std::fs::create_dir_all(scene_path.parent().expect("parent")).expect("create dirs");
                std::fs::write(
                    &scene_path,
                    format!(
                        r#"SceneDescriptor(entities: [EntityDescriptor(name: "Fox", gltf: Some((guid: "{guid}", path: "{STALE_PATH}")))])"#
                    ),
                )
                .expect("write probe scene");

                let project_dir = dir.0.display().to_string();
                let mut app = new_app();
                app.insert_resource(bsengine_core::ProjectDir(project_dir.clone()));
                let scene = ScenePlugin::from_file(scene_path.to_str().expect("utf-8 probe path"));
                if identity_first {
                    app.add_plugins(AssetIdentityPlugin);
                    app.add_plugins(scene);
                } else {
                    app.add_plugins(scene);
                    app.add_plugins(AssetIdentityPlugin);
                }
                app.update();

                assert!(
                    app.world().get_resource::<AssetIndex>().is_some(),
                    "{order}: no index was published at all, so this test is \
                     measuring nothing"
                );

                let mut q = app.world_mut().query::<&bsengine_gltf::GltfAsset>();
                let resolved: Vec<String> = q.iter(app.world()).map(|g| g.path.clone()).collect();
                assert_eq!(
                    resolved,
                    vec![format!("{project_dir}/{CURRENT_PATH}")],
                    "{order}: the scene spawned before the index it resolves \
                     against existed. That falls back to the stored path in \
                     silence, which is exactly what this whole feature being \
                     inert looks like from the outside"
                );
            }
        }
    }

    /// What `register_gameplay_reflect_types` has to leave behind for the two
    /// glTF components, checked against the registry rather than against the
    /// source text.
    ///
    /// The catalog's R1 gate scans for the *string* `register_type::<SkinnedMesh>`,
    /// so it cannot tell a registration that works from one that compiles: a
    /// type registered without `ReflectComponent` data is in the registry and
    /// still unreachable by `spawn_scene_entities` above, by the Inspector, and
    /// by MCP's `set_reflected_component` — every consumer R1 exists for. This
    /// asserts the thing the gate is a proxy for.
    #[test]
    fn the_gltf_components_register_with_the_data_their_consumers_look_up() {
        let mut app = new_app();
        super::register_gameplay_reflect_types(&mut app);

        let registry = app
            .world()
            .resource::<bevy_ecs::reflect::AppTypeRegistry>()
            .read();

        for name in ["SkinnedMesh", "AnimationClipLibrary"] {
            let type_path = format!("bsengine_gltf::skinned_mesh::{name}");
            let registration = registry.get_with_type_path(&type_path).unwrap_or_else(|| {
                panic!(
                    "{name} is not registered under '{type_path}'. \
                     `spawn_scene_entities` looks types up by exactly this path, \
                     so a component missing here is one a scene's `components:` \
                     list can only report as an unknown type path"
                )
            });
            assert!(
                registration
                    .data::<bevy_ecs::reflect::ReflectComponent>()
                    .is_some(),
                "{name} is registered but carries no `ReflectComponent`, so \
                 nothing can attach or read it reflectively — which is the \
                 whole of what R1 asks for"
            );
        }
    }

    #[test]
    fn scene_plugin_no_transform_when_not_specified() {
        let ron = r#"SceneDescriptor(entities: [EntityDescriptor(name: "Ghost")])"#;
        let path = write_temp_scene("test_no_transform.ron", ron);

        let mut app = new_app();
        app.add_plugins(ScenePlugin::from_file(&path));
        app.update();

        let mut q = app.world_mut().query::<(&Name, &Transform)>();
        assert_eq!(
            q.iter(app.world()).count(),
            0,
            "entity without transform field should have no Transform component"
        );
    }
}
