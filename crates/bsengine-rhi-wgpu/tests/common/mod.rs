//! Stands an offscreen renderer up, draws one frame, and answers questions
//! about the pixels.
//!
//! `render_frame` takes twenty-six arguments. Spelling them all out in every
//! test would bury what each test is actually about, so `Scene` carries
//! defaults and a test fills in only what it cares about.
//!
//! The scene description here is deliberately the harness's own rather than the
//! engine's `LightData`/`MaterialParams`. Those are plain data with no `Clone`,
//! because the real caller builds them fresh each frame from ECS state. Rather
//! than derive `Clone` on engine types for a test's convenience, the harness
//! keeps its own description and converts at the call.

#![allow(dead_code)] // each test binary uses a different part of this

use std::collections::HashMap;

use bsengine_rhi_wgpu::surface::{LightData, MaterialParams, PointLightEntry, WgpuSurface};
use bsengine_rhi_wgpu::{cube_vertices, plane_vertices, GpuMeshRegistry, GpuTextureRegistry};
use glam::{Mat4, Quat, Vec3};

/// Width is not a multiple of 64, so `read_pixels` must go through its row
/// padding path: `200 * 4 = 800`, and `800 % 256 = 32`.
pub const WIDTH: u32 = 200;
pub const HEIGHT: u32 = 150;

/// One draw as `WgpuSurface` takes it: mesh, transform, texture, material,
/// custom shader path.
type DrawCall = (u64, Mat4, Option<u64>, MaterialParams, Option<String>);

/// One object in a frame.
pub struct Draw {
    pub mesh: u64,
    pub transform: Mat4,
    pub texture: Option<u64>,
    pub base_color: Vec3,
    pub emissive: Vec3,
    pub metallic: f32,
    pub roughness: f32,
    pub opacity: f32,
    /// `MaterialParams::alpha_cutoff`: 0 clips nothing.
    pub alpha_cutoff: f32,
    pub custom_shader: Option<String>,
    /// Where the object was last frame, for the velocity output; `None`
    /// means it did not move.
    pub previous: Option<Mat4>,
    /// The baked lightmap it is lit from: a texture id from the registry and
    /// the `[scale_x, scale_y, offset_x, offset_y]` rectangle it owns.
    pub lightmap: Option<(u64, [f32; 4])>,
    /// The lightmap's directions (a registry id): a directional lightmap.
    pub lightmap_direction: Option<u64>,
    /// A tangent-space normal map (a registry id, uploaded linear) and the
    /// strength it is applied at.
    pub normal_map: Option<(u64, f32)>,
    /// An ORM map (a registry id, uploaded linear) and the occlusion strength.
    pub orm_map: Option<(u64, f32)>,
    /// An emissive map (a registry id, colour).
    pub emissive_map: Option<u64>,
}

impl Draw {
    pub fn new(mesh: u64, position: Vec3) -> Self {
        Self {
            mesh,
            transform: Mat4::from_translation(position),
            texture: None,
            base_color: Vec3::ONE,
            emissive: Vec3::ZERO,
            metallic: 0.0,
            roughness: 0.5,
            opacity: 1.0,
            alpha_cutoff: 0.0,
            custom_shader: None,
            previous: None,
            lightmap: None,
            normal_map: None,
            lightmap_direction: None,
            orm_map: None,
            emissive_map: None,
        }
    }

    /// Shaded with `texture` as its ORM map, occlusion at `strength`.
    #[allow(dead_code)] // pixels_orm_emissive.rs and pixels_reflection_probe.rs only
    pub fn orm_mapped(mut self, texture: u64, strength: f32) -> Self {
        self.orm_map = Some((texture, strength));
        self
    }

    /// Emitting through `texture`, times its emissive colour.
    #[allow(dead_code)] // pixels_orm_emissive.rs and pixels_reflection_probe.rs only
    pub fn emissive_mapped(mut self, texture: u64) -> Self {
        self.emissive_map = Some(texture);
        self
    }

    /// Shaded with `texture` as its normal map, at `scale`.
    #[allow(dead_code)] // pixels_normal_map.rs, pixels_reflection_probe.rs and pixels_shadergraph.rs only
    pub fn normal_mapped(mut self, texture: u64, scale: f32) -> Self {
        self.normal_map = Some((texture, scale));
        self
    }

    /// Lit from `texture`'s `scale_offset` rectangle instead of the ambient.
    pub fn lightmapped(mut self, texture: u64, scale_offset: [f32; 4]) -> Self {
        self.lightmap = Some((texture, scale_offset));
        self
    }

    /// And the lightmap is directional: `directions` holds where its light
    /// came from.
    #[allow(dead_code)] // only pixels_lightmap.rs bakes directions
    pub fn directional(mut self, directions: u64) -> Self {
        self.lightmap_direction = Some(directions);
        self
    }

    pub fn colour(mut self, rgb: Vec3) -> Self {
        self.base_color = rgb;
        self
    }

    pub fn emissive(mut self, rgb: Vec3) -> Self {
        self.emissive = rgb;
        self
    }

    pub fn scaled(mut self, scale: Vec3, position: Vec3) -> Self {
        self.transform = Mat4::from_scale_rotation_translation(scale, Quat::IDENTITY, position);
        self
    }

    /// Rotates the draw about Z, keeping its current scale and translation.
    ///
    /// Exists for the antialiasing tests: an axis-aligned box lands on exact
    /// pixel columns and rows and so has no stair-steps to smooth, which makes
    /// it useless as a fixture for anything about edge quality. Turning it a
    /// few degrees puts the silhouette across the pixel grid at an angle,
    /// which is where aliasing actually lives.
    /// Says the object stood at `previous` last frame: its velocity this
    /// frame is the move from there to where it is now.
    pub fn moved_from(mut self, previous: Mat4) -> Self {
        self.previous = Some(previous);
        self
    }

    pub fn rotated_z(mut self, radians: f32) -> Self {
        let (scale, _, translation) = self.transform.to_scale_rotation_translation();
        self.transform = Mat4::from_scale_rotation_translation(
            scale,
            Quat::from_rotation_z(radians),
            translation,
        );
        self
    }

    pub fn textured(mut self, id: u64) -> Self {
        self.texture = Some(id);
        self
    }

    /// 1.0 makes `base_color` the reflectance; 0.0 leaves the dielectric
    /// `f0 = 0.04`.
    pub fn metallic(mut self, m: f32) -> Self {
        self.metallic = m;
        self
    }

