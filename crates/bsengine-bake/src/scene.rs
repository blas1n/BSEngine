//! What the baker is given: triangles, lights and a sky, in world space.
//!
//! Every light's irradiance is the mesh shader's own formula moved to the CPU
//! (`MESH_WGSL` in `bsengine-rhi-wgpu`): `color * N.L` for the sun,
//! `color * intensity * (1 - d/range)^2 * N.L` for a point light -- a range
//! falloff, not an inverse square --, the same with the cone's smoothstep for a
//! spot, and `radiance * integral(cos)` under the `(1 - (d/range)^4)^2`
//! window for a rect light. A baked light that disagreed with its realtime
//! self would change brightness the moment a surface got a lightmap.
//!
//! Not baked, as the runtime has them: cookies and IES profiles, and each
//! light's `shadows` switch -- in a bake every light is occluded by the static
//! geometry, which is the point of baking it.

use crate::bvh::Bvh;
use crate::sample::Rng;
use glam::{Vec2, Vec3, Vec4};
use std::f32::consts::PI;

/// One static triangle, with what the path tracer needs to shade it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BakeTriangle {
    /// World-space corners.
    pub positions: [Vec3; 3],
    /// World-space vertex normals. Texels interpolate them; the path tracer
    /// shades hits with the flat geometric normal.
    pub normals: [Vec3; 3],
    /// Lightmap coordinates of the renderer's own `[0,1]²` space.
    pub uv2: [Vec2; 3],
    /// Diffuse reflectance, linear: the material's, which [`Self::colors`]
    /// and the texture multiply where a ray lands.
    pub albedo: Vec3,
    /// Emitted radiance, linear, as the material's `emissive`.
    pub emissive: Vec3,
    /// Which renderer (index into the bake's renderer list) it belongs to,
    /// or [`NO_LIGHTMAP`].
    pub renderer: u32,
    /// Texture coordinates (`Vertex::uv`), for a tracer that samples the
    /// surface's albedo texture where a ray meets it.
    pub uv: [Vec2; 3],
    /// Which of the tracer's textures `uv` reads for the albedo, or
    /// [`NO_TEXTURE`]: then `albedo` is the whole of the colour. With one,
    /// `albedo` is the factor the texel is multiplied by. An index into
    /// the bake's [`crate::BakeInput::textures`] -- read by both of its
    /// tracers -- and into the realtime GI's albedo array, a layer each
    /// (`bsengine-rhi-wgpu`'s `gi_albedo`).
    pub texture: u32,
    /// Which of the same textures is the surface's emissive map, read
    /// through the same `uv`, or [`NO_TEXTURE`]: then `emissive` is the
    /// whole of the emission. With one, `emissive` is the factor its texel
    /// is multiplied by, as the mesh shader's `emissive * map`.
    pub emissive_texture: u32,
    /// The corners' vertex colours, linear, white for none: mixed by the
    /// weights of the point a ray lands on and multiplied into
    /// [`Self::albedo`], as the mesh shader multiplies the interpolated
    /// vertex colour into its base colour (`texture * in.col * base_color`).
    /// Unity's meta pass and Unreal's Lightmass both take the surface's
    /// colour from the material as it renders, vertex colour interpolated
    /// across the triangle. Before, the triangle carried the mean of its
    /// three, so a mesh painted with a gradient -- a wall red at its foot
    /// and white at its top -- bounced pink from all of it.
    pub colors: [Vec3; 3],
    /// The alpha below which a ray passes through the triangle, 0 for an
    /// opaque one: the material's `alpha_cutoff` over its `opacity`, so the
    /// test is the mesh shader's `texture.a * opacity < cutoff` on the
    /// texel of [`Self::texture`] alone (1 without one, so a triangle whose
    /// opacity is under its cutoff lets every ray through, as the shader
    /// discards all of it). Every tracer applies it where a ray meets the
    /// triangle, the shadow rays included -- Unreal's any-hit shader for a
    /// Masked material, Unity's lightmapper with an alpha-cutout material.
    /// Before, a leaf card or a fence shadowed and bounced as the solid
    /// quad it is drawn on.
    pub alpha_clip: f32,
}

