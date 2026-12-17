use bevy_asset::Asset;
use bevy_reflect::TypePath;
use bsengine_asset::identity::sidecar::{sidecar_path, Sidecar};
use bsengine_core::ModelImportSettings;
use bsengine_rhi_wgpu::Vertex;
use gltf::image::Format as GltfFormat;

use crate::animation::{AnimationChannel, AnimationClip, Interpolation, KeyframeValues};

/// A single mesh primitive extracted from a GLTF file, ready for GPU upload.
pub struct MeshData {
    /// The mesh's name, as given in the GLTF file (or a fallback if unnamed).
    pub name: String,
    /// Vertex buffer data (position, color, normal, uv).
    pub vertices: Vec<Vertex>,
    /// Index buffer data, referencing into `vertices`.
    pub indices: Vec<u32>,
    /// Per-vertex joint/weight skinning data, one entry per `vertices` entry, if this mesh's primitive had a skin.
    pub skin: Option<Vec<VertexSkin>>,
    /// The primitive's morph targets (blend shapes), in target order; empty
    /// for none. Each holds one delta per vertex.
    pub morph_targets: Vec<MorphTarget>,
    /// One name per target, from the glTF mesh's `extras.targetNames` --
    /// not part of the core spec, but what every exporter writes -- or empty
    /// strings where the file names none.
    pub morph_target_names: Vec<String>,
    /// The mesh's default weights (`mesh.weights`), one per target; zeros
    /// where the file gives none.
    pub morph_default_weights: Vec<f32>,
    /// The first node that draws this mesh -- what a clip's `weights`
    /// channel names when it animates this mesh's targets. `None` for a mesh
    /// no node references.
    pub node: Option<usize>,
}

/// One morph target of a primitive: per-vertex offsets from the base shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MorphTarget {
    /// Position offsets, one per vertex.
    pub positions: Vec<[f32; 3]>,
    /// Normal offsets, one per vertex; zeros when the target has none.
    pub normals: Vec<[f32; 3]>,
}

/// A primitive's glTF material: its factors, and its textures as indices
/// into [`LoadedGltf::images`]. The defaults are glTF's own -- metallic and
/// roughness 1, white, nothing emitted -- what a material that leaves a field
/// out means.
#[derive(Clone, Debug, PartialEq)]
pub struct GltfMaterial {
    /// `baseColorFactor`, RGBA.
    pub base_color: [f32; 4],
    /// Whether `alphaMode` is `BLEND`: then the base colour's alpha is an
    /// opacity. `OPAQUE` ignores it; `MASK` clips by it (`mask_cutoff`).
    pub blend: bool,
    /// `alphaCutoff` when `alphaMode` is `MASK` (0.5 when the file leaves it
    /// out, as glTF defines), `None` for the other two modes.
    pub mask_cutoff: Option<f32>,
    /// `metallicFactor`.
    pub metallic: f32,
    /// `roughnessFactor`.
    pub roughness: f32,
    /// `emissiveFactor`.
    pub emissive: [f32; 3],
    /// `normalTexture`: the image, and its `scale`.
    pub normal: Option<(usize, f32)>,
    /// `metallicRoughnessTexture`: G roughness, B metallic.
    pub metallic_roughness: Option<usize>,
    /// `occlusionTexture`: R occlusion, and its `strength`.
    pub occlusion: Option<(usize, f32)>,
    /// `emissiveTexture`, sRGB.
    pub emissive_texture: Option<usize>,
}

impl Default for GltfMaterial {
    fn default() -> Self {
        Self {
            base_color: [1.0; 4],
            blend: false,
            mask_cutoff: None,
            metallic: 1.0,
            roughness: 1.0,
            emissive: [0.0; 3],
            normal: None,
            metallic_roughness: None,
            occlusion: None,
            emissive_texture: None,
        }
    }
}

impl GltfMaterial {
    pub(crate) fn read(material: gltf::Material<'_>) -> Self {
        let pbr = material.pbr_metallic_roughness();
        Self {
            base_color: pbr.base_color_factor(),
            blend: material.alpha_mode() == gltf::material::AlphaMode::Blend,
            mask_cutoff: (material.alpha_mode() == gltf::material::AlphaMode::Mask)
                .then(|| material.alpha_cutoff().unwrap_or(0.5)),
            metallic: pbr.metallic_factor(),
            roughness: pbr.roughness_factor(),
            emissive: material.emissive_factor(),
            normal: material
                .normal_texture()
                .map(|n| (n.texture().source().index(), n.scale())),
            metallic_roughness: pbr
                .metallic_roughness_texture()
                .map(|t| t.texture().source().index()),
            occlusion: material
                .occlusion_texture()
                .map(|o| (o.texture().source().index(), o.strength())),
            emissive_texture: material
                .emissive_texture()
                .map(|t| t.texture().source().index()),
        }
    }
}

/// A decoded texture image, converted to raw RGBA8 pixel data.
pub struct GltfImageData {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// Raw pixel data in RGBA8 order, `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

/// Per-node local rest-pose transform plus its parent, as decomposed straight
/// from the glTF document — the "bind pose" a skinned mesh returns to for any
/// node/joint not overridden by the currently-sampled animation clip.
// Not `Copy`: `name` is a `String`. Nothing relied on the copy — every reader
// takes `&[NodeTransform]` and looks at fields through the reference.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeTransform {
    /// The node's name, as given in the glTF file, or empty when it has none.
    ///
    /// This is the bone name a skeleton is authored against — what
    /// `Ragdoll::joint_overrides` keys on to mark a knee or an elbow as a
    /// hinge. glTF node names are optional, so an unnamed node gets `""`
    /// rather than a synthesised placeholder: a made-up name would look
    /// authorable and silently never match.
    pub name: String,
    /// Local-space translation.
    pub position: [f32; 3],
    /// Local-space rotation quaternion, [x, y, z, w].
    pub rotation: [f32; 4],
    /// Local-space scale.
    pub scale: [f32; 3],
    /// Index of this node's parent in the same `nodes` list, or `None` for a root.
    pub parent: Option<usize>,
}

impl Default for NodeTransform {
    fn default() -> Self {
        Self {
            name: String::new(),
            position: [0.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0, 1.0, 1.0],
            parent: None,
        }
    }
}