    pub fn roughness(mut self, r: f32) -> Self {
        self.roughness = r;
        self
    }

    /// Below 1.0 sends the draw to the transparent pass.
    pub fn opacity(mut self, a: f32) -> Self {
        self.opacity = a;
        self
    }

    /// Clips the pixels whose alpha (texture alpha times opacity) is below
    /// `cutoff`.
    #[allow(dead_code)] // pixels_alpha_clip.rs only
    pub fn clipped(mut self, cutoff: f32) -> Self {
        self.alpha_cutoff = cutoff;
        self
    }

    pub fn shader(mut self, path: &str) -> Self {
        self.custom_shader = Some(path.to_string());
        self
    }

    fn material(&self) -> MaterialParams {
        MaterialParams {
            metallic: self.metallic,
            roughness: self.roughness,
            emissive: self.emissive,
            base_color: self.base_color,
            opacity: self.opacity,
            alpha_cutoff: self.alpha_cutoff,
            lightmap: self.lightmap.map(|(texture_id, scale_offset)| {
                bsengine_rhi_wgpu::LightmapParams {
                    texture_id,
                    direction_id: self.lightmap_direction,
                    scale_offset,
                }
            }),
            normal_texture: self.normal_map.map(|(t, _)| t),
            normal_scale: self.normal_map.map_or(1.0, |(_, s)| s),
            orm_texture: self.orm_map.map(|(t, _)| t),
            occlusion_strength: self.orm_map.map_or(1.0, |(_, s)| s),
            emissive_texture: self.emissive_map,
        }
    }
}

/// A point light, in the harness's own terms so a `Scene` can be built twice.
#[derive(Clone)]
pub struct PointLight {
    pub position: Vec3,
    pub color: Vec3,
    pub intensity: f32,
    pub range: f32,
}

/// Lighting for a frame.
#[derive(Clone)]
pub struct Light {
    pub direction: Vec3,
    pub color: Vec3,
    pub ambient: Vec3,
    pub points: Vec<PointLight>,
    /// Rect lights, as the renderer takes them.
    pub rects: Vec<bsengine_rhi_wgpu::area_light::RectLightEntry>,
    /// Spot lights, as the renderer takes them -- cookie ids included, so a
    /// test names a texture it uploaded through the registry.
    pub spots: Vec<bsengine_rhi_wgpu::SpotLightEntry>,
    /// Point lights as the renderer takes them, after `points` -- for a test
    /// that needs a cookie or a rotation, which `PointLight` does not carry.
    pub point_entries: Vec<PointLightEntry>,
    /// The sun's direct light is baked: lightmapped draws skip it.
    pub sun_baked: bool,
}

impl Default for Light {
    fn default() -> Self {
        Self {
            direction: Vec3::new(-0.4, -0.8, -0.4).normalize(),
            color: Vec3::ONE,
            ambient: Vec3::splat(0.15),
            points: Vec::new(),
            rects: Vec::new(),
            spots: Vec::new(),
            point_entries: Vec::new(),
            sun_baked: false,
        }
    }
}

impl Light {
    fn to_engine(&self) -> LightData {
        LightData {
            direction: self.direction,
            color: self.color,
            ambient: self.ambient,
            point_lights: self
                .points
                .iter()
                .map(|p| PointLightEntry {
                    position: p.position,
                    color: p.color,
                    intensity: p.intensity,
                    range: p.range,
                    rotation: Quat::IDENTITY,
                    cookie: None,
                    baked: false,
                })
                .chain(self.point_entries.iter().cloned())
                .collect(),
            spot_lights: self.spots.clone(),
            rect_lights: self.rects.clone(),
            sun_baked: self.sun_baked,
        }
    }
}

/// A mouse for one frame: see [`Scene::pointer`].
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // only pixels_ui.rs moves the mouse
pub struct Pointer {
    /// Window pixels, top-left origin.
    pub x: f32,
    pub y: f32,
    /// The left button went down this frame...
    pub pressed: bool,
    /// ...and came up this frame.
    pub released: bool,
}

