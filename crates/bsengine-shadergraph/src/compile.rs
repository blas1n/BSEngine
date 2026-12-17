//! Graph to WGSL compilation.
//!
//! [`compile`] finds the single `Output` node, walks backwards from it to
//! collect the nodes that actually contribute, topologically sorts them, type
//! checks every connection, and emits one SSA `let n{id} = ...;` line per
//! node. Dead-node elimination is not a pass of its own: it falls out of the
//! backward walk, because a node no edge chain reaches from `Output` is never
//! collected in the first place.
//!
//! Nothing here panics on malformed input. Every failure is a [`GraphError`]
//! value, because the node editor compiles half-built graphs on every edit and
//! shows the result next to the offending node.

use std::collections::{HashMap, HashSet};

use crate::graph::{GraphError, GraphNode, NodeKind, ShaderGraph};

/// The WGSL type a value carries between nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    /// A scalar `f32`.
    F32,
    /// A `vec2<f32>`, as produced by the `Uv` node.
    Vec2,
    /// A `vec3<f32>`, as a colour or a sampled texel.
    Vec3,
}

impl ValueType {
    /// How the type is spelled in WGSL, and in `GraphError::TypeMismatch`.
    pub fn wgsl(self) -> &'static str {
        match self {
            ValueType::F32 => "f32",
            ValueType::Vec2 => "vec2<f32>",
            ValueType::Vec3 => "vec3<f32>",
        }
    }
}

/// One input port of a node kind.
///
/// Public so the node editor can label ports and decide whether to accept a
/// connection by reading **this** table -- the same one the compiler type
/// checks against -- rather than a duplicate of it that could drift.
pub struct Port {
    /// The name an `Edge`'s `to.1` must carry to connect here.
    pub name: &'static str,
    /// The type this port accepts, or `None` when it accepts any of them and
    /// the node's result type follows from what it is given.
    pub expected: Option<ValueType>,
    /// Whether leaving it unconnected is a `MissingInput` error.
    pub required: bool,
}

const fn port(name: &'static str, expected: Option<ValueType>, required: bool) -> Port {
    Port {
        name,
        expected,
        required,
    }
}

/// The input ports of a node kind, in the order they are checked.
///
/// The order is what makes error reporting deterministic: `Output` with
/// nothing connected is blamed on `color`, not on `alpha`.
fn input_ports(kind: &NodeKind) -> &'static [Port] {
    const NONE: &[Port] = &[];
    const UV: &[Port] = &[port("uv", Some(ValueType::Vec2), true)];
    const A_B: &[Port] = &[port("a", None, true), port("b", None, true)];
    const X_F32: &[Port] = &[port("x", Some(ValueType::F32), true)];
    const LERP: &[Port] = &[
        port("a", None, true),
        port("b", None, true),
        port("t", Some(ValueType::F32), true),
    ];
    const STEP: &[Port] = &[
        port("edge", Some(ValueType::F32), true),
        port("x", Some(ValueType::F32), true),
    ];
    const X_ANY: &[Port] = &[port("x", None, true)];
    const OUTPUT: &[Port] = &[
        port("color", Some(ValueType::Vec3), true),
        port("alpha", Some(ValueType::F32), false),
    ];
    // All optional: what is left unconnected stays what the material says.
    const LIT_OUTPUT: &[Port] = &[
        port("base_color", Some(ValueType::Vec3), false),
        port("normal", Some(ValueType::Vec3), false),
        port("metallic", Some(ValueType::F32), false),
        port("roughness", Some(ValueType::F32), false),
        port("occlusion", Some(ValueType::F32), false),
        port("emissive", Some(ValueType::Vec3), false),
        // Connecting it is what makes the graph transparent
        // (`LIT_TRANSPARENT_DIRECTIVE`): unconnected, the draw stays in the
        // pass the material's opacity puts it in.
        port("alpha", Some(ValueType::F32), false),
    ];

    match kind {
        NodeKind::Uv | NodeKind::Time | NodeKind::Constant(_) | NodeKind::ConstantVec3(_) => NONE,
        NodeKind::TextureSample => UV,
        NodeKind::Add | NodeKind::Multiply => A_B,
        NodeKind::Sin => X_F32,
        NodeKind::Lerp => LERP,
        NodeKind::Step => STEP,
        NodeKind::Fract => X_ANY,
        NodeKind::Normal => NONE,
        NodeKind::Dot => A_B,
        NodeKind::Output => OUTPUT,
        NodeKind::LitOutput => LIT_OUTPUT,
    }
}

impl NodeKind {
    /// The input ports this node kind accepts, in display order.
    ///
    /// This is the compiler's own table, not a copy of it: the node editor
    /// reads it to lay ports out and to decide whether a connection is
    /// type-compatible, so its accept/reject decision cannot drift from what
    /// [`compile`] would do with the same edge.
    pub fn input_ports(&self) -> &'static [Port] {
        input_ports(self)
    }

    /// The type this node produces on its single `"out"` port, or `None`
    /// when that follows from what is connected to it.
    ///
    /// `Add`, `Multiply`, `Lerp` and `Fract` are polymorphic -- `Fract` of a
    /// `vec2<f32>` is a `vec2<f32>`, `Fract` of an `f32` is an `f32` -- so
    /// there is no honest static answer for them, and inventing one would
    /// make the editor refuse connections the compiler accepts. Every other
    /// kind delegates to the compiler's own `result_type`, which is what
    /// keeps this from becoming a second table.
    pub fn output_type(&self) -> Option<ValueType> {
        match self {
            NodeKind::Add | NodeKind::Multiply | NodeKind::Lerp | NodeKind::Fract => None,
            // Polymorphic in, but always a scalar out -- and `result_type`
            // cannot say so without input types (it rejects the empty map's
            // f32 defaults as a scalar dot product).
            NodeKind::Dot => Some(ValueType::F32),
            fixed => {
                // Safe to discard the error: `result_type` only fails for the
                // polymorphic kinds excluded above, whose mismatch check needs
                // input types. The empty map is never read for the rest.
                result_type(0, fixed, &HashMap::new()).ok()
            }
        }
    }
}

/// The WGSL literal for an `f32` parameter.
///
/// `{:?}` is the shortest representation that round-trips, and for every
/// finite `f32` it carries a `.` or an `e`, so the result is always a float
/// literal rather than an integer one. A non-finite constant has no WGSL
/// spelling at all and is emitted as-is, so it fails loudly at shader-parse
/// time; substituting some other number would hide the authoring mistake.
fn wgsl_f32(v: f32) -> String {
    format!("{v:?}")
}