/// Joint data for one glTF skin: which nodes are joints (in "joint order",
/// matching vertex `JOINTS_0` indices) and each joint's inverse bind matrix
/// (column-major 4x4, as glTF stores it).
// `Default` (an empty skin: no joints, no inverse bind matrices) is what
// `SkinnedMesh::skin_data`'s `#[reflect(ignore)]` constructs when a
// `SkinnedMesh` is built reflectively — see that type's note on what is and
// is not reflected.
#[derive(Debug, Clone, Default)]
pub struct SkinData {
    /// Index (into `LoadedGltf::nodes`) of each joint, in joint order.
    pub joint_node_indices: Vec<usize>,
    /// One inverse bind matrix per joint, same order as `joint_node_indices`.
    pub inverse_bind_matrices: Vec<[[f32; 4]; 4]>,
}

/// Per-vertex skinning data: up to 4 joint indices (into a `SkinData`'s
/// `joint_node_indices`, i.e. 0..joint_count, NOT node indices) and their
/// blend weights, straight from glTF's `JOINTS_0`/`WEIGHTS_0` accessors.
#[derive(Debug, Clone, Copy, Default)]
pub struct VertexSkin {
    /// Up to 4 joint indices this vertex is bound to.
    pub joints: [u16; 4],
    /// Blend weight per joint in `joints`, same order, should sum to ~1.0.
    pub weights: [f32; 4],
}

/// The full result of loading a GLTF/GLB file: meshes, images, animations,
/// and the raw node/skin hierarchy.
#[derive(Asset, TypePath)]
pub struct LoadedGltf {
    /// All mesh primitives found in the file, in document order.
    pub meshes: Vec<MeshData>,
    /// All decoded images found in the file, in document order.
    pub images: Vec<GltfImageData>,
    /// For each entry in `meshes`, the index into `images` of its base color
    /// texture, if any.
    pub mesh_tex_indices: Vec<Option<usize>>,
    /// For each entry in `meshes`, its material as the file gives it.
    pub mesh_materials: Vec<GltfMaterial>,
    /// All animation clips found in the file.
    pub animations: Vec<AnimationClip>,
    /// Every node's local rest-pose transform and parent, indexed by glTF node index.
    pub nodes: Vec<NodeTransform>,
    /// Every skin defined in the file, in document order.
    pub skins: Vec<SkinData>,
}

impl LoadedGltf {
    /// Bakes a uniform scale into everything here that carries a length:
    /// vertex positions, every node's rest translation, the translation
    /// column of every inverse bind matrix, and every animation translation
    /// key. Rotations, node scales, normals and UVs are lengthless and stay.
    ///
    /// # Why all four, and why exactly these
    ///
    /// Skinning a vertex is `Σ w · G_j · B_j⁻¹ · v` -- the joint's animated
    /// global, the inverse of its bind global, the rest vertex. Scaling the
    /// model uniformly by `s` about the origin conjugates every node's local
    /// transform: `S·L·S⁻¹` keeps the rotation and scale and multiplies the
    /// translation by `s`, so the globals become `S·G·S⁻¹` and the bind
    /// inverses `S·B⁻¹·S⁻¹` -- again a translation column times `s`. With
    /// `v` itself times `s`, the sum is `S · (Σ w · G · B⁻¹ · v)`: exactly the
    /// scaled pose of the unscaled character. Leave any one of the four out
    /// and the skin drifts off its skeleton by the missing factor;
    /// `a_baked_scale_deforms_to_exactly_the_scaled_unscaled_pose` in
    /// `skinned_mesh.rs` fails on each such omission.
    ///
    /// Baked rather than kept as a root scale for every consumer to apply,
    /// because the consumers are many and read this data directly -- the CPU
    /// skinner, the ragdoll planner (bone lengths from node translations), the
    /// IK solver (goal distances), the nav bake (collider extents). This is
    /// also what Unity, Unreal and (with `apply_root_scale`, its default)
    /// Godot do.
    pub fn bake_scale(&mut self, scale: f32) {
        if scale == 1.0 {
            return;
        }
        for mesh in &mut self.meshes {
            for v in &mut mesh.vertices {
                for c in &mut v.position {
                    *c *= scale;
                }
            }
            // A target's offsets are positions too: unscaled, a smile on a
            // model imported at 0.01 would stretch its mouth a hundred times
            // too far.
            for target in &mut mesh.morph_targets {
                for d in &mut target.positions {
                    for c in d {
                        *c *= scale;
                    }
                }
            }
        }
        for node in &mut self.nodes {
            for c in &mut node.position {
                *c *= scale;
            }
        }
        for skin in &mut self.skins {
            for ibm in &mut skin.inverse_bind_matrices {
                // Column-major, as glTF stores it: column 3 is the translation.
                for c in &mut ibm[3][..3] {
                    *c *= scale;
                }
            }
        }
        for clip in &mut self.animations {
            for channel in &mut clip.channels {
                if let KeyframeValues::Translations(keys) = &mut channel.values {
                    // Under CubicSpline the keys are in-tangent / value /
                    // out-tangent triples; tangents are translation rates
                    // and scale the same way.
                    for key in keys {
                        for c in key {
                            *c *= scale;
                        }
                    }
                }
            }
        }
    }
}

/// Loads GLTF/GLB files from disk into engine-native mesh and animation data.
pub struct GltfLoader;

impl GltfLoader {
    /// Loads a GLTF/GLB file and returns just its meshes, discarding images
    /// and animations.
    pub fn load(path: &str) -> Result<Vec<MeshData>, String> {
        Ok(Self::load_full(path)?.meshes)
    }

    /// Loads a GLTF/GLB file, parsing its meshes, textures, and animations
    /// into engine-native data, with the import settings recorded in the
    /// `.meta` sidecar beside it -- or the defaults when there is none.
    ///
    /// Reads through the filesystem, which is what lets `gltf-rs` resolve a
    /// `.gltf`'s sibling `.bin` and image files, and is why the sidecar can
    /// be read from beside the file here at all. See
    /// [`Self::load_full_from_slice`] for the case where there is no
    /// filesystem to resolve against, and [`Self::load_full_with`] when the
    /// caller has already read the settings.
    pub fn load_full(path: &str) -> Result<LoadedGltf, String> {
        // Absent is the ordinary case and says nothing; a sidecar that exists
        // and will not read is worth a line, since its settings are ignored,
        // but not a failed load, since the model itself is fine.
        let settings = match Sidecar::read(sidecar_path(path)) {
            Ok(Some(sidecar)) => {
                if sidecar.import_is_another_kind("Model") {
                    tracing::warn!(
                        "model import: the sidecar beside {path} records {} import settings, \
                         which a model has no use for; loading it with the defaults",
                        sidecar.import.map(|i| i.kind()).unwrap_or_default()
                    );
                }
                sidecar.model_import()
            }
            Ok(None) => ModelImportSettings::default(),
            Err(e) => {
                tracing::warn!(
                    "model import: the sidecar beside {path} could not be read ({e}); \
                     loading it with the defaults"
                );
                ModelImportSettings::default()
            }
        };
        Self::load_full_with(path, &settings)
    }