/// Everything that goes into one frame. The default is "nothing in front of
/// the camera".
pub struct Scene {
    pub draws: Vec<Draw>,
    pub light: Light,
    pub camera_pos: Vec3,
    pub look_at: Vec3,
    /// GPU texture ids for UI image paths, as `bsengine-render` resolves them
    /// from its texture cache.
    ///
    /// Supplied by the test rather than looked up, because the cache lives in a
    /// crate this one cannot depend on. A test that wants an image on screen
    /// uploads a texture through the registry and names it here.
    pub ui_textures: HashMap<String, u64>,
    /// UI widgets to draw this frame.
    ///
    /// Exposed because the harness used to build a `UiState::default()`
    /// internally, which left every widget kind and every layout rule
    /// unobservable from a pixel test -- the renderer could have ignored them
    /// entirely and nothing here would have noticed.
    pub ui: bsengine_core::UiState,
    /// The mouse for this frame: the cursor in window *pixels*, and whether the
    /// left button went down and came up in it (one click, in one frame).
    /// `None` -- every scene before UI scaling -- is a cursor at the origin
    /// with no button, which is what these tests always passed.
    ///
    /// Exposed because the cursor is the one input that has to be converted
    /// from pixels to UI units when the UI is scaled, and nothing could press
    /// a scaled button to see whether the conversion happened.
    pub pointer: Option<Pointer>,
    /// Cross-fade width at each cascade boundary, as a fraction of that
    /// cascade's far distance.
    ///
    /// Exposed so a test can render the same scene with and without the fade
    /// and compare. Without an override the blend is whatever the engine
    /// defaults to, and nothing observes whether the shader's mix runs at all.
    pub shadow_blend: f32,
    /// Whether shadow edges are filtered (`ShadowSettings::soft`); the
    /// engine's default unless a test is comparing the two.
    pub soft_shadows: bool,
    /// Decals to project this frame.
    ///
    /// The renderer's own type rather than a harness-side description: the
    /// conversion from a `Decal` component lives in `bsengine-render`, and a
    /// second copy of it here would be a rule implemented twice -- the harness
    /// would pass whichever version it reimplemented, and a change to the real
    /// one would leave every pixel test still green.
    pub decals: Vec<bsengine_rhi_wgpu::decals::DecalDraw>,
    /// Terrain chunks: `(mesh, model, four layer textures, weight texture, four
    /// layer normal maps)`.
    ///
    /// Exposed because terrain had no pixel coverage at all -- `terrain_draw`
    /// calls `render_frame` directly and only checks that nothing panics, so
    /// anything terrain *renders* was unobservable from a test.
    pub terrain: Vec<bsengine_rhi_wgpu::TerrainDrawCall>,
    pub bloom: Option<bsengine_core::Bloom>,
    pub tone_map: Option<bsengine_core::ToneMap>,
    pub ssao: Option<bsengine_core::AmbientOcclusion>,
    /// Screen-space reflections. Absent means off, exactly as on a real camera.
    pub ssr: Option<bsengine_core::ScreenSpaceReflections>,
    /// Screen-space GI on the camera, or `None`.
    pub ssgi: Option<bsengine_core::ScreenSpaceGlobalIllumination>,
    /// Absent means off, exactly as it does on a real camera. Note that
    /// `render` shows almost nothing of TAA even when this is set -- it
    /// accumulates over frames, so use [`Harness::render_converged`].
    pub taa: Option<bsengine_core::Taa>,
    /// A baked light-probe volume, or `None` for the IBL/flat-ambient path.
    ///
    /// The box is **centred on the world origin**. The component itself only
    /// carries half-extents; in the engine the centre comes from the entity's
    /// `Transform`, and this harness has no entities, so the origin stands in
    /// for one. A test that wants a surface outside the volume moves the
    /// surface, not the box.
    pub light_probes: Option<bsengine_core::LightProbeVolume>,
    /// Reflection probes, as the render system hands them to the surface --
    /// with their centres, since this harness has no entities to take a
    /// position from. Empty means none: the sky (or nothing) is reflected.
    pub reflection_probes: Vec<bsengine_rhi_wgpu::ReflectionProbeParams>,
    /// Volumetric fog for this camera, or `None` for no fog at all -- which is
    /// exactly what an absent component means on a real camera, and what every
    /// other test file in this directory leaves it as.
    pub fog: Option<bsengine_core::VolumetricFog>,
    /// Colour grading for this camera, or `None` for none -- what an
    /// absent component means on a real camera.
    pub color_grading: Option<bsengine_core::ColorGrading>,
    pub vignette: Option<bsengine_core::Vignette>,
    /// Depth of field for this camera, or `None` for none.
    pub depth_of_field: Option<bsengine_core::DepthOfField>,
    /// MSAA sample count for the geometry passes: 1 (the default) is off.
    pub msaa: u32,
    /// Motion blur for this camera, or `None` for none.
    pub motion_blur: Option<bsengine_core::MotionBlur>,
    /// FXAA for this camera, or `None` for none.
    pub fxaa: Option<bsengine_core::Fxaa>,
    /// SMAA for this camera, or `None` for none.
    pub smaa: Option<bsengine_core::Smaa>,
    pub hud: HashMap<String, String>,
    pub with_skybox: bool,
    /// Particle batches for the pass that runs after transparency.
    pub particles: Vec<bsengine_rhi_wgpu::particles::ParticleBatch>,
    /// GPU emitters' steps, run through the surface's compute pass before
    /// the frame, as the render system does.
    pub gpu_particles: Vec<bsengine_rhi_wgpu::gpu_particles::GpuEmitterFrame>,
}

impl Default for Scene {
    fn default() -> Self {
        Self {
            draws: Vec::new(),
            decals: Vec::new(),
            terrain: Vec::new(),
            light: Light::default(),
            camera_pos: Vec3::new(0.0, 0.0, 5.0),
            look_at: Vec3::ZERO,
            ui: bsengine_core::UiState::default(),
            pointer: None,
            ui_textures: HashMap::new(),
            shadow_blend: bsengine_core::shadow_config::DEFAULT_CASCADE_BLEND,
            soft_shadows: bsengine_core::shadow_config::DEFAULT_SOFT_SHADOWS,
            bloom: None,
            tone_map: None,
            ssao: None,
            ssr: None,
            ssgi: None,
            taa: None,
            light_probes: None,
            reflection_probes: Vec::new(),
            fog: None,
            color_grading: None,
            vignette: None,
            depth_of_field: None,
            msaa: 1,
            motion_blur: None,
            fxaa: None,
            smaa: None,
            hud: HashMap::new(),
            with_skybox: false,
            particles: Vec::new(),
            gpu_particles: Vec::new(),
        }
    }
}

/// One frame, read back.
pub struct Pixels {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Pixels {
    pub fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.data[i],
            self.data[i + 1],
            self.data[i + 2],
            self.data[i + 3],
        ]
    }

    pub fn centre(&self) -> [u8; 4] {
        self.at(self.width / 2, self.height / 2)
    }

    /// Perceptual brightness. Used for "brighter than" comparisons, never for
    /// asserting an exact colour.
    pub fn luma(&self, x: u32, y: u32) -> f32 {
        let p = self.at(x, y);
        0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32
    }

    pub fn centre_luma(&self) -> f32 {
        self.luma(self.width / 2, self.height / 2)
    }

    /// Whether any pixel differs from another frame's.
    pub fn differs_from(&self, other: &Pixels) -> bool {
        self.data != other.data
    }

    /// How many pixels differ from another frame's, in any channel.
    ///
    /// [`Self::differs_from`] answers "at all", which is the right question for
    /// a passthrough guard. Anything measuring how *much* two frames differ --
    /// noise that should have been averaged away, say -- needs a number instead,
    /// and a count reports the extent of a difference where a maximum reports
    /// only its worst pixel.
    pub fn differing_pixels(&self, other: &Pixels) -> usize {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(other.data.as_chunks::<4>().0)
            .filter(|(a, b)| a[..3] != b[..3])
            .count()
    }

    /// The largest single-channel difference against another frame.
    pub fn max_channel_diff(&self, other: &Pixels) -> u8 {
        self.data
            .as_chunks::<4>()
            .0
            .iter()
            .zip(other.data.as_chunks::<4>().0)
            .flat_map(|(a, b)| (0..3).map(move |c| a[c].abs_diff(b[c])))
            .max()
            .unwrap_or(0)
    }

    /// Whether every pixel is this colour, within `tolerance` per channel.
    /// Alpha is ignored.
    pub fn is_uniformly(&self, rgb: [u8; 3], tolerance: u8) -> bool {
        self.data.as_chunks::<4>().0.iter().all(|p| {
            p[0].abs_diff(rgb[0]) <= tolerance
                && p[1].abs_diff(rgb[1]) <= tolerance
                && p[2].abs_diff(rgb[2]) <= tolerance
        })
    }

    /// The colour most pixels have. Handy when a test needs to report what it
    /// actually saw.
    pub fn describe(&self) -> String {
        format!(
            "centre {:?}, corner {:?}, edge {:?}",
            self.centre(),
            self.at(0, 0),
            self.at(self.width - 1, self.height / 2)
        )
    }
}