/// The connections into one node, as `port name -> source node id`.
type Inputs = HashMap<&'static str, u32>;

/// Which source node feeds `port`, if any.
fn source(inputs: &Inputs, port: &str) -> Option<u32> {
    inputs.get(port).copied()
}

/// The SSA binding name a node's result is bound to.
fn binding(id: u32) -> String {
    format!("n{id}")
}

/// The result type of a node, given the types of its connected inputs.
///
/// The polymorphic kinds resolve here rather than in the per-port check,
/// because their result depends on what they were given.
fn result_type(
    id: u32,
    kind: &NodeKind,
    types: &HashMap<&str, ValueType>,
) -> Result<ValueType, GraphError> {
    // Every required port is checked before this runs, so the polymorphic
    // ports below are known to be present.
    let get = |name: &str| types.get(name).copied().unwrap_or(ValueType::F32);

    let mismatch = |port: &str, expected: ValueType, found: ValueType| GraphError::TypeMismatch {
        node: id,
        port: port.to_string(),
        expected: expected.wgsl().to_string(),
        found: found.wgsl().to_string(),
    };

    Ok(match kind {
        NodeKind::Uv => ValueType::Vec2,
        NodeKind::Time | NodeKind::Constant(_) => ValueType::F32,
        NodeKind::ConstantVec3(_) | NodeKind::TextureSample | NodeKind::Normal => ValueType::Vec3,
        NodeKind::Sin | NodeKind::Step => ValueType::F32,
        NodeKind::Fract => get("x"),
        NodeKind::Dot => {
            // WGSL's `dot` takes two vectors of one width; a scalar has no
            // dot product, and broadcasting one (as `Add` does) would make
            // `dot(f, v)` silently mean something no author wrote.
            let (a, b) = (get("a"), get("b"));
            if a == ValueType::F32 {
                return Err(mismatch("a", ValueType::Vec3, a));
            }
            if a != b {
                return Err(mismatch("b", a, b));
            }
            ValueType::F32
        }
        NodeKind::Add | NodeKind::Multiply => {
            // WGSL broadcasts a scalar against a vector, so mixing an f32
            // with a vector is well defined and widens to the vector; two
            // different vector widths are not.
            let (a, b) = (get("a"), get("b"));
            match (a, b) {
                _ if a == b => a,
                (ValueType::F32, other) | (other, ValueType::F32) => other,
                _ => return Err(mismatch("b", a, b)),
            }
        }
        NodeKind::Lerp => {
            let (a, b) = (get("a"), get("b"));
            if a != b {
                return Err(mismatch("b", a, b));
            }
            a
        }
        // `Output` is emitted specially and its result is never consumed.
        NodeKind::Output | NodeKind::LitOutput => ValueType::Vec3,
    })
}

/// The WGSL expression a node's SSA binding is assigned.
fn expression(kind: &NodeKind, inputs: &Inputs) -> String {
    let arg = |name: &str| {
        source(inputs, name)
            .map(binding)
            // Only reachable for an optional port, which every caller below
            // handles before asking.
            .unwrap_or_else(|| "0.0".to_string())
    };

    match kind {
        NodeKind::Uv => "in.uv".to_string(),
        NodeKind::Time => "camera.time".to_string(),
        NodeKind::Constant(v) => wgsl_f32(*v),
        NodeKind::ConstantVec3([x, y, z]) => format!(
            "vec3<f32>({}, {}, {})",
            wgsl_f32(*x),
            wgsl_f32(*y),
            wgsl_f32(*z)
        ),
        NodeKind::TextureSample => {
            format!("textureSample(t_diffuse, s_diffuse, {}).rgb", arg("uv"))
        }
        NodeKind::Add => format!("({} + {})", arg("a"), arg("b")),
        NodeKind::Multiply => format!("({} * {})", arg("a"), arg("b")),
        NodeKind::Sin => format!("sin({})", arg("x")),
        NodeKind::Lerp => format!("mix({}, {}, {})", arg("a"), arg("b"), arg("t")),
        NodeKind::Step => format!("step({}, {})", arg("edge"), arg("x")),
        NodeKind::Fract => format!("fract({})", arg("x")),
        NodeKind::Normal => "surface_normal(in)".to_string(),
        NodeKind::Dot => format!("dot({}, {})", arg("a"), arg("b")),
        NodeKind::Output => {
            let alpha = source(inputs, "alpha")
                .map(binding)
                .unwrap_or_else(|| "1.0".to_string());
            format!("vec4<f32>({}, {})", arg("color"), alpha)
        }
        // The starting point `LIT_ASSIGNMENTS` changes.
        NodeKind::LitOutput => "material_surface(in)".to_string(),
    }
}

/// Everything the shader body needs around it, up to and including the vertex
/// stage.
///
/// `CameraUniform` and `ModelUniform` are copied **verbatim** from `MESH_WGSL`
/// in `crates/bsengine-rhi-wgpu/src/surface.rs`, `_pad` fields and all. Custom
/// shaders are compiled against the same `pipeline_layout` as the standard mesh
/// pipeline, so a difference of one field name, one position, or one dropped
/// pad makes pipeline creation fail inside wgpu validation -- with a message
/// naming the pipeline, nowhere near this file. `bsengine-rhi-wgpu`'s
/// `the_shadergraph_preamble_matches_the_mesh_pipeline_uniforms` compares these
/// two declarations byte for byte against the real `MESH_WGSL` so the drift is
/// caught here instead.
///
/// Groups 2 (light) and 3 (texture) belong to that same layout but are only
/// declared when used: wgpu validates the bind groups a shader references, not
/// the ones the layout offers. Group 3 arrives with [`TEXTURE_BINDINGS`].
const PREAMBLE: &str = r#"// Generated by bsengine-shadergraph. Do not edit by hand.
//
// The uniform structs below are copied verbatim from MESH_WGSL in
// crates/bsengine-rhi-wgpu/src/surface.rs. Custom shaders are compiled against
// the standard mesh pipeline's layout, so field name, order and padding must
// match it exactly or pipeline creation fails wgpu validation.
struct CameraUniform {
    view_proj: mat4x4<f32>,
    cascade_view_proj: array<mat4x4<f32>, 4>,
    cam_pos: vec3<f32>,
    time: f32,
    cam_forward: vec3<f32>,
    cascade_blend: f32,
    cascade_splits: vec4<f32>,
    cascade_count: u32,
    shadow_filter: u32,
    unjittered_view_proj: mat4x4<f32>,
    prev_view_proj: mat4x4<f32>,
};
struct ModelUniform {
    model: mat4x4<f32>,
    metallic: f32,
    roughness: f32,
    // Below this alpha a pixel is clipped (`Material::alpha_cutoff`); 0 is off.
    alpha_cutoff: f32,
    _pad1: f32,
    emissive: vec3<f32>,
    _pad2: f32,
    base_color: vec3<f32>,
    opacity: f32,
    prev_model: mat4x4<f32>,
    // Baked lighting: the rectangle of the lightmap this object owns
    // (`uv2 * xy + zw`) and the array layer it reads, negative for none.
    lightmap_scale_offset: vec4<f32>,
    lightmap_layer: f32,
    // How far the normal map tilts the normal; 0 for no normal map.
    normal_scale: f32,
    // How much of the ORM map's occlusion (R) darkens the indirect light:
    // glTF's `occlusionTexture.strength`, 0 for a map without occlusion.
    occlusion_strength: f32,
    // 1 for a directional lightmap (`lightmap_directionality`), 0 otherwise.
    lightmap_directional: f32,
};
@group(0) @binding(0) var<uniform> camera: CameraUniform;
@group(1) @binding(0) var<uniform> model_data: ModelUniform;

