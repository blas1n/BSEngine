//! The scene as global illumination sees it: the static geometry that bounces
//! light, the lights, and the sky -- converted the way the renderer converts
//! them for the GPU, into `bsengine-bake`'s types.
//!
//! Two consumers read this, and that is why it is one module: the lightmap
//! bake (`bsengine-runtime --bake`) and the realtime probe volume
//! (`LightProbeVolume { update: Realtime }`). Converted twice, a light's
//! direction or a skybox's colour space could differ between the two; here
//! they cannot.
//!
//! "Static" is [`LightmapStatic`]: Unity's single "Contribute GI" flag is the
//! model -- one marker says an object is baked, and is one tree for realtime
//! GI. Realtime GI also traces every other renderer where it is each frame
//! ([`dynamic_rows`]) unless it is [`ExcludeFromGi`].

use bevy_ecs::prelude::{Entity, Without, World};
use bsengine_bake::{BakeLight, BakeTriangle, Contribution, Sky};
use bsengine_core::{
    CustomShader, DirectionalLight, ExcludeFromGi, GlobalTransform, LightBakeMode, LightmapStatic,
    Material, PointLight, RectLight, SkyboxPath, SpotLight, Transform, Visible,
};
use bsengine_rhi_wgpu::realtime_gi::{GiAlbedoSource, GiLit, GiSplat};
use bsengine_rhi_wgpu::WgpuSurfaceResource;
use glam::{Mat3, Mat4, Vec3};

use crate::components::TerrainSplat;
use crate::texture_cache::TextureCache;

/// One static entity, as GI needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct StaticRow {
    /// The entity, for a caller that needs more of it (the bake's name).
    pub entity: Entity,
    /// `MeshRenderer::mesh_id`.
    pub mesh_id: u64,
    /// Local to world, as the renderer draws it.
    pub model: Mat4,
    /// The albedo light bounces with: the material's base colour times its
    /// texture's mean colour (white without a material), or a terrain
    /// chunk's layers mixed ([`surface_of`]).
    pub albedo: Vec3,
    /// The material's emissive radiance, times its emissive map's mean.
    pub emissive: Vec3,
    /// `LightmapStatic::resolution_scale`, for the bake's packing.
    pub resolution_scale: f32,
    /// What a tracer samples where a ray lands -- the albedo texture, or a
    /// terrain chunk's layers mixed -- and the colour it is multiplied by
    /// ([`albedo_texture`]).
    pub texture: Option<(GiAlbedoSource, Vec3)>,
    /// The emissive map a tracer samples where a ray lands -- its id in the
    /// `GpuTextureRegistry` -- and the emission it is multiplied by
    /// ([`emissive_map`]).
    pub emissive_map: Option<(u64, Vec3)>,
    /// The alpha below which a ray passes through it, 0 for none
    /// ([`alpha_clip`]).
    pub alpha_clip: f32,
}

/// What GI bounces light off an entity with, `(albedo, emissive)`.
///
/// A terrain chunk is its layers' mean colours ([`TextureCache::mean_color_of`])
/// mixed by how much of it each covers ([`TerrainSplat::mean_weights`]), and
/// emits nothing: what the renderer draws it with, whose terrain path reads
/// no `Material` (white base colour, no emissive) and takes its colour from
/// the layers alone. Before this a chunk -- an ordinary renderer to GI, its
/// `MeshRenderer` being the white copy the shadow pass draws -- bounced
/// white, so the ground under a probe volume lit everything above it grey
/// whatever it was painted. A layer the cache has no mean for (an image it
/// did not upload) counts as white, as an untextured surface does. This is
/// the colour realtime GI falls back to where the chunk's mix has no layer
/// ([`albedo_texture`]), and the one the offline bake always uses.
///
/// Anything else is its material as the mesh shader draws it, averaged: the
/// base colour times its texture's mean colour, and the emissive times its
/// emissive map's -- white and none without a material, and a texture the
/// cache has no mean for counts as white. Before the texture was counted,
/// every model whose colour was its texture bounced its factor alone: a
/// glTF's is white by default, so a red brick wall lit the room grey, and
/// an emissive map that is mostly black glowed over its whole surface.
/// The mean is what a tracer gets where the texture has no layer
/// ([`albedo_texture`]), and what the offline bake gets; the
/// renderer's other multiplier, the vertex colour, is per vertex, so
/// `world_triangles` hands each triangle its corners' colours for a tracer
/// to mix where a ray lands.
fn surface_of(
    mat: Option<&Material>,
    splat: Option<&TerrainSplat>,
    cache: Option<&TextureCache>,
) -> (Vec3, Vec3) {
    if let Some(splat) = splat {
        let albedo = splat
            .layer_texture_ids
            .iter()
            .zip(splat.mean_weights)
            .map(|(&id, w)| w * cache.and_then(|c| c.mean_color_of(id)).unwrap_or(Vec3::ONE))
            .sum();
        return (albedo, Vec3::ZERO);
    }
    let Some(m) = mat else {
        return (Vec3::ONE, Vec3::ZERO);
    };
    let mean = |id: Option<u64>| {
        id.and_then(|id| cache?.mean_color_of(id))
            .unwrap_or(Vec3::ONE)
    };
    let emissive_map = (!m.emissive_map.is_empty())
        .then(|| cache?.id_for(&m.emissive_map))
        .flatten();
    (
        *m.base_color * mean(m.texture_id),
        *m.emissive * mean(emissive_map),
    )
}

