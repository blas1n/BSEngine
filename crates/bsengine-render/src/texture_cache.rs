//! Turning a texture path into a `Material.texture_id`.
//!
//! `GpuTextureRegistry` hands out ids and never asks where a texture came from,
//! so something has to own the question "is this path already on the GPU?".
//! That is this cache, and answering it is what stops ten entities sharing one
//! image from uploading it ten times.
//!
//! The load state machine that used to live here is now
//! [`bsengine_asset::AssetSlot`], shared with the skybox, custom shaders,
//! scripts and glTF. What stays is the part that is only about textures: one
//! GPU id per path.

use std::collections::HashMap;

use bevy_ecs::prelude::*;
use bsengine_asset::TextureAsset;
use bsengine_core::{
    Camera, EditorPlayState, GlobalTransform, InspectorState, Material, ScreenSize, TexturePath,
    TextureStreamingSettings, Transform,
};
use bsengine_rhi_wgpu::{GpuMeshRegistry, GpuTextureRegistry};
use glam::Vec3;

use crate::components::MeshRenderer;

/// One texture path's load, and the GPU id it produced.
///
/// Two facts, not one: the load either arrived or did not, and separately the
/// image either reached the GPU or is still waiting for a registry. They used
/// to share an enum, whose `Ready` therefore could not describe an image that
/// had decoded before a surface existed.
struct CachedTexture {
    /// The load. Its handle is retained even after the upload, because dropping
    /// it releases the asset and switches hot reload off silently.
    slot: bsengine_asset::AssetSlot<TextureAsset>,
    /// `Some` once the image is on the GPU.
    id: Option<u64>,
    /// Whether this entry has asked for the file to be read again because
    /// the asset it found had already released its pixels (see
    /// [`poll_and_upload`]). Asked once, not every frame.
    reloading: bool,
    /// The path `slot` was requested by: the path this entry is keyed by,
    /// or its replacement in the locale that was current then
    /// ([`TextureCache::set_localized_assets`]).
    source: String,
    /// The load of another `source`, once the locale changed under an image
    /// already on the GPU: shown, under the same id, when it lands.
    switching: Option<Switch>,
    /// The image's mean colour as the GPU copy decodes it (linear), taken
    /// from the pixels each time they are uploaded ([`mean_linear_color`]).
    /// Kept here because they may be released right after: realtime GI asks
    /// for it every frame ([`TextureCache::mean_color_of`]), long after.
    mean: Option<Vec3>,
}

impl CachedTexture {
    fn requesting(asset_server: &bevy_asset::AssetServer, source: String) -> Self {
        Self {
            slot: bsengine_asset::AssetSlot::requesting(asset_server, &source),
            id: None,
            reloading: false,
            source,
            switching: None,
            mean: None,
        }
    }
}

/// `tex`'s mean colour, linear: each texel decoded as the GPU decodes the
/// upload (`srgb`, else the bytes as they are), then averaged -- not the
/// bytes averaged and then decoded, which reads every textured surface
/// darker than it draws. On a grid of at most 256 x 256 texels, so a 4K
/// image costs what a 256 one does; that is a mean of 65,536 samples, far
/// past what a tracer that shades a whole surface with one colour can tell
/// apart. `None` for an asset with no pixels to read.
///
/// What it is for: realtime GI's tracer, and the lightmap bake's, sample no
/// texture, so a surface bounces with its material's colour times this --
/// a terrain with its layers'. Enlighten, which Unity's realtime GI was, and
/// Lumen's surface cache read the albedo textures too, at their own low
/// resolution.
pub fn mean_linear_color(tex: &TextureAsset, srgb: bool) -> Option<Vec3> {
    mean_linear_rgba(tex.width, tex.height, &tex.data, srgb)
}