struct VertIn {
    @location(0) pos: vec3<f32>,
    @location(1) col: vec3<f32>,
    @location(2) normal: vec3<f32>,
    @location(3) uv: vec2<f32>,
    @location(5) tangent: vec4<f32>,
}
// Unlike games/mini-arena/assets/shaders/glow.wgsl's, this VertOut carries uv
// and the tangent. A generated shader emits both stages, so it owns its
// interstage struct, and the `Uv` node reads `in.uv` in the fragment stage --
// which is only there if the vertex stage passed it through. Copying
// glow.wgsl's normal/position-only VertOut would break every graph that
// samples a texture, and the `Normal` node needs the tangent frame the
// material's normal map was baked in.
struct VertOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_normal: vec3<f32>,
    @location(1) world_pos: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) world_tangent: vec4<f32>,
}

@vertex
fn vs_main(in: VertIn) -> VertOut {
    var out: VertOut;
    let world_pos4 = model_data.model * vec4<f32>(in.pos, 1.0);
    out.clip_pos = camera.view_proj * world_pos4;
    out.world_pos = world_pos4.xyz;
    let normal_matrix = mat3x3<f32>(
        model_data.model[0].xyz,
        model_data.model[1].xyz,
        model_data.model[2].xyz,
    );
    out.world_normal = normalize(normal_matrix * in.normal);
    // As MESH_WGSL: a direction in the surface, so the model's linear part;
    // the fragment stage orthonormalises it against the interpolated normal.
    out.world_tangent = vec4<f32>(normal_matrix * in.tangent.xyz, in.tangent.w);
    out.uv = in.uv;
    return out;
}
"#;

/// The group 3 bindings a `TextureSample` node's expression reads.
///
/// Emitted only when the graph actually contains one. Declaring them
/// unconditionally would be harmless for the layout but would make every
/// generated shader claim a texture it never reads.
const TEXTURE_BINDINGS: &str = r#"
@group(3) @binding(0) var t_diffuse: texture_2d<f32>;
@group(3) @binding(1) var s_diffuse: sampler;
"#;

/// The material normal map's group 3 bindings (`material_textures`) and
/// `normal_mapped`, which the `Normal` node's `surface_normal` reads.
///
/// `normal_mapped` is a byte-for-byte copy of `normal_map_wgsl!` in
/// `crates/bsengine-rhi-wgpu/src/surface.rs` -- the function the standard mesh
/// shader and the probe captures call -- so a graph sees the normal the lit
/// surface is shaded with. This crate cannot `concat!` that macro (it sits
/// below the renderer), so `bsengine-rhi-wgpu`'s
/// `the_shadergraph_normal_map_matches_the_mesh_pipelines` compares the two.
///
/// Emitted only for a graph with a `Normal` node, as [`TEXTURE_BINDINGS`] is.
const NORMAL_BINDINGS: &str = concat!(
    r#"
@group(3) @binding(2) var t_normal: texture_2d<f32>;
@group(3) @binding(3) var s_normal: sampler;
"#,
    r#"
// The shading normal a tangent-space normal map gives. The tangent is made
// perpendicular to the interpolated normal first (Gram-Schmidt): neither is
// unit or orthogonal after interpolation, and a morph target moves the normal
// and not the tangent. The bitangent is `cross(n, t) * w` -- glTF's and
// MikkTSpace's convention, which is what the map was baked in. glTF's
// `normalTexture.scale` multiplies x and y before normalising. A tangent with
// nothing left of it (degenerate UVs) gives back the normal untouched.
fn normal_mapped(n: vec3<f32>, tangent: vec4<f32>, uv: vec2<f32>, scale: f32) -> vec3<f32> {
    // Sampled first: a `textureSample` after the per-fragment early return
    // below would be in non-uniform control flow, which WGSL refuses (the
    // implicit derivatives it needs are undefined there).
    let m = textureSample(t_normal, s_normal, uv).xyz * 2.0 - vec3<f32>(1.0);
    let t = tangent.xyz - n * dot(n, tangent.xyz);
    let len = length(t);
    if (len < 1e-6) {
        return n;
    }
    let tt = t / len;
    let b = cross(n, tt) * select(1.0, -1.0, tangent.w < 0.0);
    return normalize(tt * (m.x * scale) + b * (m.y * scale) + n * m.z);
}
"#,
    r#"
// What the `Normal` node reads. `normal_scale` is 0 when the material has no
// normal map (or it is not uploaded yet), and the map is skipped then, as
// MESH_WGSL skips it: a flat texel decodes 0.0039 off flat in 8 bits, and the
// default texture bound in its place is not a normal map at all. The value is
// per draw, so the branch is uniform.
fn surface_normal(in: VertOut) -> vec3<f32> {
    let n = normalize(in.world_normal);
    if (model_data.normal_scale != 0.0) {
        return normal_mapped(n, in.world_tangent, in.uv, model_data.normal_scale);
    }
    return n;
}
"#
);

/// The first line of a lit custom shader, hand-written or generated: what is
/// below it is a `surface` function for the renderer to light, not a shader.
///
/// In the source because it is a property of the source, as Godot's
/// `render_mode` is of a shader: the text could not be compiled as anything
/// else, whichever entity names it.
pub const LIT_DIRECTIVE: &str = "// bsengine: lit";