/// A texture a tracer reads where a ray lands ([`BakeTriangle::texture`],
/// [`BakeTriangle::emissive_texture`]): sRGB RGBA8 texels, row by row --
/// the realtime GI's layers as they are, read back -- sampled as its
/// tracers sample them: bilinear, repeating, the texels decoded to linear
/// before they are mixed (what the GPU's sRGB filtering does). The alpha
/// is read only where a triangle clips ([`BakeTriangle::alpha_clip`]), and
/// is linear as it is stored, as an sRGB format leaves it. At the top level only: a bake's paths average many
/// rays over a texel's footprint, which is the filtering the realtime
/// tracers' ray cones stand in for with a frame's few.
#[derive(Debug, Clone, PartialEq)]
pub struct BakeTexture {
    pub width: u32,
    pub height: u32,
    /// `width * height` texels, the first row first.
    pub texels: Vec<[u8; 4]>,
}

impl BakeTexture {
    /// The linear colour at `uv`, between the four texels nearest it, the
    /// texture repeating past `[0, 1]` either way.
    pub fn sample(&self, uv: Vec2) -> Vec3 {
        self.filtered(uv, |t| {
            Vec4::new(
                srgb_to_linear(t[0]),
                srgb_to_linear(t[1]),
                srgb_to_linear(t[2]),
                0.0,
            )
        })
        .map_or(Vec3::ONE, |c| c.truncate())
    }

    /// The alpha at `uv`, filtered as [`Self::sample`] filters the colour:
    /// what a clipping triangle tests ([`BakeTriangle::alpha_clip`]). 1 for
    /// a texture with too few texels, which reads as white.
    pub fn alpha(&self, uv: Vec2) -> f32 {
        self.filtered(uv, |t| Vec4::splat(f32::from(t[3]) / 255.0))
            .map_or(1.0, |c| c.w)
    }

    /// `decode`d texels mixed between the four nearest `uv`, the texture
    /// repeating past `[0, 1]` either way; `None` when it has too few.
    fn filtered(&self, uv: Vec2, decode: impl Fn([u8; 4]) -> Vec4) -> Option<Vec4> {
        let (w, h) = (self.width.max(1) as i64, self.height.max(1) as i64);
        if self.texels.len() < (w * h) as usize {
            return None;
        }
        // Texel centres at `(i + 0.5) / w`, as a GPU sampler puts them.
        let x = uv.x * w as f32 - 0.5;
        let y = uv.y * h as f32 - 0.5;
        let (x0, y0) = (x.floor(), y.floor());
        let (fx, fy) = (x - x0, y - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let at = |xi: i64, yi: i64| {
            decode(self.texels[(yi.rem_euclid(h) * w + xi.rem_euclid(w)) as usize])
        };
        let top = at(x0, y0).lerp(at(x0 + 1, y0), fx);
        let bottom = at(x0, y0 + 1).lerp(at(x0 + 1, y0 + 1), fx);
        Some(top.lerp(bottom, fy))
    }
}

/// An sRGB byte as linear light: the transfer function an `Rgba8UnormSrgb`
/// texture is read through, from a table built once.
fn srgb_to_linear(c: u8) -> f32 {
    static TABLE: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            let c = i as f32 / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        })
    })[c as usize]
}

/// [`BakeTriangle::texture`] for a triangle whose colour is its `albedo`
/// alone.
pub const NO_TEXTURE: u32 = u32::MAX;

/// [`BakeTriangle::renderer`] for a triangle that blocks and bounces light
/// but has no lightmap of its own: it is in the tree every ray is traced
/// through, and covers no texel of the atlas. A terrain, which the probes
/// light (Unity's "Contribute GI" with "Receive GI: Light Probes"): left out
/// of the bake altogether, a house on a green field baked as if it floated
/// in the sky -- lit from below by it, and with no green on its walls.
pub const NO_LIGHTMAP: u32 = u32::MAX;