/// An offscreen renderer and the meshes registered on it.
pub struct Harness {
    surface: WgpuSurface,
    registry: GpuMeshRegistry,
    textures: GpuTextureRegistry,
    /// The buttons the last frame's [`Scene::pointer`] clicked.
    clicked: std::collections::HashSet<String>,
}

impl Harness {
    /// Panics when no adapter can be had.
    ///
    /// Skipping instead is the tempting move and the wrong one: a skipped GPU
    /// test reads exactly like a passing one, and a suite that goes quiet on
    /// the machines that matter is not a suite.
    pub fn new() -> Self {
        Self::build(false)
    }

    /// Same as [`Self::new`], but with `fast_render` set — see
    /// `WgpuSurface::is_fast_render`.
    pub fn new_fast() -> Self {
        Self::build(true)
    }

    /// A harness whose renderer outputs HDR (`hdr`): a float target holding
    /// linear scRGB, on the process's shared test device. [`Self::render`]
    /// still returns the frame as SDR would show it; [`Self::last_hdr`] has
    /// the float values.
    #[allow(dead_code)] // only pixels_hdr.rs builds one
    pub fn new_hdr(hdr: bsengine_core::HdrOutputSettings) -> Self {
        Self::new_hdr_on(hdr, &wgpu::DisplayHdrInfo::default())
    }

    /// [`Self::new_hdr`] on a display that reports `display`.
    #[allow(dead_code)] // only pixels_hdr.rs builds one
    pub fn new_hdr_on(
        hdr: bsengine_core::HdrOutputSettings,
        display: &wgpu::DisplayHdrInfo,
    ) -> Self {
        let surface = WgpuSurface::offscreen_hdr_for_testing_on(WIDTH, HEIGHT, hdr, display)
            .expect("these tests need an adapter; a skip would look like a pass");
        let registry = GpuMeshRegistry::new(surface.device_arc());
        let textures = GpuTextureRegistry::new(surface.device_arc(), surface.queue_arc());
        Self {
            surface,
            registry,
            textures,
            clicked: Default::default(),
        }
    }

    /// The buttons the last frame's [`Scene::pointer`] clicked.
    #[allow(dead_code)] // only pixels_ui.rs clicks
    pub fn clicked(&self) -> &std::collections::HashSet<String> {
        &self.clicked
    }

    /// The last frame of an HDR harness as it went to the display: linear
    /// scRGB (1.0 = 80 nits), four floats a pixel, top row first.
    #[allow(dead_code)] // only pixels_hdr.rs reads one
    pub fn last_hdr(&self) -> Vec<f32> {
        self.surface.read_pixels_hdr().expect("an HDR harness")
    }

    /// The last frame of an HDR10 harness as the signal itself: ten-bit PQ
    /// code values over BT.2020, and two-bit alpha, a pixel, top row first.
    #[allow(dead_code)] // only pixels_hdr.rs reads one
    pub fn last_hdr10(&self) -> Vec<[u16; 4]> {
        self.surface.read_pixels_hdr10().expect("an HDR10 harness")
    }

    /// The renderer under test.
    #[allow(dead_code)] // only pixels_hdr.rs asks
    pub fn surface(&self) -> &WgpuSurface {
        &self.surface
    }

    /// The renderer under test, for a setting no [`Scene`] field carries.
    #[allow(dead_code)] // only pixels_ui.rs asks
    pub fn surface_mut(&mut self) -> &mut WgpuSurface {
        &mut self.surface
    }

    /// As if the window had been moved to a screen reporting `display`.
    #[allow(dead_code)] // only pixels_hdr.rs moves one
    pub fn move_to_display(&mut self, display: &wgpu::DisplayHdrInfo) {
        self.surface.apply_display_for_testing(display);
    }

    /// Resizes the renderer to the size it already has: every screen-sized
    /// target is made anew, at a size a test can still read back. Anything
    /// that kept a view into the old targets would go on reading them.
    pub fn recreate_targets(&mut self) {
        self.surface.resize(WIDTH, HEIGHT);
    }

    /// Resizes the renderer, for a benchmark at a real screen's size; the
    /// pixel tests' readers assume `WIDTH` x `HEIGHT`.
    #[allow(dead_code)] // only the SSGI tests read it
    pub fn ssgi_trace_size(&self) -> (u32, u32) {
        self.surface.ssgi_trace_size()
    }

    #[allow(dead_code)] // only the SSGI benchmark and pixels_hdr.rs resize
    pub fn resize(&mut self, width: u32, height: u32) {
        self.surface.resize(width, height);
    }

    fn build(fast_render: bool) -> Self {
        let surface = WgpuSurface::offscreen_for_testing_with(WIDTH, HEIGHT, fast_render)
            .unwrap_or_else(|e| {
                panic!(
                    "could not create an offscreen renderer: {e}\n\
                     These tests need an adapter that can actually rasterise. On Linux CI \
                     that is mesa-vulkan-drivers (lavapipe); on Windows it is normally the \
                     D3D12 WARP adapter. If this environment has neither, that is the \
                     finding worth reporting -- do not silence it by skipping."
                )
            });
        Self::on(surface)
    }

    /// A harness on `surface`, with mesh and texture registries of its own.
    fn on(surface: WgpuSurface) -> Self {
        let registry = GpuMeshRegistry::new(surface.device_arc());
        let textures = GpuTextureRegistry::new(surface.device_arc(), surface.queue_arc());
        Self {
            surface,
            registry,
            textures,
            clicked: Default::default(),
        }
    }

    /// A harness whose renderer was built for an adapter without what
    /// `adjust` turns off (see `RenderCaps`): how a fallback that only an
    /// OpenGL ES device takes runs here, to be compared with the normal path.
    #[allow(dead_code)] // only the tests of fallbacks build one
    pub fn new_with_caps(
        adjust: impl FnOnce(&mut bsengine_rhi_wgpu::render_caps::RenderCaps),
    ) -> Self {
        Self::on(
            WgpuSurface::offscreen_for_testing_with_caps(WIDTH, HEIGHT, adjust)
                .expect("these tests need an adapter; a skip would look like a pass"),
        )
    }