/// What a tracer samples where a ray meets the renderer, and what it
/// multiplies -- [`surface_of`]'s albedo without the texture's mean, which
/// stands in where the texture cannot be sampled: a material's albedo
/// texture and its base colour, or a terrain chunk's layers mixed by its
/// splat weights ([`GiAlbedoSource::Splat`], drawn into the chunk's uvs as
/// the terrain draws them) and white, the terrain's base and vertex colour.
/// Before the chunk's mix was drawn, a chunk had none, and bounced one
/// colour for the whole of it: its layers' means mixed by its mean weights.
///
/// A renderer drawn by a lit custom shader is that shader's `surface`
/// ([`lit_surface`]): its albedo drawn into the renderer's uvs
/// ([`GiAlbedoSource::Lit`]), times white -- the base colour is in what the
/// surface returns. Before this it bounced its `Material`, which is not what
/// it is drawn as: a panel the shader turns green lit the room red.
fn albedo_texture(
    mat: Option<&Material>,
    splat: Option<&TerrainSplat>,
    lit: Option<GiLit>,
) -> Option<(GiAlbedoSource, Vec3)> {
    if let Some(splat) = splat {
        return Some((
            GiAlbedoSource::Splat(GiSplat {
                weight: splat.weight_texture_id,
                layers: splat.layer_texture_ids,
            }),
            Vec3::ONE,
        ));
    }
    if let Some(lit) = lit {
        return Some((GiAlbedoSource::Lit(lit), Vec3::ONE));
    }
    let m = mat?;
    Some((GiAlbedoSource::Texture(m.texture_id?), *m.base_color))
}

/// The lit custom shader `entity` is drawn with, as GI reads it: its
/// shader, and the material its draw call binds (`plugin::material_params`,
/// the conversion the draw call makes). `None` for none, an unlit shader,
/// or one the surface cannot draw a layer of yet
/// (`WgpuSurface::lit_shader_has_gi_albedo`: compiling still, or a
/// `surface` its capture module refuses) -- the renderer is then its
/// `Material` to GI, texture layer and all, as before, rather than a
/// source with no layer while it waits. Without a surface (a headless bake
/// with no renderer), none.
fn lit_surface(
    entity: Entity,
    shader: Option<&CustomShader>,
    mat: Option<&Material>,
    surface: Option<&WgpuSurfaceResource>,
    cache: Option<&TextureCache>,
) -> Option<GiLit> {
    let path = &shader?.path;
    surface?.0.lit_shader_has_gi_albedo(path).then(|| GiLit {
        shader: bsengine_rhi_wgpu::realtime_gi::lit_shader_key(path),
        entity: entity.to_bits(),
        texture: mat.and_then(|m| m.texture_id),
        material: crate::plugin::material_params(mat, cache),
    })
}

