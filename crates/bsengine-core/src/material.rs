use crate::reflect_color::ReflectColor;
use bevy_ecs::prelude::{Component, ReflectComponent};
use bevy_reflect::prelude::ReflectDefault;
use bevy_reflect::Reflect;
use glam::Vec3;

/// PBR (physically-based rendering) surface material properties.
#[derive(Component, Debug, Clone, Reflect)]
#[reflect(Component, Default)]
pub struct Material {
    /// Id of the base color texture asset, or `None` for a flat-colored surface.
    pub texture_id: Option<u64>,
    /// How metallic the surface is, from 0 (dielectric) to 1 (metal).
    pub metallic: f32,
    /// Surface microfacet roughness, from 0 (mirror-smooth) to 1 (fully diffuse).
    pub roughness: f32,
    /// Self-emitted light color, added regardless of scene lighting.
    pub emissive: ReflectColor,
    /// Base (albedo) color of the surface.
    pub base_color: ReflectColor,
    /// How opaque the surface is: 1.0 is solid, 0.0 fully invisible.
    ///
    /// Anything below 1.0 takes the object out of the opaque pass and into the
    /// sorted transparent one. It is a material property alongside `metallic`
    /// and `roughness` rather than a fourth channel on `base_color`, because
    /// [`ReflectColor`] is shared with `emissive` and with light colours, where
    /// an alpha channel would mean nothing.
    pub opacity: f32,
    /// Alpha clipping (a cutout): a pixel whose alpha -- the base colour
    /// texture's alpha times `opacity` -- is below this is not drawn at all,
    /// so it leaves no colour and no depth. 0 is off: no alpha is below it.
    ///
    /// For leaves, fences and hair cards, whose edge is in the texture and
    /// which want neither the transparent pass's sorting nor its cost. One
    /// threshold rather than a mode plus a threshold: Unity's Alpha Clipping
    /// toggle and Threshold, Unreal's Masked blend mode and Opacity Mask Clip
    /// Value, Godot's Alpha Scissor and its threshold and glTF's `MASK` with
    /// `alphaCutoff` all come down to "discard below this", and 0 is a
    /// threshold nothing falls under. Below `opacity` 1 the draw is still
    /// blended, with the pixels under the threshold clipped out of it.
    /// Under MSAA an opaque clipped draw's holes are smoothed by
    /// alpha-to-coverage: the alpha, sharpened to a pixel about the cutoff,
    /// picks the samples covered.
    ///
    /// The depth prepass, the shadow passes (sun, spot and point) and the
    /// light and reflection probes' capture clip by the same rule -- for a
    /// lit custom shader, by its `surface`'s alpha in every one of them. So
    /// do the GI's tracers -- the realtime probes, the ray-traced
    /// reflections and the offline bake, shadow rays included: a ray passes
    /// through where the texture's alpha is under the cutoff over
    /// `opacity`; for a lit custom shader, where its `surface`'s alpha, as
    /// drawn once into its GI layer, is under the cutoff (a hole that moves
    /// with time stays where it was drawn).
    pub alpha_cutoff: f32,
    /// The tangent-space normal map, as a path (or the name a loaded model
    /// registered an embedded image under); empty for none. Read in the
    /// frame of the mesh's tangents -- MikkTSpace's, or the model's own --
    /// with green as +v (glTF's and Blender's convention; a map baked for
    /// DirectX conventions has green flipped). Uploaded linear whatever its
    /// sidecar says: a normal map is data, and decoding it as sRGB would
    /// turn every texel's angle.
    pub normal_map: String,
    /// How far the normal map's x and y tilt the normal: 1 as authored, 0
    /// flat. glTF's `normalTexture.scale`, Unity's "Bump Scale".
    pub normal_scale: f32,
    /// Occlusion, roughness and metallic in one image's R, G and B -- glTF's
    /// packing, and Unreal's and Godot's ORM. G multiplies `roughness` and B
    /// `metallic`, so with a map those two are factors (1 to take the map as
    /// it is); R darkens the indirect light. One image rather than three:
    /// a mesh pipeline may sample sixteen textures and the renderer already
    /// uses most of them. Uploaded linear, like the normal map. Empty for
    /// none.
    pub orm_map: String,
    /// How much the ORM map's R darkens the indirect light: 1 as authored,
    /// 0 to ignore it (an ORM whose R holds something else). glTF's
    /// `occlusionTexture.strength`.
    pub occlusion_strength: f32,
    /// The emitted colour, as an image (sRGB); multiplies `emissive`, so
    /// set that to white to take the map as it is. Empty for none.
    pub emissive_map: String,
}

/// The image this entity wants as its base color texture, named by path.
///
/// Lives beside [`Material`] rather than in the scene crate because it is what
/// a material is *asking for*: the scene writes it, the renderer reads it, and
/// the editor round-trips it, and all three already depend on this crate. Put
/// in the scene crate it would have made the renderer depend on the scene file
/// format, which is not a thing rendering should know about.
///
/// Kept after the texture loads rather than removed. `Material` records only
/// the id it ended up with, and an id cannot be turned back into a path, so
/// removing this would mean the editor could not write the reference back out
/// when saving a scene.
#[derive(Component, Debug, Clone, PartialEq, Default, Reflect)]
#[reflect(Component, Default)]
pub struct TexturePath(pub String);

impl Default for Material {
    fn default() -> Self {
        Self {
            texture_id: None,
            metallic: 0.0,
            roughness: 0.5,
            emissive: Vec3::ZERO.into(),
            base_color: Vec3::ONE.into(),
            opacity: 1.0,
            alpha_cutoff: 0.0,
            normal_map: String::new(),
            normal_scale: 1.0,
            orm_map: String::new(),
            occlusion_strength: 1.0,
            emissive_map: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn material_default_has_no_texture() {
        let m = Material::default();
        assert!(m.texture_id.is_none());
    }

    #[test]
    fn material_default_pbr_values() {
        let m = Material::default();
        assert_eq!(m.metallic, 0.0);
        assert!((m.roughness - 0.5).abs() < 1e-6);
        assert_eq!(m.emissive, Vec3::ZERO.into());
    }

    #[test]
    fn material_is_registered_reflectable() {
        use bevy_reflect::TypeRegistry;
        let mut registry = TypeRegistry::default();
        registry.register::<Material>();
        let registration = registry
            .get(std::any::TypeId::of::<Material>())
            .expect("Material not registered");
        assert_eq!(
            registration.type_info().type_path(),
            "bsengine_core::material::Material"
        );
    }
}