    /// A harness whose renderer draws into a target of `format`: an
    /// `Rgba8Unorm` one is what an Android GLES surface gives, a target that
    /// cannot encode sRGB.
    #[allow(dead_code)] // only pixels_srgb_encode.rs builds one
    pub fn new_in_format(format: wgpu::TextureFormat) -> Self {
        Self::on(
            WgpuSurface::offscreen_for_testing_in_format(WIDTH, HEIGHT, format)
                .expect("these tests need an adapter; a skip would look like a pass"),
        )
    }

    /// What the renderer was built for.
    #[allow(dead_code)] // only the tests of fallbacks read it
    pub fn render_caps(&self) -> bsengine_rhi_wgpu::render_caps::RenderCaps {
        self.surface.render_caps()
    }

    /// The device this renderer is on: the one every test here shares.
    pub fn device(&self) -> std::sync::Arc<wgpu::Device> {
        self.surface.device_arc()
    }

    pub fn cube(&mut self) -> u64 {
        let (v, i) = cube_vertices();
        self.registry.register(&v, &i)
    }

    /// The same cube, registered as a skinned mesh with every vertex bound
    /// to joint 0 at full weight and room for `joint_count` joints. Until
    /// [`Self::skin`] it draws at rest, i.e. exactly like [`Self::cube`].
    pub fn skinned_cube(&mut self, joint_count: u32) -> u64 {
        let (v, i) = cube_vertices();
        let skin: Vec<bsengine_rhi_wgpu::GpuVertexSkin> = v
            .iter()
            .map(|_| bsengine_rhi_wgpu::GpuVertexSkin {
                joints: [0, 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0],
            })
            .collect();
        self.registry.register_skinned(&v, &skin, &i, joint_count)
    }

    /// Skins a mesh from [`Self::skinned_cube`] with `joints`, on the GPU,
    /// and flushes the dispatch so the next render sees it -- what the
    /// skinning system does once per frame for every character.
    pub fn skin(&mut self, id: u64, joints: &[Mat4]) -> bool {
        let accepted = self.registry.skin(&self.surface.queue_arc(), id, joints);
        self.flush_skinning();
        accepted
    }

    /// The skinning system's end-of-frame flush with no character posed --
    /// a frame in which every pose held.
    pub fn flush_skinning(&mut self) {
        let queue = self.surface.queue_arc();
        self.registry.flush_skinning(&queue);
    }

    /// Registers a mesh exactly as given -- for a test that needs a vertex
    /// layout the built-in primitives do not have, such as a `uv2` that
    /// differs from `uv`.
    pub fn mesh(&mut self, vertices: &[bsengine_rhi_wgpu::Vertex], indices: &[u32]) -> u64 {
        self.registry.register(vertices, indices)
    }

    /// How many lightmap layers the surface has drawn so far.
    pub fn lightmap_layers_drawn(&self) -> u64 {
        self.surface.lightmap_layers_drawn()
    }

    pub fn plane(&mut self) -> u64 {
        let (v, i) = plane_vertices();
        self.registry.register(&v, &i)
    }

    /// A 2x1 texture, `left` in one texel and `right` in the other.
    ///
    /// Two colours rather than one on purpose: a flat texture reads the same
    /// whether or not the UVs are right, so it cannot tell a working sampler
    /// from a broken one.
    pub fn two_colour_texture(&mut self, left: [u8; 4], right: [u8; 4]) -> u64 {
        let mut rgba = Vec::with_capacity(8);
        rgba.extend_from_slice(&left);
        rgba.extend_from_slice(&right);
        self.textures.load_from_rgba(2, 1, &rgba)
    }