/// The emissive map a tracer samples where a ray meets the renderer, and
/// the emission it multiplies -- [`surface_of`]'s emissive without the
/// map's mean, which stands in where the map cannot be sampled: the
/// material's map, read through the same uvs as its albedo texture, as the
/// mesh shader reads it (`emissive * map`). Before the map was sampled, a
/// surface whose map lit a stripe glowed over the whole of it at the
/// stripe's share. A terrain chunk emits nothing.
fn emissive_map(
    mat: Option<&Material>,
    splat: Option<&TerrainSplat>,
    cache: Option<&TextureCache>,
) -> Option<(u64, Vec3)> {
    if splat.is_some() {
        return None;
    }
    let m = mat?;
    if m.emissive_map.is_empty() {
        return None;
    }
    Some((cache?.id_for(&m.emissive_map)?, *m.emissive))
}

/// The alpha a ray needs to find where it meets the renderer to stop there
/// ([`bsengine_bake::BakeTriangle::alpha_clip`]): the material's
/// `alpha_cutoff` over its `opacity`, so a tracer tests the texture's alpha
/// alone and gets the mesh shader's `texture.a * opacity < cutoff`. 0 for no
/// cutoff, and for no opacity a threshold no alpha reaches -- the shader
/// discards all of it. Before, the tracers stopped at a cutout whole: a
/// fence shadowed its whole panel in a lightmap and the probes behind it.
///
/// The cutoff alone for a lit custom shader the GI can draw (`lit`): its
/// albedo layer holds its `surface`'s alpha, which the shader's passes test
/// against the cutoff as it is -- the material's opacity is in that alpha
/// already, or left out of it, as the author wrote it. Over the opacity
/// again, a shader that reads it would be clipped by it twice.
///
/// 0 for a terrain chunk, which has no cutoff.
fn alpha_clip(mat: Option<&Material>, splat: Option<&TerrainSplat>, lit: bool) -> f32 {
    let Some(m) = mat.filter(|m| splat.is_none() && m.alpha_cutoff > 0.0) else {
        return 0.0;
    };
    if lit {
        return m.alpha_cutoff;
    }
    if m.opacity <= 0.0 {
        return f32::MAX;
    }
    m.alpha_cutoff / m.opacity
}

/// Every [`LightmapStatic`] entity with a mesh, in entity order.
pub fn static_rows(world: &mut World) -> Vec<StaticRow> {
    let mut q = world.query::<(
        Entity,
        &LightmapStatic,
        &crate::MeshRenderer,
        &Transform,
        Option<&GlobalTransform>,
        Option<&Material>,
        Option<&TerrainSplat>,
        Option<&CustomShader>,
    )>();
    let cache = world.get_resource::<TextureCache>();
    let surface = world.get_resource::<WgpuSurfaceResource>();
    q.iter(world)
        .map(|(entity, s, mesh, t, gt, mat, splat, shader)| {
            let (albedo, emissive) = surface_of(mat, splat, cache);
            let lit = lit_surface(entity, shader, mat, surface, cache);
            StaticRow {
                alpha_clip: alpha_clip(mat, splat, lit.is_some()),
                texture: albedo_texture(mat, splat, lit),
                emissive_map: emissive_map(mat, splat, cache),
                entity,
                mesh_id: mesh.mesh_id,
                model: gt.map(|g| g.to_matrix()).unwrap_or_else(|| t.to_matrix()),
                albedo,
                emissive,
                resolution_scale: s.resolution_scale,
            }
        })
        .collect()
}

/// Every terrain chunk ([`TerrainSplat`]), as the lightmap bake traces it:
/// blocking and bouncing the light the lightmaps and the baked probes are
/// made of. A chunk is never [`LightmapStatic`] (the engine spawns it); its
/// `Terrain` may be, and then the bake gives all of that terrain's chunks
/// one lightmap rectangle (Unity's "Receive GI: Lightmaps"); otherwise the
/// probes light it ("Receive GI: Light Probes"). Which terrain a chunk is
/// of is `bsengine-app`'s to say, so the bake sorts them. One marked
/// [`ExcludeFromGi`] stays out, as realtime GI leaves it out.
/// `resolution_scale` is unused: the terrain's own is.
///
/// Before this the bake saw no ground under a terrain scene: a static house
/// on it was baked lit from below by the sky, with none of the grass's
/// colour on its walls, and the baked probes over it likewise.
///
/// Each chunk's `texture` is its painted mix ([`GiAlbedoSource::Splat`]),
/// which the bake reads where a ray lands as the realtime GI does; its
/// `albedo` the mean the bake falls back to without it.
pub fn terrain_rows(world: &mut World) -> Vec<StaticRow> {
    let mut q = world.query_filtered::<(
        Entity,
        &crate::MeshRenderer,
        &Transform,
        Option<&GlobalTransform>,
        &TerrainSplat,
    ), (Without<LightmapStatic>, Without<ExcludeFromGi>)>();
    let cache = world.get_resource::<TextureCache>();
    q.iter(world)
        .map(|(entity, mesh, t, gt, splat)| {
            let (albedo, emissive) = surface_of(None, Some(splat), cache);
            StaticRow {
                texture: albedo_texture(None, Some(splat), None),
                emissive_map: None,
                alpha_clip: 0.0,
                entity,
                mesh_id: mesh.mesh_id,
                model: gt.map(|g| g.to_matrix()).unwrap_or_else(|| t.to_matrix()),
                albedo,
                emissive,
                resolution_scale: 0.0,
            }
        })
        .collect()
}