/// [`mean_linear_color`] of pixels that are not an asset: `rgba`, RGBA8, row
/// by row -- what an uploader outside this cache (a glTF's embedded images)
/// hands [`TextureCache::record_mean`].
pub fn mean_linear_rgba(width: u32, height: u32, rgba: &[u8], srgb: bool) -> Option<Vec3> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let decode: [f32; 256] = std::array::from_fn(|i| {
        let c = i as f32 / 255.0;
        if !srgb {
            c
        } else if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    let (step_x, step_y) = (w.div_ceil(256), h.div_ceil(256));
    let mut sum = Vec3::ZERO;
    let mut count = 0u32;
    for y in (0..h).step_by(step_y) {
        for x in (0..w).step_by(step_x) {
            let i = (y * w + x) * 4;
            let px = &rgba[i..i + 3];
            sum += Vec3::new(
                decode[px[0] as usize],
                decode[px[1] as usize],
                decode[px[2] as usize],
            );
            count += 1;
        }
    }
    Some(sum / count as f32)
}

/// A [`CachedTexture`]'s next source, loading.
struct Switch {
    slot: bsengine_asset::AssetSlot<TextureAsset>,
    source: String,
    /// As [`CachedTexture::reloading`].
    reloading: bool,
}

/// What `path` is loaded from while `localized` (original -> replacement, by
/// project path) is the locale's: the replacement, else `path` as it is.
fn localized_source(localized: &HashMap<String, String>, path: &str) -> String {
    if localized.is_empty() {
        return path.to_string();
    }
    bsengine_asset::asset_key(path)
        .ok()
        .and_then(|key| localized.get(&key))
        .cloned()
        .unwrap_or_else(|| path.to_string())
}

/// One entry per texture path.
#[derive(Resource, Default)]
pub struct TextureCache {
    by_path: HashMap<String, CachedTexture>,
    /// The same, for paths used as *data* -- normal maps -- and uploaded
    /// linear whatever the sidecar says ([`Self::upload_data`]). A separate
    /// map, so an image used both ways (rare, but legal) is two GPU copies
    /// rather than one copy that is wrong for one of its uses.
    by_path_data: HashMap<String, CachedTexture>,
    /// Textures whose pixels are pushed in each frame rather than loaded
    /// from a file -- a video's frames ([`Self::set_frame`]) -- by name.
    dynamic: HashMap<String, u64>,
    /// The current locale's replacements, original -> replacement, by
    /// project path ([`Self::set_localized_assets`]).
    localized: HashMap<String, String>,
    /// Mean colours of textures uploaded elsewhere, by GPU id
    /// ([`Self::record_mean`]).
    recorded_means: HashMap<u64, Vec3>,
}

impl TextureCache {
    /// The GPU id for a path, once it has finished uploading.
    pub fn id_for(&self, path: &str) -> Option<u64> {
        self.dynamic
            .get(path)
            .copied()
            .or_else(|| self.by_path.get(path).and_then(|c| c.id))
    }

    /// [`Self::id_for`] for a path used as data ([`Self::upload_data`]): the
    /// linear copy. A name registered with [`Self::insert_named`] answers
    /// both, since whoever registered it uploaded it the way it is used.
    pub fn id_for_data(&self, path: &str) -> Option<u64> {
        self.dynamic
            .get(path)
            .copied()
            .or_else(|| self.by_path_data.get(path).and_then(|c| c.id))
    }

    /// The mean colour (linear) of the colour upload whose GPU id is `id`
    /// ([`mean_linear_color`]): what GI multiplies a material's colour by,
    /// and mixes a terrain's from. An upload of this cache's, or one another
    /// uploader recorded ([`Self::record_mean`]). `None` for anything else --
    /// a video's frame -- or one not uploaded yet: GI then takes it as white.
    pub fn mean_color_of(&self, id: u64) -> Option<Vec3> {
        self.by_path
            .values()
            .find(|c| c.id == Some(id))
            .and_then(|c| c.mean)
            .or_else(|| self.recorded_means.get(&id).copied())
    }

    /// Records the mean colour of a texture uploaded outside this cache, so
    /// [`Self::mean_color_of`] knows it: a glTF's embedded images go straight
    /// to the registry, and a model's base colour is mostly its texture --
    /// left out, every imported model would bounce its untextured factor,
    /// white by glTF's default. Again under the same id replaces it (a
    /// reload uploads afresh).
    pub fn record_mean(&mut self, id: u64, mean: Vec3) {
        self.recorded_means.insert(id, mean);
    }

    /// Names a texture already on the GPU, so a material can name it like a
    /// file: what a loaded model does with its embedded images, which have
    /// no path of their own.
    pub fn insert_named(&mut self, name: &str, id: u64) {
        self.dynamic.insert(name.to_string(), id);
    }

    /// Shows `rgba` as the texture named `name`: uploaded the first time,
    /// written over in place after (`GpuTextureRegistry::update_pixels`).
    /// A material or UI image naming it draws whatever was set last -- how a
    /// video reaches the screen. Colour, no mips: a frame is replaced before
    /// a mip chain built for it would be used twice.
    pub fn set_frame(
        &mut self,
        name: &str,
        width: u32,
        height: u32,
        rgba: &[u8],
        registry: &mut GpuTextureRegistry,
    ) -> u64 {
        if let Some(&id) = self.dynamic.get(name) {
            if registry.update_pixels(id, width, height, rgba) {
                return id;
            }
        }
        let settings = bsengine_core::TextureImportSettings {
            mipmaps: false,
            ..Default::default()
        };
        let id = registry.load_with(width, height, rgba, settings);
        self.dynamic.insert(name.to_string(), id);
        id
    }

    /// Whether this path reached a terminal failure.
    ///
    /// Distinct from "has no id": a path still loading also has no id, and a
    /// test that cannot tell those apart cannot tell a give-up from an infinite
    /// retry, which is the failure mode [`bsengine_asset::AssetSlot::GaveUp`]
    /// exists to prevent.
    ///
    /// Either copy counts: both are the one file, and a file that cannot be
    /// read failed for whichever use asked ([`Self::upload_data`] too).
    pub fn gave_up(&self, path: &str) -> bool {
        [&self.by_path, &self.by_path_data]
            .iter()
            .any(|m| m.get(path).is_some_and(|c| c.slot.gave_up()))
    }

    /// How many distinct paths have reached the GPU. Uploading each one exactly
    /// once is what this cache is for, so tests count it.
    pub fn uploaded_count(&self) -> usize {
        self.by_path.values().filter(|c| c.id.is_some()).count()
    }

    /// The handle this cache retains for a path it has requested. Retained,
    /// not cloned weak: dropping it would free the asset and turn the next
    /// reload into a silent no-op, and a test that wants to prove hot reload
    /// can reach an image asks here for the id to watch.
    pub fn asset_handle(&self, path: &str) -> Option<&bevy_asset::Handle<TextureAsset>> {
        self.by_path.get(path).map(|c| c.slot.handle())
    }

    /// Requests `path` if this is the first time anyone asked, polls it, and
    /// uploads it once it arrives. Returns the GPU id when there is one.
    ///
    /// Split out of [`resolve_texture_paths`] so that callers with nowhere to
    /// write an id -- UI images, which are not entities -- go through exactly
    /// the same request-once, upload-once path that entities do, rather than a
    /// second copy of it that could diverge. Public for the same reason: the
    /// skybox and a terrain's layers used to request and upload their own
    /// copies of an image straight from `Assets`, which is what kept
    /// `TextureImportSettings::release_pixels` unsafe for any image one of
    /// them shared with a material. One owner of the GPU copy, everyone
    /// asks it by path.
    pub fn upload(
        &mut self,
        path: &str,
        asset_server: &bevy_asset::AssetServer,
        textures: &mut bevy_asset::Assets<TextureAsset>,
        registry: &mut GpuTextureRegistry,
    ) -> Option<u64> {
        // A name a video is showing under is not a file to load: what it
        // names is whatever picture was set last.
        if let Some(&id) = self.dynamic.get(path) {
            return Some(id);
        }
        // Requested here, the first time anyone asks for this path, so
        // "request exactly once" is a property of the map rather than of any
        // caller's control flow. From the locale's replacement, if it has
        // one: the original is then never read.
        let localized = &self.localized;
        let entry = self.by_path.entry(path.to_string()).or_insert_with(|| {
            CachedTexture::requesting(asset_server, localized_source(localized, path))
        });
        let (id, uploaded) = poll_and_upload(entry, path, false, asset_server, textures, registry);
        if uploaded {
            self.release_once_all_uploaded(path, textures);
        }
        id
    }

    /// [`Self::upload`] for an image used as data -- a normal map -- which is
    /// uploaded linear whatever its sidecar says, as Godot does when it finds
    /// an image used as a normal map (Unity asks first; both end with the
    /// texture imported as one). Decoded as sRGB, a normal map's every texel
    /// would point the wrong way. The sidecar's other settings -- filter,
    /// wrap, mips -- stand.
    pub fn upload_data(
        &mut self,
        path: &str,
        asset_server: &bevy_asset::AssetServer,
        textures: &mut bevy_asset::Assets<TextureAsset>,
        registry: &mut GpuTextureRegistry,
    ) -> Option<u64> {
        if let Some(&id) = self.dynamic.get(path) {
            return Some(id);
        }
        let localized = &self.localized;
        let entry = self
            .by_path_data
            .entry(path.to_string())
            .or_insert_with(|| {
                CachedTexture::requesting(asset_server, localized_source(localized, path))
            });
        let (id, uploaded) = poll_and_upload(entry, path, true, asset_server, textures, registry);
        if uploaded {
            self.release_once_all_uploaded(path, textures);
        }
        id
    }

    /// Releases `path`'s pixels, when its sidecar asks for that, only once
    /// every copy of it this cache keeps -- colour and data -- is on the GPU.
    /// An image both copies want is one asset: released after the first
    /// upload, it would leave the second nothing to upload (a zero-length
    /// write wgpu rejects, as a panic).
    fn release_once_all_uploaded(
        &self,
        path: &str,
        textures: &mut bevy_asset::Assets<TextureAsset>,
    ) {
        let pending =
            |m: &HashMap<String, CachedTexture>| m.get(path).is_some_and(|e| e.id.is_none());
        if pending(&self.by_path) || pending(&self.by_path_data) {
            return;
        }
        if let Some(entry) = self
            .by_path
            .get(path)
            .or_else(|| self.by_path_data.get(path))
        {
            release_if_asked(textures, entry.slot.handle(), path);
        }
    }

    /// Follows a change of locale: `localized` is the new locale's
    /// replacements, original -> replacement, by project path
    /// (`bsengine_core::Localization::localized_assets`).
    ///
    /// A path whose source changes and that is already on the GPU loads its
    /// new source beside the old and, once it lands, is written over **under
    /// the id it already had** ([`Self::poll_switches`]) -- the way a hot
    /// reload is -- so every material, UI image, decal and cookie naming the
    /// original shows the new locale's image without being asked again;
    /// materials, in particular, never ask again once they have an id. Until
    /// then the old image stays, rather than a frame without one. A path not
    /// on the GPU yet is simply requested from the new source. The
    /// replacements also decide what any path asked for later is loaded
    /// from ([`Self::upload`]).
    pub fn set_localized_assets(
        &mut self,
        localized: HashMap<String, String>,
        asset_server: &bevy_asset::AssetServer,
    ) {
        if localized == self.localized {
            return;
        }
        self.localized = localized;
        let Self {
            by_path,
            by_path_data,
            localized,
            ..
        } = self;
        for (path, entry) in by_path.iter_mut().chain(by_path_data.iter_mut()) {
            let wanted = localized_source(localized, path);
            if entry.id.is_none() {
                if wanted != entry.source {
                    *entry = CachedTexture::requesting(asset_server, wanted);
                }
            } else if wanted == entry.source {
                // Back to what is on the GPU before the switch landed.
                entry.switching = None;
            } else if entry.switching.as_ref().map(|s| &s.source) != Some(&wanted) {
                entry.switching = Some(Switch {
                    slot: bsengine_asset::AssetSlot::requesting(asset_server, &wanted),
                    source: wanted,
                    reloading: false,
                });
            }
        }
    }

    /// Shows each [`Self::set_localized_assets`] switch whose new source has
    /// arrived, under its entry's id. A source that fails to load leaves the
    /// image as it was, with a warning naming both paths -- a frame of the
    /// wrong language's logo is better than no logo -- and is not retried
    /// until the locale changes again.
    fn poll_switches(
        &mut self,
        asset_server: &bevy_asset::AssetServer,
        textures: &mut bevy_asset::Assets<TextureAsset>,
        registry: &mut GpuTextureRegistry,
    ) {
        let mut switched = Vec::new();
        let colour = self.by_path.iter_mut().map(|(p, e)| (p, e, false));
        let data = self.by_path_data.iter_mut().map(|(p, e)| (p, e, true));
        for (path, entry, as_data) in colour.chain(data) {
            if poll_switch(entry, path, as_data, asset_server, textures, registry) {
                switched.push(path.clone());
            }
        }
        for path in switched {
            self.release_once_all_uploaded(&path, textures);
        }
    }
}

/// One entry's part of [`TextureCache::poll_switches`]; whether it switched.
fn poll_switch(
    entry: &mut CachedTexture,
    path: &str,
    data: bool,
    asset_server: &bevy_asset::AssetServer,
    textures: &mut bevy_asset::Assets<TextureAsset>,
    registry: &mut GpuTextureRegistry,
) -> bool {
    let (Some(id), Some(switch)) = (entry.id, entry.switching.as_mut()) else {
        return false;
    };
    if let bsengine_asset::Polled::Failed(e) = switch.slot.poll(asset_server, textures) {
        tracing::warn!(
            "[texture] '{path}' stays as it was: '{}', its replacement in this locale, \
             failed to load: {e}",
            switch.source
        );
    }
    if switch.slot.gave_up() {
        entry.switching = None;
        return false;
    }
    let Some(tex) = textures.get(switch.slot.handle()) else {
        return false;
    };
    if tex.pixels_released {
        // Another path uses the replacement too and released it once its
        // own copy was up: read it again, as `poll_and_upload` does.
        if !switch.reloading {
            match asset_server.get_path(switch.slot.handle().id()) {
                Some(loaded_as) => asset_server.reload(loaded_as.into_owned()),
                None => asset_server.reload(bsengine_asset::asset_key_or_raw(&switch.source)),
            }
            switch.reloading = true;
        }
        return false;
    }
    let mean = mean_linear_color(tex, for_use(tex.settings, data).srgb);
    if !registry.replace_with(
        id,
        tex.width,
        tex.height,
        &tex.data,
        for_use(tex.settings, data),
    ) {
        tracing::warn!(
            "[texture] '{path}' switched locale but its GPU texture {id} is no longer \
             registered; whatever samples it keeps the old image"
        );
    }
    let Some(switch) = entry.switching.take() else {
        return false;
    };
    entry.mean = mean;
    // The old source's handle goes with the old slot: its asset is freed
    // unless something else holds it, and hot reload follows the new file.
    entry.slot = switch.slot;
    entry.source = switch.source;
    entry.reloading = false;
    true
}

/// Gives the [`TextureCache`] the current locale's asset replacements
/// whenever the `Localization` changes -- a script's `setLocale`, the
/// editor's locale menu, the starting locale -- so the textures that have a
/// replacement switch to it ([`TextureCache::set_localized_assets`]). Runs
/// before [`resolve_texture_paths`], so on the first frame the starting
/// locale's replacements are what is requested, and the original is never
/// read.
pub fn sync_localized_textures(
    localization: Option<Res<bsengine_core::Localization>>,
    mut cache: ResMut<TextureCache>,
    asset_server: Res<bevy_asset::AssetServer>,
) {
    let Some(localization) = localization.filter(|l| l.is_changed()) else {
        return;
    };
    cache.set_localized_assets(localization.localized_assets(), &asset_server);
}

/// `settings` as uploaded for a use: linear for data.
fn for_use(
    settings: bsengine_core::TextureImportSettings,
    data: bool,
) -> bsengine_core::TextureImportSettings {
    if data {
        bsengine_core::TextureImportSettings {
            srgb: false,
            ..settings
        }
    } else {
        settings
    }
}

/// Polls `entry`'s load and uploads it once it is there.
///
/// An image whose pixels are already released -- another use of it uploaded
/// first, and the asset was released before this one asked (a material that
/// starts using an image as its normal map at runtime, say) -- is read from
/// its file again, and uploaded when that lands: the asset is shared, so
/// there are no pixels to upload until then. The release that follows waits
/// for every use ([`TextureCache::release_once_all_uploaded`]).
///
/// Returns the id, and whether this call uploaded: only then may the caller
/// release. Released on a frame that uploaded nothing, a hot reload's fresh
/// pixels would go before `reupload_modified_textures` could rebuild from
/// them -- the skybox's reload test caught exactly that.
fn poll_and_upload(
    entry: &mut CachedTexture,
    path: &str,
    data: bool,
    asset_server: &bevy_asset::AssetServer,
    textures: &mut bevy_asset::Assets<TextureAsset>,
    registry: &mut GpuTextureRegistry,
) -> (Option<u64>, bool) {
    let mut uploaded = false;
    if let bsengine_asset::Polled::Failed(e) = entry.slot.poll(asset_server, textures) {
        tracing::warn!("[texture] '{path}' failed to load: {e}");
    }
    if entry.id.is_none() {
        if let Some(tex) = textures.get(entry.slot.handle()) {
            if tex.pixels_released {
                if !entry.reloading {
                    // By the path the server loaded this handle by -- its
                    // project path (`assets/x.png`) -- not by `path`, the
                    // engine form this cache is keyed by: reloading a
                    // spelling the server never loaded is a silent no-op,
                    // and the second use waited forever for pixels that
                    // were never read again.
                    match asset_server.get_path(entry.slot.handle().id()) {
                        Some(loaded_as) => asset_server.reload(loaded_as.into_owned()),
                        None => {
                            asset_server.reload(bsengine_asset::asset_key_or_raw(&entry.source))
                        }
                    }
                    entry.reloading = true;
                }
            } else {
                entry.id = Some(registry.load_with(
                    tex.width,
                    tex.height,
                    &tex.data,
                    for_use(tex.settings, data),
                ));
                entry.mean = mean_linear_color(tex, for_use(tex.settings, data).srgb);
                entry.reloading = false;
                uploaded = true;
            }
        }
    }
    (entry.id, uploaded)
}

/// Re-uploads a cached texture whose asset was modified -- a saved edit to
/// the image, or to the import settings in the sidecar beside it -- under
/// the id every `Material` already holds.
///
/// Until this existed a material texture was uploaded once and never again:
/// the asset watcher reloaded the file into `Assets<TextureAsset>`, the
/// `Modified` event fired, and nothing listened, so the GPU copy stayed as it
/// was while the skybox (which had its own handler) and glTF meshes (theirs)
/// updated. The sidecar path makes the gap visible in a way a pixel edit did
/// not: toggling `srgb` in a `.meta` is *only* an upload change.
pub fn reupload_modified_textures(
    mut events: bevy_ecs::prelude::MessageReader<bevy_asset::AssetEvent<TextureAsset>>,
    mut cache: ResMut<TextureCache>,
    mut textures: ResMut<bevy_asset::Assets<TextureAsset>>,
    mut registry: Option<ResMut<GpuTextureRegistry>>,
) {
    for event in events.read() {
        let bevy_asset::AssetEvent::Modified { id } = event else {
            continue;
        };
        let Some(registry) = registry.as_mut() else {
            continue;
        };
        let colour = cache.by_path.iter().map(|(p, e)| (p, e, false));
        let data = cache.by_path_data.iter().map(|(p, e)| (p, e, true));
        // Released after every copy is rebuilt, not after each: the copies of
        // an image used as colour and as data share the asset, and the second
        // would find nothing to rebuild from (and keep the pre-edit pixels).
        let mut rebuilt: Vec<(String, bool, Option<Vec3>)> = Vec::new();
        for (path, entry, as_data) in colour.chain(data) {
            if entry.slot.handle().id() != *id {
                continue;
            }
            let (Some(gpu_id), Some(tex)) = (entry.id, textures.get(entry.slot.handle())) else {
                continue;
            };
            // Releasing the pixels below is itself a modification of the
            // asset, and the event for it arrives here a frame later: there
            // is nothing to upload from it, and the GPU copy is current.
            if tex.pixels_released {
                continue;
            }
            if !registry.replace_with(
                gpu_id,
                tex.width,
                tex.height,
                &tex.data,
                for_use(tex.settings, as_data),
            ) {
                tracing::warn!(
                    "[texture] '{path}' was modified but its GPU texture {gpu_id} is no longer \
                     registered; whatever samples it keeps the pre-edit pixels"
                );
            }
            // The edit's colour, for realtime GI: a layer repainted from
            // grass to sand would otherwise keep bouncing green.
            let mean = mean_linear_color(tex, for_use(tex.settings, as_data).srgb);
            rebuilt.push((path.clone(), as_data, mean));
        }
        for (path, as_data, mean) in rebuilt {
            let map = if as_data {
                &mut cache.by_path_data
            } else {
                &mut cache.by_path
            };
            if let Some(entry) = map.get_mut(&path) {
                entry.mean = mean;
            }
            cache.release_once_all_uploaded(&path, &mut textures);
        }
    }
}

/// Drops an uploaded texture's pixels from `Assets` when its sidecar says
/// to (`TextureImportSettings::release_pixels`) -- the CPU copy Unity frees
/// unless "Read/Write Enabled" is on. The asset keeps its size, settings
/// and handle, so hot reload still reaches it; the file's next load brings
/// fresh pixels for one more upload, after which they are released again.
fn release_if_asked(
    textures: &mut bevy_asset::Assets<TextureAsset>,
    handle: &bevy_asset::Handle<TextureAsset>,
    path: &str,
) {
    let wants_release = textures
        .get(handle)
        .is_some_and(|t| t.settings.release_pixels && !t.pixels_released);
    if !wants_release {
        return;
    }
    if let Some(mut tex) = textures.get_mut(handle) {
        tex.release_pixels();
        tracing::debug!("[texture] '{path}' is on the GPU; its pixels are released from RAM");
    }
}

/// The largest on-screen extent, in pixels, of a sphere of `radius` at
/// `distance` from a camera whose vertical field of view has `tan_half_fov`
/// and whose viewport is `screen_height` pixels tall. Infinite when the
/// camera is inside the sphere.
///
/// The number a texture's wanted level is read from, once divided by how
/// many times the mesh lays the texture across itself
/// (`GpuMeshRegistry::get_uv_extent`): drawn across this many pixels per
/// repeat, a level with this many texels has one per pixel and more are
/// not visible.
fn projected_pixels(radius: f32, distance: f32, tan_half_fov: f32, screen_height: f32) -> f32 {
    let clear = distance - radius;
    if clear <= 0.0 {
        return f32::INFINITY;
    }
    radius * screen_height / (clear * tan_half_fov)
}

/// Moves one streamed texture one mip level towards what the screen asks
/// for, every frame.
///
/// A texture whose sidecar says `streaming: true` uploads with only its
/// small levels resident (`GpuTextureRegistry::load_with`), so a scene full
/// of them draws on the first frame at a fraction of the memory and the
/// upload time. This is the other half. Each frame it measures, for every
/// entity drawing a streamed texture, how many pixels tall that entity's
/// bounding sphere is from the camera, records the largest per texture as
/// its want (`GpuTextureRegistry::set_wants`), and lets the registry take
/// one step (`step_streaming`): a level in for the texture furthest below
/// its want, or a level out for one holding more than it wants or when the
/// project's budget is exceeded. This is the shape Unity's mipmap streaming
/// and Unreal's texture pool share: a wanted mip per texture from its
/// screen size, a memory budget that overrides it, one change at a time.
///
/// One level per frame rather than every pending level because each change
/// is a texture allocation plus a re-upload on the queue, and the scenes
/// this is for have many textures arriving together; spreading them is
/// what keeps the frame that follows a scene load from stalling.
///
/// Without a camera or a screen size -- a headless test, the frame before
/// the window reports its size -- nothing can be measured, and every
/// streamed texture is wanted whole, as it was before wants existed. A
/// streamed texture no mesh draws (a UI image, a particle sheet) is wanted
/// whole for the same reason. While the editor is stopped its orbit camera
/// is the one looking, as it is for culling.
#[allow(clippy::too_many_arguments)]
pub fn stream_textures(
    registry: Option<ResMut<GpuTextureRegistry>>,
    meshes: Option<Res<GpuMeshRegistry>>,
    settings: Option<Res<TextureStreamingSettings>>,
    screen: Option<Res<ScreenSize>>,
    inspector: Option<Res<InspectorState>>,
    cameras: Query<(&Camera, &Transform, Option<&GlobalTransform>)>,
    users: Query<(
        &MeshRenderer,
        &Transform,
        Option<&GlobalTransform>,
        &Material,
    )>,
) {
    let Some(mut registry) = registry else {
        return;
    };
    // Levels read off the frame thread since last frame land first, so the
    // step below sees the residency they made and never asks for them twice.
    let landed = registry.poll_reads();
    if !landed.is_empty() {
        tracing::debug!(
            "[texture] {} streamed level(s) arrived from disk",
            landed.len()
        );
    }
    let settings = settings.map(|s| *s).unwrap_or_default();
    let budget = (settings.budget_bytes > 0).then_some(settings.budget_bytes);

    let mut wants: HashMap<u64, f32> = HashMap::new();
    let eye = camera_eye(inspector.as_deref(), &cameras);
    if let (Some((cam_pos, tan_half_fov)), Some(screen)) = (eye, screen) {
        let screen_height = screen.height as f32;
        for (mr, t, gt, material) in users.iter() {
            let Some(id) = material.texture_id else {
                continue;
            };
            if !registry.is_streaming(id) {
                continue;
            }
            let model = gt.map(|g| g.to_matrix()).unwrap_or_else(|| t.to_matrix());
            let max_scale = model
                .x_axis
                .truncate()
                .length()
                .max(model.y_axis.truncate().length())
                .max(model.z_axis.truncate().length());
            // The mesh's own sphere and UV extent when it is registered;
            // otherwise the unit sphere laid over once, which is what the
            // primitives and any mesh not yet on the GPU are taken to be.
            // Erring large wants a larger level, never a blurrier one.
            let (local_center, local_radius, uv_extent) = meshes
                .as_deref()
                .and_then(|m| {
                    let (center, radius) = m.get_bounds(mr.mesh_id)?;
                    Some((center, radius, m.get_uv_extent(mr.mesh_id)?))
                })
                .unwrap_or((Vec3::ZERO, 1.0, 1.0));
            let center = (model * local_center.extend(1.0)).truncate();
            let radius = local_radius * max_scale;
            // Per repeat of the texture: a mesh that tiles it four times
            // shows each repeat a quarter as large and wants two levels
            // less; one that samples a quarter of an atlas shows that
            // quarter four times as large and wants two levels more. What
            // Unity's texel density and Unreal's TexelFactor feed in.
            let pixels = projected_pixels(
                radius,
                (center - cam_pos).length(),
                tan_half_fov,
                screen_height,
            ) / uv_extent;
            let want = wants.entry(id).or_insert(0.0);
            *want = want.max(pixels);
        }
    }
    registry.set_wants(&wants, settings.mip_bias);
    registry.step_streaming(budget);
    bsengine_rhi_wgpu::profiler::record_streaming(
        registry.streamed_resident_bytes(),
        settings.budget_bytes,
        registry.textures_below_wanted(),
    );
}

/// Where the frame is looked at from and how wide: `(position, tan(fov/2))`.
/// The editor's orbit camera while the editor is stopped, otherwise the
/// first `Camera` entity; `None` without either.
fn camera_eye(
    inspector: Option<&InspectorState>,
    cameras: &Query<(&Camera, &Transform, Option<&GlobalTransform>)>,
) -> Option<(Vec3, f32)> {
    if let Some(insp) = inspector {
        if insp.editor_mode && insp.play_state == EditorPlayState::Stopped {
            // A perspective projection's [1][1] is 1 / tan(fov_y / 2).
            let m11 = insp.editor_proj[1][1];
            if m11.is_finite() && m11 > 0.0 {
                return Some((Vec3::from(insp.editor_cam_pos), 1.0 / m11));
            }
        }
    }
    let (cam, t, gt) = cameras.iter().next()?;
    let pos = gt
        .map(|g| g.to_matrix().w_axis.truncate())
        .unwrap_or(t.position.0);
    Some((pos, (cam.fov_y_degrees.to_radians() * 0.5).tan()))
}

/// What a draw is lit from, given its `Lightmap` component and the cache.
///
/// `None` for no component, an unset path, and a path whose texture has not
/// finished uploading -- the last on purpose: a lightmap that is still loading
/// (or never will) shades the entity as it shaded before it had one, rather
/// than leaving it dark until the file arrives.
pub(crate) fn lightmap_params(
    lightmap: Option<&bsengine_core::Lightmap>,
    cache: Option<&TextureCache>,
) -> Option<bsengine_rhi_wgpu::LightmapParams> {
    let lightmap = lightmap.filter(|l| l.is_set())?;
    let cache = cache?;
    let texture_id = cache.id_for(&lightmap.texture_path)?;
    Some(bsengine_rhi_wgpu::LightmapParams {
        texture_id,
        // The data copy (linear, like the bake writes it): a direction
        // decoded as sRGB would point every texel's light the wrong way.
        direction_id: (!lightmap.direction_path.is_empty())
            .then(|| cache.id_for_data(&lightmap.direction_path))
            .flatten(),
        scale_offset: lightmap.scale_offset,
    })
}

/// Requests, polls and uploads the textures entities are waiting for, then
/// writes the resulting id onto their `Material`.
///
/// An entity keeps its `TexturePath` afterwards -- it is the record of what was
/// asked for, and the editor writes it back out when saving. The work is not
/// repeated because a `Material` that already has an id is skipped.
#[allow(clippy::too_many_arguments)] // Bevy system params
pub fn resolve_texture_paths(
    mut cache: ResMut<TextureCache>,
    mut wanting: Query<(Option<&TexturePath>, &mut Material)>,
    ui_state: Option<Res<bsengine_core::UiState>>,
    spot_lights: Query<&bsengine_core::SpotLight>,
    point_lights: Query<&bsengine_core::PointLight>,
    decals: Query<&bsengine_core::Decal>,
    lightmaps: Query<&bsengine_core::Lightmap>,
    asset_server: Res<bevy_asset::AssetServer>,
    mut textures: ResMut<bevy_asset::Assets<TextureAsset>>,
    registry: Option<ResMut<GpuTextureRegistry>>,
) {
    let Some(mut registry) = registry else {
        // No GPU registry yet (headless startup, or the surface has not
        // arrived). Nothing is dropped; the requests are simply still pending.
        return;
    };

    // A material's other maps: the normal and ORM maps as data, the emissive
    // map as colour. Gathered from the same query as the albedo -- a second
    // query reading `Material` would conflict with this one writing it -- and
    // requested below, after the albedo.
    let mut data_maps: Vec<String> = Vec::new();
    let mut colour_maps: Vec<String> = Vec::new();
    for (wanted, mut material) in wanting.iter_mut() {
        for map in [&material.normal_map, &material.orm_map] {
            if !map.is_empty() {
                data_maps.push(map.clone());
            }
        }
        if !material.emissive_map.is_empty() {
            colour_maps.push(material.emissive_map.clone());
        }
        let Some(wanted) = wanted else {
            continue;
        };
        if material.texture_id.is_some() {
            continue;
        }
        let id = cache.upload(
            wanted.0.as_str(),
            &asset_server,
            &mut textures,
            &mut registry,
        );
        if let Some(id) = id {
            material.texture_id = Some(id);
        }
    }

    // UI images want the same thing an entity does -- a path on the GPU -- but
    // they are not entities and have no `Material` to write an id onto, so the
    // query above never sees them. Without this a `UiWidget::Image` names a
    // texture that is never requested, which is one of the two reasons that
    // widget drew nothing at all.
    if let Some(ui) = ui_state {
        for widget in &ui.widgets {
            if let bsengine_core::UiWidget::Image { texture_path, .. } = widget {
                if !texture_path.is_empty() {
                    cache.upload(texture_path, &asset_server, &mut textures, &mut registry);
                }
            }
        }
    }

    // Light cookies and decals name textures the same way, and are looked up
    // by path when the frame is built (`TextureCache::id_for`), so they too
    // need someone to *request* the path. Decals had nobody: their texture
    // appeared only when a material happened to share its path, and a decal
    // with an image of its own drew nothing. Point lights' cookies then
    // repeated it: they were added to the frame but not to this list, and
    // their tests set the texture into the cache by hand.
    let named = spot_lights
        .iter()
        .map(|sl| sl.cookie.as_str())
        .chain(point_lights.iter().map(|pl| pl.cookie.as_str()))
        .chain(
            decals
                .iter()
                .flat_map(|d| [d.texture_path.as_str(), d.normal_map_path.as_str()]),
        )
        // Lightmaps are looked up by path when the frame is built, like decals,
        // so they too need someone to request the path. Two of the earlier
        // path-named fields (decals', then point lights' cookies) shipped
        // without this and drew nothing.
        .chain(lightmaps.iter().map(|l| l.texture_path.as_str()));
    for path in named {
        if !path.is_empty() {
            cache.upload(path, &asset_server, &mut textures, &mut registry);
        }
    }

    // Normal maps, as data: looked up by path when the frame is built
    // (`id_for_data`), so requested here like the paths above -- the step
    // decals and point cookies each shipped without once.
    for path in &data_maps {
        cache.upload_data(path, &asset_server, &mut textures, &mut registry);
    }
    // A directional lightmap's directions, data like the maps above.
    for lightmap in lightmaps.iter() {
        if !lightmap.direction_path.is_empty() {
            cache.upload_data(
                &lightmap.direction_path,
                &asset_server,
                &mut textures,
                &mut registry,
            );
        }
    }
    for path in &colour_maps {
        cache.upload(path, &asset_server, &mut textures, &mut registry);
    }
    // Images already on the GPU whose locale changed: nobody asks for them
    // again (a material with an id is skipped above), so the switch is
    // polled here, for every path.
    cache.poll_switches(&asset_server, &mut textures, &mut registry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsengine_app::new_app;

    /// A real headless device, and the registry built on it.
    ///
    /// `WgpuRHIPlugin` only builds a `GpuTextureRegistry` next to a swapchain
    /// surface, which needs a window -- the same reason `bsengine-gltf`'s tests
    /// construct theirs by hand. Without one, `resolve_texture_paths` takes its
    /// early return and every test here would pass by doing nothing.
    fn with_gpu(app: &mut bevy_app::App) {
        let surface = pollster::block_on(bsengine_rhi_wgpu::surface::WgpuSurface::new_offscreen(
            16, 16, false,
        ))
        .expect("these tests need an adapter; a skip here would look like a pass");
        app.insert_resource(GpuMeshRegistry::new(surface.device_arc()));
        app.insert_resource(GpuTextureRegistry::new(
            surface.device_arc(),
            surface.queue_arc(),
        ));
    }

    /// An octahedron of radius 1 -- the same bounding sphere the unit-sphere
    /// fallback assumes, so a test that registers it changes only the UV
    /// extent -- with its UVs spanning `0..uv_extent`.
    fn octahedron(uv_extent: f32) -> (Vec<bsengine_rhi_wgpu::Vertex>, Vec<u32>) {
        let positions = [
            [1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
        ];
        let vertices = positions
            .iter()
            .enumerate()
            .map(|(i, p)| bsengine_rhi_wgpu::Vertex {
                position: *p,
                color: [1.0; 3],
                normal: *p,
                uv: [
                    if i % 2 == 0 { uv_extent } else { 0.0 },
                    if i < 3 { uv_extent } else { 0.0 },
                ],
                uv2: [0.0, 0.0],
                tangent: [0.0; 4],
            })
            .collect();
        (vertices, vec![0, 2, 4, 1, 3, 5])
    }

    fn test_app() -> bevy_app::App {
        let mut app = new_app();
        // The project `REAL_TEXTURE` lives in, so that path is inside it.
        app.insert_resource(bsengine_core::ProjectDir(FIXTURE_PROJECT.into()));
        app.add_plugins(bsengine_asset::AssetPlugin);
        with_gpu(&mut app);
        app.init_resource::<TextureCache>();
        app.add_systems(
            bevy_app::Update,
            (
                resolve_texture_paths,
                reupload_modified_textures,
                stream_textures,
            ),
        );
        app
    }

    /// A streamed file texture reaches the GPU small and then grows a level
    /// a frame until it is whole -- counted in frames, so a system that
    /// raised everything at once, or nothing, both fail. The 256x256
    /// checker starts at 64x64 (two levels waiting), so it takes exactly two
    /// updates after the upload to become whole.
    #[test]
    fn a_streamed_texture_grows_one_level_per_frame_until_whole() {
        use bsengine_core::TextureImportSettings;

        let mut app = test_app();
        app.world_mut()
            .spawn((Material::default(), TexturePath(REAL_TEXTURE.into())));
        for _ in 0..60 {
            app.update();
        }
        let gpu_id = app
            .world()
            .resource::<TextureCache>()
            .id_for(REAL_TEXTURE)
            .expect("premise: the texture uploaded");
        let handle = app.world().resource::<TextureCache>().by_path[REAL_TEXTURE]
            .slot
            .handle()
            .clone();
        assert!(
            !app.world()
                .resource::<GpuTextureRegistry>()
                .is_streaming(gpu_id),
            "premise: without a sidecar the texture is not streamed"
        );

        // A sidecar edit turning streaming on, as the watcher delivers it:
        // the same handle, modified, and re-uploaded by the reload system.
        // The pixels are replaced with a 256x256 image at the same time so
        // the number of levels waiting (two) does not depend on the size of
        // the file on disk.
        {
            let mut textures = app
                .world_mut()
                .resource_mut::<bevy_asset::Assets<TextureAsset>>();
            let mut tex = textures.get_mut(&handle).expect("the asset is loaded");
            tex.width = 256;
            tex.height = 256;
            tex.data = vec![90u8; 256 * 256 * 4];
            // What a reload produces: fresh pixels, not yet released. Without
            // this the upload above has released the asset (the default) and
            // the re-upload rightly skips a modification with nothing in it.
            tex.pixels_released = false;
            tex.settings = TextureImportSettings {
                streaming: true,
                ..Default::default()
            };
        }
        // Sampled after every update. The event is read the frame after it
        // is written, and within that frame the reupload and the streaming
        // system are unordered, so the first streamed sample is 2 or 1
        // depending on which ran first; from there it must step down by
        // exactly one per frame. A system that raised every pending level
        // at once would show 0 as its first sample; one that never raised
        // would stay at 2.
        let mut residency_per_frame = Vec::new();
        for _ in 0..6 {
            app.update();
            let registry = app.world().resource::<GpuTextureRegistry>();
            residency_per_frame.push(registry.residency(gpu_id).map(|r| r.0));
        }
        let streamed: Vec<u32> = residency_per_frame.iter().flatten().copied().collect();
        let first = *streamed
            .first()
            .expect("the modified settings must reach the GPU");
        assert!(
            first >= 1,
            "the first streamed frame must still have a level waiting; got {residency_per_frame:?}"
        );
        let expected: Vec<u32> = (0..=first).rev().collect();
        assert_eq!(
            &streamed[..expected.len()],
            &expected[..],
            "one level per frame down to 0; got {residency_per_frame:?}"
        );
        assert!(
            streamed[expected.len()..].iter().all(|r| *r == 0),
            "and it stays whole; got {residency_per_frame:?}"
        );
        assert_eq!(
            app.world()
                .resource::<GpuTextureRegistry>()
                .get_gpu_footprint(gpu_id)
                .map(|f| (f.0, f.1)),
            Some((256, 256)),
            "and it ends whole"
        );
    }

    /// Makes the uploaded checker a 256x256 streamed texture through the
    /// reload path, as `a_streamed_texture_grows_one_level_per_frame_until_whole`
    /// does, and returns its GPU id. Two levels wait above the 64 it starts
    /// with.
    fn restream_as_256(app: &mut bevy_app::App) -> u64 {
        use bsengine_core::TextureImportSettings;
        let gpu_id = app
            .world()
            .resource::<TextureCache>()
            .id_for(REAL_TEXTURE)
            .expect("premise: the texture uploaded");
        let handle = app.world().resource::<TextureCache>().by_path[REAL_TEXTURE]
            .slot
            .handle()
            .clone();
        let mut textures = app
            .world_mut()
            .resource_mut::<bevy_asset::Assets<TextureAsset>>();
        let mut tex = textures.get_mut(&handle).expect("the asset is loaded");
        tex.width = 256;
        tex.height = 256;
        tex.data = vec![90u8; 256 * 256 * 4];
        // As a reload leaves the asset: fresh pixels, not yet released.
        tex.pixels_released = false;
        tex.settings = TextureImportSettings {
            streaming: true,
            ..Default::default()
        };
        gpu_id
    }

    /// The camera decides how far a streamed texture goes, and the budget
    /// overrides the camera. A unit sphere 33 units from a 60-degree camera
    /// on a 720-tall screen is 39 pixels across, so its texture wants the
    /// 64 level it already holds and **stays there** -- the assertion a
    /// streamer that raised everything to full (stage 1) fails. Brought to
    /// 3 units it is 620 pixels and the texture goes whole, a level a
    /// frame; sent to 200 units it is 6 pixels and the texture gives levels
    /// back down to the slack below the 8 level. A budget of one byte then
    /// drives it to its 1x1 level however close the camera is, and a mip
    /// bias of 2 with no budget lets it back up to two levels short.
    #[test]
    fn residency_follows_the_cameras_distance_and_the_budget() {
        use bsengine_core::{Camera, ScreenSize, TextureStreamingSettings};

        let mut app = test_app();
        // Where the camera is comes from its GlobalTransform, as in a game,
        // so the camera has to move the way a game moves it: Transform in
        // Update, propagated in PostUpdate. Before the GlobalTransform was a
        // required component this camera had none and streaming read its
        // Transform directly -- a path no shipped camera took, since the scene
        // loader always gave them one.
        app.add_systems(
            bevy_app::PostUpdate,
            bsengine_core::propagate_global_transforms,
        );
        app.insert_resource(ScreenSize {
            width: 1280,
            height: 720,
        });
        let camera = app
            .world_mut()
            .spawn((
                Camera::default(),
                Transform {
                    position: Vec3::new(0.0, 0.0, 33.0).into(),
                    ..Default::default()
                },
            ))
            .id();
        // A mesh no registry knows: the unit sphere stands in for it.
        app.world_mut().spawn((
            MeshRenderer { mesh_id: 4242 },
            Transform::default(),
            Material::default(),
            TexturePath(REAL_TEXTURE.into()),
        ));
        for _ in 0..60 {
            app.update();
        }
        let gpu_id = restream_as_256(&mut app);
        let residency = |app: &bevy_app::App| {
            app.world()
                .resource::<GpuTextureRegistry>()
                .residency(gpu_id)
                .map(|r| r.0)
        };
        let wanted =
            |app: &bevy_app::App| app.world().resource::<GpuTextureRegistry>().wanted(gpu_id);
        let move_camera = |app: &mut bevy_app::App, z: f32| {
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .position
                .0 = Vec3::new(0.0, 0.0, z);
        };

        let far: Vec<Option<u32>> = (0..6)
            .map(|_| {
                app.update();
                residency(&app)
            })
            .collect();
        assert_eq!(wanted(&app), Some(2), "39 px wants the 64 level");
        // The first sample may predate the re-upload (the modified event is
        // read the frame after it is written), as in the growth test above;
        // every streamed sample must be the 64 level.
        let streamed: Vec<u32> = far.iter().flatten().copied().collect();
        assert!(
            streamed.len() >= 4 && streamed.iter().all(|r| *r == 2),
            "at 33 units the texture must hold the 64 level and no more: {far:?}"
        );

        move_camera(&mut app, 3.0);
        let near: Vec<Option<u32>> = (0..5)
            .map(|_| {
                app.update();
                residency(&app)
            })
            .collect();
        assert_eq!(wanted(&app), Some(0), "620 px wants everything");
        // The first frame still sees the camera where PostUpdate last put it
        // -- streaming runs in Update -- and then it climbs a level a frame.
        assert_eq!(
            near,
            vec![Some(2), Some(1), Some(0), Some(0), Some(0)],
            "one level a frame up to whole, then rest"
        );

        move_camera(&mut app, 200.0);
        let away: Vec<Option<u32>> = (0..8)
            .map(|_| {
                app.update();
                residency(&app)
            })
            .collect();
        assert_eq!(wanted(&app), Some(5), "6 px wants the 8 level");
        // Again a frame late, for the same reason as `near`.
        assert_eq!(
            away,
            vec![
                Some(0),
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(4),
                Some(4),
                Some(4)
            ],
            "one level a frame down to the slack below the want"
        );

        // A budget of one byte: over it however little is resident, so the
        // levels go until only the 1x1 is left, and a close camera cannot
        // bring any back.
        app.insert_resource(TextureStreamingSettings {
            budget_bytes: 1,
            mip_bias: 0,
        });
        move_camera(&mut app, 3.0);
        for _ in 0..8 {
            app.update();
        }
        assert_eq!(wanted(&app), Some(0));
        assert_eq!(
            residency(&app),
            Some(8),
            "the budget holds the texture at its smallest level"
        );

        // No budget, a bias of two levels: the close camera asks for level
        // 0 and gets level 2 -- 64 -- and no more.
        app.insert_resource(TextureStreamingSettings {
            budget_bytes: 0,
            mip_bias: 2,
        });
        for _ in 0..10 {
            app.update();
        }
        assert_eq!(wanted(&app), Some(2));
        assert_eq!(
            residency(&app),
            Some(2),
            "raised back up to the biased want"
        );
    }

    /// How the mesh lays the texture over itself decides the want along
    /// with the distance: the same octahedron at the same 33 units that
    /// wants the 64 level when its UVs span the texture once wants the 16
    /// level (two smaller) when they tile it four times, and the whole 256
    /// (two larger) when they sample a quarter of it. The bounding sphere
    /// is the unit sphere in every case, so nothing but the UV extent
    /// moves the answer -- a streamer that ignored it would want 64 in all
    /// three.
    #[test]
    fn a_meshs_uv_extent_scales_the_level_it_wants() {
        use bsengine_core::{Camera, ScreenSize};

        let mut app = test_app();
        app.insert_resource(ScreenSize {
            width: 1280,
            height: 720,
        });
        app.world_mut().spawn((
            Camera::default(),
            Transform {
                position: Vec3::new(0.0, 0.0, 33.0).into(),
                ..Default::default()
            },
        ));
        let (once, tiled, atlas) = {
            let mut meshes = app.world_mut().resource_mut::<GpuMeshRegistry>();
            let (v, i) = octahedron(1.0);
            let once = meshes.register(&v, &i);
            let (v, i) = octahedron(4.0);
            let tiled = meshes.register(&v, &i);
            let (v, i) = octahedron(0.25);
            let atlas = meshes.register(&v, &i);
            assert_eq!(meshes.get_uv_extent(tiled), Some(4.0), "premise");
            assert_eq!(meshes.get_uv_extent(atlas), Some(0.25), "premise");
            let (_, radius) = meshes.get_bounds(once).unwrap();
            assert!((radius - 1.0).abs() < 1e-6, "premise: the unit sphere");
            (once, tiled, atlas)
        };
        let entity = app
            .world_mut()
            .spawn((
                MeshRenderer { mesh_id: once },
                Transform::default(),
                Material::default(),
                TexturePath(REAL_TEXTURE.into()),
            ))
            .id();
        for _ in 0..60 {
            app.update();
        }
        let gpu_id = restream_as_256(&mut app);
        let wanted =
            |app: &bevy_app::App| app.world().resource::<GpuTextureRegistry>().wanted(gpu_id);
        let use_mesh = |app: &mut bevy_app::App, mesh_id: u64| {
            app.world_mut()
                .get_mut::<MeshRenderer>(entity)
                .unwrap()
                .mesh_id = mesh_id;
        };

        for _ in 0..3 {
            app.update();
        }
        assert_eq!(wanted(&app), Some(2), "laid once at 39 px: the 64 level");

        use_mesh(&mut app, tiled);
        app.update();
        assert_eq!(
            wanted(&app),
            Some(4),
            "tiled four times, each repeat is 10 px: the 16 level"
        );

        use_mesh(&mut app, atlas);
        app.update();
        assert_eq!(
            wanted(&app),
            Some(0),
            "a quarter of an atlas drawn 156 px tall: the whole texture"
        );
    }

    /// The pixels leave `Assets` once the texture is on the GPU -- by
    /// default, as Unity's Read/Write Enabled is off by default -- and only
    /// then: the asset keeps its size and handle, and the modification the
    /// release itself is does not re-upload nothing. A sidecar saying
    /// `release_pixels: false` keeps them, with the fresh pixels reaching
    /// the GPU first; and a later edit with the setting back on is uploaded
    /// and released again.
    /// Each texel decoded, then averaged: black and sRGB 188 (linear 0.503)
    /// average to 0.251 -- averaging the bytes first would give sRGB 94,
    /// linear 0.112, a surface drawn twice as dark as GI would bounce it. A
    /// linear (data) upload is the bytes as they are.
    #[test]
    fn the_mean_colour_decodes_each_texel_before_averaging() {
        let tex = TextureAsset {
            width: 2,
            height: 1,
            data: vec![0, 0, 0, 255, 188, 188, 188, 255],
            settings: Default::default(),
            pixels_released: false,
        };
        let srgb = mean_linear_color(&tex, true).unwrap();
        assert!((srgb.x - 0.2515).abs() < 1e-3, "{srgb}");
        let linear = mean_linear_color(&tex, false).unwrap();
        assert!((linear.x - 188.0 / 510.0).abs() < 1e-6, "{linear}");
        // Wider than the 256-texel grid: still every channel of every
        // sampled texel, and the samples spread over the whole image -- a
        // grid confined to its left half would read 0 here.
        let wide = TextureAsset {
            width: 1000,
            height: 1,
            data: (0..1000u32)
                .flat_map(|x| {
                    if x < 500 {
                        [0, 0, 0, 255]
                    } else {
                        [255, 255, 255, 255]
                    }
                })
                .collect(),
            settings: Default::default(),
            pixels_released: false,
        };
        let m = mean_linear_color(&wide, false).unwrap();
        assert!((m.x - 0.5).abs() < 0.01, "{m}");
        let empty = TextureAsset {
            data: Vec::new(),
            pixels_released: true,
            ..tex
        };
        assert_eq!(mean_linear_color(&empty, true), None);
    }

    /// Realtime GI bounces a material as the mesh shader draws it, averaged:
    /// its base colour times its texture's mean, its emissive times its
    /// emissive map's. Before, a textured material bounced its factor alone
    /// -- here (0.5, 1, 1) instead of (0.5, 0.503, 0) -- and a half-black
    /// emissive map glowed as if it were white all over.
    ///
    /// And where a tracer can sample them, the row names the texture and the
    /// emissive map with the factors their texels multiply: the material's
    /// own, without the means.
    #[test]
    fn realtime_gi_takes_a_materials_texture_and_emissive_map_into_account() {
        let dir = std::env::temp_dir().join(format!("bse_render_gi_mat_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 188, 0, 255]))
            .save(dir.join("assets/albedo.png"))
            .unwrap();
        image::RgbaImage::from_fn(2, 1, |x, _| {
            image::Rgba(if x == 0 {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            })
        })
        .save(dir.join("assets/glow.png"))
        .unwrap();
        let dir = dir.to_string_lossy().replace('\\', "/");

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(dir.clone()));
        app.add_plugins(bsengine_asset::AssetPlugin);
        with_gpu(&mut app);
        app.init_resource::<TextureCache>();
        app.add_systems(bevy_app::Update, resolve_texture_paths);
        let e = app
            .world_mut()
            .spawn((
                MeshRenderer { mesh_id: 7 },
                Transform::default(),
                Material {
                    base_color: Vec3::new(0.5, 1.0, 1.0).into(),
                    emissive: Vec3::new(2.0, 4.0, 6.0).into(),
                    emissive_map: format!("{dir}/assets/glow.png"),
                    ..Default::default()
                },
                TexturePath(format!("{dir}/assets/albedo.png")),
            ))
            .id();
        for _ in 0..60 {
            app.update();
        }
        let material = app.world().get::<Material>(e).unwrap();
        let texture = material.texture_id.expect("premise: the texture resolved");
        let map = app
            .world()
            .resource::<TextureCache>()
            .id_for(&material.emissive_map)
            .expect("premise: the emissive map uploaded");

        let rows = crate::gi_scene::dynamic_rows(app.world_mut());
        assert_eq!(rows.len(), 1);
        let (albedo, emissive) = (rows[0].albedo, rows[0].emissive);
        assert!(
            (albedo - Vec3::new(0.5, 0.5029, 0.0)).abs().max_element() < 1e-3,
            "albedo {albedo}"
        );
        assert!(
            (emissive - Vec3::new(1.0, 2.0, 3.0)).abs().max_element() < 1e-3,
            "emissive {emissive}"
        );
        assert_eq!(
            rows[0].texture,
            Some((
                bsengine_rhi_wgpu::realtime_gi::GiAlbedoSource::Texture(texture),
                Vec3::new(0.5, 1.0, 1.0)
            ))
        );
        assert_eq!(
            rows[0].emissive_map,
            Some((map, Vec3::new(2.0, 4.0, 6.0))),
            "the map, times the material's emissive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The mean colour outlives the pixels it was taken from -- released
    /// after the upload, by default -- and follows an edit: realtime GI asks
    /// for it every frame, long after either.
    #[test]
    fn the_mean_colour_survives_the_release_and_follows_an_edit() {
        let mut app = test_app();
        app.world_mut()
            .spawn((Material::default(), TexturePath(REAL_TEXTURE.into())));
        for _ in 0..60 {
            app.update();
        }
        let cache = app.world().resource::<TextureCache>();
        let gpu_id = cache
            .id_for(REAL_TEXTURE)
            .expect("premise: the texture uploaded");
        let handle = cache.by_path[REAL_TEXTURE].slot.handle().clone();
        let released = |app: &bevy_app::App| {
            app.world()
                .resource::<bevy_asset::Assets<TextureAsset>>()
                .get(&handle)
                .expect("the asset is loaded")
                .pixels_released
        };
        assert!(released(&app), "premise: the pixels are gone");
        let before = cache
            .mean_color_of(gpu_id)
            .expect("the mean was taken before they went");
        assert_eq!(
            cache.mean_color_of(gpu_id + 1000),
            None,
            "an id it never uploaded"
        );

        // An edit, as the watcher delivers it: sRGB 188 everywhere.
        {
            let mut textures = app
                .world_mut()
                .resource_mut::<bevy_asset::Assets<TextureAsset>>();
            let mut tex = textures.get_mut(&handle).unwrap();
            tex.width = 4;
            tex.height = 4;
            tex.data = [188u8, 188, 188, 255].repeat(16);
            tex.pixels_released = false;
        }
        for _ in 0..4 {
            app.update();
        }
        assert!(
            released(&app),
            "premise: released again after the re-upload"
        );
        let after = app
            .world()
            .resource::<TextureCache>()
            .mean_color_of(gpu_id)
            .unwrap();
        assert!(
            (after - Vec3::splat(0.5029)).abs().max_element() < 1e-3,
            "the edit's colour, not the file's ({before})"
        );
        assert!(
            (after - before).abs().max_element() > 0.01,
            "premise: the file is not that grey already ({before})"
        );
    }

    #[test]
    fn release_pixels_drops_the_cpu_copy_once_the_texture_is_on_the_gpu() {
        use bsengine_core::TextureImportSettings;

        let mut app = test_app();
        app.world_mut()
            .spawn((Material::default(), TexturePath(REAL_TEXTURE.into())));
        for _ in 0..60 {
            app.update();
        }
        let gpu_id = app
            .world()
            .resource::<TextureCache>()
            .id_for(REAL_TEXTURE)
            .expect("premise: the texture uploaded");
        let handle = app.world().resource::<TextureCache>().by_path[REAL_TEXTURE]
            .slot
            .handle()
            .clone();
        let asset = |app: &bevy_app::App| {
            let textures = app.world().resource::<bevy_asset::Assets<TextureAsset>>();
            let t = textures.get(&handle).expect("the asset is loaded");
            (t.data.len(), t.pixels_released, t.width)
        };
        let (bytes, released, width) = asset(&app);
        assert!(
            bytes == 0 && released,
            "released after the first upload, by default (a file with no sidecar)"
        );
        assert!(width > 0, "the size is kept");
        let footprint = app
            .world()
            .resource::<GpuTextureRegistry>()
            .get_gpu_footprint(gpu_id)
            .unwrap();
        assert_eq!(
            (footprint.0, footprint.1),
            (width, width),
            "premise: the GPU copy was made from the pixels before they went"
        );

        // The sidecar edit, as the watcher delivers it: the same asset,
        // modified, with the setting turned *off* and 256x256 pixels of a
        // new value. Uploaded, and kept.
        {
            let mut textures = app
                .world_mut()
                .resource_mut::<bevy_asset::Assets<TextureAsset>>();
            let mut tex = textures.get_mut(&handle).unwrap();
            tex.width = 256;
            tex.height = 256;
            tex.data = vec![90u8; 256 * 256 * 4];
            tex.pixels_released = false;
            tex.settings = TextureImportSettings {
                release_pixels: false,
                ..Default::default()
            };
        }
        for _ in 0..4 {
            app.update();
        }
        let (bytes, released, width_after) = asset(&app);
        assert_eq!(
            bytes,
            256 * 256 * 4,
            "a sidecar saying false keeps the pixels"
        );
        assert!(!released);
        assert_eq!(width_after, 256);
        assert_eq!(
            app.world()
                .resource::<GpuTextureRegistry>()
                .get_gpu_footprint(gpu_id)
                .map(|f| (f.0, f.1)),
            Some((256, 256)),
            "and the edit reached the GPU"
        );
        assert_ne!(
            footprint.0, 256,
            "premise: the original is not 256 wide, so the upload is observable (was {width})"
        );

        // The setting back to its default, with another edit: uploaded (the
        // GPU object is the new size) and released again.
        {
            let mut textures = app
                .world_mut()
                .resource_mut::<bevy_asset::Assets<TextureAsset>>();
            let mut tex = textures.get_mut(&handle).unwrap();
            tex.width = 128;
            tex.height = 128;
            tex.data = vec![7u8; 128 * 128 * 4];
            tex.settings = TextureImportSettings::default();
        }
        for _ in 0..4 {
            app.update();
        }
        assert_eq!(
            app.world()
                .resource::<GpuTextureRegistry>()
                .get_gpu_footprint(gpu_id)
                .map(|f| (f.0, f.1)),
            Some((128, 128)),
            "the edit reached the GPU"
        );
        let (bytes, released, _) = asset(&app);
        assert_eq!(bytes, 0, "and its pixels were released again");
        assert!(released);
    }

    /// The property the sidecar story depends on: an asset modified after it
    /// was uploaded is uploaded again under the same id, with its new pixels
    /// and its new settings. Driven through `Assets::get_mut`, which is what
    /// a reload ends in, rather than through the file watcher -- that half is
    /// `bsengine-asset`'s to prove.
    #[test]
    fn a_modified_texture_asset_is_reuploaded_under_its_existing_id() {
        use bsengine_core::TextureImportSettings;

        let mut app = test_app();
        app.world_mut()
            .spawn((Material::default(), TexturePath(REAL_TEXTURE.into())));
        for _ in 0..60 {
            app.update();
        }
        let gpu_id = app
            .world()
            .resource::<TextureCache>()
            .id_for(REAL_TEXTURE)
            .expect("premise: the texture uploaded");
        let handle = app.world().resource::<TextureCache>().by_path[REAL_TEXTURE]
            .slot
            .handle()
            .clone();
        {
            let registry = app.world().resource::<GpuTextureRegistry>();
            let (w, h) = registry.get_size(gpu_id).unwrap();
            assert_ne!((w, h), (2, 2), "premise: the checker is not already 2x2");
            assert_eq!(
                registry.get_settings(gpu_id),
                Some(TextureImportSettings::default()),
                "premise: a file texture without a sidecar uploads with the defaults"
            );
        }

        // What a reload produces: the same handle, new contents. `get_mut`
        // marks the asset modified, which is the event under test.
        let data_settings = TextureImportSettings {
            srgb: false,
            ..Default::default()
        };
        {
            let mut textures = app
                .world_mut()
                .resource_mut::<bevy_asset::Assets<TextureAsset>>();
            let mut tex = textures.get_mut(&handle).expect("the asset is loaded");
            tex.width = 2;
            tex.height = 2;
            tex.data = vec![0u8; 16];
            // As a reload leaves the asset: fresh pixels, not yet released.
            tex.pixels_released = false;
            tex.settings = data_settings;
        }
        for _ in 0..3 {
            app.update();
        }

        let registry = app.world().resource::<GpuTextureRegistry>();
        assert_eq!(
            app.world().resource::<TextureCache>().id_for(REAL_TEXTURE),
            Some(gpu_id),
            "the id materials hold must not change"
        );
        assert_eq!(
            registry.get_size(gpu_id),
            Some((2, 2)),
            "the GPU texture must carry the modified pixels"
        );
        assert_eq!(
            registry.get_settings(gpu_id),
            Some(data_settings),
            "and the modified import settings"
        );
    }

    /// A project in a fresh temp directory holding `assets/logo.png` (4x4)
    /// and `assets/logo_ko.png` (8x8) -- sizes the GPU copy reports, so which
    /// file is on the GPU can be read back -- with a `Localization` that
    /// replaces the first with the second in Korean, starting in `locale`.
    /// Returns the directory, as `ProjectDir` spells it.
    ///
    /// With `plugin`, the systems are `RenderPlugin`'s, as every runtime and
    /// the editor have them; otherwise this module's, registered here.
    fn localized_project(tag: &str, locale: &str, plugin: bool) -> (bevy_app::App, String) {
        let dir = std::env::temp_dir().join(format!(
            "bse_render_l10n_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        for (name, size) in [("logo.png", 4), ("logo_ko.png", 8)] {
            image::RgbaImage::from_pixel(size, size, image::Rgba([200, 30, 30, 255]))
                .save(dir.join("assets").join(name))
                .unwrap();
        }
        let dir = dir.to_string_lossy().replace('\\', "/");
        let mut localization =
            bsengine_core::Localization::from_csv_tables([("t.csv", "keys,en,ko\nA,a,가\n")], "en")
                .unwrap();
        let remaps = [(
            "assets/logo.png".to_string(),
            [("ko".to_string(), "assets/logo_ko.png".to_string())].into(),
        )]
        .into();
        localization.set_asset_remaps(&remaps).unwrap();
        localization.set_locale(locale);

        let mut app = new_app();
        app.insert_resource(bsengine_core::ProjectDir(dir.clone()));
        app.insert_resource(localization);
        app.add_plugins(bsengine_asset::AssetPlugin);
        if plugin {
            app.add_plugins(crate::RenderPlugin);
            with_gpu(&mut app);
            return (app, dir);
        }
        with_gpu(&mut app);
        app.init_resource::<TextureCache>();
        app.add_systems(
            bevy_app::Update,
            (
                sync_localized_textures.before(resolve_texture_paths),
                resolve_texture_paths,
                reupload_modified_textures,
            ),
        );
        (app, dir)
    }

    /// The switch is wired into `RenderPlugin`: from the starting locale, and
    /// on a change.
    #[test]
    fn render_plugin_follows_the_locale_with_a_textures_replacement() {
        let (mut app, dir) = localized_project("plugin", "ko", true);
        let entity = app
            .world_mut()
            .spawn((
                Material::default(),
                TexturePath(format!("{dir}/assets/logo.png")),
            ))
            .id();
        update_until(&mut app, "the Korean image", |app| {
            app.world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .is_some_and(|id| {
                    app.world().resource::<GpuTextureRegistry>().get_size(id) == Some((8, 8))
                })
        });
        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("en");
        update_until(&mut app, "the original", |app| {
            let id = app
                .world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .unwrap();
            app.world().resource::<GpuTextureRegistry>().get_size(id) == Some((4, 4))
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Updates `app` until `done` holds, failing after a few hundred frames:
    /// loads land on other threads, so how many frames one takes is not
    /// fixed.
    fn update_until(app: &mut bevy_app::App, what: &str, done: impl Fn(&bevy_app::App) -> bool) {
        for _ in 0..400 {
            if done(app) {
                return;
            }
            app.update();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("never happened: {what}");
    }

    /// The GPU size of what the material holds, once it holds something.
    fn material_size(app: &mut bevy_app::App, entity: Entity) -> Option<(u32, u32)> {
        let id = app.world().get::<Material>(entity)?.texture_id?;
        app.world().resource::<GpuTextureRegistry>().get_size(id)
    }

    /// The game starts in Korean: the material is given the Korean image,
    /// and the original file is never loaded -- what the cache requested is
    /// the replacement's path.
    #[test]
    fn a_texture_starts_as_its_replacement_in_the_starting_locale() {
        let (mut app, dir) = localized_project("start", "ko", false);
        let logo = format!("{dir}/assets/logo.png");
        let entity = app
            .world_mut()
            .spawn((Material::default(), TexturePath(logo.clone())))
            .id();
        update_until(&mut app, "the logo uploaded", |app| {
            app.world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .is_some()
        });
        assert_eq!(
            material_size(&mut app, entity),
            Some((8, 8)),
            "the Korean image"
        );
        let cache = app.world().resource::<TextureCache>();
        let handle = cache.asset_handle(&logo).expect("requested");
        assert_eq!(
            app.world()
                .resource::<bevy_asset::AssetServer>()
                .get_path(handle.id())
                .map(|p| p.to_string()),
            Some("assets/logo_ko.png".to_string()),
            "loaded from the replacement, not the original"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The locale changes under a texture already on the GPU, both ways: the
    /// new locale's image replaces it **under the id the material already
    /// holds** -- materials never ask again once they have one -- and no
    /// second GPU texture is made.
    #[test]
    fn a_locale_change_swaps_the_image_under_the_same_id() {
        let (mut app, dir) = localized_project("swap", "en", false);
        let logo = format!("{dir}/assets/logo.png");
        let entity = app
            .world_mut()
            .spawn((Material::default(), TexturePath(logo)))
            .id();
        update_until(&mut app, "the logo uploaded", |app| {
            app.world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .is_some()
        });
        let id = app.world().get::<Material>(entity).unwrap().texture_id;
        assert_eq!(
            material_size(&mut app, entity),
            Some((4, 4)),
            "premise: the original"
        );

        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("ko");
        update_until(&mut app, "the Korean image arrived", |app| {
            let id = app
                .world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .unwrap();
            app.world().resource::<GpuTextureRegistry>().get_size(id) == Some((8, 8))
        });
        assert_eq!(
            app.world().get::<Material>(entity).unwrap().texture_id,
            id,
            "the same id"
        );
        assert_eq!(app.world().resource::<TextureCache>().uploaded_count(), 1);

        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("en-US");
        update_until(&mut app, "the original came back", |app| {
            let id = app
                .world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .unwrap();
            app.world().resource::<GpuTextureRegistry>().get_size(id) == Some((4, 4))
        });
        assert_eq!(app.world().get::<Material>(entity).unwrap().texture_id, id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A path not on the GPU when the locale changes is requested again from
    /// the new source rather than left to its old load. Made deterministic
    /// by an original that is missing, so its load has given up -- no id,
    /// for good -- before the change; the replacement then uploads.
    #[test]
    fn a_texture_not_on_the_gpu_yet_is_requested_from_the_new_locales_source() {
        let (mut app, dir) = localized_project("pending", "en", false);
        std::fs::remove_file(format!("{dir}/assets/logo.png")).unwrap();
        let logo = format!("{dir}/assets/logo.png");
        let entity = app
            .world_mut()
            .spawn((Material::default(), TexturePath(logo.clone())))
            .id();
        update_until(&mut app, "the original's load gave up", |app| {
            app.world().resource::<TextureCache>().gave_up(&logo)
        });
        assert_eq!(
            app.world().get::<Material>(entity).unwrap().texture_id,
            None,
            "premise: nothing on the GPU"
        );
        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("ko");
        update_until(&mut app, "the Korean image uploaded", |app| {
            app.world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .is_some()
        });
        assert_eq!(material_size(&mut app, entity), Some((8, 8)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A replacement that cannot be loaded leaves the image as it was -- not
    /// a blank, and not a retry every frame -- and the next change of locale
    /// is followed as usual.
    #[test]
    fn a_replacement_that_fails_to_load_leaves_the_image_as_it_was() {
        let (mut app, dir) = localized_project("missing", "en", false);
        std::fs::remove_file(format!("{dir}/assets/logo_ko.png")).unwrap();
        let logo = format!("{dir}/assets/logo.png");
        let entity = app
            .world_mut()
            .spawn((Material::default(), TexturePath(logo.clone())))
            .id();
        update_until(&mut app, "the logo uploaded", |app| {
            app.world()
                .get::<Material>(entity)
                .unwrap()
                .texture_id
                .is_some()
        });
        app.world_mut()
            .resource_mut::<bsengine_core::Localization>()
            .set_locale("ko");
        app.update();
        assert!(
            app.world().resource::<TextureCache>().by_path[&logo]
                .switching
                .is_some(),
            "premise: the change started a switch"
        );
        update_until(&mut app, "the switch gave up", |app| {
            app.world().resource::<TextureCache>().by_path[&logo]
                .switching
                .is_none()
        });
        assert_eq!(
            material_size(&mut app, entity),
            Some((4, 4)),
            "the original stays on screen"
        );
        assert!(
            !app.world().resource::<TextureCache>().gave_up(&logo),
            "and the path itself is still fine"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The progressive loader is wired into `RenderPlugin`, which is what
    /// every runtime and the editor add -- a system only the test above
    /// registers by hand would be a system nothing ships. Driven through the
    /// registry directly rather than a file, since the wiring is the
    /// question here and the file path is proven above.
    #[test]
    fn render_plugin_brings_a_streamed_textures_levels_in_frame_by_frame() {
        use bsengine_core::TextureImportSettings;

        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(crate::RenderPlugin);
        with_gpu(&mut app);
        let id = app
            .world_mut()
            .resource_mut::<GpuTextureRegistry>()
            .load_with(
                256,
                256,
                &vec![0u8; 256 * 256 * 4],
                TextureImportSettings {
                    streaming: true,
                    ..Default::default()
                },
            );
        let residency = |app: &bevy_app::App| {
            app.world()
                .resource::<GpuTextureRegistry>()
                .residency(id)
                .map(|r| r.0)
        };
        assert_eq!(residency(&app), Some(2), "premise: two levels waiting");
        app.update();
        assert_eq!(
            residency(&app),
            Some(1),
            "the plugin's Update brings one level in per frame"
        );
        app.update();
        assert_eq!(residency(&app), Some(0));
        app.update();
        assert_eq!(residency(&app), Some(0), "and rests once whole");
    }

    /// The same, from a cache file: each level is read on a worker thread
    /// and lands on a later frame, through the plugin's own polling -- no
    /// test code asks the registry for it. Counted by reads rather than by
    /// frames, since how many frames a read takes is the disk's business.
    #[test]
    fn render_plugin_brings_a_streamed_textures_levels_in_from_a_cache_file() {
        use bsengine_core::TextureImportSettings;

        let dir =
            std::env::temp_dir().join(format!("bse_render_stream_disk_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = new_app();
        app.add_plugins(bsengine_asset::AssetPlugin);
        app.add_plugins(crate::RenderPlugin);
        with_gpu(&mut app);
        let id = {
            let mut registry = app.world_mut().resource_mut::<GpuTextureRegistry>();
            registry.set_mip_cache_root(Some(dir.clone()));
            registry.load_with(
                256,
                256,
                &vec![0u8; 256 * 256 * 4],
                TextureImportSettings {
                    streaming: true,
                    ..Default::default()
                },
            )
        };
        fn registry(app: &bevy_app::App) -> &GpuTextureRegistry {
            app.world().resource::<GpuTextureRegistry>()
        }
        assert!(
            registry(&app).mip_cache_file(id).is_some(),
            "premise: the chain went to a cache file"
        );
        assert_eq!(registry(&app).residency(id), Some((2, 9)));

        // A worker reads each level; frames go by until it lands. Two
        // hundred frames is far more than two reads of a few hundred
        // kilobytes need, and a loop that never gets there is the failure.
        let mut frames = 0;
        while registry(&app).residency(id) != Some((0, 9)) {
            app.update();
            frames += 1;
            assert!(
                frames < 200,
                "the levels never all arrived through the plugin's frames"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            registry(&app).disk_reads(),
            (2, 128 * 128 * 4 + 256 * 256 * 4),
            "two levels, read once each, and nothing else"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real image, reached from this crate's directory -- the engine form of
    /// `assets/textures/checker.png` in [`FIXTURE_PROJECT`].
    ///
    /// A made-up path would make the dedupe test below pass with *zero*
    /// uploads, which is the shape of vacuous test this repository has been
    /// finding all week.
    const REAL_TEXTURE: &str = "../../games/mini-arena/assets/textures/checker.png";

    /// The project [`REAL_TEXTURE`] belongs to, as a test's `ProjectDir`.
    /// Assets load by their project path and nothing outside the project is
    /// read, so an app that loads `REAL_TEXTURE` has to have this as its
    /// project: from the crate directory, `../../games/...` is outside any
    /// other.
    const FIXTURE_PROJECT: &str = "../../games/mini-arena";

    #[test]
    fn two_entities_sharing_a_texture_upload_it_once() {
        // The reason this cache exists at all. Without it each entity takes its
        // own id and its own copy of the same image on the GPU.
        let mut app = test_app();
        for _ in 0..2 {
            app.world_mut()
                .spawn((Material::default(), TexturePath(REAL_TEXTURE.into())));
        }

        for _ in 0..60 {
            app.update();
        }

        assert_eq!(
            app.world().resource::<TextureCache>().uploaded_count(),
            1,
            "exactly one upload: zero would mean the image never loaded and this              test proved nothing, two would mean the cache is not doing its job"
        );

        // And both entities got that same id.
        let mut q = app.world_mut().query::<&Material>();
        let ids: Vec<Option<u64>> = q.iter(app.world()).map(|m| m.texture_id).collect();
        assert_eq!(ids.len(), 2);
        assert!(
            ids[0].is_some() && ids[0] == ids[1],
            "both should share one id, got {ids:?}"
        );
    }

    /// Whether `path` is on the GPU after a minute of frames with only
    /// `bundle` -- no material -- naming it. Each consumer gets its own
    /// test, so a path dropped from the list fails exactly its own.
    fn uploaded_for(bundle: impl Bundle, path: &str) -> bool {
        let mut app = test_app();
        assert!(
            app.world()
                .resource::<TextureCache>()
                .id_for(path)
                .is_none(),
            "premise: nothing has asked for {path} yet"
        );
        app.world_mut().spawn(bundle);
        for _ in 0..60 {
            app.update();
        }
        app.world()
            .resource::<TextureCache>()
            .id_for(path)
            .is_some()
    }

    /// A spot light's cookie reaches the GPU on the light's say-so alone:
    /// the frame looks it up by path, so something must request it.
    #[test]
    fn a_spot_lights_cookie_is_uploaded() {
        let light = bsengine_core::SpotLight {
            cookie: REAL_TEXTURE.into(),
            ..Default::default()
        };
        assert!(uploaded_for(light, REAL_TEXTURE));
    }

    /// And a point light's, which the frame looks up the same way.
    #[test]
    fn a_point_lights_cookie_is_uploaded() {
        let light = bsengine_core::PointLight {
            cookie: REAL_TEXTURE.into(),
            ..Default::default()
        };
        assert!(uploaded_for(light, REAL_TEXTURE));
    }

    /// The same for a decal's colour texture -- which nothing requested
    /// before cookies did: a decal drew its image only when a material
    /// happened to share the path.
    #[test]
    fn a_decals_texture_is_uploaded() {
        let decal = bsengine_core::Decal {
            texture_path: REAL_TEXTURE.into(),
            ..Default::default()
        };
        assert!(uploaded_for(decal, REAL_TEXTURE));
    }

    /// And its normal map, a path of its own.
    #[test]
    fn a_decals_normal_map_is_uploaded() {
        // A path of its own inside the fixture project: the same image under
        // a second spelling the colour map does not use.
        const OTHER: &str = "../../games/mini-arena/assets/./textures/checker.png";
        let decal = bsengine_core::Decal {
            normal_map_path: OTHER.into(),
            ..Default::default()
        };
        assert!(uploaded_for(decal, OTHER));
    }

    /// A material's normal map reaches the GPU on the material's say-so --
    /// it is looked up by path when the frame is built, so something must
    /// request it -- and as data: uploaded linear though the file's sidecar
    /// says sRGB (the default, and what this fixture's says), and not under
    /// the colour lookup, which would hand a draw the sRGB-decoded copy.
    #[test]
    fn a_materials_normal_map_is_uploaded_linear() {
        let mut app = test_app();
        app.world_mut().spawn(Material {
            normal_map: REAL_TEXTURE.into(),
            ..Default::default()
        });
        for _ in 0..60 {
            app.update();
        }
        let cache = app.world().resource::<TextureCache>();
        let id = cache
            .id_for_data(REAL_TEXTURE)
            .expect("the normal map was requested and uploaded");
        assert!(cache.id_for(REAL_TEXTURE).is_none(), "not as a colour");
        let settings = app
            .world()
            .resource::<GpuTextureRegistry>()
            .get_settings(id)
            .expect("on the GPU");
        assert!(!settings.srgb, "uploaded linear: {settings:?}");
    }

    /// One image named both as a material's albedo and as its normal map is
    /// two uploads of one asset -- colour and data -- and the pixels the
    /// sidecar asks to release (the default) are released only after both:
    /// released after the first, they left the second a zero-length write,
    /// which wgpu rejects by panicking. Premise: the release is on for this
    /// fixture, and happens once both are up.
    #[test]
    fn an_image_used_as_colour_and_as_data_is_uploaded_both_ways() {
        let mut app = test_app();
        app.world_mut().spawn((
            TexturePath(REAL_TEXTURE.into()),
            Material {
                normal_map: REAL_TEXTURE.into(),
                ..Default::default()
            },
        ));
        for _ in 0..60 {
            app.update();
        }
        let cache = app.world().resource::<TextureCache>();
        let colour = cache.id_for(REAL_TEXTURE).expect("the colour copy");
        let data = cache.id_for_data(REAL_TEXTURE).expect("the data copy");
        assert_ne!(colour, data, "two GPU copies");
        let handle = cache.asset_handle(REAL_TEXTURE).unwrap().clone();
        let released = app
            .world()
            .resource::<bevy_asset::Assets<TextureAsset>>()
            .get(&handle)
            .is_some_and(|t| t.pixels_released);
        assert!(
            released,
            "premise: the pixels are released once both are up"
        );
    }

    /// And a second use that arrives after the first has released the
    /// pixels -- the albedo up and released, then a material starting to use
    /// the same image as its normal map -- has the file read again and is
    /// uploaded from that, rather than from the empty asset.
    #[test]
    fn a_second_use_after_the_pixels_were_released_reads_the_file_again() {
        let mut app = test_app();
        let entity = app
            .world_mut()
            .spawn((TexturePath(REAL_TEXTURE.into()), Material::default()))
            .id();
        for _ in 0..60 {
            app.update();
        }
        let handle = app
            .world()
            .resource::<TextureCache>()
            .asset_handle(REAL_TEXTURE)
            .expect("requested")
            .clone();
        assert!(
            app.world()
                .resource::<bevy_asset::Assets<TextureAsset>>()
                .get(&handle)
                .is_some_and(|t| t.pixels_released),
            "premise: the albedo is up and its pixels released"
        );
        app.world_mut()
            .get_mut::<Material>(entity)
            .unwrap()
            .normal_map = REAL_TEXTURE.into();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while app
            .world()
            .resource::<TextureCache>()
            .id_for_data(REAL_TEXTURE)
            .is_none()
        {
            assert!(
                std::time::Instant::now() < deadline,
                "the normal map was never uploaded"
            );
            app.update();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A lightmap's atlas reaches the GPU on the component's say-so alone:
    /// the frame looks it up by path, so something must request it.
    #[test]
    fn a_lightmaps_texture_is_uploaded() {
        assert!(uploaded_for(
            bsengine_core::Lightmap::new(REAL_TEXTURE),
            REAL_TEXTURE
        ));
    }

    /// What reaches the draw call: the uploaded texture's id and the
    /// component's rectangle -- and nothing for any of the ways a lightmap is
    /// not usable yet, so the entity keeps shading as it did.
    #[test]
    fn a_draw_gets_its_lightmap_only_once_the_texture_is_on_the_gpu() {
        let mut app = test_app();
        let lightmap = bsengine_core::Lightmap {
            texture_path: REAL_TEXTURE.into(),
            scale_offset: [0.25, 0.5, 0.125, 0.75],
            ..Default::default()
        };
        let params = |app: &bevy_app::App, l: Option<&bsengine_core::Lightmap>| {
            lightmap_params(l, app.world().get_resource::<TextureCache>())
        };

        assert_eq!(params(&app, None), None, "no component, no lightmap");
        assert_eq!(
            params(&app, Some(&bsengine_core::Lightmap::default())),
            None,
            "an unset path names nothing"
        );
        assert_eq!(
            params(&app, Some(&lightmap)),
            None,
            "premise: before the upload the path has no id"
        );
        assert_eq!(lightmap_params(Some(&lightmap), None), None, "no cache");

        app.world_mut().spawn(lightmap.clone());
        for _ in 0..60 {
            app.update();
        }
        let id = app
            .world()
            .resource::<TextureCache>()
            .id_for(REAL_TEXTURE)
            .expect("the lightmap's texture was uploaded");
        assert_eq!(
            params(&app, Some(&lightmap)),
            Some(bsengine_rhi_wgpu::LightmapParams {
                texture_id: id,
                direction_id: None,
                scale_offset: [0.25, 0.5, 0.125, 0.75],
            }),
            "the draw carries the texture's id and the component's rectangle"
        );

        // A terrain chunk's draw, given the `Lightmap` its terrain copied to
        // it, carries the same -- and nothing before the upload.
        let splat = crate::components::TerrainSplat {
            weight_texture_id: 1,
            layer_texture_ids: [2; 4],
            layer_normal_texture_ids: [None; 4],
            layer_orm_texture_ids: [None; 4],
            mean_weights: [0.25; 4],
        };
        let chunk = |l: Option<&bsengine_core::Lightmap>, cache: Option<&TextureCache>| {
            crate::plugin::terrain_draw_call(7, glam::Mat4::IDENTITY, &splat, l, cache).lightmap
        };
        let cache = app.world().get_resource::<TextureCache>();
        assert_eq!(chunk(Some(&lightmap), cache), params(&app, Some(&lightmap)));
        assert_eq!(chunk(None, cache), None, "a chunk of an unbaked terrain");
        assert_eq!(
            chunk(Some(&lightmap), Some(&TextureCache::default())),
            None,
            "a chunk whose atlas is not up yet"
        );
    }

    /// A directional lightmap's directions are requested on the component's
    /// say-so and reach the draw as the image's *data* copy: the same file as
    /// the irradiance here, so the two ids differ only if the directions went
    /// up linear (an sRGB-decoded direction points the light the wrong way).
    #[test]
    fn a_directional_lightmaps_directions_reach_the_draw_as_data() {
        let mut app = test_app();
        let lightmap = bsengine_core::Lightmap {
            texture_path: REAL_TEXTURE.into(),
            direction_path: REAL_TEXTURE.into(),
            scale_offset: [1.0, 1.0, 0.0, 0.0],
        };
        app.world_mut().spawn(lightmap.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let ids = loop {
            let cache = app.world().resource::<TextureCache>();
            if let (Some(colour), Some(data)) =
                (cache.id_for(REAL_TEXTURE), cache.id_for_data(REAL_TEXTURE))
            {
                break (colour, data);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the directions were never uploaded"
            );
            app.update();
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_ne!(ids.0, ids.1, "premise: colour and data are two copies");
        let params = lightmap_params(Some(&lightmap), app.world().get_resource::<TextureCache>())
            .expect("the irradiance is up");
        assert_eq!(params.texture_id, ids.0);
        assert_eq!(
            params.direction_id,
            Some(ids.1),
            "the directions' linear copy"
        );
    }

    #[test]
    fn a_missing_texture_reaches_a_terminal_state_instead_of_retrying_forever() {
        // The hazard this whole state machine exists for. A path that is
        // re-requested every frame sits in Loading forever, so its failure is
        // never observable -- not here, and not in AssetStatuses either.
        let mut app = test_app();
        app.world_mut().spawn((
            Material::default(),
            TexturePath("does/not/exist.png".into()),
        ));

        let gave_up = |app: &bsengine_app::App| {
            app.world()
                .resource::<TextureCache>()
                .gave_up("does/not/exist.png")
        };

        let mut settled = false;
        for _ in 0..80 {
            app.update();
            if gave_up(&app) {
                settled = true;
                break;
            }
        }
        assert!(
            settled,
            "a texture that cannot load has to end up in GaveUp; staying in Loading \
             is indistinguishable from still trying, which is the bug"
        );

        // And stays there on every frame, not merely on the one this happens to
        // sample. A loop that re-requests the failed path passes back through
        // GaveUp repeatedly, so a single late reading cannot tell a give-up
        // from an infinite retry -- the very distinction being tested.
        for frame in 0..40 {
            app.update();
            assert!(
                gave_up(&app),
                "the texture left GaveUp on frame {frame}, which means something \
                 re-requested the failed path"
            );
        }
    }

    #[test]
    fn a_material_that_already_has_a_texture_is_left_alone() {
        // The request is not removed once satisfied -- the editor reads it back
        // when saving -- so the guard against redoing the work is the id being
        // present. If that guard goes, every frame re-runs the lookup.
        let mut app = test_app();
        let e = app
            .world_mut()
            .spawn((
                Material {
                    texture_id: Some(4242),
                    ..Default::default()
                },
                TexturePath("shared.png".into()),
            ))
            .id();

        for _ in 0..10 {
            app.update();
        }

        assert_eq!(
            app.world().get::<Material>(e).unwrap().texture_id,
            Some(4242),
            "an id already set must not be overwritten"
        );
        assert_eq!(
            app.world().resource::<TextureCache>().uploaded_count(),
            0,
            "and nothing should have been requested for it"
        );
    }
}