/// Whether a light's direct light is baked as well as its bounces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contribution {
    /// Bounces only: the runtime still draws its direct light.
    Indirect,
    /// Direct light and shadows too; the runtime skips it on lightmapped
    /// surfaces.
    Baked,
}

/// A light, in the units the mesh shader uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BakeLight {
    Directional {
        /// The direction the light travels (the shader's `light.direction`).
        direction: Vec3,
        /// Colour times intensity.
        color: Vec3,
        contribution: Contribution,
    },
    Point {
        position: Vec3,
        color: Vec3,
        intensity: f32,
        range: f32,
        contribution: Contribution,
    },
    Spot {
        position: Vec3,
        /// The way the cone points.
        direction: Vec3,
        color: Vec3,
        intensity: f32,
        range: f32,
        inner_cos: f32,
        outer_cos: f32,
        contribution: Contribution,
    },
    Rect {
        /// Centre of the panel.
        position: Vec3,
        /// Half the panel along its width and height, in world space. It
        /// shines out of the side `half_width x half_height` points away from.
        half_width: Vec3,
        half_height: Vec3,
        /// `color * intensity`: the radiance the panel emits.
        radiance: Vec3,
        range: f32,
        contribution: Contribution,
        /// A tube (`AreaLightShape::Tube`): `half_width` is half its axis,
        /// `half_height`'s length its radius, and it shines all round --
        /// integrated along its axis line, as the renderer's `ltc_line` is.
        tube: bool,
    },
}

impl BakeLight {
    pub fn contribution(&self) -> Contribution {
        match *self {
            Self::Directional { contribution, .. }
            | Self::Point { contribution, .. }
            | Self::Spot { contribution, .. }
            | Self::Rect { contribution, .. } => contribution,
        }
    }
}

/// Points on a rect light per irradiance estimate, stratified 4x4.
const RECT_SAMPLES: u32 = 4;
/// How far a shadow ray starts off the surface, and stops short of a light.
pub(crate) const EPS: f32 = 1e-3;