    /// [`Self::load_full`] with the import settings given rather than read
    /// from beside the file.
    pub fn load_full_with(
        path: &str,
        settings: &ModelImportSettings,
    ) -> Result<LoadedGltf, String> {
        let (doc, buffers, raw_images) = gltf::import(path).map_err(|e| format!("gltf: {e}"))?;
        Self::from_parts(doc, buffers, raw_images, settings, path)
    }

    /// The same, from bytes already in hand -- and so with the import
    /// settings in hand too, since bytes have no sidecar beside them.
    ///
    /// # When this works, and when it cannot
    ///
    /// Only for a **self-contained** asset — a `.glb`, or a `.gltf` whose
    /// buffers and images are embedded as data URIs. A `.gltf` that references
    /// sibling files has nothing to resolve them against here, and `gltf-rs`
    /// will say so rather than silently returning a model with no geometry.
    ///
    /// This exists because a packaged build serves assets out of a `.pak`,
    /// where there is no path to hand to [`Self::load_full`] at all.
    pub fn load_full_from_slice(
        bytes: &[u8],
        settings: &ModelImportSettings,
    ) -> Result<LoadedGltf, String> {
        let (doc, buffers, raw_images) =
            gltf::import_slice(bytes).map_err(|e| format!("gltf: {e}"))?;
        Self::from_parts(doc, buffers, raw_images, settings, "<bytes>")
    }