/// One moving entity, as realtime GI traces it.
#[derive(Clone, Debug, PartialEq)]
pub struct DynamicRow {
    /// `MeshRenderer::mesh_id`.
    pub mesh_id: u64,
    /// Local to world, this frame.
    pub model: Mat4,
    /// As [`StaticRow::albedo`].
    pub albedo: Vec3,
    /// As [`StaticRow::emissive`].
    pub emissive: Vec3,
    /// As [`StaticRow::texture`].
    pub texture: Option<(GiAlbedoSource, Vec3)>,
    /// As [`StaticRow::emissive_map`].
    pub emissive_map: Option<(u64, Vec3)>,
    /// As [`StaticRow::alpha_clip`].
    pub alpha_clip: f32,
}

/// Every other renderer realtime GI traces, in entity order: each one with a
/// mesh that is not [`LightmapStatic`], not hidden ([`Visible`]), and not
/// [`ExcludeFromGi`]. The default is that a renderer takes part -- Lumen's
/// and RTXGI's, and Unreal's "Affect Dynamic Indirect Lighting" -- so a crate
/// a script slides across the room shadows and lights the probes where it is
/// now. (The lightmap bake reads [`static_rows`] and [`terrain_rows`] alone:
/// a bake cannot follow a moving thing.)
pub fn dynamic_rows(world: &mut World) -> Vec<DynamicRow> {
    let mut q = world.query_filtered::<(
        Entity,
        &crate::MeshRenderer,
        &Transform,
        Option<&GlobalTransform>,
        Option<&Material>,
        Option<&TerrainSplat>,
        Option<&CustomShader>,
        Option<&Visible>,
    ), (Without<LightmapStatic>, Without<ExcludeFromGi>)>();
    let cache = world.get_resource::<TextureCache>();
    let surface = world.get_resource::<WgpuSurfaceResource>();
    q.iter(world)
        .filter(|(.., vis)| vis.map(|v| v.is_visible).unwrap_or(true))
        .map(|(entity, mesh, t, gt, mat, splat, shader, _)| {
            let (albedo, emissive) = surface_of(mat, splat, cache);
            let lit = lit_surface(entity, shader, mat, surface, cache);
            DynamicRow {
                alpha_clip: alpha_clip(mat, splat, lit.is_some()),
                texture: albedo_texture(mat, splat, lit),
                emissive_map: emissive_map(mat, splat, cache),
                mesh_id: mesh.mesh_id,
                model: gt.map(|g| g.to_matrix()).unwrap_or_else(|| t.to_matrix()),
                albedo,
                emissive,
            }
        })
        .collect()
}

/// `row`'s mesh in world space, appended to `out` as `renderer`'s triangles
/// -- [`bsengine_rhi_wgpu::realtime_gi::world_triangles`], the conversion the
/// realtime update makes of the same mesh.
pub fn world_triangles(
    vertices: &[bsengine_rhi_wgpu::mesh::Vertex],
    indices: &[u32],
    row: &StaticRow,
    renderer: u32,
    out: &mut Vec<BakeTriangle>,
) {
    bsengine_rhi_wgpu::realtime_gi::world_triangles(
        vertices,
        indices,
        row.model,
        row.albedo,
        row.emissive,
        renderer,
        out,
    );
}

/// The bake's rule: a `Realtime` light is not baked at all, `Indirect` only
/// bounces, `Baked` also has its direct light and shadow written.
pub fn bake_contribution(mode: LightBakeMode) -> Option<Contribution> {
    match mode {
        LightBakeMode::Realtime => None,
        LightBakeMode::Indirect => Some(Contribution::Indirect),
        LightBakeMode::Baked => Some(Contribution::Baked),
    }
}