/// Irradiance `E` from `light` at `p` on a surface facing `n`, shadowed by
/// `bvh`. The mesh shader's diffuse is `kd * albedo / PI * E`.
pub(crate) fn irradiance(light: &BakeLight, p: Vec3, n: Vec3, bvh: &Bvh, rng: &mut Rng) -> Vec3 {
    match *light {
        BakeLight::Directional {
            direction, color, ..
        } => {
            let l = -direction.normalize();
            let n_dot_l = n.dot(l);
            if n_dot_l <= 0.0 || bvh.occluded(p, l, f32::INFINITY) {
                return Vec3::ZERO;
            }
            color * n_dot_l
        }
        BakeLight::Point {
            position,
            color,
            intensity,
            range,
            ..
        } => {
            let to = position - p;
            let d = to.length();
            if d >= range || d <= 0.0 {
                return Vec3::ZERO;
            }
            let l = to / d;
            let n_dot_l = n.dot(l);
            if n_dot_l <= 0.0 || bvh.occluded(p, l, d - EPS) {
                return Vec3::ZERO;
            }
            let t = 1.0 - d / range;
            color * (intensity * t * t) * n_dot_l
        }
        BakeLight::Spot {
            position,
            direction,
            color,
            intensity,
            range,
            inner_cos,
            outer_cos,
            ..
        } => {
            let to = position - p;
            let d = to.length();
            if d >= range || d <= 0.0 {
                return Vec3::ZERO;
            }
            let l = to / d;
            let spot = smoothstep(outer_cos, inner_cos, (-l).dot(direction.normalize()));
            let n_dot_l = n.dot(l);
            if spot <= 0.0 || n_dot_l <= 0.0 || bvh.occluded(p, l, d - EPS) {
                return Vec3::ZERO;
            }
            let t = 1.0 - d / range;
            color * (intensity * t * t * spot) * n_dot_l
        }
        BakeLight::Rect {
            position,
            half_width,
            half_height,
            radiance,
            range,
            tube,
            ..
        } => {
            let d = (position - p).length() / range.max(1e-4);
            let w = (1.0 - d * d * d * d).clamp(0.0, 1.0);
            let window = w * w;
            if window <= 0.0 {
                return Vec3::ZERO;
            }
            if tube {
                return radiance
                    * tube_form(bvh, rng, p, n, position, half_width, half_height.length())
                    * window;
            }
            let cross = half_width.cross(half_height);
            let area = 4.0 * cross.length();
            if area <= 0.0 {
                return Vec3::ZERO;
            }
            let light_n = -cross.normalize();
            // Stratified points on the panel: E = L * integral(cos_s * cos_l / r^2 dA).
            let mut sum = 0.0;
            for i in 0..RECT_SAMPLES {
                for j in 0..RECT_SAMPLES {
                    let u = (i as f32 + rng.next_f32()) / RECT_SAMPLES as f32 * 2.0 - 1.0;
                    let v = (j as f32 + rng.next_f32()) / RECT_SAMPLES as f32 * 2.0 - 1.0;
                    let q = position + half_width * u + half_height * v;
                    let to = q - p;
                    let r2 = to.length_squared();
                    if r2 <= 1e-12 {
                        continue;
                    }
                    let r = r2.sqrt();
                    let l = to / r;
                    let cos_s = n.dot(l);
                    let cos_l = light_n.dot(-l);
                    if cos_s <= 0.0 || cos_l <= 0.0 || bvh.occluded(p, l, r - EPS) {
                        continue;
                    }
                    sum += cos_s * cos_l / r2;
                }
            }
            radiance * (sum * area / (RECT_SAMPLES * RECT_SAMPLES) as f32) * window
        }
    }
}

/// `E / L` from a tube of `radius` round the axis `centre +- half_axis`:
/// the strip `2 radius` wide the renderer stands the tube in for
/// (`ltc_line`), whose solid angle per length is `2 radius sin(alpha) / r^2`,
/// so `E = L * integral(cos_s 2 radius sin(alpha) / r^2 dl)`.
///
/// Stratified in the angle `theta` along the line from its nearest point,
/// `d` away, not in length: with `l = d tan(theta)` the integrand is
/// `cos_s cos(theta) / d`, smooth, where in length it is a spike `d` wide
/// that sixteen points along a long tube land on or miss. Shadowed toward
/// each point on the axis.
fn tube_form(
    bvh: &Bvh,
    rng: &mut Rng,
    p: Vec3,
    n: Vec3,
    centre: Vec3,
    half_axis: Vec3,
    radius: f32,
) -> f32 {
    let half_len = half_axis.length();
    if half_len <= 0.0 {
        return 0.0;
    }
    let axis = half_axis / half_len;
    let rel = centre - p;
    let along = rel.dot(axis);
    let foot = rel - axis * along;
    let d = foot.length();
    // On the axis line itself: seen end on, the strip has no length.
    if d <= 1e-6 {
        return 0.0;
    }
    let (t1, t2) = ((along - half_len).atan2(d), (along + half_len).atan2(d));
    let samples = RECT_SAMPLES * RECT_SAMPLES;
    let mut sum = 0.0;
    for i in 0..samples {
        let theta = t1 + (t2 - t1) * (i as f32 + rng.next_f32()) / samples as f32;
        let to = foot + axis * (d * theta.tan());
        let r = to.length();
        let l = to / r;
        let cos_s = n.dot(l);
        if cos_s <= 0.0 || bvh.occluded(p, l, r - EPS) {
            continue;
        }
        sum += cos_s * theta.cos();
    }
    2.0 * radius * sum * (t2 - t1) / (samples as f32 * d)
}