    /// Turns what `gltf-rs` produced into engine-native data, however it was
    /// read, and applies the import settings to it. `what` names the source
    /// in the one warning this can raise.
    fn from_parts(
        doc: gltf::Document,
        buffers: Vec<gltf::buffer::Data>,
        raw_images: Vec<gltf::image::Data>,
        settings: &ModelImportSettings,
        what: &str,
    ) -> Result<LoadedGltf, String> {
        let images: Vec<GltfImageData> = raw_images
            .iter()
            .map(|img| {
                let rgba = gltf_pixels_to_rgba(&img.pixels, img.format, img.width, img.height);
                GltfImageData {
                    width: img.width,
                    height: img.height,
                    rgba,
                }
            })
            .collect();

        let nodes: Vec<NodeTransform> = {
            let mut out = vec![NodeTransform::default(); doc.nodes().count()];
            for node in doc.nodes() {
                let (t, r, s) = node.transform().decomposed();
                out[node.index()] = NodeTransform {
                    name: node.name().unwrap_or_default().to_string(),
                    position: t,
                    rotation: r,
                    scale: s,
                    parent: None,
                };
            }
            for node in doc.nodes() {
                for child in node.children() {
                    out[child.index()].parent = Some(node.index());
                }
            }
            out
        };

        let skins: Vec<SkinData> = doc
            .skins()
            .map(|skin| {
                let reader = skin.reader(|b| Some(&buffers[b.index()]));
                let joint_node_indices: Vec<usize> = skin.joints().map(|j| j.index()).collect();
                let inverse_bind_matrices: Vec<[[f32; 4]; 4]> = reader
                    .read_inverse_bind_matrices()
                    .map(|m| m.collect())
                    .unwrap_or_else(|| {
                        vec![glam::Mat4::IDENTITY.to_cols_array_2d(); joint_node_indices.len()]
                    });
                SkinData {
                    joint_node_indices,
                    inverse_bind_matrices,
                }
            })
            .collect();

        let mut meshes = Vec::new();
        let mut mesh_tex_indices = Vec::new();
        let mut mesh_materials = Vec::new();
        // The first node drawing each mesh: a `weights` animation channel
        // targets a node, and the node is how it reaches the mesh's targets.
        let mut node_of_mesh: std::collections::HashMap<usize, usize> =
            std::collections::HashMap::new();
        for node in doc.nodes() {
            if let Some(mesh) = node.mesh() {
                node_of_mesh.entry(mesh.index()).or_insert(node.index());
            }
        }

        for mesh in doc.meshes() {
            let name = mesh.name().unwrap_or("mesh").to_string();
            let target_names: Vec<String> = mesh
                .extras()
                .as_ref()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
                .and_then(|v| {
                    v.get("targetNames")?.as_array().map(|names| {
                        names
                            .iter()
                            .map(|n| n.as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                })
                .unwrap_or_default();
            let default_weights: Vec<f32> = mesh.weights().map(<[f32]>::to_vec).unwrap_or_default();
            for primitive in mesh.primitives() {
                let reader = primitive.reader(|b| Some(&buffers[b.index()]));

                let tex_idx = primitive
                    .material()
                    .pbr_metallic_roughness()
                    .base_color_texture()
                    .map(|info| info.texture().source().index());
                let material = GltfMaterial::read(primitive.material());

                let positions: Vec<[f32; 3]> = reader
                    .read_positions()
                    .ok_or("primitive has no positions")?
                    .collect();
                let vertex_count = positions.len();
                // A target that leaves out positions or normals offsets
                // nothing there; one whose length disagrees with the base is
                // malformed and would read past it, so it is dropped whole.
                let morph_targets: Vec<MorphTarget> = reader
                    .read_morph_targets()
                    .map(|(p, n, _tangents)| MorphTarget {
                        positions: p
                            .map(|i| i.collect())
                            .unwrap_or_else(|| vec![[0.0; 3]; vertex_count]),
                        normals: n
                            .map(|i| i.collect())
                            .unwrap_or_else(|| vec![[0.0; 3]; vertex_count]),
                    })
                    .filter(|t| {
                        t.positions.len() == vertex_count && t.normals.len() == vertex_count
                    })
                    .collect();
                let target_count = morph_targets.len();
                let names_for_targets: Vec<String> = (0..target_count)
                    .map(|i| target_names.get(i).cloned().unwrap_or_default())
                    .collect();
                let weights_for_targets: Vec<f32> = (0..target_count)
                    .map(|i| default_weights.get(i).copied().unwrap_or(0.0))
                    .collect();

                // Some valid glTF primitives omit the indices accessor entirely
                // (a flat, non-indexed triangle list -- legal per the glTF spec,
                // and used by real-world assets, e.g. Khronos's own Fox sample
                // model). Fall back to a sequential 0..N index buffer rather
                // than rejecting the whole file.
                let indices: Vec<u32> = match reader.read_indices() {
                    Some(indices) => indices.into_u32().collect(),
                    None => (0..positions.len() as u32).collect(),
                };

                let colors: Vec<[f32; 3]> = reader
                    .read_colors(0)
                    .map(|c| c.into_rgb_f32().collect())
                    .unwrap_or_else(|| vec![[0.8, 0.8, 0.8]; positions.len()]);

                let normals: Vec<[f32; 3]> = reader
                    .read_normals()
                    .map(|n| n.collect())
                    .unwrap_or_else(|| vec![[0.0, 1.0, 0.0]; positions.len()]);

                let uvs: Vec<[f32; 2]> = reader
                    .read_tex_coords(0)
                    .map(|t| t.into_f32().collect())
                    .unwrap_or_else(|| vec![[0.0, 0.0]; positions.len()]);

                let skin: Option<Vec<VertexSkin>> = {
                    let joints_u16: Option<Vec<[u16; 4]>> =
                        reader.read_joints(0).map(|j| j.into_u16().collect());
                    let weights_f32: Option<Vec<[f32; 4]>> =
                        reader.read_weights(0).map(|w| w.into_f32().collect());
                    match (joints_u16, weights_f32) {
                        (Some(js), Some(ws)) => Some(
                            js.into_iter()
                                .zip(ws)
                                .map(|(joints, weights)| VertexSkin { joints, weights })
                                .collect(),
                        ),
                        _ => None,
                    }
                };

                // The lightmap UV set. Absent is `[0, 0]` for every vertex, not an
                // error: most models are never baked, and a mesh that is baked
                // without one is unwrapped later (`lightmap_uv::unwrap`) rather
                // than here, where a skinned mesh's parallel arrays forbid it.
                let uv2s: Option<Vec<[f32; 2]>> =
                    reader.read_tex_coords(1).map(|t| t.into_f32().collect());

                // The tangents the model's normal maps were baked against, when
                // it brings them (glTF `TANGENT`: xyz and the handedness in w).
                // Absent, they are MikkTSpace's, generated below -- what the
                // spec says to do and what the baker most likely used.
                let tangents: Option<Vec<[f32; 4]>> = reader.read_tangents().map(|t| t.collect());

                let vertices: Vec<Vertex> = positions
                    .into_iter()
                    .zip(colors)
                    .zip(normals)
                    .zip(uvs)
                    .enumerate()
                    .map(|(i, (((position, color), normal), uv))| Vertex {
                        position,
                        color,
                        normal,
                        uv,
                        uv2: uv2s
                            .as_ref()
                            .and_then(|u| u.get(i).copied())
                            .unwrap_or([0.0, 0.0]),
                        // A `w` of 0 is "none", which the generation below fills.
                        tangent: tangents
                            .as_ref()
                            .and_then(|t| t.get(i).copied())
                            .unwrap_or([0.0; 4]),
                    })
                    .collect();

                // A static mesh that did not bring its own lightmap UVs gets
                // them generated, as Unity, Godot and Unreal all do at import.
                // Not a skinned or morphed one: the unwrap duplicates vertices
                // on chart borders, and the skin weights and morph deltas are
                // arrays parallel to the vertices -- it would leave them
                // pointing at the wrong ones. Those keep `uv2 = [0, 0]`; a
                // lightmap is for static geometry.
                let (vertices, indices) =
                    if uv2s.is_none() && skin.is_none() && morph_targets.is_empty() {
                        bsengine_rhi_wgpu::lightmap_uv::unwrap(
                            &vertices,
                            &indices,
                            &bsengine_rhi_wgpu::lightmap_uv::UnwrapSettings::default(),
                        )
                    } else {
                        (vertices, indices)
                    };
                // After the unwrap, which only copies vertices (tangent and
                // all) onto chart borders, so a model's own tangents survive
                // it. Here rather than left to the GPU registry, which would
                // fill them too, because the skinned path keeps this mesh as
                // its CPU rest pose (`SkinnedMesh::rest_vertices`) and the
                // compute pass is held to it.
                let mut vertices = vertices;
                if bsengine_rhi_wgpu::tangents::missing(&vertices) {
                    bsengine_rhi_wgpu::tangents::generate(&mut vertices, &indices);
                }

                meshes.push(MeshData {
                    name: name.clone(),
                    vertices,
                    indices,
                    skin,
                    morph_targets,
                    morph_target_names: names_for_targets,
                    morph_default_weights: weights_for_targets,
                    node: node_of_mesh.get(&mesh.index()).copied(),
                });
                mesh_tex_indices.push(tex_idx);
                mesh_materials.push(material);
            }
        }

        // Off means the clips never exist, not that they load and are hidden:
        // a skinned model then gets an empty clip library and holds its rest
        // pose, and nothing downstream can find a clip to play by accident.
        let animations = if settings.import_animations {
            parse_animations(&doc, &buffers)
        } else {
            Vec::new()
        };

        let mut loaded = LoadedGltf {
            meshes,
            images,
            mesh_tex_indices,
            mesh_materials,
            animations,
            skins,
            nodes,
        };
        let (scale, usable) = settings.usable_scale();
        if !usable {
            tracing::warn!(
                "model import: {what} asks for a scale of {}, which would collapse or invert \
                 it; loading it at 1.0",
                settings.scale
            );
        }
        loaded.bake_scale(scale);
        Ok(loaded)
    }
}

fn parse_animations(doc: &gltf::Document, buffers: &[gltf::buffer::Data]) -> Vec<AnimationClip> {
    let mut clips = Vec::new();

    for anim in doc.animations() {
        let name = anim.name().unwrap_or("animation").to_string();
        let mut channels = Vec::new();
        let mut duration = 0.0f32;

        for channel in anim.channels() {
            let node_index = channel.target().node().index();
            let reader = channel.reader(|b| Some(&buffers[b.index()]));

            let times: Vec<f32> = match reader.read_inputs() {
                Some(inputs) => inputs.collect(),
                None => continue,
            };

            if let Some(&last) = times.last() {
                duration = duration.max(last);
            }

            let interpolation = match channel.sampler().interpolation() {
                gltf::animation::Interpolation::Linear => Interpolation::Linear,
                gltf::animation::Interpolation::Step => Interpolation::Step,
                gltf::animation::Interpolation::CubicSpline => Interpolation::CubicSpline,
            };

            let values = match reader.read_outputs() {
                Some(gltf::animation::util::ReadOutputs::Translations(t)) => {
                    KeyframeValues::Translations(t.collect())
                }
                Some(gltf::animation::util::ReadOutputs::Rotations(r)) => {
                    KeyframeValues::Rotations(r.into_f32().collect())
                }
                Some(gltf::animation::util::ReadOutputs::Scales(s)) => {
                    KeyframeValues::Scales(s.collect())
                }
                Some(gltf::animation::util::ReadOutputs::MorphTargetWeights(w)) => {
                    KeyframeValues::Weights(w.into_f32().collect())
                }
                _ => continue,
            };

            channels.push(AnimationChannel {
                node_index,
                times,
                values,
                interpolation,
            });
        }

        clips.push(AnimationClip {
            name,
            channels,
            duration,
        });
    }

    clips
}

fn gltf_pixels_to_rgba(pixels: &[u8], format: GltfFormat, width: u32, height: u32) -> Vec<u8> {
    match format {
        GltfFormat::R8G8B8A8 => pixels.to_vec(),
        GltfFormat::R8G8B8 => {
            let mut out = Vec::with_capacity((width * height * 4) as usize);
            for chunk in pixels.chunks(3) {
                out.extend_from_slice(chunk);
                out.push(255);
            }
            out
        }
        _ => vec![255u8; (width * height * 4) as usize],
    }
}

/// Standard base64, for the data-URI buffers the hand-written test fixtures
/// carry (so they load from bytes or from a file alike).
#[cfg(test)]
pub(crate) fn base64(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A self-contained glTF for morph-target tests: one triangle
/// (0,0,0) (1,0,0) (0,1,0) with a single target named "smile" that moves
/// vertex 0 by +1 Z and bends its normal by +1 Y, and a default weight of
/// 0.25. The buffer is a base64 data URI, so it loads from bytes or from a
/// file alike. Written out by hand, as an exporter would, rather than built
/// through the code under test.
#[cfg(test)]
pub(crate) fn morph_triangle_gltf() -> String {
    morph_triangle_gltf_with(false)
}

/// [`morph_triangle_gltf`], optionally with a one-second clip "smile_anim"
/// whose `weights` channel takes the smile from 0 to 1, linearly.
#[cfg(test)]
pub(crate) fn morph_triangle_gltf_with(animated: bool) -> String {
    fn f32s(values: &[f32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
    buffer.extend(f32s(&[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]));
    // Keyframe times, then the weights at them.
    buffer.extend(f32s(&[0.0, 1.0, 0.0, 1.0]));
    let animations = if animated {
        r#","animations": [{
    "name": "smile_anim",
    "channels": [{"sampler": 0, "target": {"node": 0, "path": "weights"}}],
    "samplers": [{"input": 3, "output": 4, "interpolation": "LINEAR"}]
  }]"#
    } else {
        ""
    };
    format!(
        r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{
    "name": "face",
    "primitives": [{{"attributes": {{"POSITION": 0}}, "targets": [{{"POSITION": 1, "NORMAL": 2}}]}}],
    "weights": [0.25],
    "extras": {{"targetNames": ["smile"]}}
  }}],
  "buffers": [{{"byteLength": 124, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 72, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 108, "byteLength": 8}},
    {{"buffer": 0, "byteOffset": 116, "byteLength": 8}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [0, 0, 1]}},
    {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC3"}},
    {{"bufferView": 3, "componentType": 5126, "count": 2, "type": "SCALAR", "min": [0], "max": [1]}},
    {{"bufferView": 4, "componentType": 5126, "count": 2, "type": "SCALAR"}}
  ]{}
}}"#,
        base64(&buffer),
        animations
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A glTF's morph targets come through the loader whole: per-vertex
    /// position and normal offsets, the name from `extras.targetNames`, the
    /// mesh's default weight -- and the position offsets scaled with the
    /// model, the normals not (a normal offset is a direction). A target
    /// the scale missed would stretch a smile on a centimetre model a
    /// hundredfold.
    /// A hand-written one-triangle glTF with both UV sets, the second
    /// distinct from the first -- and a second triangle-less variant with only
    /// `TEXCOORD_0` -- so `uv2` must come from `TEXCOORD_1` and from nowhere
    /// else (not a copy of `uv`, not zero when the set is present).
    fn two_uv_sets_gltf(with_second_set: bool) -> String {
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        buffer.extend(f32s(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6]));
        let second = if with_second_set {
            ", \"TEXCOORD_1\": 2"
        } else {
            ""
        };
        format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1{second}}}}}]}}],
  "buffers": [{{"byteLength": 84, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}},
    {{"buffer": 0, "byteOffset": 60, "byteLength": 24}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}},
    {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}}
  ]
}}"#,
            base64(&buffer)
        )
    }

    /// One triangle in the XY plane with `u` along +x, and -- when asked for --
    /// a `TANGENT` of (0, 0, 1, -1): one no generator would give this
    /// triangle, so a loader that regenerated (or dropped) the file's
    /// tangents cannot read as one that kept them.
    fn tangent_gltf(with_tangents: bool) -> String {
        fn f32s(values: &[f32]) -> Vec<u8> {
            values.iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        let mut buffer = f32s(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        buffer.extend(f32s(&[0.0, 0.0, 1.0, 0.0, 0.0, 1.0]));
        buffer.extend(f32s(&[0.0, 0.0, 1.0, -1.0].repeat(3)));
        buffer.extend(f32s(&[0.0, 0.0, 1.0].repeat(3)));
        let tangent = if with_tangents {
            ", \"TANGENT\": 3"
        } else {
            ""
        };
        format!(
            r#"{{
  "asset": {{"version": "2.0"}},
  "scene": 0,
  "scenes": [{{"nodes": [0]}}],
  "nodes": [{{"mesh": 0}}],
  "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0, "TEXCOORD_0": 1, "TEXCOORD_1": 2, "NORMAL": 4{tangent}}}}}]}}],
  "buffers": [{{"byteLength": 168, "uri": "data:application/octet-stream;base64,{}"}}],
  "bufferViews": [
    {{"buffer": 0, "byteOffset": 0, "byteLength": 36}},
    {{"buffer": 0, "byteOffset": 36, "byteLength": 24}},
    {{"buffer": 0, "byteOffset": 60, "byteLength": 24}},
    {{"buffer": 0, "byteOffset": 84, "byteLength": 48}},
    {{"buffer": 0, "byteOffset": 132, "byteLength": 36}}
  ],
  "accessors": [
    {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3", "min": [0, 0, 0], "max": [1, 1, 0]}},
    {{"bufferView": 1, "componentType": 5126, "count": 3, "type": "VEC2"}},
    {{"bufferView": 2, "componentType": 5126, "count": 3, "type": "VEC2"}},
    {{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC4"}},
    {{"bufferView": 4, "componentType": 5126, "count": 3, "type": "VEC3"}}
  ]
}}"#,
            base64(&buffer)
        )
    }

    /// A model's `TANGENT` is loaded as it is -- the frame its normal maps
    /// were baked in -- and a model without one gets MikkTSpace's at load,
    /// before anything (the skinned path's CPU rest pose included) keeps the
    /// vertices: +x along `u`, right-handed, on this triangle.
    #[test]
    fn a_models_tangents_are_kept_and_missing_ones_generated_at_load() {
        let load = |with: bool| {
            GltfLoader::load_full_from_slice(
                tangent_gltf(with).as_bytes(),
                &ModelImportSettings::default(),
            )
            .expect("the fixture loads")
        };
        let kept = load(true);
        for v in &kept.meshes[0].vertices {
            assert_eq!(v.tangent, [0.0, 0.0, 1.0, -1.0], "the file's own");
        }
        let generated = load(false);
        for v in &generated.meshes[0].vertices {
            let t = v.tangent;
            assert!(
                (t[0] - 1.0).abs() < 1e-5 && t[1].abs() < 1e-5 && t[2].abs() < 1e-5 && t[3] == 1.0,
                "MikkTSpace's: {t:?}"
            );
        }
    }

    #[test]
    fn texcoord_1_loads_into_uv2_and_a_missing_set_is_zero() {
        let load = |with: bool| {
            GltfLoader::load_full_from_slice(
                two_uv_sets_gltf(with).as_bytes(),
                &ModelImportSettings::default(),
            )
            .expect("the fixture loads")
        };
        let with = load(true);
        let v = &with.meshes[0].vertices;
        assert_eq!(v.len(), 3);
        // Premise: the two sets in the file really differ, so equality with
        // the right one cannot be a copy of the other.
        assert_ne!(v[1].uv, v[1].uv2);
        assert_eq!(v[0].uv, [0.0, 0.0]);
        assert_eq!(v[1].uv, [1.0, 0.0]);
        assert_eq!(v[2].uv, [0.0, 1.0]);
        assert_eq!(v[0].uv2, [0.1, 0.2]);
        assert_eq!(v[1].uv2, [0.3, 0.4]);
        assert_eq!(v[2].uv2, [0.5, 0.6]);

        // Without TEXCOORD_1 a static mesh is unwrapped: the triangle keeps
        // its positions and `uv`, and gets a valid, non-degenerate `uv2`.
        let without = load(false);
        let mesh = &without.meshes[0];
        assert_eq!(mesh.indices.len(), 3);
        assert_eq!(mesh.vertices[1].uv, [1.0, 0.0], "uv unaffected");
        assert!(
            bsengine_rhi_wgpu::lightmap_uv::uv2_is_valid(&mesh.vertices, &mesh.indices),
            "the generated uv2 is a valid parameterisation"
        );
        assert_ne!(mesh.vertices[0].uv2, mesh.vertices[1].uv2, "not all zero");
    }

    /// A morphed mesh has deltas parallel to its vertices, so unwrapping it
    /// (which duplicates vertices on chart borders) would misalign them: it
    /// keeps its vertex count and a zero `uv2`.
    #[test]
    fn a_morphed_mesh_without_texcoord_1_is_not_unwrapped() {
        let loaded = GltfLoader::load_full_from_slice(
            morph_triangle_gltf().as_bytes(),
            &ModelImportSettings::default(),
        )
        .expect("the fixture loads");
        let mesh = &loaded.meshes[0];
        assert!(!mesh.morph_targets.is_empty(), "premise: it is morphed");
        assert_eq!(mesh.vertices.len(), mesh.morph_targets[0].positions.len());
        assert!(mesh.vertices.iter().all(|v| v.uv2 == [0.0, 0.0]));
    }

    #[test]
    fn morph_targets_load_with_their_names_weights_and_the_import_scale() {
        let json = morph_triangle_gltf();
        let loaded =
            GltfLoader::load_full_from_slice(json.as_bytes(), &ModelImportSettings::default())
                .expect("the fixture loads");
        let mesh = &loaded.meshes[0];
        assert_eq!(mesh.morph_targets.len(), 1);
        assert_eq!(
            mesh.morph_targets[0].positions,
            vec![[0.0, 0.0, 1.0], [0.0; 3], [0.0; 3]]
        );
        assert_eq!(
            mesh.morph_targets[0].normals,
            vec![[0.0, 1.0, 0.0], [0.0; 3], [0.0; 3]]
        );
        assert_eq!(mesh.morph_target_names, vec!["smile".to_string()]);
        assert_eq!(mesh.morph_default_weights, vec![0.25]);

        let scaled = GltfLoader::load_full_from_slice(
            json.as_bytes(),
            &ModelImportSettings {
                scale: 2.0,
                ..Default::default()
            },
        )
        .expect("the fixture loads");
        let target = &scaled.meshes[0].morph_targets[0];
        assert_eq!(target.positions[0], [0.0, 0.0, 2.0], "positions scale");
        assert_eq!(target.normals[0], [0.0, 1.0, 0.0], "normals do not");
    }

    /// A clip's `weights` channel loads as `KeyframeValues::Weights`, aimed
    /// at the node that draws the mesh -- which the mesh records, so the two
    /// can be matched up at playback.
    #[test]
    fn a_weights_channel_loads_and_names_the_meshs_node() {
        let json = morph_triangle_gltf_with(true);
        let loaded =
            GltfLoader::load_full_from_slice(json.as_bytes(), &ModelImportSettings::default())
                .expect("the fixture loads");
        assert_eq!(loaded.meshes[0].node, Some(0));
        let clip = &loaded.animations[0];
        assert_eq!(clip.name, "smile_anim");
        assert_eq!(clip.duration, 1.0);
        let channel = &clip.channels[0];
        assert_eq!(channel.node_index, 0);
        assert!(
            matches!(&channel.values, KeyframeValues::Weights(w) if w == &vec![0.0, 1.0]),
            "{:?}",
            channel.values
        );
    }

    #[test]
    fn load_nonexistent_file_returns_error() {
        assert!(GltfLoader::load("nonexistent.gltf").is_err());
    }

    #[test]
    fn load_full_nonexistent_returns_error() {
        assert!(GltfLoader::load_full("nonexistent.gltf").is_err());
    }

    #[test]
    fn load_full_result_has_animations_field() {
        let result = GltfLoader::load_full("nonexistent.gltf");
        assert!(result.is_err());
        // Verify LoadedGltf struct has the animations field by constructing one
        let loaded = LoadedGltf {
            meshes: vec![],
            images: vec![],
            mesh_tex_indices: vec![],
            mesh_materials: vec![],
            animations: vec![],
            skins: vec![],
            nodes: vec![],
        };
        assert_eq!(loaded.animations.len(), 0);
    }

    #[test]
    fn skin_joint_and_node_data_default_empty_for_unskinned_asset() {
        let result = GltfLoader::load_full("nonexistent.gltf");
        assert!(result.is_err());
        let loaded = LoadedGltf {
            meshes: vec![],
            images: vec![],
            mesh_tex_indices: vec![],
            mesh_materials: vec![],
            animations: vec![],
            skins: vec![],
            nodes: vec![],
        };
        assert!(loaded.skins.is_empty());
        assert!(loaded.nodes.is_empty());
    }

    #[test]
    fn node_transform_decomposes_identity_by_default() {
        let n = NodeTransform::default();
        assert_eq!(n.position, [0.0, 0.0, 0.0]);
        assert_eq!(n.rotation, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(n.scale, [1.0, 1.0, 1.0]);
        assert_eq!(n.parent, None);
    }

    #[test]
    fn gltf_pixels_rgb_to_rgba_adds_alpha() {
        let rgb = vec![255u8, 0, 0, 0, 255, 0];
        let out = gltf_pixels_to_rgba(&rgb, GltfFormat::R8G8B8, 2, 1);
        assert_eq!(out, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn gltf_pixels_rgba_passthrough() {
        let rgba = vec![1u8, 2, 3, 4];
        let out = gltf_pixels_to_rgba(&rgba, GltfFormat::R8G8B8A8, 1, 1);
        assert_eq!(out, rgba);
    }

    #[test]
    fn loaded_gltf_is_an_asset() {
        fn assert_asset<T: bevy_asset::Asset>() {}
        assert_asset::<LoadedGltf>();
    }

    fn fox() -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../games/mini-arena/assets/models/fox.glb")
            .to_str()
            .unwrap()
            .to_owned()
    }

    fn fox_with(settings: ModelImportSettings) -> LoadedGltf {
        GltfLoader::load_full_with(&fox(), &settings).expect("fox.glb loads")
    }

    fn scaled(scale: f32) -> ModelImportSettings {
        ModelImportSettings {
            scale,
            ..Default::default()
        }
    }

    /// Every translation key of every clip, flattened -- what the bake must
    /// scale and the rotation/scale keys beside it must not.
    fn translation_keys(g: &LoadedGltf) -> Vec<[f32; 3]> {
        g.animations
            .iter()
            .flat_map(|c| &c.channels)
            .filter_map(|ch| match &ch.values {
                KeyframeValues::Translations(t) => Some(t.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn close(scaled: f32, expected: f32) -> bool {
        (scaled - expected).abs() <= 1e-4 * expected.abs().max(1.0)
    }

    /// Every length the file carries is scaled, and nothing lengthless is --
    /// listed one by one. The skinning identity in `skinned_mesh.rs` says only
    /// that the *composition* is right; a bake that scaled the wrong things
    /// consistently (a bind matrix's whole linear part along with its
    /// translation, say) could pass it while breaking every consumer that
    /// reads one part alone, such as the ragdoll planner reading node
    /// translations.
    #[test]
    fn a_baked_scale_reaches_every_length_the_file_carries_and_nothing_else() {
        const S: f32 = 2.5;
        let one = fox_with(scaled(1.0));
        let two = fox_with(scaled(S));

        // Premises: the fixture has each of the four things, non-trivially.
        // A file whose nodes all sat at the origin would pass a bake that
        // skipped them.
        assert!(
            !one.skins.is_empty() && !one.animations.is_empty(),
            "premise: fox.glb is skinned and animated"
        );
        assert!(
            one.nodes.iter().any(|n| n.position != [0.0; 3]),
            "premise: some node sits away from its parent"
        );
        assert!(
            one.skins[0]
                .inverse_bind_matrices
                .iter()
                .any(|m| m[3][..3] != [0.0; 3]),
            "premise: some inverse bind matrix has a translation"
        );
        assert!(
            translation_keys(&one).iter().any(|k| *k != [0.0; 3]),
            "premise: some translation key is non-zero"
        );

        assert_eq!(one.meshes.len(), two.meshes.len());
        for (a, b) in one.meshes.iter().zip(&two.meshes) {
            assert_eq!(a.indices, b.indices, "indices are not lengths");
            for (va, vb) in a.vertices.iter().zip(&b.vertices) {
                for i in 0..3 {
                    assert!(
                        close(vb.position[i], va.position[i] * S),
                        "vertex position {:?} should scale to {:?}, got {:?}",
                        va.position,
                        va.position.map(|c| c * S),
                        vb.position
                    );
                }
                assert_eq!(va.normal, vb.normal, "normals are directions");
                assert_eq!(va.uv, vb.uv, "uvs are not lengths");
                assert_eq!(va.color, vb.color);
            }
        }

        assert_eq!(one.nodes.len(), two.nodes.len());
        for (a, b) in one.nodes.iter().zip(&two.nodes) {
            for i in 0..3 {
                assert!(
                    close(b.position[i], a.position[i] * S),
                    "node {:?} translation {:?} should scale, got {:?}",
                    a.name,
                    a.position,
                    b.position
                );
            }
            assert_eq!(a.rotation, b.rotation, "node rotations stay");
            assert_eq!(a.scale, b.scale, "node scales stay");
            assert_eq!(a.parent, b.parent);
        }

        assert_eq!(one.skins.len(), two.skins.len());
        for (a, b) in one.skins.iter().zip(&two.skins) {
            assert_eq!(a.joint_node_indices, b.joint_node_indices);
            for (ma, mb) in a.inverse_bind_matrices.iter().zip(&b.inverse_bind_matrices) {
                for col in 0..3 {
                    assert_eq!(ma[col], mb[col], "the bind matrix's linear part stays");
                }
                for row in 0..3 {
                    assert!(
                        close(mb[3][row], ma[3][row] * S),
                        "bind translation {:?} should scale, got {:?}",
                        &ma[3][..3],
                        &mb[3][..3]
                    );
                }
                assert_eq!(ma[3][3], mb[3][3]);
            }
        }

        assert_eq!(one.animations.len(), two.animations.len());
        for (a, b) in one.animations.iter().zip(&two.animations) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.duration, b.duration, "time is not a length");
            assert_eq!(a.channels.len(), b.channels.len());
            for (ca, cb) in a.channels.iter().zip(&b.channels) {
                assert_eq!(ca.times, cb.times);
                assert_eq!(ca.node_index, cb.node_index);
                match (&ca.values, &cb.values) {
                    (KeyframeValues::Translations(x), KeyframeValues::Translations(y)) => {
                        for (ka, kb) in x.iter().zip(y) {
                            for i in 0..3 {
                                assert!(
                                    close(kb[i], ka[i] * S),
                                    "translation key {ka:?} should scale, got {kb:?}"
                                );
                            }
                        }
                    }
                    (KeyframeValues::Rotations(x), KeyframeValues::Rotations(y)) => {
                        assert_eq!(x, y, "rotation keys stay")
                    }
                    (KeyframeValues::Scales(x), KeyframeValues::Scales(y)) => {
                        assert_eq!(x, y, "scale keys stay")
                    }
                    (KeyframeValues::Weights(x), KeyframeValues::Weights(y)) => {
                        assert_eq!(x, y, "morph weights are unitless and stay")
                    }
                    _ => panic!("channel kinds differ between the two loads"),
                }
            }
        }
    }

    /// Off means no clips at all, with the geometry and skeleton untouched:
    /// what makes a skinned model hold its rest pose is that there is
    /// nothing for the player to find.
    #[test]
    fn import_animations_off_loads_the_geometry_and_skeleton_without_the_clips() {
        let with = fox_with(ModelImportSettings::default());
        let without = fox_with(ModelImportSettings {
            import_animations: false,
            ..Default::default()
        });
        assert!(
            !with.animations.is_empty(),
            "premise: fox.glb has clips to leave out"
        );
        assert!(without.animations.is_empty(), "no clips were imported");
        assert_eq!(with.meshes.len(), without.meshes.len());
        assert_eq!(with.nodes, without.nodes);
        assert_eq!(
            with.skins[0].joint_node_indices,
            without.skins[0].joint_node_indices
        );
    }

    /// A copy of the fixture in a directory of its own, so a sidecar can be
    /// put beside it without touching the committed one.
    struct FoxCopy {
        dir: std::path::PathBuf,
        path: String,
    }

    impl FoxCopy {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "bsengine-model-import-{tag}-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let copy = dir.join("fox.glb");
            std::fs::copy(fox(), &copy).unwrap();
            Self {
                dir,
                path: copy.to_str().unwrap().to_owned(),
            }
        }

        fn with_sidecar(self, import: Option<bsengine_asset::identity::ImportSettings>) -> Self {
            use bsengine_asset::identity::{measure_file, AssetGuid};
            let (hash, size) = measure_file(&self.path).unwrap();
            Sidecar {
                guid: AssetGuid::new(),
                hash,
                size: Some(size),
                former_paths: Vec::new(),
                import,
            }
            .write(sidecar_path(&self.path))
            .unwrap();
            self
        }
    }

    impl Drop for FoxCopy {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    fn first_vertex_x(g: &LoadedGltf) -> f32 {
        g.meshes[0].vertices[0].position[0]
    }

    /// The synchronous entry point reads the sidecar beside the file itself,
    /// so a direct load and an `AssetServer` load of the same file come out
    /// the same size. Three sidecars: a model's settings, which apply; none,
    /// which is the defaults; and a texture's, which is the defaults too --
    /// the model is fine and its sidecar is somebody's hand-edit.
    #[test]
    fn load_full_reads_the_sidecar_beside_the_file() {
        use bsengine_asset::identity::ImportSettings;
        let reference = fox_with(ModelImportSettings::default());
        assert!(
            first_vertex_x(&reference) != 0.0,
            "premise: the first vertex is off the x = 0 plane, so a scale shows"
        );

        let tuned =
            FoxCopy::new("tuned").with_sidecar(Some(ImportSettings::Model(ModelImportSettings {
                scale: 2.0,
                import_animations: false,
            })));
        let loaded = GltfLoader::load_full(&tuned.path).unwrap();
        assert!(
            close(first_vertex_x(&loaded), first_vertex_x(&reference) * 2.0),
            "the sidecar's scale applies: {} vs {}",
            first_vertex_x(&loaded),
            first_vertex_x(&reference)
        );
        assert!(
            loaded.animations.is_empty(),
            "and so does its animation toggle"
        );

        let bare = FoxCopy::new("bare");
        let loaded = GltfLoader::load_full(&bare.path).unwrap();
        assert_eq!(first_vertex_x(&loaded), first_vertex_x(&reference));
        assert_eq!(loaded.animations.len(), reference.animations.len());

        let wrong_kind = FoxCopy::new("wrong-kind").with_sidecar(Some(ImportSettings::Texture(
            bsengine_core::TextureImportSettings::default(),
        )));
        let loaded = GltfLoader::load_full(&wrong_kind.path).unwrap();
        assert_eq!(
            first_vertex_x(&loaded),
            first_vertex_x(&reference),
            "a texture's settings beside a model are the defaults"
        );
    }

    /// A zero scale would collapse the model to a point and a negative one
    /// turn it inside out; both load as authored rather than as nothing.
    #[test]
    fn an_unusable_scale_loads_the_model_as_authored() {
        let reference = fox_with(ModelImportSettings::default());
        for bad in [0.0, -2.0, f32::NAN] {
            let loaded = fox_with(scaled(bad));
            assert_eq!(
                first_vertex_x(&loaded),
                first_vertex_x(&reference),
                "scale {bad} must be read as 1.0"
            );
        }
    }
}