/// Realtime GI's rule: every light bounces, whatever its bake mode -- the
/// probes are lit by the scene as it is now -- and none is direct, since a
/// probe stores only the light arriving from elsewhere and the mesh shader
/// draws every light's direct term itself.
pub fn realtime_contribution(_mode: LightBakeMode) -> Option<Contribution> {
    Some(Contribution::Indirect)
}

/// Position and rotation of a light, as the renderer reads them.
fn pose(t: &Transform, gt: Option<&GlobalTransform>) -> (Vec3, glam::Quat) {
    gt.map(|g| {
        let (_, r, p) = g.to_matrix().to_scale_rotation_translation();
        (p, r)
    })
    .unwrap_or((t.position.0, t.rotation.0))
}

/// Every light `contribution` keeps, converted as the renderer converts it.
pub fn lights(
    world: &mut World,
    contribution: impl Fn(LightBakeMode) -> Option<Contribution>,
) -> Vec<BakeLight> {
    let mut lights = Vec::new();
    // The first directional light only: the renderer shades no other.
    let mut suns = world.query::<(&DirectionalLight, &Transform, Option<&GlobalTransform>)>();
    if let Some((l, t, gt)) = suns.iter(world).next() {
        if let Some(contribution) = contribution(l.bake_mode) {
            let direction = gt
                .map(|g| -Mat3::from_mat4(g.to_matrix()).z_axis)
                .unwrap_or_else(|| t.rotation.0 * Vec3::NEG_Z);
            lights.push(BakeLight::Directional {
                direction: direction.normalize_or(Vec3::NEG_Y),
                color: *l.color,
                contribution,
            });
        }
    }
    let mut points = world.query::<(&PointLight, &Transform, Option<&GlobalTransform>)>();
    for (l, t, gt) in points.iter(world) {
        if let Some(contribution) = contribution(l.bake_mode) {
            lights.push(BakeLight::Point {
                position: pose(t, gt).0,
                color: *l.color,
                intensity: l.intensity,
                range: l.range,
                contribution,
            });
        }
    }
    let mut spots = world.query::<(&SpotLight, &Transform, Option<&GlobalTransform>)>();
    for (l, t, gt) in spots.iter(world) {
        if let Some(contribution) = contribution(l.bake_mode) {
            let direction = gt
                .map(|g| -Mat3::from_mat4(g.to_matrix()).z_axis)
                .unwrap_or_else(|| t.rotation.0 * Vec3::NEG_Z);
            lights.push(BakeLight::Spot {
                position: pose(t, gt).0,
                direction: direction.normalize_or(Vec3::NEG_Y),
                color: *l.color,
                intensity: l.intensity,
                range: l.range,
                inner_cos: l.inner_angle_degrees.to_radians().cos(),
                outer_cos: l.outer_angle_degrees.to_radians().cos(),
                contribution,
            });
        }
    }
    let mut rects = world.query::<(&RectLight, &Transform, Option<&GlobalTransform>)>();
    for (l, t, gt) in rects.iter(world) {
        if let Some(contribution) = contribution(l.bake_mode) {
            let (position, rotation) = pose(t, gt);
            lights.push(BakeLight::Rect {
                position,
                half_width: rotation * Vec3::X * (l.width * 0.5),
                half_height: rotation * Vec3::Y * (l.height * 0.5),
                radiance: *l.color * l.intensity,
                range: l.range,
                contribution,
                tube: l.shape == bsengine_core::AreaLightShape::Tube,
            });
        }
    }
    lights
}

/// The renderer's own default ambient, when there is no directional light
/// (`LightData::default`).
pub const DEFAULT_AMBIENT: Vec3 = Vec3::splat(0.15);

/// The scene's ambient: the first directional light's, else the renderer's
/// default. What lights a miss when there is no skybox.
pub fn ambient(world: &mut World) -> Vec3 {
    let mut suns = world.query::<&DirectionalLight>();
    suns.iter(world)
        .next()
        .map(|l| *l.ambient)
        .unwrap_or(DEFAULT_AMBIENT)
}

/// The skybox's path, if the scene has one.
pub fn skybox_path(world: &World) -> Option<String> {
    world.get_resource::<SkyboxPath>().and_then(|p| p.0.clone())
}