/// The direction `light`'s light arrives at `p` from: toward the light, a
/// unit vector. For a rect light, toward its centre -- what a directional
/// lightmap keeps of it (the panel's spread is in the irradiance already).
pub(crate) fn light_direction(light: &BakeLight, p: Vec3) -> Vec3 {
    match *light {
        BakeLight::Directional { direction, .. } => -direction.normalize_or_zero(),
        BakeLight::Point { position, .. }
        | BakeLight::Spot { position, .. }
        | BakeLight::Rect { position, .. } => (position - p).normalize_or_zero(),
    }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// What a ray that leaves the scene sees.
#[derive(Debug, Clone, PartialEq)]
pub enum Sky {
    /// The same radiance from every direction: the runtime's flat `ambient`,
    /// which it adds as `ambient * albedo` -- exactly a uniform sky's
    /// `E / PI`.
    Uniform(Vec3),
    /// An equirectangular panorama, linear and already multiplied by the
    /// skybox's intensity, read by direction exactly as the sky shader reads
    /// it: `u = atan2(z, x) / 2pi + 1/2`, `v = 1/2 - asin(y) / pi`.
    Equirect {
        width: u32,
        height: u32,
        texels: Vec<Vec3>,
    },
}

impl Sky {
    pub fn radiance(&self, dir: Vec3) -> Vec3 {
        match self {
            Self::Uniform(l) => *l,
            Self::Equirect {
                width,
                height,
                texels,
            } => {
                if texels.is_empty() {
                    return Vec3::ZERO;
                }
                let u = dir.z.atan2(dir.x) / (2.0 * PI) + 0.5;
                let v = 0.5 - dir.y.clamp(-1.0, 1.0).asin() / PI;
                let x = ((u * *width as f32) as u32).min(width - 1);
                let y = ((v * *height as f32) as u32).min(height - 1);
                texels[(y * width + x) as usize]
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nothing() -> Bvh {
        Bvh::build(&[])
    }

    /// The point light's falloff is the shader's `(1 - d/range)^2`, not an
    /// inverse square. At distance 1 of range 4 the two differ (0.5625 against
    /// 1): a first version measured at distance 2, where both are 0.25, and
    /// an inverse-square mutation passed it.
    #[test]
    fn a_point_light_falls_off_as_the_shader_does() {
        let light = BakeLight::Point {
            position: Vec3::new(0.0, 1.0, 0.0),
            color: Vec3::ONE,
            intensity: 3.0,
            range: 4.0,
            contribution: Contribution::Indirect,
        };
        let e = irradiance(&light, Vec3::ZERO, Vec3::Y, &nothing(), &mut Rng::new(0));
        assert!((e.x - 3.0 * 0.5625).abs() < 1e-5, "{e}");
        let beyond = irradiance(
            &light,
            Vec3::new(0.0, -4.0, 0.0),
            Vec3::Y,
            &nothing(),
            &mut Rng::new(0),
        );
        assert_eq!(beyond, Vec3::ZERO, "past the range, nothing");
    }

    /// A spot light lights its axis fully, nothing outside its outer cone,
    /// and blends between the two with the shader's smoothstep.
    #[test]
    fn a_spot_light_lights_inside_its_cone_only() {
        let light = BakeLight::Spot {
            position: Vec3::new(0.0, 1.0, 0.0),
            direction: Vec3::NEG_Y,
            color: Vec3::ONE,
            intensity: 2.0,
            range: 4.0,
            inner_cos: 20f32.to_radians().cos(),
            outer_cos: 30f32.to_radians().cos(),
            contribution: Contribution::Indirect,
        };
        let e = |x: f32| {
            irradiance(
                &light,
                Vec3::new(x, 0.0, 0.0),
                Vec3::Y,
                &nothing(),
                &mut Rng::new(0),
            )
        };
        let axis = e(0.0);
        assert!((axis.x - 2.0 * 0.5625).abs() < 1e-5, "on the axis: {axis}");
        // tan(40 deg) ~= 0.84: well outside the 30-degree cone.
        assert_eq!(e(0.84), Vec3::ZERO, "outside the cone");
        // tan(25 deg) ~= 0.466: between inner and outer, partly lit.
        let rim = e(0.466);
        assert!(
            rim.x > 0.0 && rim.x < axis.x * 0.9,
            "the rim blends: {rim} vs {axis}"
        );
    }

    /// Closed form: a small square panel of side `s` straight above a patch
    /// at height `h`, facing it, gives `E ~= L * s^2 / h^2` (the far-field
    /// limit, where cos ~= 1 on both ends). Pins the area, the sign of the
    /// panel's normal and the sample weighting.
    #[test]
    fn a_rect_light_gives_the_far_field_irradiance() {
        let (s, h) = (0.2f32, 2.0f32);
        let light = BakeLight::Rect {
            position: Vec3::new(0.0, h, 0.0),
            // half_width x half_height = X x -Z = +Y, so it shines down (-Y).
            half_width: Vec3::X * (s / 2.0),
            half_height: Vec3::NEG_Z * (s / 2.0),
            radiance: Vec3::splat(10.0),
            range: 1000.0,
            contribution: Contribution::Baked,
            tube: false,
        };
        let e = irradiance(&light, Vec3::ZERO, Vec3::Y, &nothing(), &mut Rng::new(0));
        let want = 10.0 * s * s / (h * h);
        assert!((e.x / want - 1.0).abs() < 0.01, "{} vs {want}", e.x);
        // Turned to shine up, it lights nothing below it.
        let up = BakeLight::Rect {
            position: Vec3::new(0.0, h, 0.0),
            half_width: Vec3::X * (s / 2.0),
            half_height: Vec3::Z * (s / 2.0),
            radiance: Vec3::splat(10.0),
            range: 1000.0,
            contribution: Contribution::Baked,
            tube: false,
        };
        assert_eq!(
            irradiance(&up, Vec3::ZERO, Vec3::Y, &nothing(), &mut Rng::new(0)),
            Vec3::ZERO
        );
    }

    /// Closed form: under an infinitely long cylinder of radius `r` lying
    /// parallel at height `h`, the form factor is `r / h`, so `E = pi L r /
    /// h` -- a tube 40 long stands in for one, short of it by 0.1%. Pins the
    /// strip's width, the angle stratification (sixteen points in length
    /// along a tube this long land on a peak one unit wide or miss it) and
    /// the cosine. Turned about its own axis, the same; a short one, less;
    /// half sunk below the horizon, as its upper half; and seen end on,
    /// nothing.
    #[test]
    fn a_tube_light_gives_the_cylinders_irradiance() {
        let (r, h) = (0.05f32, 1.0f32);
        let tube = |half_axis: Vec3, half_height: Vec3, position: Vec3| BakeLight::Rect {
            position,
            half_width: half_axis,
            half_height,
            radiance: Vec3::splat(10.0),
            range: 1000.0,
            contribution: Contribution::Baked,
            tube: true,
        };
        let e = |light: &BakeLight| {
            irradiance(light, Vec3::ZERO, Vec3::Y, &nothing(), &mut Rng::new(7)).x
        };
        let above = Vec3::new(0.0, h, 0.0);
        let long = e(&tube(Vec3::X * 20.0, Vec3::Y * r, above));
        let want = std::f32::consts::PI * 10.0 * r / h;
        assert!((long / want - 1.0).abs() < 0.01, "{long} vs {want}");
        assert_eq!(
            e(&tube(Vec3::X * 20.0, Vec3::Z * r, above)),
            long,
            "turned about its axis, the same"
        );
        let short = e(&tube(Vec3::X * 0.5, Vec3::Y * r, above));
        assert!(
            short < long * 0.8 && short > 0.0,
            "a short one, less: {short}"
        );
        // Upright beside the patch, half sunk below its plane: the half below
        // the horizon adds nothing.
        let sunk = e(&tube(Vec3::Y * 0.5, Vec3::X * r, Vec3::new(0.5, 0.0, 0.0)));
        let upper = e(&tube(
            Vec3::Y * 0.25,
            Vec3::X * r,
            Vec3::new(0.5, 0.25, 0.0),
        ));
        assert!(upper > 0.0, "premise: the upper half lights the patch");
        assert!(
            (sunk / upper - 1.0).abs() < 0.02,
            "half below the horizon, as its upper half: {sunk} against {upper}"
        );
        assert_eq!(
            e(&tube(Vec3::Y * 0.5, Vec3::X * r, above)),
            0.0,
            "end on, nothing"
        );
    }

    /// An occluder between the surface and the sun blocks it.
    #[test]
    fn a_shadow_ray_blocks_the_sun() {
        let roof = [
            Vec3::new(-5.0, 1.0, -5.0),
            Vec3::new(5.0, 1.0, -5.0),
            Vec3::new(0.0, 1.0, 5.0),
        ];
        let sun = BakeLight::Directional {
            direction: Vec3::NEG_Y,
            color: Vec3::ONE,
            contribution: Contribution::Baked,
        };
        let open = irradiance(&sun, Vec3::ZERO, Vec3::Y, &nothing(), &mut Rng::new(0));
        let shaded = irradiance(
            &sun,
            Vec3::ZERO,
            Vec3::Y,
            &Bvh::build(&[roof]),
            &mut Rng::new(0),
        );
        assert_eq!(open, Vec3::ONE, "premise: unshaded it is lit");
        assert_eq!(shaded, Vec3::ZERO);
    }

    /// The panorama is read with the sky shader's mapping: straight up is
    /// the top row, and +X is the middle column's right-hand neighbour
    /// boundary (u = 0.5).
    #[test]
    fn the_sky_is_read_as_the_sky_shader_reads_it() {
        let (w, h) = (4u32, 2u32);
        let mut texels = vec![Vec3::ZERO; 8];
        texels[2] = Vec3::X; // top row, u in [0.5, 0.75)
        let sky = Sky::Equirect {
            width: w,
            height: h,
            texels,
        };
        // Up and slightly toward +X, +Z: u just above 0.5, v near 0.
        let dir = Vec3::new(0.2, 0.9, 0.05).normalize();
        assert_eq!(sky.radiance(dir), Vec3::X);
        assert_eq!(
            sky.radiance(Vec3::NEG_Y),
            Vec3::ZERO,
            "the bottom row is black"
        );
    }

    /// `BakeTexture::sample` is a GPU sampler's bilinear, repeating read of
    /// an sRGB texture: a texel's centre is its colour, linear; halfway
    /// between two texels is their mean, past either edge too (the texture
    /// repeats); and the mix is of linear values, not of the bytes.
    #[test]
    fn a_texture_samples_as_a_repeating_bilinear_srgb_read() {
        let t = BakeTexture {
            width: 2,
            height: 1,
            texels: vec![[255, 0, 0, 255], [0, 128, 0, 255]],
        };
        let grey = 0.215_861_6; // 128 through the sRGB curve
        let close = |a: Vec3, b: Vec3| (a - b).length() < 1e-5;
        assert!(close(t.sample(Vec2::new(0.25, 0.5)), Vec3::X));
        assert!(close(
            t.sample(Vec2::new(0.75, 0.5)),
            Vec3::new(0.0, grey, 0.0)
        ));
        let half = Vec3::new(0.5, grey * 0.5, 0.0);
        assert!(close(t.sample(Vec2::new(0.5, 0.5)), half));
        // Between the last texel and the first, repeating -- either way.
        assert!(
            close(t.sample(Vec2::new(0.0, 0.5)), half),
            "{}",
            t.sample(Vec2::new(0.0, 0.5))
        );
        assert!(close(t.sample(Vec2::new(1.0, 0.5)), half));
        assert!(close(t.sample(Vec2::new(-0.75, 0.5)), Vec3::X));
        assert!(close(t.sample(Vec2::new(1.25, 3.5)), Vec3::X));
    }
}
