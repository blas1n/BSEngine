//! Core ECS components and resources shared across BSEngine.
//!
//! Defines the real, actively-used component types (`Transform`, `Camera`,
//! light variants, `Material`, physics-adjacent components like
//! `Velocity`/`Damping`/`Shield`, ...) plus their `bevy_reflect`
//! registrations backing the editor's generic Inspector UI, the
//! `ReflectVec3`/`ReflectColor`/... opaque wrapper types reflection needs,
//! and editor-facing infrastructure (`InspectorState`, `EditorPanelRegistry`).
#![warn(missing_docs)]

/// Screen-space ambient occlusion post-process settings.
pub mod ambient_occlusion;
/// Named events fired when an animation crosses a time.
pub mod animation_events;
/// Simple single-clip skeletal/sprite animation playback component.
pub mod animation_player;
/// Graph-based animation state machine with parameterized transitions.
pub mod animation_state_machine;
/// What runs when the app leaves the screen and when it returns.
pub mod app_lifecycle;
/// Behaviour trees: tree assets of composites, decorators and tasks ticked
/// against a blackboard.
pub mod behavior_tree;
/// HDR bloom post-process settings.
pub mod bloom;
/// Perspective camera component and projection math.
pub mod camera;
/// Wall-clock time that works in a browser build too (`web-time`).
pub mod clock;
/// Colour grading (contrast, saturation, colour filter) after tonemapping.
pub mod color_grading;
/// The per-user log file and crash reports, and the panic hook that writes them.
pub mod crash;
/// Cursor visibility/lock configuration resource.
pub mod cursor_config;
/// Current cursor position resource, in window space.
pub mod cursor_pos;
/// Custom shader override component for materials.
pub mod custom_shader;
/// A texture projected onto the geometry inside a box.
pub mod decal;
/// Depth of field: near and far blur bands.
pub mod depth_of_field;
/// Editor-side dockable panel trait and registry.
pub mod editor_panel;
/// Leaves a moving renderer out of realtime GI.
pub mod exclude_from_gi;
/// Components that make an entity's transform track another entity.
pub mod follow;
/// Fast approximate antialiasing (FXAA) settings for a camera.
pub mod fxaa;
/// The realtime GI budget.
pub mod gi_config;
/// World-space transform resulting from local transform + parent hierarchy.
pub mod global_transform;
/// Which graphics APIs an Android build tries, in order.
pub mod graphics_api;
/// The project's MSAA setting.
pub mod hdr_output;
/// Parent-entity reference for building transform hierarchies.
pub mod hierarchy;
/// Named on-screen HUD text overlay resource.
pub mod hud_texts;
/// The one `import:` value a sidecar carries: a texture's or a model's
/// settings, whichever the asset is.
pub mod import_settings;
/// Editor inspector state, entity snapshots, and inspector command protocol.
pub mod inspector;
/// Countdown-to-despawn component for temporary entities.
pub mod lifetime;
/// Directional, point, and spot light components.
pub mod light;
/// Baked light-probe volume providing position-varying indirect lighting.
pub mod light_probe;
/// Baked lighting for a static renderer (an RGBM atlas read by `uv2`).
pub mod lightmap;
/// Marks a renderer as static geometry for a lightmap bake.
pub mod lightmap_static;
/// Translated strings by key from CSV string tables, a current locale and a fallback.
pub mod localization;
/// Engine-wide logging initialization.
pub mod logging;
/// PBR material properties component.
pub mod material;
/// Shared state between the editor mixer panel and the audio buses.
pub mod mixer_state;
/// Per-model import settings (uniform scale, whether to import animations),
/// stored in an asset's sidecar and baked into the loaded data.
pub mod model_import;
/// Morph target (blend shape) weights for a mesh.
pub mod morph_weights;
/// Camera motion blur along how the camera moved since the last frame.
pub mod motion_blur;
pub mod msaa_config;
/// Native crashes (signals, structured exceptions): a minidump and a report,
/// written by a monitor process.
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
pub mod native_crash;
/// Baked navigation mesh resource used for pathfinding.
pub mod nav_mesh;
/// Nav-mesh-driven pathing agent component and its runtime state.
pub mod nav_mesh_agent;
/// Component that asks for the navigation mesh to be baked from the scene's
/// static colliders, carrying the agent parameters the bake needs.
pub mod nav_mesh_surface;
/// Convex decomposition of walkable space into rectangles, and the portals
/// between them.
pub mod nav_poly;
/// Resources the networking and scripting layers use to hand player input to
/// each other, since neither crate depends on the other.
pub mod net_input;
/// Networked entity identity and authority components.
pub mod network_id;
/// Runtime switch for occlusion culling, set from `project.toml`.
pub mod occlusion_config;
/// Short-lived billboarded particles and the emitter that owns them.
pub mod particles;
/// Whether gameplay simulation is currently paused.
pub mod pause_state;
pub mod physics_systems;
/// Marks an entity as the root of a live prefab instance, tracking its source file.
pub mod prefab_instance;
/// Root directory of the current project, used to resolve project-relative asset paths.
pub mod project_dir;
pub mod ray_traced_reflections;
/// `bevy_reflect`-friendly wrapper for RGBA color values.
pub mod reflect_color;
/// `bevy_reflect`-friendly wrapper for angles expressed in degrees.
pub mod reflect_degrees;
/// `bevy_reflect`-friendly wrappers for `glam` vector and quaternion types.
pub mod reflect_glam;
/// `bevy_reflect`-friendly wrapper for a `glam::Mat4`.
pub mod reflect_mat4;
/// Validation trait for reflected component field values.
pub mod reflect_validate;
/// Reflection probes: captured cubemaps reflected by surfaces inside a box.
pub mod reflection_probe;
/// Root motion: an animation's root-bone travel moving the entity.
pub mod root_motion;
/// Remote procedure calls in flight, between the network and scripting layers.
pub mod rpc_state;
/// The part of the window system bars and cutouts leave uncovered.
pub mod safe_area;
/// Serializable save-game data resource.
pub mod save_data;
pub mod save_dir;
/// Current window/render-target size resource.
pub mod screen_size;
/// Screen-space reflections applied by a camera.
pub mod screen_space_gi;
pub mod screen_space_reflections;
pub mod shadow_config;
/// Depletable shield/absorb-damage component.
pub mod shield;
/// Skybox background component and its projection mode.
pub mod skybox;
/// Subpixel morphological antialiasing (SMAA) settings for a camera.
pub mod smaa;
/// Temporal antialiasing post-process settings.
pub mod taa;
/// Per-texture import settings (sRGB, mipmaps, filter, wrap), stored in an
/// asset's sidecar and applied at upload.
pub mod texture_import;
/// Texture streaming budget and mip bias, set from `project.toml`.
pub mod texture_streaming_config;
/// Frame and elapsed-time resource driven by the app's main loop.
pub mod time;
/// Cutscene sequencing: a `Timeline` asset of camera/animation/event tracks,
/// the `TimelinePlayer` that plays one, and the pure evaluation both use.
pub mod timeline;
/// Simple countdown timer component.
pub mod timer;
/// HDR-to-LDR tone mapping post-process settings.
pub mod tone_map;
/// Local position/rotation/scale transform component.
pub mod transform;
/// Time-driven property tween/animation component.
pub mod tween;
/// The project's UI fonts, ahead of the built-in ones.
pub mod ui_fonts;
/// How the UI is sized against the window.
pub mod ui_scale;
/// Immediate-mode UI widget tree and state resource.
pub mod ui_state;
/// A video playing on an entity, and the frames it shows.
pub mod video;
/// Visibility toggle component controlling whether an entity is rendered.
pub mod visible;
/// Volumetric (froxel) fog post-process settings.
pub mod volumetric_fog;