/// The sky a ray that hits nothing sees: the skybox panorama, decoded from
/// sRGB as the renderer samples it, or `ambient` when there is none or it
/// cannot be read. Decoding a panorama is not cheap; callers that run every
/// frame keep the result until [`skybox_path`] or the ambient changes.
pub fn sky(path: Option<&str>, ambient: Vec3) -> Sky {
    let Some(path) = path else {
        return Sky::Uniform(ambient);
    };
    match image::open(path) {
        Ok(img) => {
            let rgba = img.to_rgba8();
            let (width, height) = rgba.dimensions();
            let linear = |c: u8| {
                let c = c as f32 / 255.0;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let texels = rgba
                .pixels()
                .map(|p| Vec3::new(linear(p[0]), linear(p[1]), linear(p[2])))
                .collect();
            Sky::Equirect {
                width,
                height,
                texels,
            }
        }
        Err(e) => {
            tracing::warn!(
                "global illumination: cannot read the skybox {path} ({e}); using the ambient"
            );
            Sky::Uniform(ambient)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A renderer drawn by a lit custom shader is that shader's surface to
    /// GI ([`GiAlbedoSource::Lit`]) once the surface can draw its layer --
    /// its shader, its entity, and the material its draw call binds, times
    /// white -- static or moving. Until then, and for an unlit shader, it
    /// is its `Material`, texture layer and all, as every custom-shaded
    /// renderer was before: a source naming a shader still compiling would
    /// have no layer, and bounce its mean while it waited.
    #[test]
    fn a_lit_shaders_renderer_is_its_surface_once_the_shader_can_be_drawn() {
        let lit_path = "shaders/lit.wgsl";
        let unlit_path = "shaders/unlit.wgsl";
        let mut surface = bsengine_rhi_wgpu::surface::WgpuSurface::offscreen_for_testing(16, 16)
            .expect("these tests need an adapter; a skip would look like a pass");
        surface
            .compile_and_store_shader(
                lit_path,
                "// bsengine: lit\n\
                 fn surface(in: VertOut) -> Surface {\n\
                 \x20   return material_surface(in);\n\
                 }\n",
            )
            .expect("valid");
        surface
            .compile_and_store_shader(
                unlit_path,
                "struct VsOut { @builtin(position) pos: vec4<f32> };\n\
                 @vertex fn vs_main(@location(0) p: vec3<f32>) -> VsOut { return VsOut(vec4<f32>(p, 1.0)); }\n\
                 @fragment fn fs_main() -> @location(0) vec4<f32> { return vec4<f32>(1.0); }\n",
            )
            .expect("valid");
        for (path, verdict) in surface.finish_custom_shaders() {
            verdict.unwrap_or_else(|e| panic!("premise: '{path}' compiled: {e}"));
        }
        assert!(surface.lit_shader_has_gi_albedo(lit_path), "premise");
        assert!(!surface.lit_shader_has_gi_albedo(unlit_path), "premise");
        let mut world = World::new();
        world.insert_resource(WgpuSurfaceResource(surface));
        let material = Material {
            base_color: Vec3::new(0.2, 0.4, 0.6).into(),
            roughness: 0.7,
            texture_id: Some(7),
            alpha_cutoff: 0.5,
            opacity: 0.8,
            ..Default::default()
        };
        let mut spawn = |path: &str, statik: bool| {
            let mut e = world.spawn((
                crate::MeshRenderer { mesh_id: 3 },
                Transform::default(),
                material.clone(),
                CustomShader { path: path.into() },
            ));
            if statik {
                e.insert(LightmapStatic::default());
            }
            e.id()
        };
        let entities: Vec<(Entity, &str, bool)> = [
            (lit_path, false),
            (lit_path, true),
            (unlit_path, false),
            ("shaders/still_compiling.wgsl", false),
        ]
        .into_iter()
        .map(|(path, statik)| (spawn(path, statik), path, statik))
        .collect();
        let statics = static_rows(&mut world);
        let dynamics = dynamic_rows(&mut world);
        assert_eq!((statics.len(), dynamics.len()), (1, 3), "premise");
        let as_material = Some((GiAlbedoSource::Texture(7), Vec3::new(0.2, 0.4, 0.6)));
        // Rows come in entity order, the static one in its own list.
        let mut moving = dynamics.iter();
        for (entity, path, statik) in entities {
            let (texture, clip) = if statik {
                (statics[0].texture, statics[0].alpha_clip)
            } else {
                let row = moving.next().expect("a row per moving entity");
                (row.texture, row.alpha_clip)
            };
            // The surface's alpha against the cutoff alone; a material's
            // texture against the cutoff over its opacity.
            let want_clip = if path == lit_path { 0.5 } else { 0.625 };
            assert_eq!(clip, want_clip, "'{path}', static: {statik}");
            let want = if path == lit_path {
                Some((
                    GiAlbedoSource::Lit(GiLit {
                        shader: bsengine_rhi_wgpu::realtime_gi::lit_shader_key(lit_path),
                        entity: entity.to_bits(),
                        texture: Some(7),
                        material: crate::plugin::material_params(Some(&material), None),
                    }),
                    Vec3::ONE,
                ))
            } else {
                as_material
            };
            assert_eq!(texture, want, "'{path}', static: {statik}");
        }
    }

    /// A rect light's shape reaches the bake and the realtime GI: the tube
    /// and the panel in one world come out as one of each, with the axes
    /// they share either way. A bake that read every rect light as a panel
    /// would light only one side of a tube.
    #[test]
    fn a_tubes_shape_reaches_the_bake() {
        let mut world = World::new();
        for shape in [
            bsengine_core::AreaLightShape::Rectangle,
            bsengine_core::AreaLightShape::Tube,
        ] {
            world.spawn((
                RectLight {
                    shape,
                    width: 2.0,
                    height: 0.1,
                    ..Default::default()
                },
                Transform::default(),
            ));
        }
        let mut tubes: Vec<bool> = lights(&mut world, realtime_contribution)
            .into_iter()
            .map(|l| match l {
                BakeLight::Rect {
                    half_width,
                    half_height,
                    tube,
                    ..
                } => {
                    assert_eq!((half_width, half_height), (Vec3::X, Vec3::Y * 0.05));
                    tube
                }
                other => panic!("not a rect light: {other:?}"),
            })
            .collect();
        tubes.sort();
        assert_eq!(tubes, [false, true]);
    }
    /// What a tracer samples reaches both kinds of row: a textured
    /// material's texture with its base colour alone -- the mean that the
    /// row's `albedo` carries is what stands in without a layer, and
    /// multiplying it in again would darken every textured hit -- nothing
    /// for an untextured material or no material, and a terrain chunk's
    /// weights and layers, whatever material it has, times white.
    #[test]
    fn a_rows_albedo_texture_is_its_materials_with_the_base_colour() {
        let mut world = World::new();
        let base = Vec3::new(0.5, 1.0, 0.25);
        let textured = Material {
            texture_id: Some(5),
            base_color: base.into(),
            ..Default::default()
        };
        let plain = Material {
            base_color: base.into(),
            ..Default::default()
        };
        let splat = TerrainSplat {
            weight_texture_id: 1,
            layer_texture_ids: [2; 4],
            layer_normal_texture_ids: [None; 4],
            layer_orm_texture_ids: [None; 4],
            mean_weights: [0.25; 4],
        };
        // A mesh each, which is how a dynamic row -- it carries no entity --
        // is told apart: the world's order is not the order of spawning.
        let renderer = |mesh_id| (crate::MeshRenderer { mesh_id }, Transform::default());
        for statik in [true, false] {
            let spawn = |world: &mut World, mat: Option<Material>, terrain: bool, mesh: u64| {
                let mut e = world.spawn(renderer(mesh));
                if statik {
                    e.insert(LightmapStatic::default());
                }
                if let Some(m) = mat {
                    e.insert(m);
                }
                if terrain {
                    e.insert(splat);
                }
                e.id()
            };
            let a = spawn(&mut world, Some(textured.clone()), false, 1);
            let b = spawn(&mut world, Some(plain.clone()), false, 2);
            let c = spawn(&mut world, None, false, 3);
            let d = spawn(&mut world, Some(textured.clone()), true, 4);
            let rows: Vec<(Entity, Option<(GiAlbedoSource, Vec3)>)> = if statik {
                static_rows(&mut world)
                    .into_iter()
                    .map(|r| (r.entity, r.texture))
                    .collect()
            } else {
                let ids = [a, b, c, d];
                dynamic_rows(&mut world)
                    .into_iter()
                    .map(|r| (ids[r.mesh_id as usize - 1], r.texture))
                    .collect()
            };
            let of = |e: Entity| rows.iter().find(|(x, _)| *x == e).map(|(_, t)| *t);
            assert_eq!(
                of(a),
                Some(Some((GiAlbedoSource::Texture(5), base))),
                "static: {statik}"
            );
            assert_eq!(of(b), Some(None), "static: {statik}");
            assert_eq!(of(c), Some(None), "static: {statik}");
            let chunk = GiSplat {
                weight: splat.weight_texture_id,
                layers: splat.layer_texture_ids,
            };
            assert_eq!(
                of(d),
                Some(Some((GiAlbedoSource::Splat(chunk), Vec3::ONE))),
                "static: {statik}"
            );
            for e in [a, b, c, d] {
                world.despawn(e);
            }
        }
    }

    /// A lit custom shader's cutoff is the material's as it is, over no
    /// opacity: what its layer holds is its `surface`'s alpha, which its
    /// passes test against the cutoff alone. Before this it had none, and
    /// was opaque to the tracers.
    #[test]
    fn a_lit_rows_alpha_clip_is_its_cutoff_alone() {
        let material = Material {
            alpha_cutoff: 0.5,
            opacity: 0.8,
            ..Default::default()
        };
        assert_eq!(alpha_clip(Some(&material), None, true), 0.5);
        assert_eq!(alpha_clip(Some(&material), None, false), 0.625, "premise");
        let uncut = Material {
            alpha_cutoff: 0.0,
            ..material.clone()
        };
        assert_eq!(alpha_clip(Some(&uncut), None, true), 0.0);
        let clear = Material {
            opacity: 0.0,
            ..material
        };
        assert_eq!(alpha_clip(Some(&clear), None, true), 0.5);
        assert_eq!(alpha_clip(None, None, true), 0.0);
    }

    /// A row's cutoff is the material's over its opacity, so a tracer tests
    /// the texture's alpha alone against what the mesh shader tests
    /// `texture.a * opacity` against; none without a cutoff, none for a
    /// terrain chunk (the terrain draws no `Material`), and for no opacity
    /// a threshold no alpha reaches. Static and moving rows alike.
    #[test]
    fn a_rows_alpha_clip_is_its_cutoff_over_its_opacity() {
        let mut world = World::new();
        let cut = |cutoff: f32, opacity: f32| Material {
            texture_id: Some(5),
            alpha_cutoff: cutoff,
            opacity,
            ..Default::default()
        };
        let splat = TerrainSplat {
            weight_texture_id: 1,
            layer_texture_ids: [2; 4],
            layer_normal_texture_ids: [None; 4],
            layer_orm_texture_ids: [None; 4],
            mean_weights: [0.25; 4],
        };
        for statik in [true, false] {
            let cases = [
                (cut(0.5, 0.8), false, 0.625),
                (cut(0.0, 0.8), false, 0.0),
                (cut(0.5, 0.0), false, f32::MAX),
                (cut(0.5, 1.0), true, 0.0),
            ];
            let mut spawned = Vec::new();
            for (i, (mat, terrain, want)) in cases.into_iter().enumerate() {
                let mut e = world.spawn((
                    crate::MeshRenderer {
                        mesh_id: i as u64 + 1,
                    },
                    Transform::default(),
                    mat,
                ));
                if statik {
                    e.insert(LightmapStatic::default());
                }
                if terrain {
                    e.insert(splat);
                }
                spawned.push((e.id(), want));
            }
            let clips: Vec<(u64, f32)> = if statik {
                static_rows(&mut world)
                    .into_iter()
                    .map(|r| (r.mesh_id, r.alpha_clip))
                    .collect()
            } else {
                dynamic_rows(&mut world)
                    .into_iter()
                    .map(|r| (r.mesh_id, r.alpha_clip))
                    .collect()
            };
            assert_eq!(clips.len(), 4, "static {statik}: a row each");
            for (i, (_, want)) in spawned.iter().enumerate() {
                let got = clips.iter().find(|(m, _)| *m == i as u64 + 1).unwrap().1;
                assert_eq!(got, *want, "static {statik}: case {i}");
            }
            for (e, _) in spawned {
                world.despawn(e);
            }
        }
    }
}