/// The first line of a lit custom shader whose `surface` decides how opaque
/// each pixel is (`Surface.alpha`): every draw with it goes to the sorted,
/// blended transparent pass, whatever its material's opacity.
///
/// A property of the shader, not of the pixel, because the pass a draw goes
/// to is decided before any pixel of it is shaded -- as Unity's Shader Graph
/// takes it from the graph's Surface Type and Unreal from the material's
/// Blend Mode. Godot infers it from whether the shader writes `ALPHA`; that
/// needs a compiler of its own language, which WGSL text does not give us.
/// Without it a `surface` may still set `alpha`, which then counts only where
/// the material's opacity already puts the draw in the transparent pass.
pub const LIT_TRANSPARENT_DIRECTIVE: &str = "// bsengine: lit transparent";

fn directive(wgsl: &str) -> Option<&str> {
    wgsl.lines().next().map(str::trim)
}

/// Whether `wgsl` is a lit custom shader: its first line is [`LIT_DIRECTIVE`]
/// or [`LIT_TRANSPARENT_DIRECTIVE`].
pub fn is_lit_shader(wgsl: &str) -> bool {
    matches!(
        directive(wgsl),
        Some(LIT_DIRECTIVE | LIT_TRANSPARENT_DIRECTIVE)
    )
}

/// Whether `wgsl` is a lit custom shader drawn in the transparent pass: its
/// first line is [`LIT_TRANSPARENT_DIRECTIVE`].
pub fn is_transparent_lit_shader(wgsl: &str) -> bool {
    directive(wgsl) == Some(LIT_TRANSPARENT_DIRECTIVE)
}

/// How each port of a `LitOutput` reaches the `Surface`: `(port, field, range)`.
///
/// Clamped to what the field can mean, as Unreal saturates its material
/// outputs: a graph's numbers are whatever a `Sin` or an `Add` left them, and
/// the lighting has no meaning for a negative colour (a negative emissive is a
/// surface that takes light away from the frame's bloom and TAA history).
/// The normal is not clamped: `shade` normalises it.
const LIT_ASSIGNMENTS: [(&str, &str, Option<&str>); 7] = [
    (
        "base_color",
        "albedo",
        Some("clamp({}, vec3<f32>(0.0), vec3<f32>(1.0))"),
    ),
    ("normal", "normal", None),
    ("metallic", "metallic", Some("clamp({}, 0.0, 1.0)")),
    ("roughness", "roughness", Some("clamp({}, 0.0, 1.0)")),
    ("occlusion", "occlusion", Some("clamp({}, 0.0, 1.0)")),
    ("emissive", "emissive", Some("max({}, vec3<f32>(0.0))")),
    ("alpha", "alpha", Some("clamp({}, 0.0, 1.0)")),
];

/// Compiles a graph to a WGSL shader.
///
/// With a [`NodeKind::LitOutput`] the result is a lit custom shader instead
/// (see [`LIT_DIRECTIVE`]), which is the renderer's to complete: its lighting
/// sits above this crate, and it is that lighting the graph is meant to reach
/// rather than a copy of it.
///
/// Only the nodes reachable backwards from the single `Output` node are
/// emitted, each as one SSA `let` binding, in an order where every node's
/// inputs are already bound.
///
/// # Errors
///
/// Returns a [`GraphError`] rather than panicking for every malformed graph:
/// no `Output` or several of them, an edge naming a node that does not exist,
/// a cycle, a required input left unconnected, or a connection between
/// incompatible types. Half-built graphs are the normal case for the node
/// editor, so none of these is exceptional.
pub fn compile(graph: &ShaderGraph) -> Result<String, GraphError> {
    let mut nodes: HashMap<u32, &GraphNode> = HashMap::new();
    for node in &graph.nodes {
        // A duplicated id is authoring corruption with no error variant of
        // its own; the first definition wins so the result stays stable.
        nodes.entry(node.id).or_insert(node);
    }

    // 1. Exactly one Output.
    let mut outputs = graph
        .nodes
        .iter()
        .filter(|n| matches!(n.kind, NodeKind::Output | NodeKind::LitOutput))
        .map(|n| n.id);
    let output_id = outputs.next().ok_or(GraphError::NoOutput)?;
    if outputs.next().is_some() {
        return Err(GraphError::MultipleOutputs);
    }

    // The connections into each node, resolved once. An edge naming a port
    // the destination node does not have is ignored, as is a second edge into
    // an already-connected port -- neither has an error variant, and the
    // first connection winning keeps compilation deterministic.
    let mut incoming: HashMap<u32, Inputs> = HashMap::new();
    for edge in &graph.edges {
        let (to_id, to_port) = (&edge.to.0, edge.to.1.as_str());
        let Some(dest) = nodes.get(to_id) else {
            continue;
        };
        let Some(port) = input_ports(&dest.kind).iter().find(|p| p.name == to_port) else {
            continue;
        };
        incoming
            .entry(*to_id)
            .or_default()
            .entry(port.name)
            .or_insert(edge.from.0);
    }
    let no_inputs = Inputs::new();
    let inputs_of = |id: &u32| incoming.get(id).unwrap_or(&no_inputs);

    // 2. Walk backwards from Output. `seen` is what stops a cycle here from
    // looping forever -- the cycle itself is reported in step 3.
    let mut seen: HashSet<u32> = HashSet::from([output_id]);
    let mut stack = vec![output_id];
    while let Some(id) = stack.pop() {
        let kind = &nodes[&id].kind;
        let inputs = inputs_of(&id);
        for p in input_ports(kind) {
            let Some(src) = source(inputs, p.name) else {
                continue;
            };
            if !nodes.contains_key(&src) {
                return Err(GraphError::UnknownNode(src));
            }
            if seen.insert(src) {
                stack.push(src);
            }
        }
    }

    // 3. Topologically sort the reachable set. Starting from ascending ids
    // and preserving that order makes the emitted shader reproducible.
    let mut pending: Vec<u32> = seen.iter().copied().collect();
    pending.sort_unstable();

    let mut order: Vec<u32> = Vec::with_capacity(pending.len());
    let mut resolved: HashSet<u32> = HashSet::new();
    while !pending.is_empty() {
        let mut blocked = Vec::new();
        let mut progressed = false;
        for id in pending {
            let inputs = inputs_of(&id);
            let ready = input_ports(&nodes[&id].kind)
                .iter()
                .filter_map(|p| source(inputs, p.name))
                .all(|src| resolved.contains(&src));
            if ready {
                resolved.insert(id);
                order.push(id);
                progressed = true;
            } else {
                blocked.push(id);
            }
        }
        if !progressed {
            return Err(GraphError::Cycle(blocked));
        }
        pending = blocked;
    }

    // 4 and 5. Type check and emit, in dependency order so every input's
    // type is already known by the time it is read.
    let mut types: HashMap<u32, ValueType> = HashMap::new();
    let mut body = String::new();
    for id in &order {
        let node = nodes[id];
        let inputs = inputs_of(id);
        let mut input_types: HashMap<&str, ValueType> = HashMap::new();

        for p in input_ports(&node.kind) {
            let Some(src) = source(inputs, p.name) else {
                if p.required {
                    return Err(GraphError::MissingInput {
                        node: *id,
                        port: p.name.to_string(),
                    });
                }
                continue;
            };
            let found = types[&src];
            if let Some(expected) = p.expected {
                if expected != found {
                    return Err(GraphError::TypeMismatch {
                        node: *id,
                        port: p.name.to_string(),
                        expected: expected.wgsl().to_string(),
                        found: found.wgsl().to_string(),
                    });
                }
            }
            input_types.insert(p.name, found);
        }

        types.insert(*id, result_type(*id, &node.kind, &input_types)?);
        body.push_str(&format!(
            "    let {} = {};\n",
            binding(*id),
            expression(&node.kind, inputs)
        ));
    }

    if nodes[&output_id].kind == NodeKind::LitOutput {
        let inputs = inputs_of(&output_id);
        // A connected alpha is a graph that means to be see-through, which
        // the material's opacity alone would not let it be.
        let directive = if source(inputs, "alpha").is_some() {
            LIT_TRANSPARENT_DIRECTIVE
        } else {
            LIT_DIRECTIVE
        };
        let mut wgsl = format!(
            "{directive}\n// Generated by bsengine-shadergraph. Do not edit by hand.\n\
             fn surface(in: VertOut) -> Surface {{\n{body}    var s = {};\n",
            binding(output_id)
        );
        for (port, field, range) in LIT_ASSIGNMENTS {
            let Some(src) = source(inputs, port) else {
                continue;
            };
            let value = match range {
                Some(range) => range.replacen("{}", &binding(src), 1),
                None => binding(src),
            };
            wgsl.push_str(&format!("    s.{field} = {value};\n"));
        }
        wgsl.push_str("    return s;\n}\n");
        return Ok(wgsl);
    }

    let uses_texture = order
        .iter()
        .any(|id| nodes[id].kind == NodeKind::TextureSample);

    let uses_normal = order.iter().any(|id| nodes[id].kind == NodeKind::Normal);

    let mut wgsl = String::from(PREAMBLE);
    if uses_texture {
        wgsl.push_str(TEXTURE_BINDINGS);
    }
    if uses_normal {
        wgsl.push_str(NORMAL_BINDINGS);
    }
    wgsl.push_str("\n@fragment\nfn fs_main(in: VertOut) -> @location(0) vec4<f32> {\n");
    wgsl.push_str(&body);
    wgsl.push_str(&format!("    return {};\n}}\n", binding(output_id)));
    Ok(wgsl)
}

