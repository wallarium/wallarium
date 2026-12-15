//! Concrete linked shader input and compiler result used by the bounded CPU worker.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Stage {
    Vertex,
    Fragment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompilerRoute {
    NagaGlsl,
    ShadercSpirv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValueType {
    Float,
    Int,
    Vec2,
    Vec3,
    Vec4,
    Mat3,
    Mat4,
}

impl ValueType {
    pub fn glsl(self) -> &'static str {
        match self {
            Self::Float => "float",
            Self::Int => "int",
            Self::Vec2 => "vec2",
            Self::Vec3 => "vec3",
            Self::Vec4 => "vec4",
            Self::Mat3 => "mat3",
            Self::Mat4 => "mat4",
        }
    }

    pub fn components(self) -> usize {
        match self {
            Self::Float | Self::Int => 1,
            Self::Vec2 => 2,
            Self::Vec3 => 3,
            Self::Vec4 => 4,
            Self::Mat3 => 9,
            Self::Mat4 => 16,
        }
    }

    pub fn locations(self) -> u32 {
        match self {
            Self::Mat3 => 3,
            Self::Mat4 => 4,
            _ => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConstantValue {
    Float(f32),
    Int(i32),
    Floats(Vec<f32>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceVar {
    pub name: String,
    pub ty: ValueType,
    pub array_len: u32,
    pub location: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UniformField {
    pub name: String,
    pub ty: ValueType,
    pub array_len: u32,
    pub offset: u32,
    pub material: Option<String>,
    /// None requires an explicit built-in value before a GPU run; never silently zero-fill it.
    pub value: Option<ConstantValue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UniformBlock {
    pub stage: Stage,
    pub binding: u32,
    pub byte_len: u32,
    pub fields: Vec<UniformField>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplerBinding {
    pub slot: u32,
    pub texture_binding: u32,
    pub sampler_binding: u32,
    pub stages: Vec<Stage>,
    /// None for slot zero is the pass source. Missing other slots are capability errors.
    pub asset: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceStamp {
    pub path: String,
    pub origin: String,
    pub sha256: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceProgram {
    pub label: String,
    pub vertex: String,
    pub fragment: String,
    pub material_constants: BTreeMap<String, serde_json::Value>,
    pub override_constants: BTreeMap<String, serde_json::Value>,
    pub material_combos: BTreeMap<String, i32>,
    pub override_combos: BTreeMap<String, i32>,
    pub material_textures: BTreeMap<u32, String>,
    pub override_textures: BTreeMap<u32, String>,
    pub closure: Vec<SourceStamp>,
    /// Winning constants whose authored value is driven by a SceneScript. Their
    /// static `value` is retained; binding one to an active uniform is refused,
    /// while a script on a preprocessor-dead constant has no observable effect.
    #[serde(default)]
    pub scripted_constants: std::collections::BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineInput {
    /// Diagnostic label only: compilation and dispatch never branch on it.
    pub label: String,
    pub vertex: String,
    pub fragment: String,
    pub attributes: Vec<InterfaceVar>,
    pub varyings: Vec<InterfaceVar>,
    /// Vertex binding 0 and fragment binding 1 preserve conditional stage-specific types.
    pub uniform_blocks: Vec<UniformBlock>,
    /// Textures use bindings 2+2*slot, samplers use 3+2*slot, in group zero.
    pub samplers: Vec<SamplerBinding>,
    pub closure: Vec<SourceStamp>,
    /// Explicit pass+instance values only. Source defaults remain distinguishable below.
    pub combos: BTreeMap<String, i32>,
    pub discovered_combos: BTreeMap<String, i32>,
    pub source_sha256: String,
}

fn conservative_live_field() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectedMember {
    /// Field read plan derived from the final WGSL.
    /// Missing older metadata is conservative: it cannot authorize zero-fill.
    #[serde(default = "conservative_live_field")]
    pub active: bool,
    /// Original semantic name retained for exact PipelineInput packing identity.
    pub name: String,
    /// Exact identifier captured from the validated final WGSL uniform member.
    /// Older records require the semantic name literally; no suffix is guessed.
    /// A freshly matched worker is required to produce this additive evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted_name: Option<String>,
    pub ty: String,
    pub offset: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflectedBinding {
    pub group: u32,
    pub binding: u32,
    pub name: String,
    pub kind: String,
    pub min_size: Option<u64>,
    pub active: bool,
    pub members: Vec<ReflectedMember>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflectedLocation {
    pub location: u32,
    pub ty: String,
    pub interpolation: Option<String>,
    pub sampling: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledStage {
    pub stage: Stage,
    pub wgsl: String,
    pub entry_point: String,
    pub bindings: Vec<ReflectedBinding>,
    pub inputs: Vec<ReflectedLocation>,
    pub outputs: Vec<ReflectedLocation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledProgram {
    pub route: CompilerRoute,
    pub vertex: CompiledStage,
    pub fragment: CompiledStage,
    pub elapsed_micros: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpikeError {
    pub phase: String,
    pub feature: String,
    pub detail: String,
}

impl SpikeError {
    pub fn new(phase: &str, feature: &str, detail: impl Into<String>) -> Self {
        Self {
            phase: phase.into(),
            feature: feature.into(),
            detail: detail.into(),
        }
    }
}

impl fmt::Display for SpikeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}: {}", self.phase, self.feature, self.detail)
    }
}

impl std::error::Error for SpikeError {}

/// Actual texture/sampler state supplied by the host after conditional source preparation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingFilter {
    Nearest,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingAddress {
    ClampToEdge,
    Repeat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SamplingFormat {
    Rgba8Unorm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplerPolicy {
    pub slot: u32,
    pub texture_binding: u32,
    pub sampler_binding: u32,
    pub stages: Vec<Stage>,
    pub storage: [u32; 2],
    pub mip_count: u32,
    pub mag: SamplingFilter,
    pub min: SamplingFilter,
    pub mip: SamplingFilter,
    pub address_u: SamplingAddress,
    pub address_v: SamplingAddress,
    pub format: SamplingFormat,
}

/// Every request executes in an independently retired CPU child.
#[derive(Debug, Serialize, Deserialize)]
pub enum CompileRequest {
    Prepare(SourceProgram),
    Compile {
        pipeline: PipelineInput,
        policies: Vec<SamplerPolicy>,
    },
    /// Asks whether the supplied program computes what the reference computes.
    Compare(Box<Comparison>),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Comparison {
    pub supplied: SourceProgram,
    pub reference: SourceProgram,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum CompileResponse {
    Prepared(Result<PipelineInput, SpikeError>),
    Compiled(Result<CompiledProgram, SpikeError>),
    /// The error names the first difference or the reason equality is unproven.
    Compared(Result<(), SpikeError>),
}