    /// Uploads arbitrary RGBA8 texels with explicit import settings -- the
    /// path a file texture takes, where `two_colour_texture` and friends take
    /// the settings-less one.
    pub fn texture_with(
        &mut self,
        settings: bsengine_core::TextureImportSettings,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> u64 {
        assert_eq!(
            rgba.len() as u32,
            width * height * 4,
            "width * height RGBA texels"
        );
        self.textures.load_with(width, height, rgba, settings)
    }

    /// Replaces texture `id`'s pixels under the same id -- what a hot reload
    /// does, and what gives the object behind the id a new generation.
    #[allow(dead_code)] // only pixels_normal_map.rs reloads a texture
    pub fn replace_texture(
        &mut self,
        id: u64,
        settings: bsengine_core::TextureImportSettings,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> bool {
        self.textures
            .replace_with(id, width, height, rgba, settings)
    }

    /// Brings the next mip level of a streamed texture onto the GPU -- what
    /// the progressive-loading system does for one texture per frame.
    pub fn raise_residency(&mut self, id: u64) -> bool {
        self.textures.raise_residency(id)
    }

    /// A streamed texture's `(resident_base, level_count)`; `None` if `id`
    /// is not streamed.
    pub fn residency(&self, id: u64) -> Option<(u32, u32)> {
        self.textures.residency(id)
    }

    /// The GPU object's level-0 size and footprint in bytes, as the
    /// profiler counts it -- what says a compressed upload is smaller.
    pub fn gpu_footprint(&self, id: u64) -> Option<(u32, u32, u64)> {
        self.textures.get_gpu_footprint(id)
    }

    /// The GPU format and level count a texture went up as.
    pub fn gpu_shape(&self, id: u64) -> Option<(wgpu::TextureFormat, u32)> {
        self.textures.get_gpu_shape(id)
    }

    /// Whether this device uploads BC1/BC3 textures compressed at all.
    pub fn bc_supported(&self) -> bool {
        self.textures.bc_supported()
    }

    /// Makes compressed textures go up as ASTC, as on a phone, where the GPU
    /// has it; false (and nothing changed) where it does not.
    pub fn use_astc(&mut self) -> bool {
        self.textures.use_astc_for_testing()
    }

    /// The unit cube with every UV multiplied by `factor`, so a face spans
    /// `factor` repeats of its texture. Only a UV outside `0..1` can show what
    /// a wrap mode does.
    pub fn cube_uv_scaled(&mut self, factor: f32) -> u64 {
        let (mut v, i) = cube_vertices();
        for vertex in &mut v {
            vertex.uv = [vertex.uv[0] * factor, vertex.uv[1] * factor];
        }
        self.registry.register(&v, &i)
    }

    /// Compiles a custom shader that ignores lighting and returns one colour,
    /// and hands back the path key a `Draw` refers to it by.
    ///
    /// The uniform declarations have to mirror the standard mesh shader's
    /// exactly: custom shaders are compiled against the same pipeline layout,
    /// so a mismatch in field order or padding fails pipeline creation.
    pub fn constant_colour_shader(&mut self, rgb: [f32; 3], key: &str) -> String {
        let [r, g, b] = rgb;
        let wgsl = format!(
            r#"
struct CameraUniform {{
    view_proj: mat4x4<f32>,
    cascade_view_proj: array<mat4x4<f32>, 4>,
    cam_pos: vec3<f32>,
    time: f32,
    cam_forward: vec3<f32>,
    cascade_blend: f32,
    cascade_splits: vec4<f32>,
    cascade_count: u32,
}};
struct ModelUniform {{
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    _pad0: f32,
    _pad1: f32,
    emissive: vec3<f32>,
    _pad2: f32,
    base_color: vec3<f32>,
    _pad3: f32,
}};
@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> model_data: ModelUniform;

struct VertIn {{
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
}};
struct VertOut {{
    @builtin(position) clip: vec4<f32>,
}};

@vertex fn vs_main(in: VertIn) -> VertOut {{
    var out: VertOut;
    out.clip = camera.view_proj * model_data.model * vec4<f32>(in.pos, 1.0);
    return out;
}}
@fragment fn fs_main(in: VertOut) -> @location(0) vec4<f32> {{
    return vec4<f32>({r:?}, {g:?}, {b:?}, 1.0);
}}
"#
        );
        self.compile_shader(key, &wgsl)
            .expect("the test shader should compile");
        key.to_string()
    }

    /// Puts a single flat colour in the skybox.
    /// Binds a colour-grading LUT strip given as sRGB RGBA8 pixels, as an
    /// image file would hold them. The post pass's refusal, if any, is
    /// returned rather than panicked on, so a test can assert it.
    pub fn set_color_lut(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
        self.surface.set_color_lut_from_rgba(width, height, rgba)
    }

    pub fn set_test_skybox(&mut self, rgba: [u8; 4]) {
        self.surface.set_skybox_from_rgba(1, 1, &rgba);
    }

    /// Installs an arbitrary equirectangular skybox image.
    ///
    /// A flat one-texel sky is enough to prove a reflection picks up the
    /// environment's *colour*, but not that it picks up its *structure*: every
    /// prefiltered mip of a constant environment is that same constant, so a
    /// roughness test against [`Self::set_test_skybox`] would pass with mip
    /// selection removed entirely. Tests that care about blur need a sky with
    /// something in it to blur.
    pub fn set_test_skybox_image(&mut self, width: u32, height: u32, rgba: &[u8]) {
        assert_eq!(
            rgba.len() as u32,
            width * height * 4,
            "the equirect data must be exactly width * height RGBA texels"
        );
        self.surface.set_skybox_from_rgba(width, height, rgba);
    }

    /// Installs an equirectangular skybox image the way the engine does:
    /// uploaded into the texture registry as any texture is, then copied
    /// GPU-to-GPU onto the skybox (`WgpuSurface::set_skybox_from_texture`).
    /// The two `set_test_skybox*` methods above feed the pixels straight in;
    /// a test that renders the same image both ways is what says the copy
    /// carries the image and not only its size.
    pub fn set_test_skybox_via_registry(&mut self, width: u32, height: u32, rgba: &[u8]) {
        // As a colour image with a default sidecar uploads: sRGB, which is
        // also how `set_test_skybox_image` takes the same bytes, so the two
        // paths differ in nothing but the copy. Mipmaps off, since the sky
        // pass samples level 0 and the direct path has only that.
        let settings = bsengine_core::TextureImportSettings {
            mipmaps: false,
            ..Default::default()
        };
        let id = self.textures.load_with(width, height, rgba, settings);
        let source = self.textures.get_texture(id).expect("just uploaded");
        self.surface.set_skybox_from_texture(source);
    }

    /// Unloads the skybox, taking the IBL maps with it.
    pub fn clear_test_skybox(&mut self) {
        self.surface.clear_skybox();
    }

    /// Whether the renderer currently holds IBL maps.
    pub fn has_ibl(&self) -> bool {
        self.surface.has_ibl()
    }

    /// Draws one frame and reads it back.
    ///
    /// The TAA history is discarded first, so this is always a single fresh
    /// frame. The surface is reused across every call on a `Harness`, and
    /// without the reset a frame would blend against whatever the previous
    /// `render` on the same harness drew -- every existing pixel test calls
    /// this two or more times, so results would silently depend on test
    /// order.
    pub fn render(&mut self, scene: &Scene) -> Pixels {
        self.surface.invalidate_taa_history();
        self.render_frame_at(scene, 0, 0.0)
    }

    /// Two consecutive frames -- `from`, then `to` -- returning the second.
    ///
    /// [`Self::render`] is always a fresh frame, a camera cut, so it can never
    /// show anything measured *between* frames: motion blur being the case in
    /// point. This cuts once, draws `from` to establish the previous camera,
    /// then draws `to` continuing from it -- the frame a camera moving from
    /// `from`'s pose to `to`'s would produce.
    pub fn render_moving(&mut self, from: &Scene, to: &Scene) -> Pixels {
        self.surface.invalidate_taa_history();
        self.render_frame_at(from, 0, 0.0);
        self.render_frame_at(to, 0, 0.0)
    }

    /// [`Self::render_moving`] with `between` run after the first frame and
    /// before the second -- where a running game poses its characters for the
    /// next frame (`Self::skin`), which a scene alone cannot say.
    #[allow(dead_code)] // only pixels_motion_vectors.rs poses between frames
    pub fn render_moving_with(
        &mut self,
        from: &Scene,
        between: impl FnOnce(&mut Self),
        to: &Scene,
    ) -> Pixels {
        self.surface.invalidate_taa_history();
        self.render_frame_at(from, 0, 0.0);
        between(self);
        self.render_frame_at(to, 0, 0.0)
    }

    /// Consecutive frames, one per scene, returning the last: a cut, then
    /// each frame continuing from the one before -- TAA accumulating and the
    /// frame counter advancing as in a running game. What
    /// [`Self::render_converged`] is for a still scene, this is for one in
    /// which something moves.
    pub fn render_sequence(&mut self, scenes: &[Scene]) -> Pixels {
        assert!(
            !scenes.is_empty(),
            "render_sequence needs at least one frame"
        );
        self.surface.invalidate_taa_history();
        let mut last = None;
        for (i, scene) in scenes.iter().enumerate() {
            last = Some(self.render_frame_at(scene, i as u32, 0.0));
        }
        last.expect("at least one frame")
    }

    /// The last frame's velocity buffer, row by row from the top: each
    /// pixel's screen motion since the frame before, in uv units (x right,
    /// y down), or 65504 where nothing wrote one. See
    /// `WgpuSurface::read_velocity`.
    pub fn velocity(&self) -> Vec<[f32; 2]> {
        self.surface.read_velocity()
    }

    /// The last frame's GI albedo and indirect light, row by row from the
    /// top; `WgpuSurface::read_gi`.
    #[allow(dead_code)] // only the SSGI tests switch it
    pub fn set_ssgi_multibounce(&mut self, on: bool) {
        self.surface.set_ssgi_multibounce_for_testing(on);
    }

    #[allow(dead_code)] // only the SSGI tests switch it
    pub fn set_ssgi_spatial(&mut self, on: bool) {
        self.surface.set_ssgi_spatial_for_testing(on);
    }

    #[allow(dead_code)] // only the GI target tests read it
    pub fn gi(&self) -> (Vec<[f32; 3]>, Vec<[f32; 3]>) {
        self.surface.read_gi()
    }

    /// One fresh frame with `camera.time` set to `seconds`.
    ///
    /// [`Self::render`] renders at time zero, which is what makes it
    /// repeatable, and that is exactly why it cannot show anything the clock
    /// drives -- a shader that scrolls its UVs by `camera.time` being the case
    /// in point. This is [`Self::render`] with the clock chosen: history is
    /// discarded first either way, so two calls differing only in `seconds`
    /// differ only in what the shader's `camera.time` reads.
    pub fn render_at_time(&mut self, scene: &Scene, seconds: f32) -> Pixels {
        self.surface.invalidate_taa_history();
        self.render_frame_at(scene, 0, seconds)
    }

    /// Compiles arbitrary WGSL and stores it under `key`, which a
    /// [`Draw::shader`] then names.
    ///
    /// [`Self::constant_colour_shader`] is this with a fixed body. Tests whose
    /// shader source comes from somewhere else -- a file, or a compiled shader
    /// graph -- need the source to be theirs to supply, and need the `Err` so
    /// they can print what failed to compile rather than leave a wgpu
    /// validation message to be interpreted on its own.
    ///
    /// Waits for the device's verdict too, which the surface otherwise picks
    /// up at a later frame's start: a test asserting on a rejection needs it
    /// now, and one rendering right after needs the pipeline already there.
    pub fn compile_shader(&mut self, key: &str, wgsl: &str) -> Result<(), String> {
        self.surface.compile_and_store_shader(key, wgsl)?;
        self.surface
            .finish_custom_shaders()
            .into_iter()
            .find(|(path, _)| path == key)
            .map_or(Ok(()), |(_, verdict)| verdict)
    }

    /// One fresh frame at an arbitrary point in the frame counter.
    ///
    /// [`Self::render`] always renders frame 0, which is what makes it
    /// repeatable, and that is exactly why it cannot show anything the frame
    /// index drives -- the froxel fog's depth dither being the case in point.
    /// This is [`Self::render`] with the index chosen: history is discarded
    /// first, so what comes back is a single unaccumulated frame either way,
    /// and two calls with different indices differ only in what the frame
    /// counter feeds.
    pub fn render_at_frame(&mut self, scene: &Scene, frame_index: u32) -> Pixels {
        self.surface.invalidate_taa_history();
        self.render_frame_at(scene, frame_index, 0.0)
    }

    /// Renders `frames` consecutive frames of the same scene and returns the
    /// last one.
    ///
    /// TAA accumulates: each frame samples a different sub-pixel position and
    /// blends into the history built by the ones before it, so a single
    /// `render` call can never show its effect. A test that used one would be
    /// measuring the un-antialiased first frame and calling it a pass.
    ///
    /// History is discarded once at the start and then deliberately allowed to
    /// carry across the frames -- that accumulation is the thing under test.
    pub fn render_converged(&mut self, scene: &Scene, frames: u32) -> Pixels {
        assert!(frames > 0, "render_converged needs at least one frame");
        self.surface.invalidate_taa_history();
        let mut last = None;
        for frame in 0..frames {
            last = Some(self.render_frame_at(scene, frame, 0.0));
        }
        last.expect("the loop runs at least once")
    }

    /// One frame at jitter position `frame_index`, with the history left
    /// exactly as it was.
    ///
    /// The jitter is computed the same way `bsengine-render`'s `render_frame`
    /// system computes it -- from the frame counter when TAA is on, and not at
    /// all when it is off. Deriving it independently here would let the
    /// harness antialias with a sequence the engine never uses.
    fn render_frame_at(&mut self, scene: &Scene, frame_index: u32, elapsed_seconds: f32) -> Pixels {
        let aspect = WIDTH as f32 / HEIGHT as f32;
        let proj = Mat4::perspective_rh(60.0_f32.to_radians(), aspect, 0.1, 100.0);
        let view = Mat4::look_at_rh(scene.camera_pos, scene.look_at, Vec3::Y);
        let view_proj = proj * view;
        self.surface.set_vignette(scene.vignette);

        let draw_calls: Vec<DrawCall> = scene
            .draws
            .iter()
            .map(|d| {
                (
                    d.mesh,
                    d.transform,
                    d.texture,
                    d.material(),
                    d.custom_shader.clone(),
                )
            })
            .collect();

        // Where each draw was last frame; one that says nothing did not move.
        let prev_models: Vec<Mat4> = scene
            .draws
            .iter()
            .map(|d| d.previous.unwrap_or(d.transform))
            .collect();

        let sky_vp_inv = if scene.with_skybox {
            Some(view_proj.inverse())
        } else {
            None
        };

        // Exactly the conversion `bsengine-render`'s `render_frame` system
        // does, minus the entity transform: origin at the box's minimum
        // corner, extent as the full size, and the resolution already through
        // `clamped_resolution` so the harness can never ask for more probes
        // than the GPU uniform holds.
        let light_probes = scene.light_probes.map(|v| {
            let half = *v.half_extents;
            bsengine_rhi_wgpu::ProbeVolumeParams {
                origin: -half,
                extent: half * 2.0,
                resolution: v.clamped_resolution(),
            }
        });

        let jitter_clip = if scene.taa.map(|t| t.enabled).unwrap_or(false) {
            bsengine_rhi_wgpu::taa_jitter::jitter_clip_offset(frame_index, WIDTH, HEIGHT)
        } else {
            (0.0, 0.0)
        };

        // Every frame: a surface is shared across a harness's renders, and a
        // scene that does not ask for MSAA must not inherit the last one's.
        self.surface.set_msaa(scene.msaa);
        self.surface.set_ssgi(scene.ssgi);
        self.surface.step_gpu_particles(&scene.gpu_particles);
        self.clicked = self
            .surface
            .render_frame(
                view_proj,
                scene.camera_pos,
                &{
                    let mut cascades =
                        light_view_proj(scene.light.direction, view_proj, scene.shadow_blend);
                    cascades.soft = scene.soft_shadows;
                    cascades
                },
                sky_vp_inv,
                &draw_calls,
                &scene.terrain,
                &scene.decals,
                0,
                &self.registry,
                scene.light.to_engine(),
                Some(&self.textures),
                &scene.hud,
                &scene.ui,
                &scene.ui_textures,
                scene.pointer.map_or(0.0, |p| p.x),
                scene.pointer.map_or(0.0, |p| p.y),
                scene.pointer.is_some_and(|p| p.pressed),
                scene.pointer.is_some_and(|p| p.released),
                proj,
                scene.bloom,
                scene.tone_map,
                scene.ssao,
                scene.ssr,
                None,
                &[],
                false,
                false,
                false,
                None,
                None,
                elapsed_seconds,
                &scene.particles,
                scene.taa,
                jitter_clip,
                // The counter itself, not only the offset derived from it: the
                // froxel depth dither runs whether or not TAA does, so it needs
                // the index even on the frames `jitter_clip` is zero.
                frame_index,
                // The unjittered matrix, on purpose: reprojection has to track
                // the camera, not the jitter.
                view_proj,
                // `None` leaves `probes.enabled` at 0, so every scene that does
                // not ask for a volume keeps rendering exactly as it did before
                // light probes existed.
                light_probes,
                // Empty uploads `count: 0`, so every scene without probes
                // keeps the sky's specular exactly as before.
                &scene.reflection_probes,
                // `None` uploads `enabled: 0`, so the fog apply pass is an
                // exact passthrough and every scene that does not ask for fog
                // renders as it did before the froxel volumes existed.
                scene.fog,
                // `None` leaves `grade_enabled` at 0: the tonemapped colour
                // passes through, as in every scene before grading existed.
                scene.color_grading.clone(),
                // `None` skips the pass: the fogged image goes on unchanged.
                scene.depth_of_field,
                // `None` skips the pass too.
                scene.motion_blur,
                // `None` skips FXAA: the resolve reads the composite as before.
                scene.fxaa,
                // `None` skips SMAA's passes.
                scene.smaa,
                &prev_models,
            )
            .expect("render_frame failed");

        Pixels {
            data: self.surface.read_pixels().expect("read_pixels failed"),
            width: WIDTH,
            height: HEIGHT,
        }
    }

    /// Realtime reflection refreshes finished so far (six faces captured
    /// again and filtered into a probe's slot).
    #[allow(dead_code)] // only pixels_reflection_probe.rs counts them
    pub fn reflection_refreshes(&self) -> u32 {
        self.surface.reflection_refreshes()
    }

    /// Cube-face scene passes every probe capture has encoded so far.
    #[allow(dead_code)] // only pixels_reflection_probe.rs counts them
    pub fn cube_face_passes(&self) -> u32 {
        self.surface.cube_face_passes()
    }

    /// The sample count the last frame's geometry passes drew with -- 1
    /// where MSAA is off or this adapter cannot do it, which an MSAA test
    /// checks as its premise.
    pub fn msaa_samples(&self) -> u32 {
        self.surface.msaa_samples()
    }

    /// The most recently rendered frame's profiler stats. Panics if
    /// `render()` hasn't been called yet -- every test using this calls
    /// `render()` first, so a `None` here would be a real bug, not an
    /// expected state to handle quietly.
    /// A GPU emitter's particles as the GPU holds them: each slot's instance
    /// (size 0 when dead) and velocity.
    pub fn gpu_particles(
        &self,
        id: u64,
    ) -> Option<Vec<(bsengine_rhi_wgpu::particles::ParticleInstance, Vec3)>> {
        self.surface.read_gpu_particles(id)
    }

    /// See `WgpuSurface::fail_gpu_pass_readbacks_for_testing`.
    pub fn fail_gpu_pass_readbacks(&mut self) -> usize {
        self.surface.fail_gpu_pass_readbacks_for_testing()
    }

    pub fn frame_stats(&self) -> bsengine_rhi_wgpu::profiler::FrameStats {
        self.surface
            .latest_frame_stats()
            .expect("render() should have populated frame stats")
    }

    /// Whether this adapter can run the instanced shadow path. A suite that
    /// means to exercise instancing should assert this first: on an adapter
    /// without `VERTEX_STORAGE` the per-object fallback runs instead, and
    /// draw-call assertions would silently be measuring that.
    pub fn instancing_supported(&self) -> bool {
        self.surface.is_instancing_supported()
    }

    /// Shared handle to the rolling frame-stats history.
    pub fn frame_stats_history(
        &self,
    ) -> std::sync::Arc<
        std::sync::Mutex<std::collections::VecDeque<bsengine_rhi_wgpu::profiler::FrameStats>>,
    > {
        self.surface.frame_stats_history()
    }
}

/// The directional shadow map's view-projection: the engine's own, not a
/// copy of it.
///
/// This used to be a reimplementation, because the calculation lived in
/// `bsengine-render` and the dependency runs the other way. Its comment was
/// candid about the cost -- "the shadow tests prove that the shadow pipeline
/// darkens what *this* matrix says is occluded. They do not prove the runtime
/// picks a good matrix." The calculation now lives in this crate, so that
/// caveat is retired: these tests render with the matrix the game renders
/// with.
pub fn light_view_proj(
    light_dir: Vec3,
    camera_view_proj: Mat4,
    blend: f32,
) -> bsengine_rhi_wgpu::shadow::DirectionalCascades {
    let s = bsengine_core::ShadowSettings::default();
    bsengine_rhi_wgpu::shadow::DirectionalCascades::new(
        light_dir,
        camera_view_proj,
        s.distance,
        s.cascades,
        blend,
    )
}