#[cfg(test)]
mod tests {
    use crate::compile::{compile, ValueType};
    use crate::graph::{Edge, GraphError, GraphNode, NodeKind, ShaderGraph};

    /// `(from_node, to_node, to_port)` -- every node's single output port is
    /// named `"out"`, so spelling it at each call site only adds noise.
    fn edge(from: u32, to: u32, port: &str) -> Edge {
        Edge {
            from: (from, "out".to_string()),
            to: (to, port.to_string()),
        }
    }

    fn node(id: u32, kind: NodeKind) -> GraphNode {
        // The compiler ignores `position`, so every compiler test leaves it
        // at the origin; `the_compiler_ignores_node_positions` is where that
        // indifference is actually asserted.
        GraphNode {
            id,
            kind,
            position: [0.0, 0.0],
        }
    }

    #[test]
    fn a_constant_into_output_compiles() {
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([0.25, 0.5, 0.75])),
                node(1, NodeKind::Output),
            ],
            edges: vec![edge(0, 1, "color")],
        };

        let wgsl = compile(&graph).expect("the simplest possible graph must compile");

        assert!(
            wgsl.contains("let n0 = vec3<f32>(0.25, 0.5, 0.75);"),
            "the constant must be emitted as its own SSA binding:\n{wgsl}"
        );
        assert!(
            wgsl.contains("fn fs_main"),
            "the result must be a whole shader, not a bare expression:\n{wgsl}"
        );
    }

    #[test]
    fn only_nodes_reachable_from_output_are_emitted() {
        // Node 2 is wired to nothing. Dead-node elimination falls out of
        // walking backwards from Output; asserting it here is what keeps
        // that property from silently regressing into "emit everything".
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([0.25, 0.5, 0.75])),
                node(1, NodeKind::Output),
                node(2, NodeKind::ConstantVec3([9.5, 9.5, 9.5])),
            ],
            edges: vec![edge(0, 1, "color")],
        };

        let wgsl = compile(&graph).expect("a dead node must not stop a valid graph compiling");

        assert!(
            wgsl.contains("let n0 ="),
            "the reachable node must still be emitted:\n{wgsl}"
        );
        assert!(
            !wgsl.contains("let n2 ="),
            "the unreachable node must not be emitted:\n{wgsl}"
        );
        assert!(
            !wgsl.contains("9.5"),
            "the unreachable node's expression must not appear anywhere:\n{wgsl}"
        );
    }

    #[test]
    fn a_cycle_is_reported_not_panicked() {
        // 2 and 3 feed each other, and 2 feeds the Output so the cycle is
        // reachable. Must return Err, never panic and never loop forever --
        // the editor calls this on half-built graphs constantly.
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(1, NodeKind::Output),
                node(2, NodeKind::Add),
                node(3, NodeKind::Add),
            ],
            edges: vec![
                edge(0, 2, "a"),
                edge(3, 2, "b"),
                edge(0, 3, "a"),
                edge(2, 3, "b"),
                edge(2, 1, "color"),
            ],
        };

        match compile(&graph) {
            Err(GraphError::Cycle(mut ids)) => {
                ids.sort_unstable();
                // `Cycle` carries every node left unresolvable, which is the
                // two cycle members plus the Output that waits on them --
                // exactly the set the editor should mark as stuck. Node 0
                // resolves fine and must not be blamed.
                assert_eq!(ids, vec![1, 2, 3], "the stuck nodes must be named");
            }
            other => panic!("expected Err(Cycle), got {other:?}"),
        }
    }

    #[test]
    fn the_scrolling_texture_shape_emits_ssa_in_dependency_order() {
        // `Uv + (Time * 0.1)` -> `Fract` -> `TextureSample` -> `Output`, the
        // shape the demo graph is authored in. It pins two things a later
        // task depends on: the port names, and that adding an f32 to a
        // vec2 broadcasts rather than being a type error, so the UV offset
        // does not need a ConstantVec3 to spell.
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Uv),
                node(1, NodeKind::Time),
                node(2, NodeKind::Constant(0.1)),
                node(3, NodeKind::Multiply),
                node(4, NodeKind::Add),
                node(5, NodeKind::Fract),
                node(6, NodeKind::TextureSample),
                node(7, NodeKind::Output),
            ],
            edges: vec![
                edge(1, 3, "a"),
                edge(2, 3, "b"),
                edge(0, 4, "a"),
                edge(3, 4, "b"),
                edge(4, 5, "x"),
                edge(5, 6, "uv"),
                edge(6, 7, "color"),
            ],
        };

        let wgsl = compile(&graph).expect("the demo graph shape must compile");

        for line in [
            "let n0 = in.uv;",
            "let n1 = camera.time;",
            "let n2 = 0.1;",
            "let n3 = (n1 * n2);",
            "let n4 = (n0 + n3);",
            "let n5 = fract(n4);",
            "let n6 = textureSample(t_diffuse, s_diffuse, n5).rgb;",
            "let n7 = vec4<f32>(n6, 1.0);",
            "return n7;",
        ] {
            assert!(wgsl.contains(line), "missing `{line}` in:\n{wgsl}");
        }

        // Every binding must be defined before it is read.
        let at = |needle: &str| wgsl.find(needle).expect(needle);
        assert!(at("let n3 =") < at("let n4 ="));
        assert!(at("let n4 =") < at("let n5 ="));
        assert!(at("let n6 =") < at("let n7 ="));
    }

    #[test]
    fn the_generated_vert_out_carries_uv_and_the_vertex_stage_fills_it() {
        // `glow.wgsl`'s VertOut has no uv, so copying it would leave `in.uv`
        // undefined in the fragment stage and break every texturing graph.
        // The generated shader owns both stages, so it must declare its own.
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(1, NodeKind::Output),
            ],
            edges: vec![edge(0, 1, "color")],
        };

        let wgsl = compile(&graph).expect("the simplest graph must compile");

        let vert_out = wgsl
            .split_once("struct VertOut {")
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(body, _)| body.to_string())
            .expect("the preamble must declare a VertOut");
        assert!(
            vert_out.contains("uv: vec2<f32>"),
            "VertOut must carry uv, unlike glow.wgsl's:\n{vert_out}"
        );
        assert!(
            wgsl.contains("out.uv = in.uv;"),
            "vs_main must pass uv through, or `in.uv` is never written:\n{wgsl}"
        );
    }

    #[test]
    fn the_texture_bindings_appear_only_when_a_graph_samples_a_texture() {
        // wgpu validates the bind groups a shader references, not the ones its
        // layout offers, so group 3 is declared on demand. Asserting both
        // directions is what stops "declare it always" from creeping back in.
        let untextured = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(1, NodeKind::Output),
            ],
            edges: vec![edge(0, 1, "color")],
        };
        let textured = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Uv),
                node(1, NodeKind::TextureSample),
                node(2, NodeKind::Output),
            ],
            edges: vec![edge(0, 1, "uv"), edge(1, 2, "color")],
        };

        let without = compile(&untextured).expect("an untextured graph must compile");
        let with = compile(&textured).expect("a texturing graph must compile");

        assert!(
            !without.contains("t_diffuse"),
            "a graph that samples nothing must not declare group 3:\n{without}"
        );
        assert!(
            with.contains("@group(3) @binding(0) var t_diffuse: texture_2d<f32>;")
                && with.contains("@group(3) @binding(1) var s_diffuse: sampler;"),
            "a texturing graph must declare the bindings its body reads:\n{with}"
        );
        // Declaration before use: WGSL is order-independent for module-scope
        // items, but the emitted file should still read top to bottom.
        let at = |haystack: &str, needle: &str| haystack.find(needle).map(|i| i as isize);
        assert!(
            at(&with, "var t_diffuse") < at(&with, "fn fs_main"),
            "the bindings must precede the fragment stage that reads them"
        );
    }

    /// `Normal`, dotted with a constant direction, broadcast into a colour --
    /// the shape of a Lambert term.
    fn lambert_graph() -> ShaderGraph {
        ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Normal),
                node(1, NodeKind::ConstantVec3([0.0, 1.0, 0.0])),
                node(2, NodeKind::Dot),
                node(3, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(4, NodeKind::Multiply),
                node(5, NodeKind::Output),
            ],
            edges: vec![
                edge(0, 2, "a"),
                edge(1, 2, "b"),
                edge(3, 4, "a"),
                edge(2, 4, "b"),
                edge(4, 5, "color"),
            ],
        }
    }

    #[test]
    fn the_normal_node_reads_the_material_normal_map_in_the_tangent_frame() {
        let with = compile(&lambert_graph()).expect("a Lambert graph must compile");
        for line in [
            "let n0 = surface_normal(in);",
            "let n2 = dot(n0, n1);",
            "@group(3) @binding(2) var t_normal: texture_2d<f32>;",
            "@group(3) @binding(3) var s_normal: sampler;",
            "fn normal_mapped(",
            "return normal_mapped(n, in.world_tangent, in.uv, model_data.normal_scale);",
            // The tangent must reach the fragment stage, or the frame the map
            // was baked in is unknown there.
            "@location(5) tangent: vec4<f32>,",
            "@location(3) world_tangent: vec4<f32>,",
            "out.world_tangent = vec4<f32>(normal_matrix * in.tangent.xyz, in.tangent.w);",
        ] {
            assert!(with.contains(line), "missing `{line}` in:\n{with}");
        }

        // And the other direction, as for the texture: a graph without the
        // node declares no normal-map binding. `t_diffuse` stays absent too --
        // the Normal node reads the normal map, not the albedo.
        let without = compile(&ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(1, NodeKind::Output),
            ],
            edges: vec![edge(0, 1, "color")],
        })
        .expect("the simplest graph must compile");
        assert!(
            !without.contains("t_normal") && !without.contains("surface_normal"),
            "a graph without a Normal node must not declare the normal map:\n{without}"
        );
        assert!(!with.contains("t_diffuse"), "{with}");
    }

    #[test]
    fn dot_takes_two_vectors_of_one_width_and_gives_a_scalar() {
        assert_eq!(NodeKind::Dot.output_type(), Some(ValueType::F32));
        assert_eq!(NodeKind::Normal.output_type(), Some(ValueType::Vec3));

        // Vec2 . Vec2 is fine, and is a scalar: Output.alpha takes it.
        let uv_dot = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Uv),
                node(1, NodeKind::Dot),
                node(2, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(3, NodeKind::Output),
            ],
            edges: vec![
                edge(0, 1, "a"),
                edge(0, 1, "b"),
                edge(2, 3, "color"),
                edge(1, 3, "alpha"),
            ],
        };
        assert!(compile(&uv_dot).is_ok(), "{:?}", compile(&uv_dot));

        // A Dot into the colour port is a scalar where a vec3 is needed.
        let mut scalar_colour = lambert_graph();
        scalar_colour.edges = vec![edge(0, 2, "a"), edge(1, 2, "b"), edge(2, 5, "color")];
        assert_eq!(
            compile(&scalar_colour),
            Err(GraphError::TypeMismatch {
                node: 5,
                port: "color".to_string(),
                expected: "vec3<f32>".to_string(),
                found: "f32".to_string(),
            })
        );

        // Mixed widths, and scalars, are refused rather than broadcast.
        let dot_of = |a: NodeKind, b: NodeKind| ShaderGraph {
            nodes: vec![
                node(0, a),
                node(1, b),
                node(2, NodeKind::Dot),
                node(3, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(4, NodeKind::Output),
            ],
            edges: vec![
                edge(0, 2, "a"),
                edge(1, 2, "b"),
                edge(3, 4, "color"),
                edge(2, 4, "alpha"),
            ],
        };
        assert_eq!(
            compile(&dot_of(NodeKind::Normal, NodeKind::Uv)),
            Err(GraphError::TypeMismatch {
                node: 2,
                port: "b".to_string(),
                expected: "vec3<f32>".to_string(),
                found: "vec2<f32>".to_string(),
            })
        );
        assert_eq!(
            compile(&dot_of(NodeKind::Constant(1.0), NodeKind::Constant(2.0))),
            Err(GraphError::TypeMismatch {
                node: 2,
                port: "a".to_string(),
                expected: "vec3<f32>".to_string(),
                found: "f32".to_string(),
            })
        );
    }

    #[test]
    fn a_graph_without_an_output_is_rejected() {
        let graph = ShaderGraph {
            nodes: vec![node(0, NodeKind::ConstantVec3([1.0, 0.0, 0.0]))],
            edges: vec![],
        };

        assert_eq!(compile(&graph), Err(GraphError::NoOutput));
    }

    #[test]
    fn an_unconnected_required_input_is_rejected() {
        // `Output.color` is required; `Output.alpha` is not, so leaving both
        // unconnected must still be blamed on `color`.
        let graph = ShaderGraph {
            nodes: vec![node(7, NodeKind::Output)],
            edges: vec![],
        };

        assert_eq!(
            compile(&graph),
            Err(GraphError::MissingInput {
                node: 7,
                port: "color".to_string(),
            })
        );
    }

    #[test]
    fn connecting_a_vec3_into_a_float_port_is_rejected() {
        // `Output.alpha` is an f32 port; node 2 hands it a vec3.
        let graph = ShaderGraph {
            nodes: vec![
                node(0, NodeKind::ConstantVec3([1.0, 1.0, 1.0])),
                node(1, NodeKind::Output),
                node(2, NodeKind::ConstantVec3([0.5, 0.5, 0.5])),
            ],
            edges: vec![edge(0, 1, "color"), edge(2, 1, "alpha")],
        };

        assert_eq!(
            compile(&graph),
            Err(GraphError::TypeMismatch {
                node: 1,
                port: "alpha".to_string(),
                expected: "f32".to_string(),
                found: "vec3<f32>".to_string(),
            })
        );
    }

    #[test]
    fn input_ports_are_publicly_queryable_with_their_types() {
        // The editor needs this to refuse a type-mismatched connection
        // before it is made. Without a public API it would have to
        // duplicate the port table and drift from the compiler's.
        assert_eq!(NodeKind::Lerp.input_ports().len(), 3);
        assert_eq!(NodeKind::Sin.output_type(), Some(ValueType::F32));

        // Names, types and requiredness must all be readable, since the UI
        // labels ports with them and decides acceptance from them.
        let out = NodeKind::Output.input_ports();
        assert_eq!(out[0].name, "color");
        assert_eq!(out[0].expected, Some(ValueType::Vec3));
        assert!(out[0].required);
        assert_eq!(out[1].name, "alpha");
        assert_eq!(out[1].expected, Some(ValueType::F32));
        assert!(
            !out[1].required,
            "alpha is optional; a UI that marked it required would demand a \
             connection the compiler does not"
        );

        // A source node with no inputs still answers, and answers nothing.
        assert!(NodeKind::Uv.input_ports().is_empty());
        assert_eq!(NodeKind::Uv.output_type(), Some(ValueType::Vec2));
        assert_eq!(ValueType::Vec2.wgsl(), "vec2<f32>");
    }

    #[test]
    fn the_public_port_table_is_the_one_the_compiler_uses() {
        // The whole point of exposing the table is that the editor's
        // accept/reject decision is identical to the compiler's. Assert that
        // by driving the compiler from the *public* API alone: for every
        // typed port the table names, feed it a source of the wrong type and
        // require the compiler to reject exactly that node and port. A
        // duplicated or stale table would pass
        // `input_ports_are_publicly_queryable_with_their_types` and fail
        // here.

        /// A node kind that produces `t`, for filling ports correctly.
        fn source_of(t: ValueType) -> NodeKind {
            match t {
                ValueType::F32 => NodeKind::Constant(1.0),
                ValueType::Vec2 => NodeKind::Uv,
                ValueType::Vec3 => NodeKind::ConstantVec3([1.0, 1.0, 1.0]),
            }
        }

        for kind in [
            NodeKind::TextureSample,
            NodeKind::Sin,
            NodeKind::Step,
            NodeKind::Lerp,
            NodeKind::Output,
            NodeKind::LitOutput,
        ] {
            for under_test in kind.input_ports() {
                // A port that accepts anything cannot be given a wrong type.
                let Some(expected) = under_test.expected else {
                    continue;
                };
                let wrong = if expected == ValueType::Vec3 {
                    ValueType::F32
                } else {
                    ValueType::Vec3
                };

                // Node 1 is the kind under test. Every *other* required port
                // gets a correctly typed source, or the node would be blamed
                // for `MissingInput` on an earlier port and never reach the
                // type check this test is about.
                let mut nodes = vec![node(1, kind.clone())];
                let mut edges = Vec::new();
                for (i, p) in kind.input_ports().iter().enumerate() {
                    let feed = if p.name == under_test.name {
                        wrong
                    } else if p.required {
                        p.expected.unwrap_or(ValueType::F32)
                    } else {
                        continue;
                    };
                    let src = 10 + i as u32;
                    nodes.push(node(src, source_of(feed)));
                    edges.push(edge(src, 1, p.name));
                }
                // Unless it is the Output itself, the node under test must
                // feed one, or the backward walk never reaches it and dead-node
                // elimination hides the error entirely.
                if !matches!(kind, NodeKind::Output | NodeKind::LitOutput) {
                    nodes.push(node(2, NodeKind::Output));
                    edges.push(edge(1, 2, "color"));
                }

                assert_eq!(
                    compile(&ShaderGraph { nodes, edges }),
                    Err(GraphError::TypeMismatch {
                        node: 1,
                        port: under_test.name.to_string(),
                        expected: expected.wgsl().to_string(),
                        found: wrong.wgsl().to_string(),
                    }),
                    "the compiler must reject what the public table says is \
                     wrong for {kind:?}.{}",
                    under_test.name
                );
            }
        }
    }

    #[test]
    fn a_lit_output_compiles_to_a_surface_the_renderer_completes() {
        let wgsl = compile(&ShaderGraph {
            nodes: vec![
                node(0, NodeKind::Constant(0.5)),
                node(1, NodeKind::LitOutput),
            ],
            edges: vec![edge(0, 1, "roughness")],
        })
        .expect("a LitOutput with one port connected must compile");
        assert!(crate::is_lit_shader(&wgsl), "no directive:\n{wgsl}");
        assert!(
            wgsl.contains("fn surface(in: VertOut) -> Surface"),
            "{wgsl}"
        );
        assert!(
            wgsl.contains("s.roughness = clamp(n0, 0.0, 1.0);"),
            "{wgsl}"
        );
        // The rest is the renderer's: a second `camera` or `vs_main` would be
        // a redefinition once the two halves are put together.
        for not_here in ["var<uniform>", "fn vs_main", "@fragment", "var t_diffuse"] {
            assert!(!wgsl.contains(not_here), "{not_here} in:\n{wgsl}");
        }
    }

    #[test]
    fn a_lit_output_needs_nothing_connected_and_sets_only_what_is() {
        let wgsl = compile(&ShaderGraph {
            nodes: vec![node(1, NodeKind::LitOutput)],
            edges: vec![],
        })
        .expect("nothing connected is the standard material");
        assert!(wgsl.contains("material_surface(in)"), "{wgsl}");
        assert!(!wgsl.contains("s."), "no field may be overwritten:\n{wgsl}");
    }

    #[test]
    fn every_lit_port_reaches_a_field() {
        // `LIT_ASSIGNMENTS` is matched to the port table by name, and a name
        // that matched nothing would drop the connection without a word.
        for port in NodeKind::LitOutput.input_ports() {
            let source = match port.expected {
                Some(ValueType::F32) => NodeKind::Constant(0.5),
                _ => NodeKind::ConstantVec3([0.5, 0.5, 0.5]),
            };
            let wgsl = compile(&ShaderGraph {
                nodes: vec![node(0, source), node(1, NodeKind::LitOutput)],
                edges: vec![edge(0, 1, port.name)],
            })
            .expect("one port connected must compile");
            assert!(
                wgsl.lines()
                    .any(|l| l.trim_start().starts_with("s.") && l.contains("n0")),
                "port {} reached no field:\n{wgsl}",
                port.name
            );
        }
    }

    #[test]
    fn two_outputs_of_different_kinds_are_still_two() {
        assert_eq!(
            compile(&ShaderGraph {
                nodes: vec![node(0, NodeKind::Output), node(1, NodeKind::LitOutput)],
                edges: vec![],
            }),
            Err(GraphError::MultipleOutputs)
        );
    }

    #[test]
    fn only_the_first_line_makes_a_shader_lit() {
        assert!(crate::is_lit_shader("// bsengine: lit\nfn surface() {}"));
        // An editor on Windows saves this with a CR, which is not a different
        // directive.
        assert!(crate::is_lit_shader("// bsengine: lit\r\nfn surface() {}"));
        // Nor is a comment *about* it, in a whole shader, a request for one.
        assert!(!crate::is_lit_shader("// a shader\n// bsengine: lit\n"));
        assert!(!crate::is_lit_shader("@fragment fn fs_main() {}"));
        assert!(!crate::is_lit_shader(""));
        assert!(!crate::is_transparent_lit_shader(
            "// bsengine: lit\nfn surface() {}"
        ));
    }

    #[test]
    fn the_transparent_directive_is_lit_and_transparent() {
        let wgsl = "// bsengine: lit transparent\r\nfn surface() {}";
        assert!(crate::is_lit_shader(wgsl));
        assert!(crate::is_transparent_lit_shader(wgsl));
        // Only the whole word: a misspelt mode is not quietly opaque.
        assert!(!crate::is_lit_shader("// bsengine: lit transparnt\n"));
    }

    #[test]
    fn a_connected_alpha_makes_the_graph_transparent() {
        let with = |port: &str| {
            compile(&ShaderGraph {
                nodes: vec![
                    node(0, NodeKind::Constant(0.25)),
                    node(1, NodeKind::LitOutput),
                ],
                edges: vec![edge(0, 1, port)],
            })
            .expect("one port connected must compile")
        };
        let alpha = with("alpha");
        assert!(crate::is_transparent_lit_shader(&alpha), "{alpha}");
        assert!(alpha.contains("s.alpha = clamp(n0, 0.0, 1.0);"), "{alpha}");
        // The hard side: any other port leaves the graph in the material's pass.
        let roughness = with("roughness");
        assert!(crate::is_lit_shader(&roughness), "{roughness}");
        assert!(!crate::is_transparent_lit_shader(&roughness), "{roughness}");
    }

    #[test]
    fn the_compiler_ignores_node_positions() {
        // `position` is editor layout, not semantics. If the compiler ever
        // started reading it, moving a node in the editor would silently
        // change the shader it produces.
        let build = |positions: [f32; 2]| ShaderGraph {
            nodes: vec![
                GraphNode {
                    id: 0,
                    kind: NodeKind::ConstantVec3([0.25, 0.5, 0.75]),
                    position: positions,
                },
                GraphNode {
                    id: 1,
                    kind: NodeKind::Output,
                    position: [positions[1], positions[0]],
                },
            ],
            edges: vec![edge(0, 1, "color")],
        };

        let at_origin = compile(&build([0.0, 0.0])).expect("must compile at the origin");
        let moved = compile(&build([-931.5, 42.0])).expect("must compile once moved");

        assert_eq!(
            at_origin, moved,
            "moving a node must not change a single byte of the generated WGSL"
        );
    }
}