pub use ambient_occlusion::AmbientOcclusion;
pub use animation_events::{
    AnimationEvent, AnimationEventFired, AnimationEvents, AnimationPoseSystems, AnimationSystems,
};
pub use animation_player::AnimationPlayer;
pub use animation_state_machine::{
    AnimationStateMachine, AsmState, AsmTransition, BlendClip, BlendClip2D, BlendTree1D,
    BlendTree2D, TransitionCondition,
};
pub use app_lifecycle::AppLifecycleHooks;
pub use behavior_tree::{
    BbValue, BehaviorTree, BehaviorTreeAsset, BehaviorTreeSystems, Blackboard, BtNode,
    BtScriptCall, BtScriptQueue, BtScriptRequest, BtStatus,
};
pub use bloom::Bloom;
pub use camera::Camera;
pub use color_grading::ColorGrading;
/// Darkening toward the edges of the picture.
pub mod vignette;
pub use cursor_config::CursorConfig;
pub use cursor_pos::CursorPos;
pub use custom_shader::CustomShader;
pub use decal::{Decal, MAX_DECALS};
pub use depth_of_field::DepthOfField;
pub use editor_panel::{EditorPanel, EditorPanelContext, EditorPanelRegistry};
pub use exclude_from_gi::ExcludeFromGi;
pub use follow::{Follow, LookAt};
pub use fxaa::Fxaa;
pub use gi_config::GiSettings;
pub use global_transform::GlobalTransform;
pub use graphics_api::{GraphicsApi, GraphicsApis};
pub use hdr_output::{HdrOutputFormat, HdrOutputSettings};
pub use hierarchy::{ChildOf, Children};
pub use hud_texts::HudTexts;
pub use import_settings::ImportSettings;
pub use inspector::{
    AssetGraphSnapshot, AssetImportSnapshot, AssetReferencesSnapshot, EditorPlayState, GizmoMode,
    InspectorCmd, InspectorEntityInfo, InspectorState, ParticlePreview, ParticleSnapshot,
    PreviewCamera, TerrainBrushKind, TerrainBrushSettings, TerrainBrushStroke, TimelinePreview,
    PRIMITIVE_KINDS,
};
pub use lifetime::Lifetime;
pub use light::{
    AreaLightShape, DirectionalLight, LightBakeMode, PointLight, RectLight, SpotLight,
};
pub use light_probe::{
    BakedLightProbes, LightProbeVolume, ProbePlacement, ProbeUpdate, MAX_ADAPTIVE_PROBES,
    MAX_BAKED_PROBES, MAX_PROBES, MAX_PROBE_BRICKS,
};
pub use lightmap::{Lightmap, LIGHTMAP_RGBM_RANGE};
pub use lightmap_static::LightmapStatic;
pub use localization::Localization;
pub use logging::init_logging;
pub use material::{Material, TexturePath};
pub use mixer_state::{MixerBus, MixerShared, MixerState};
pub use model_import::ModelImportSettings;
pub use morph_weights::MorphWeights;
pub use motion_blur::MotionBlur;
pub use msaa_config::MsaaSettings;
pub use nav_mesh::{NavBakeParams, NavMesh};
pub use nav_mesh_agent::{NavAgentState, NavMeshAgent};
pub use nav_mesh_surface::NavMeshSurface;
pub use net_input::{LocalHeldKeys, PendingReplays, RemoteHeldKeys, ReplayRequest};
pub use network_id::{NetworkAuthority, NetworkId};
pub use occlusion_config::OcclusionCullingEnabled;
pub use particles::{
    GpuParticleStep, Particle, ParticleCollision, ParticleEmitter, ParticleSimulation, Rng,
};
pub use pause_state::PauseState;
pub use physics_systems::PhysicsSystems;
pub use prefab_instance::{PrefabInstance, PrefabInstanceBaseline};
pub use project_dir::{
    project_path, resolve_project_path, resolve_project_path_checked, ProjectDir, ProjectPathError,
};
pub use ray_traced_reflections::RayTracedReflections;
pub use reflect_color::ReflectColor;
pub use reflect_degrees::ReflectDegrees;
pub use reflect_glam::{ReflectQuat, ReflectVec2, ReflectVec3, ReflectVec4};
pub use reflect_mat4::ReflectMat4;
pub use reflect_validate::{ReflectValidate, Validate};
pub use reflection_probe::{ReflectionProbe, MAX_REFLECTION_PROBES};
pub use root_motion::RootMotion;
pub use rpc_state::{OutgoingRpc, RpcCall, RpcQueues, RpcTarget};
pub use safe_area::SafeArea;
pub use save_data::SaveData;
pub use save_dir::{SaveDir, SaveStore};
pub use screen_size::ScreenSize;
pub use screen_space_gi::ScreenSpaceGlobalIllumination;
pub use screen_space_reflections::ScreenSpaceReflections;
pub use shadow_config::ShadowSettings;
pub use shield::Shield;
pub use skybox::{Skybox, SkyboxPath, SkyboxProjection};
pub use smaa::{Smaa, SmaaQuality};
pub use taa::Taa;
pub use texture_import::{
    CoverageCutoff, TextureCompression, TextureFilter, TextureImportSettings, TextureWrap,
};
pub use texture_streaming_config::TextureStreamingSettings;
pub use time::{Time, TimeSystems};
pub use timeline::{
    animations_between, evaluate, events_between, AnimationKey, CameraKey, CameraPose, EventKey,
    ShotCut, Timeline, TimelineEvents, TimelinePlayer, Track,
};
pub use timer::Timer;
pub use tone_map::{ToneMap, ToneMappingMode};
pub use transform::Transform;
pub use tween::{EasingFn, RepeatMode, Tween, TweenTarget};
pub use ui_fonts::{UiFont, UiFonts};
pub use ui_scale::{UiScale, UiScaleFactor, UiScaleMode};
pub use ui_state::{UiAlign, UiAnchor, UiAutoTranslate, UiDirection, UiRect, UiState, UiWidget};
pub use video::{VideoFrameData, VideoFrames, VideoPlayer, VideoStatus};
pub use vignette::Vignette;
pub use visible::Visible;
pub use volumetric_fog::VolumetricFog;

/// Recomputes every entity's [`GlobalTransform`] from its local [`Transform`]
/// and [`Parent`] chain, iterating a fixed number of passes to settle deep hierarchies.
pub fn propagate_global_transforms(world: &mut bevy_ecs::world::World) {
    use bevy_ecs::prelude::Entity;
    use glam::Mat4;
    use std::collections::HashMap;

    let mut query = world.query::<(Entity, &Transform, Option<&ChildOf>)>();
    let entries: Vec<(Entity, Mat4, Option<Entity>)> = query
        .iter(world)
        .map(|(e, t, p)| (e, t.to_matrix(), p.map(|p| p.0)))
        .collect();

    let mut globals: HashMap<Entity, Mat4> =
        entries.iter().map(|(e, local, _)| (*e, *local)).collect();

    for _ in 0..8 {
        for (e, local, parent) in &entries {
            if let Some(parent_e) = parent {
                if let Some(&parent_global) = globals.get(parent_e) {
                    globals.insert(*e, parent_global * *local);
                }
            }
        }
    }

    let mut gt_query = world.query::<(Entity, &mut GlobalTransform)>();
    for (e, mut gt) in gt_query.iter_mut(world) {
        if let Some(&mat) = globals.get(&e) {
            gt.0 = mat.into();
        }
    }
}
