//! Bounded production route A consuming the normalized authored program.
//!
//! This module does not preprocess with shaderc on the Naga GLSL route, assign
//! bindings, rewrite effect names, or pass SPIR-V directly to a GPU driver.

use std::{collections::BTreeMap, time::Instant};

use naga::{AddressSpace, Binding, Handle, Module, ScalarKind, Type, TypeInner};

use super::model::{
    CompiledProgram, CompiledStage, CompilerRoute, PipelineInput, ReflectedBinding,
    ReflectedLocation, ReflectedMember, SamplerPolicy, SpikeError, Stage, ValueType,
};

fn failure(stage: Stage, phase: &str, feature: &str, detail: String) -> SpikeError {
    SpikeError {
        phase: format!(
            "{}.{phase}",
            match stage {
                Stage::Vertex => "vertex",
                Stage::Fragment => "fragment",
            }
        ),
        feature: feature.into(),
        detail,
    }
}

/// Validation errors nest the actionable cause (e.g. a type mismatch inside a
/// named function); the top-level text alone only names the function.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut detail = error.to_string();
    let mut source = error.source();
    // Bounded: naga nests a handful of levels; untrusted input cannot grow it.
    for _ in 0..8 {
        let Some(cause) = source else { break };
        detail.push_str(": ");
        detail.push_str(&cause.to_string());
        source = cause.source();
    }
    detail
}

fn naga_stage(stage: Stage) -> naga::ShaderStage {
    match stage {
        Stage::Vertex => naga::ShaderStage::Vertex,
        Stage::Fragment => naga::ShaderStage::Fragment,
    }
}

#[path = "field_usage.rs"]
mod field_usage;
#[path = "texture_channels.rs"]
mod texture_channels;
/// Conservative final-WGSL proof: only red of every sampled/loaded texel is observed.
/// Unknown operations, escaping texture/sample values or other channels retain RGBA.
pub fn red_only_texture_bindings(program: &CompiledProgram) -> std::collections::BTreeSet<u32> {
    texture_channels::program(program)
}

#[path = "ir_remap.rs"]
mod ir_remap;
#[path = "static_loop.rs"]
mod static_loop;
#[path = "trig_range.rs"]
mod trig_range;

fn parse(source: &str, stage: Stage, route: CompilerRoute) -> Result<Module, SpikeError> {
    if source.len() > 1024 * 1024 || source.contains('\0') {
        return Err(failure(
            stage,
            "input",
            "source_limit",
            "source is over 1 MiB or contains NUL".into(),
        ));
    }
    match route {
        CompilerRoute::NagaGlsl => naga::front::glsl::Frontend::default()
            .parse(&naga::front::glsl::Options::from(naga_stage(stage)), source)
            .map_err(|e| failure(stage, "naga_glsl", "parse", e.emit_to_string(source))),
        CompilerRoute::ShadercSpirv => Err(failure(
            stage,
            "backend",
            "unsupported_route",
            "Production authored passes admit only the Naga GLSL route".into(),
        )),
    }
}

#[path = "hlsl_repair.rs"]
mod hlsl_repair;

/// Parses and validates one stage. A failure that is an HLSL implicit
/// conversion (decision `shaders/implicit-casts-naga-types`) is repaired in the source and checked again, at
/// most [`hlsl_repair::MAX_REPAIRS`] times. A shader naga accepts is never
/// edited; one the repairs cannot fix reports its first unrepaired error.
pub(super) fn parse_and_validate(
    source: &str,
    stage: Stage,
    route: CompilerRoute,
) -> Result<(Module, naga::valid::ModuleInfo), SpikeError> {
    let mut current = std::borrow::Cow::Borrowed(source);
    let mut repairs = 0;
    loop {
        // The source limit and the route are checked on every attempt.
        let module = parse(&current, stage, route);
        let (error, repaired) = match module {
            Ok(module) => match naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            {
                Ok(info) => return Ok((module, info)),
                Err(error) => (
                    failure(stage, "validation", "naga_module", error_chain(&error)),
                    hlsl_repair::validation(&current, &module, error.as_inner()),
                ),
            },
            Err(error) if error.phase.ends_with(".naga_glsl") => {
                let repaired = naga::front::glsl::Frontend::default()
                    .parse(
                        &naga::front::glsl::Options::from(naga_stage(stage)),
                        &current,
                    )
                    .err()
                    .and_then(|errors| hlsl_repair::parse(&current, &errors));
                (error, repaired)
            }
            Err(error) => return Err(error),
        };
        match repaired {
            Some(next) if repairs < hlsl_repair::MAX_REPAIRS => {
                current = std::borrow::Cow::Owned(next);
                repairs += 1;
            }
            _ => {
                let mut error = error;
                if repairs > 0 {
                    error
                        .detail
                        .push_str(&format!(" (after {repairs} HLSL conversion repairs)"));
                }
                return Err(error);
            }
        }
    }
}

fn scalar_name(scalar: naga::Scalar) -> String {
    match (scalar.kind, scalar.width) {
        (ScalarKind::Float, 4) => "float".into(),
        (ScalarKind::Sint, 4) => "int".into(),
        (ScalarKind::Uint, 4) => "uint".into(),
        (ScalarKind::Bool, _) => "bool".into(),
        _ => format!("{:?}{}", scalar.kind, scalar.width * 8),
    }
}

fn type_name(module: &Module, ty: Handle<Type>) -> String {
    match &module.types[ty].inner {
        TypeInner::Scalar(scalar) => scalar_name(*scalar),
        TypeInner::Vector { size, scalar } => {
            let prefix = match scalar.kind {
                ScalarKind::Float => "",
                ScalarKind::Sint => "i",
                ScalarKind::Uint => "u",
                ScalarKind::Bool => "b",
                _ => "?",
            };
            format!("{prefix}vec{}", *size as u8)
        }
        TypeInner::Matrix {
            columns,
            rows,
            scalar,
        } => format!(
            "mat{}x{}<{}>",
            *columns as u8,
            *rows as u8,
            scalar_name(*scalar)
        ),
        TypeInner::Array { base, size, stride } => {
            format!("{}[{size:?};stride={stride}]", type_name(module, *base))
        }
        TypeInner::Struct { members, span } => {
            let fields: Vec<_> = members
                .iter()
                .map(|m| format!("{}:{}", m.offset, type_name(module, m.ty)))
                .collect();
            format!("struct<{span};{}>", fields.join(","))
        }
        other => format!("{other:?}"),
    }
}

fn locations(
    module: &Module,
    ty: Handle<Type>,
    binding: Option<&Binding>,
    output: &mut Vec<ReflectedLocation>,
    stage: Stage,
) -> Result<(), SpikeError> {
    match binding {
        Some(Binding::BuiltIn(_)) => Ok(()),
        Some(Binding::Location {
            location,
            interpolation,
            sampling,
            blend_src,
            per_primitive,
        }) => {
            if blend_src.is_some() || *per_primitive {
                return Err(failure(
                    stage,
                    "reflection",
                    "stage_location",
                    format!("unsupported binding {binding:?}"),
                ));
            }
            output.push(ReflectedLocation {
                location: *location,
                ty: type_name(module, ty),
                interpolation: interpolation.map(|i| format!("{i:?}")),
                sampling: sampling.map(|s| format!("{s:?}")),
            });
            Ok(())
        }
        None => {
            let TypeInner::Struct { members, .. } = &module.types[ty].inner else {
                return Err(failure(
                    stage,
                    "reflection",
                    "stage_location",
                    "entry interface has neither location nor struct members".into(),
                ));
            };
            for member in members {
                locations(module, member.ty, member.binding.as_ref(), output, stage)?;
            }
            Ok(())
        }
    }
}

/// Frontend declares std140 scalar/vec2/vec3 arrays as their 16-byte slots.
fn padded_slot(module: &Module, handle: Handle<Type>, expected: ValueType) -> bool {
    let TypeInner::Vector {
        size: naga::VectorSize::Quad,
        scalar,
    } = module.types[handle].inner
    else {
        return false;
    };
    match expected {
        ValueType::Float | ValueType::Vec2 | ValueType::Vec3 => {
            scalar.kind == ScalarKind::Float && scalar.width == 4
        }
        ValueType::Int => scalar.kind == ScalarKind::Sint && scalar.width == 4,
        ValueType::Vec4 | ValueType::Mat3 | ValueType::Mat4 => false,
    }
}

fn matches_value(
    module: &Module,
    handle: Handle<Type>,
    expected: ValueType,
    array_len: u32,
) -> bool {
    let inner = &module.types[handle].inner;
    if array_len != 1 {
        return match inner {
            TypeInner::Array {
                base,
                size: naga::ArraySize::Constant(size),
                ..
            } if size.get() == array_len => {
                matches_value(module, *base, expected, 1) || padded_slot(module, *base, expected)
            }
            _ => false,
        };
    }
    let f32_scalar = naga::Scalar {
        kind: ScalarKind::Float,
        width: 4,
    };
    match (expected, inner) {
        (ValueType::Float, TypeInner::Scalar(scalar)) => *scalar == f32_scalar,
        (ValueType::Int, TypeInner::Scalar(scalar)) => {
            scalar.kind == ScalarKind::Sint && scalar.width == 4
        }
        (
            ValueType::Vec2,
            TypeInner::Vector {
                size: naga::VectorSize::Bi,
                scalar,
            },
        )
        | (
            ValueType::Vec3,
            TypeInner::Vector {
                size: naga::VectorSize::Tri,
                scalar,
            },
        )
        | (
            ValueType::Vec4,
            TypeInner::Vector {
                size: naga::VectorSize::Quad,
                scalar,
            },
        ) => *scalar == f32_scalar,
        (
            ValueType::Mat3,
            TypeInner::Matrix {
                columns: naga::VectorSize::Tri,
                rows: naga::VectorSize::Tri,
                scalar,
            },
        )
        | (
            ValueType::Mat4,
            TypeInner::Matrix {
                columns: naga::VectorSize::Quad,
                rows: naga::VectorSize::Quad,
                scalar,
            },
        ) => *scalar == f32_scalar,
        _ => false,
    }
}

fn verify_resource_plan(
    module: &Module,
    stage: Stage,
    input: &PipelineInput,
) -> Result<(), SpikeError> {
    for (_, global) in module.global_variables.iter() {
        let Some(binding) = global.binding else {
            continue;
        };
        if binding.group != 0 {
            return Err(failure(
                stage,
                "plan",
                "binding_group",
                format!(
                    "binding {} uses group {} rather than zero",
                    binding.binding, binding.group
                ),
            ));
        }
        match global.space {
            AddressSpace::Uniform => {
                let plan = input
                    .uniform_blocks
                    .iter()
                    .find(|block| block.stage == stage && block.binding == binding.binding)
                    .ok_or_else(|| {
                        failure(
                            stage,
                            "plan",
                            "unplanned_uniform",
                            format!("binding {} has no uniform plan", binding.binding),
                        )
                    })?;
                let TypeInner::Struct { members, span } = &module.types[global.ty].inner else {
                    return Err(failure(
                        stage,
                        "plan",
                        "uniform_type",
                        "uniform is not a block".into(),
                    ));
                };
                if span.div_ceil(16).saturating_mul(16) != plan.byte_len
                    || members.len() != plan.fields.len()
                {
                    return Err(failure(
                        stage,
                        "plan",
                        "uniform_layout",
                        format!(
                            "binding {} reflected span {span}/members {}, expected span {}/members {}",
                            binding.binding,
                            members.len(),
                            plan.byte_len,
                            plan.fields.len()
                        ),
                    ));
                }
                for (member, field) in members.iter().zip(&plan.fields) {
                    if member.offset != field.offset
                        || !matches_value(module, member.ty, field.ty, field.array_len)
                    {
                        return Err(failure(
                            stage,
                            "plan",
                            "uniform_field",
                            format!(
                                "binding {} field {} expected {:?}[{}] at {}, reflected {} at {}",
                                binding.binding,
                                field.name,
                                field.ty,
                                field.array_len,
                                field.offset,
                                type_name(module, member.ty),
                                member.offset
                            ),
                        ));
                    }
                }
            }
            AddressSpace::Handle => {
                let is_sampler = matches!(module.types[global.ty].inner, TypeInner::Sampler { .. });
                if !input.samplers.iter().any(|sampler| {
                    sampler.stages.contains(&stage)
                        && if is_sampler {
                            sampler.sampler_binding == binding.binding
                        } else {
                            sampler.texture_binding == binding.binding
                        }
                }) {
                    return Err(failure(
                        stage,
                        "plan",
                        "unplanned_sampler",
                        format!(
                            "binding {} has no matching stage/slot plan",
                            binding.binding
                        ),
                    ));
                }
            }
            _ => {}
        }
    }
    for block in input
        .uniform_blocks
        .iter()
        .filter(|block| block.stage == stage)
    {
        if !module.global_variables.iter().any(|(_, global)| {
            global.space == AddressSpace::Uniform
                && global
                    .binding
                    .is_some_and(|binding| binding.group == 0 && binding.binding == block.binding)
        }) {
            return Err(failure(
                stage,
                "plan",
                "missing_uniform",
                format!(
                    "planned binding {} absent from compiled module",
                    block.binding
                ),
            ));
        }
    }
    Ok(())
}

fn compile_stage(
    source: &str,
    stage: Stage,
    route: CompilerRoute,
    input: &PipelineInput,
) -> Result<CompiledStage, SpikeError> {
    // No optional device features are enabled by the GPU probe. Validate with
    // the corresponding baseline profile instead of accepting every capability.
    let (mut module, original_info) = parse_and_validate(source, stage, route)?;
    let lowered = static_loop::lower(&mut module)
        .map_err(|error| failure(stage, "static_loop", "unsupported_or_over_budget", error))?;
    let pruned = field_usage::prune_dead_locals(&mut module)
        .map_err(|error| failure(stage, "field_liveness", "dead_local_analysis", error))?;
    // After loop admission: its budgets count authored operations only.
    let reduced = trig_range::lower(&mut module)
        .map_err(|error| failure(stage, "trig_range", "argument_reduction", error))?;
    let info = if lowered || pruned || reduced {
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .map_err(|error| failure(stage, "lowered_ir", "revalidation", error_chain(&error)))?
    } else {
        original_info
    };
    let entry_index = module
        .entry_points
        .iter()
        .position(|ep| ep.stage == naga_stage(stage) && ep.name == "main")
        .ok_or_else(|| {
            failure(
                stage,
                "reflection",
                "entry_point",
                "missing main entry point for expected stage".into(),
            )
        })?;
    if module.entry_points.len() != 1 {
        return Err(failure(
            stage,
            "reflection",
            "entry_point",
            "profile requires exactly one entry point per stage".into(),
        ));
    }
    let entry = &module.entry_points[entry_index];
    let mut bindings = Vec::new();
    for (_, global) in module.global_variables.iter() {
        let Some(binding) = global.binding else {
            continue;
        };
        let (kind, min_size, members) = match (&global.space, &module.types[global.ty].inner) {
            (AddressSpace::Uniform, TypeInner::Struct { members, span }) => (
                "uniform",
                Some(u64::from(*span)),
                members
                    .iter()
                    .map(|member| ReflectedMember {
                        // Only analysis of the final WGSL may authorize unread bytes.
                        active: true,
                        name: member.name.clone().unwrap_or_default(),
                        emitted_name: None,
                        ty: type_name(&module, member.ty),
                        offset: member.offset,
                    })
                    .collect(),
            ),
            (
                AddressSpace::Handle,
                TypeInner::Image {
                    dim: naga::ImageDimension::D2,
                    arrayed: false,
                    class:
                        naga::ImageClass::Sampled {
                            kind: ScalarKind::Float,
                            multi: false,
                        },
                },
            ) => ("texture_2d_float", None, Vec::new()),
            (AddressSpace::Handle, TypeInner::Sampler { comparison: false }) => {
                ("sampler_filtering", None, Vec::new())
            }
            _ => {
                return Err(failure(
                    stage,
                    "reflection",
                    "resource_type",
                    format!(
                        "group {} binding {}: {:?} {:?}",
                        binding.group, binding.binding, global.space, module.types[global.ty].inner
                    ),
                ));
            }
        };
        bindings.push(ReflectedBinding {
            group: binding.group,
            binding: binding.binding,
            name: global.name.clone().unwrap_or_default(),
            kind: kind.into(),
            min_size,
            active: false,
            members,
        });
    }
    bindings.sort_by_key(|binding| (binding.group, binding.binding));
    verify_resource_plan(&module, stage, input)?;
    let mut inputs = Vec::new();
    for argument in &entry.function.arguments {
        locations(
            &module,
            argument.ty,
            argument.binding.as_ref(),
            &mut inputs,
            stage,
        )?;
    }
    let mut outputs = Vec::new();
    if let Some(result) = &entry.function.result {
        locations(
            &module,
            result.ty,
            result.binding.as_ref(),
            &mut outputs,
            stage,
        )?;
    }
    inputs.sort_by_key(|v| v.location);
    outputs.sort_by_key(|v| v.location);
    let wgsl = naga::back::wgsl::write_string(
        &module,
        &info,
        naga::back::wgsl::WriterFlags::EXPLICIT_TYPES,
    )
    .map_err(|e| failure(stage, "wgsl", "generation", e.to_string()))?;
    if wgsl.len() > 8 * 1024 * 1024 {
        return Err(failure(
            stage,
            "wgsl",
            "source_limit",
            "WGSL exceeds8MiB handoff profile".into(),
        ));
    }
    // WGSL is the actual safe GPU handoff. Validate that emitted handoff too.
    let roundtrip = naga::front::wgsl::parse_str(&wgsl)
        .map_err(|e| failure(stage, "wgsl", "roundtrip_parse", e.emit_to_string(&wgsl)))?;
    let roundtrip_info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&roundtrip)
    .map_err(|e| failure(stage, "wgsl", "roundtrip_validation", e.to_string()))?;
    if !matches!(roundtrip.entry_points.as_slice(), [emitted] if emitted.name == entry.name && emitted.stage == entry.stage)
    {
        return Err(failure(
            stage,
            "wgsl",
            "entry_point",
            "emitted WGSL changed entry identity".into(),
        ));
    }
    verify_resource_plan(&roundtrip, stage, input)?;
    capture_emitted_reflection(stage, &mut bindings, &roundtrip, &roundtrip_info)?;
    Ok(CompiledStage {
        stage,
        wgsl,
        entry_point: entry.name.clone(),
        bindings,
        inputs,
        outputs,
    })
}

fn link(vertex: &CompiledStage, fragment: &CompiledStage) -> Result<(), SpikeError> {
    for input in &fragment.inputs {
        let output = vertex
            .outputs
            .iter()
            .find(|v| v.location == input.location)
            .ok_or_else(|| {
                failure(
                    Stage::Fragment,
                    "link",
                    "missing_varying",
                    format!("no vertex output at location {}", input.location),
                )
            })?;
        if output.ty != input.ty
            || output.interpolation != input.interpolation
            || output.sampling != input.sampling
        {
            return Err(failure(
                Stage::Fragment,
                "link",
                "varying_mismatch",
                format!(
                    "location {}: vertex {output:?}, fragment {input:?}",
                    input.location
                ),
            ));
        }
    }
    let mut bindings = BTreeMap::new();
    // Uniform member activity describes reads in each stage independently.
    for binding in vertex.bindings.iter().chain(&fragment.bindings) {
        if let Some(previous) = bindings.insert((binding.group, binding.binding), binding)
            && (previous.kind != binding.kind
                || previous.min_size != binding.min_size
                || previous.members.len() != binding.members.len()
                || previous.members.iter().zip(&binding.members).any(|(a, b)| {
                    a.name != b.name
                        || a.emitted_name != b.emitted_name
                        || a.ty != b.ty
                        || a.offset != b.offset
                }))
        {
            return Err(failure(
                Stage::Fragment,
                "link",
                "binding_mismatch",
                format!(
                    "group {} binding {} differs between stages",
                    binding.group, binding.binding
                ),
            ));
        }
    }
    Ok(())
}

pub fn compile(input: &PipelineInput, route: CompilerRoute) -> Result<CompiledProgram, SpikeError> {
    let started = Instant::now();
    let vertex = compile_stage(&input.vertex, Stage::Vertex, route, input)?;
    let fragment = compile_stage(&input.fragment, Stage::Fragment, route, input)?;
    link(&vertex, &fragment)?;
    Ok(CompiledProgram {
        route,
        vertex,
        fragment,
        elapsed_micros: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
    })
}

/// Validate actual sampler policies, compile and link the stages, then check GPU
/// admission in the CPU-only worker. Sampling uses hardware instructions per
/// decision `render/hardware-bilinear-sampling`.
pub fn compile_with_sampling(
    input: &PipelineInput,
    policies: &[SamplerPolicy],
) -> Result<CompiledProgram, SpikeError> {
    let started = Instant::now();
    super::sampling::validate_policies(input, policies)
        .map_err(|detail| SpikeError::new("sampling", "resource_policy", detail))?;
    let mut program = compile(input, CompilerRoute::NagaGlsl)?;
    admit_gpu(&program)?;
    program.elapsed_micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    Ok(program)
}

/// Reflect activity from the final WGSL and capture names across a validated layout.
/// Naga's WGSL Namer may sanitize identifiers (e.g. a trailing digit), so these
/// exact names are distinct from the original semantic names used by packing.
fn capture_emitted_reflection(
    stage: Stage,
    bindings: &mut [ReflectedBinding],
    module: &Module,
    info: &naga::valid::ModuleInfo,
) -> Result<(), SpikeError> {
    let uses = info.get_entry_point(0);
    let fields = field_usage::uniform_fields(module)
        .map_err(|error| failure(stage, "field_liveness", "final_member_reads", error))?;
    for binding in bindings.iter_mut() {
        let (handle, global) = module
            .global_variables
            .iter()
            .find(|(_, global)| {
                global.binding.is_some_and(|resource| {
                    resource.group == binding.group && resource.binding == binding.binding
                })
            })
            .ok_or_else(|| {
                failure(
                    stage,
                    "field_liveness",
                    "resource_identity",
                    format!("binding {} missing from emitted WGSL", binding.binding),
                )
            })?;
        binding.active = !uses[handle].is_empty();
        if binding.kind != "uniform" {
            continue;
        }
        let TypeInner::Struct { members, span } = &module.types[global.ty].inner else {
            return Err(failure(
                stage,
                "field_liveness",
                "uniform_type",
                "emitted uniform is not a retained struct".into(),
            ));
        };
        if global.space != AddressSpace::Uniform
            || Some(u64::from(*span)) != binding.min_size
            || members.len() != binding.members.len()
        {
            return Err(failure(
                stage,
                "field_liveness",
                "layout_identity",
                format!(
                    "binding{} changed span/member count during emitted-name capture",
                    binding.binding
                ),
            ));
        }
        for (index, (actual, planned)) in members.iter().zip(&mut binding.members).enumerate() {
            if actual.offset != planned.offset || type_name(module, actual.ty) != planned.ty {
                return Err(failure(
                    stage,
                    "field_liveness",
                    "member_identity",
                    format!(
                        "binding{} member{} changed type/offset during emitted-name capture",
                        binding.binding, planned.name
                    ),
                ));
            }
            planned.emitted_name = Some(actual.name.clone().ok_or_else(|| {
                failure(
                    stage,
                    "field_liveness",
                    "member_identity",
                    format!(
                        "binding{} member{} has no emitted identifier",
                        binding.binding, planned.name
                    ),
                )
            })?);
            planned.active = fields
                .get(&handle)
                .is_some_and(|fields| fields.contains(&(index as u32)));
        }
    }
    Ok(())
}

fn verify_field_plan(compiled: &CompiledStage, module: &Module) -> Result<(), SpikeError> {
    let fields = field_usage::uniform_fields(module).map_err(|error| {
        failure(
            compiled.stage,
            "field_liveness",
            "final_member_reads",
            error,
        )
    })?;
    for binding in &compiled.bindings {
        if binding.kind != "uniform" {
            continue;
        }
        let (handle, global) = module
            .global_variables
            .iter()
            .find(|(_, global)| {
                global
                    .binding
                    .is_some_and(|b| b.group == binding.group && b.binding == binding.binding)
            })
            .ok_or_else(|| {
                failure(
                    compiled.stage,
                    "field_liveness",
                    "resource_identity",
                    format!("uniform binding{} missing", binding.binding),
                )
            })?;
        let TypeInner::Struct { members, span } = &module.types[global.ty].inner else {
            return Err(failure(
                compiled.stage,
                "field_liveness",
                "uniform_type",
                "expected retained uniform struct".into(),
            ));
        };
        if global.space != AddressSpace::Uniform
            || Some(u64::from(*span)) != binding.min_size
            || members.len() != binding.members.len()
        {
            return Err(failure(
                compiled.stage,
                "field_liveness",
                "layout_identity",
                format!("binding{} span/member mismatch", binding.binding),
            ));
        }
        for (index, (actual, planned)) in members.iter().zip(&binding.members).enumerate() {
            let live = fields
                .get(&handle)
                .is_some_and(|fields| fields.contains(&(index as u32)));
            if actual.offset != planned.offset
                || type_name(module, actual.ty) != planned.ty
                || actual.name.as_deref()
                    != Some(planned.emitted_name.as_deref().unwrap_or(&planned.name))
                || live && !planned.active
            {
                return Err(failure(
                    compiled.stage,
                    "field_liveness",
                    "member_identity",
                    format!(
                        "binding{} member{} emitted{:?}/actual{:?} offset{}/{} type{}/{} live{}/planned{} mismatch",
                        binding.binding,
                        planned.name,
                        planned.emitted_name.as_deref().unwrap_or(&planned.name),
                        actual.name,
                        planned.offset,
                        actual.offset,
                        planned.ty,
                        type_name(module, actual.ty),
                        live,
                        planned.active
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Admit a deliberately narrow, finite GPU execution profile before device use.
/// Validation alone does not exclude an infinite loop. This first profile
/// rejects every reachable loop, including statically bounded ones, rather than
/// claiming that a CPU readback timeout could interrupt a GPU driver.
pub fn admit_gpu(program: &CompiledProgram) -> Result<(), SpikeError> {
    for compiled in [&program.vertex, &program.fragment] {
        let stage = compiled.stage;
        if compiled.wgsl.len() > 8 * 1024 * 1024 {
            return Err(failure(
                stage,
                "gpu_profile",
                "source_limit",
                "WGSL exceeds 8 MiB handoff profile".into(),
            ));
        }
        let module = naga::front::wgsl::parse_str(&compiled.wgsl).map_err(|e| {
            failure(
                stage,
                "gpu_profile",
                "wgsl_parse",
                e.emit_to_string(&compiled.wgsl),
            )
        })?;
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .map_err(|e| failure(stage, "gpu_profile", "validation", e.to_string()))?;
        verify_field_plan(compiled, &module)?;
        if !module.overrides.is_empty() {
            return Err(failure(
                stage,
                "gpu_profile",
                "specialization_override",
                "specialization overrides are outside the first probe profile".into(),
            ));
        }
        let entry_index = module
            .entry_points
            .iter()
            .position(|entry| {
                entry.name == compiled.entry_point && entry.stage == naga_stage(stage)
            })
            .ok_or_else(|| {
                failure(
                    stage,
                    "gpu_profile",
                    "entry_point",
                    "compiled entry point missing".into(),
                )
            })?;
        let uses = info.get_entry_point(entry_index);
        let mut layouter = naga::proc::Layouter::default();
        layouter
            .update(module.to_ctx())
            .map_err(|e| failure(stage, "gpu_profile", "type_layout", e.to_string()))?;
        for (handle, _) in module.types.iter() {
            if layouter[handle].size > 65536 {
                return Err(failure(
                    stage,
                    "gpu_profile",
                    "type_size",
                    format!("type {} exceeds 64 KiB", handle.index()),
                ));
            }
        }
        let private_bytes: u64 = module
            .global_variables
            .iter()
            .filter(|(_, global)| global.space == AddressSpace::Private)
            .map(|(_, global)| u64::from(layouter[global.ty].size))
            .sum();
        let local_bytes: u64 = module
            .functions
            .iter()
            .map(|(_, function)| function)
            .chain(module.entry_points.iter().map(|entry| &entry.function))
            .flat_map(|function| function.local_variables.iter())
            .map(|(_, local)| u64::from(layouter[local.ty].size))
            .sum();
        if private_bytes.saturating_add(local_bytes) > 65536 {
            return Err(failure(
                stage,
                "gpu_profile",
                "private_memory",
                "aggregate declared private/local storage exceeds 64 KiB".into(),
            ));
        }
        for (handle, global) in module.global_variables.iter() {
            if !uses[handle].is_empty()
                && !matches!(
                    global.space,
                    AddressSpace::Private | AddressSpace::Uniform | AddressSpace::Handle
                )
            {
                return Err(failure(
                    stage,
                    "gpu_profile",
                    "global_address_space",
                    format!(
                        "{} uses {:?}",
                        global.name.as_deref().unwrap_or("unnamed"),
                        global.space
                    ),
                ));
            }
        }
        let entry = &module.entry_points[entry_index];
        let mut costs = BTreeMap::new();
        let cost = profile_block(
            &module,
            &entry.function,
            &entry.function.body,
            stage,
            &entry.name,
            0,
            &mut costs,
        )?
        .saturating_add(entry.function.expressions.len() as u64);
        if cost > 50_000 {
            return Err(failure(
                stage,
                "gpu_profile",
                "instruction_budget",
                format!("conservative expanded expression/statement cost {cost} exceeds 50000"),
            ));
        }
    }
    Ok(())
}

/// Recognizes the frontend's guarded runtime loop in final WGSL: the body opens
/// with `if (g >= cap) { break; } g = g + 1;` for a local `g` initialized to zero
/// and written nowhere else. Returns the iteration cap (at most 256).
fn guarded_loop_cap(function: &naga::Function, body: &naga::Block) -> Option<u64> {
    use naga::{Expression as E, Statement as S};
    let local_of = |handle: Handle<E>| match function.expressions[handle] {
        E::LocalVariable(local) => Some(local),
        _ => None,
    };
    let loaded = |handle: Handle<E>| match function.expressions[handle] {
        E::Load { pointer } => local_of(pointer),
        _ => None,
    };
    let literal = |handle: Handle<E>| match function.expressions[handle] {
        E::Literal(naga::Literal::I32(value)) => Some(value),
        _ => None,
    };
    let mut statements = body.iter().filter(|s| !matches!(s, S::Emit(_)));
    let S::If {
        condition,
        accept,
        reject,
    } = statements.next()?
    else {
        return None;
    };
    if !(accept.len() == 1 && matches!(accept.iter().next(), Some(S::Break))) || !reject.is_empty()
    {
        return None;
    }
    let E::Binary {
        op: naga::BinaryOperator::GreaterEqual,
        left,
        right,
    } = function.expressions[*condition]
    else {
        return None;
    };
    let guard = loaded(left)?;
    let cap = literal(right).filter(|cap| (1..=256).contains(cap))?;
    let S::Store { pointer, value } = statements.next()? else {
        return None;
    };
    let E::Binary {
        op: naga::BinaryOperator::Add,
        left,
        right,
    } = function.expressions[*value]
    else {
        return None;
    };
    if local_of(*pointer)? != guard || loaded(left)? != guard || literal(right)? != 1 {
        return None;
    }
    let init = function.local_variables[guard].init?;
    if literal(init)? != 0 || guard_writes(function, &function.body, guard) != 1 {
        return None;
    }
    Some(cap as u64)
}

/// Stores to, or pointer escapes of, one local anywhere in a function body.
fn guard_writes(
    function: &naga::Function,
    block: &naga::Block,
    guard: Handle<naga::LocalVariable>,
) -> usize {
    use naga::{Expression as E, Statement as S};
    let is_guard = |handle: Handle<E>| matches!(function.expressions[handle], E::LocalVariable(local) if local == guard);
    block
        .iter()
        .map(|statement| match statement {
            S::Store { pointer, .. } => usize::from(is_guard(*pointer)),
            S::Call { arguments, .. } => arguments.iter().filter(|a| is_guard(**a)).count(),
            S::Block(inner) => guard_writes(function, inner, guard),
            S::If { accept, reject, .. } => {
                guard_writes(function, accept, guard) + guard_writes(function, reject, guard)
            }
            S::Switch { cases, .. } => cases
                .iter()
                .map(|case| guard_writes(function, &case.body, guard))
                .sum(),
            S::Loop {
                body, continuing, ..
            } => guard_writes(function, body, guard) + guard_writes(function, continuing, guard),
            _ => 0,
        })
        .sum()
}

fn profile_block(
    module: &Module,
    function: &naga::Function,
    block: &naga::Block,
    stage: Stage,
    function_name: &str,
    depth: u32,
    costs: &mut BTreeMap<(usize, u32), u64>,
) -> Result<u64, SpikeError> {
    if depth > 32 {
        return Err(failure(
            stage,
            "gpu_profile",
            "nesting_budget",
            format!("function/block nesting exceeds 32 in {function_name}"),
        ));
    }
    let mut cost = block.len() as u64;
    for statement in block.iter() {
        match statement {
            naga::Statement::Block(inner) => {
                cost = cost.saturating_add(profile_block(
                    module,
                    function,
                    inner,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?)
            }
            naga::Statement::If { accept, reject, .. } => {
                cost = cost.saturating_add(profile_block(
                    module,
                    function,
                    accept,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?);
                cost = cost.saturating_add(profile_block(
                    module,
                    function,
                    reject,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?);
            }
            naga::Statement::Switch { cases, .. } => {
                for case in cases {
                    cost = cost.saturating_add(profile_block(
                        module,
                        function,
                        &case.body,
                        stage,
                        function_name,
                        depth + 1,
                        costs,
                    )?);
                }
            }
            naga::Statement::Call {
                function: callee, ..
            } => {
                let called_cost = if let Some(cost) = costs.get(&(callee.index(), depth)) {
                    *cost
                } else {
                    let called = &module.functions[*callee];
                    let name = called.name.as_deref().unwrap_or("unnamed");
                    let cost =
                        profile_block(module, called, &called.body, stage, name, depth + 1, costs)?
                            .saturating_add(called.expressions.len() as u64);
                    costs.insert((callee.index(), depth), cost);
                    cost
                };
                cost = cost.saturating_add(called_cost);
            }
            naga::Statement::Emit(_)
            | naga::Statement::Store { .. }
            | naga::Statement::Return { .. }
            | naga::Statement::Break
            | naga::Statement::Continue => {}
            naga::Statement::Loop {
                body, continuing, ..
            } if let Some(cap) = guarded_loop_cap(function, body) => {
                let iteration = profile_block(
                    module,
                    function,
                    body,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?
                .saturating_add(profile_block(
                    module,
                    function,
                    continuing,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?);
                cost = cost.saturating_add(iteration.saturating_mul(cap));
            }
            naga::Statement::Loop { .. } => {
                return Err(failure(
                    stage,
                    "gpu_profile",
                    "reachable_loop",
                    format!(
                        "reachable loop in {function_name}; bounded loops are not yet admitted"
                    ),
                ));
            }
            other => {
                return Err(failure(
                    stage,
                    "gpu_profile",
                    "side_effect_or_statement",
                    format!("unsupported statement in {function_name}: {other:?}"),
                ));
            }
        }
        if cost > 50_000 {
            return Err(failure(
                stage,
                "gpu_profile",
                "instruction_budget",
                format!("conservative expanded cost exceeds 50000 in {function_name}"),
            ));
        }
    }
    Ok(cost)
}

#[cfg(test)]
pub(super) fn assert_hardware_sample(module: &Module, texture_binding: u32) {
    let mut sampled = false;
    for function in module
        .functions
        .iter()
        .map(|(_, function)| function)
        .chain(module.entry_points.iter().map(|entry| &entry.function))
    {
        for (_, expression) in function.expressions.iter() {
            match expression {
                naga::Expression::ImageLoad { .. } => panic!("unexpected image load in WGSL"),
                naga::Expression::ImageSample {
                    image,
                    level,
                    gather,
                    ..
                } => {
                    if let naga::Expression::GlobalVariable(handle) = &function.expressions[*image]
                        && module.global_variables[*handle]
                            .binding
                            .is_some_and(|binding| {
                                binding.group == 0 && binding.binding == texture_binding
                            })
                    {
                        assert!(
                            gather.is_none(),
                            "group 0 binding {texture_binding} must use textureSample, found gather {gather:?}"
                        );
                        assert_eq!(
                            *level,
                            naga::SampleLevel::Auto,
                            "group 0 binding {texture_binding} must use implicit LOD"
                        );
                        sampled = true;
                    }
                }
                _ => {}
            }
        }
    }
    assert!(sampled, "group 0 binding {texture_binding} must be sampled");
}

#[cfg(test)]
mod tests {
    use super::*;
    fn synthetic(vertex: &str, fragment: &str) -> PipelineInput {
        PipelineInput {
            label: "independent-new-program-name".into(),
            vertex: vertex.into(),
            fragment: fragment.into(),
            attributes: Vec::new(),
            varyings: Vec::new(),
            uniform_blocks: Vec::new(),
            samplers: Vec::new(),
            closure: Vec::new(),
            combos: BTreeMap::new(),
            discovered_combos: BTreeMap::new(),
            source_sha256: String::new(),
        }
    }

    const VERTEX: &str = "#version 450\nlayout(location=0) in vec2 a_Position; layout(location=0) out vec2 v_Uv; void main(){v_Uv=a_Position*0.5+0.5;gl_Position=vec4(a_Position,0.0,1.0);}";
    const FRAGMENT: &str = "#version 450\nlayout(location=0) in vec2 v_Uv; layout(location=0) out vec4 color; void main(){color=vec4(v_Uv,0.375,1.0);}";

    #[test]
    fn link_checks_uniform_layout_with_stage_specific_member_activity() {
        let stage_with_uniform = |stage, active| CompiledStage {
            stage,
            wgsl: String::new(),
            entry_point: "main".into(),
            bindings: vec![ReflectedBinding {
                group: 0,
                binding: 0,
                name: "params".into(),
                kind: "uniform".into(),
                min_size: Some(16),
                active: true,
                members: vec![ReflectedMember {
                    active,
                    name: "scale".into(),
                    emitted_name: Some("scale".into()),
                    ty: "float".into(),
                    offset: 0,
                }],
            }],
            inputs: Vec::new(),
            outputs: Vec::new(),
        };
        let vertex = stage_with_uniform(Stage::Vertex, true);
        let mut fragment = stage_with_uniform(Stage::Fragment, false);
        link(&vertex, &fragment).expect("shared uniform layout allows different member activity");

        fragment.bindings[0].members[0].offset = 4;
        let error = link(&vertex, &fragment).expect_err("different member offsets must fail link");
        assert_eq!(error.feature, "binding_mismatch");
    }

    #[test]
    fn generic_glsl_compilation_changes_with_source_and_ignores_filename() {
        let mut input = synthetic(VERTEX, FRAGMENT);
        let first =
            compile(&input, CompilerRoute::NagaGlsl).expect("original synthetic shader compiles");
        input.label = "an-unrelated/other-program".into();
        let renamed = compile(&input, CompilerRoute::NagaGlsl).expect("renamed shader compiles");
        assert_eq!(first.fragment.wgsl, renamed.fragment.wgsl);
        input.fragment = input.fragment.replace("0.375", "0.625");
        let changed =
            compile(&input, CompilerRoute::NagaGlsl).expect("changed synthetic shader compiles");
        assert_ne!(first.fragment.wgsl, changed.fragment.wgsl);
        assert_eq!(first.vertex.outputs[0].ty, "vec2");
        assert_eq!(first.fragment.inputs[0].location, 0);
    }

    #[test]
    fn invalid_glsl_keeps_exact_stage_and_frontend_failure() {
        let input = synthetic(VERTEX, "#version 450\nvoid main(){unknown_function();}");
        let error =
            compile(&input, CompilerRoute::NagaGlsl).expect_err("unknown function must fail");
        assert_eq!(error.phase, "fragment.naga_glsl");
        assert_eq!(error.feature, "parse");
        assert!(!error.detail.is_empty());
    }

    #[test]
    fn gpu_profile_rejects_reachable_infinite_loop_before_device_creation() {
        let fragment = "#version 450\nlayout(location=0) out vec4 color; void main(){for(;;){color=vec4(1.0);}}";
        // Independently preserve the final WGSL gate, even when the compiler
        // rejects an unsupported typed loop before generating its handoff.
        let module = parse(fragment, Stage::Fragment, CompilerRoute::NagaGlsl)
            .expect("loop is legal shader syntax");
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let mut compiled = compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::NagaGlsl).unwrap();
        compiled.fragment.wgsl = naga::back::wgsl::write_string(
            &module,
            &info,
            naga::back::wgsl::WriterFlags::EXPLICIT_TYPES,
        )
        .unwrap();
        let error =
            admit_gpu(&compiled).expect_err("residual loop never admits unbounded GPU work");
        assert_eq!(error.phase, "fragment.gpu_profile");
        assert_eq!(error.feature, "reachable_loop");
    }

    #[test]
    fn gpu_profile_admits_only_the_exact_guarded_loop_shape() {
        // Dynamic `<=` bound: kept by static_loop with an injected cap.
        let fragment = "#version 450\nlayout(location=0) in vec2 v_Uv; layout(location=0) out vec4 color; void main(){float s=0.0;for(int i=int(v_Uv.x);i<=int(v_Uv.y*8.0);++i){s+=0.125;}color=vec4(s);}";
        let compiled = compile(&synthetic(VERTEX, fragment), CompilerRoute::NagaGlsl)
            .expect("texture-free dynamic loop is guarded");
        assert!(compiled.fragment.wgsl.contains("_we_loop_guard"));
        admit_gpu(&compiled).expect("guarded loop admitted by final-WGSL gate");
        // The same shape with a cap above 256 or a second write is not a guard.
        for (from, to) in [
            ("256i", "257i"),
            ("break;", "break; } if (false) { _we_loop_guard = 0i;"),
        ] {
            let mut forged = compiled.clone();
            assert!(forged.fragment.wgsl.contains(from), "{from}");
            forged.fragment.wgsl = forged.fragment.wgsl.replacen(from, to, 1);
            let error = admit_gpu(&forged).expect_err("forged guard refused");
            assert_eq!(error.feature, "reachable_loop", "{to}");
        }
    }

    #[test]
    fn gpu_profile_accepts_straight_line_shader_without_touching_device() {
        let compiled = compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::NagaGlsl)
            .expect("straight line synthetic shader compiles");
        admit_gpu(&compiled).expect("finite pure vertex/fragment profile admitted");
    }

    #[test]
    fn production_rejects_non_a_route_explicitly() {
        let error = compile(&synthetic(VERTEX, FRAGMENT), CompilerRoute::ShadercSpirv)
            .expect_err("B is not a production dependency");
        assert_eq!(error.feature, "unsupported_route");
    }

    #[test]
    fn sampling_compile_emits_hardware_sample_and_preserves_binding_activity() {
        use super::super::model::{
            SamplerBinding, SamplingAddress, SamplingFilter, SamplingFormat,
        };
        let fragment = "#version 450\nlayout(location=0) in vec2 v_Uv; layout(location=0) out vec4 color; layout(set=0,binding=4) uniform texture2D image; layout(set=0,binding=5) uniform sampler image_sampler; void main(){color=texture(sampler2D(image,image_sampler),v_Uv);}";
        let mut input = synthetic(VERTEX, fragment);
        input.samplers.push(SamplerBinding {
            slot: 1,
            texture_binding: 4,
            sampler_binding: 5,
            stages: vec![Stage::Fragment],
            asset: Some("first-party-mask".into()),
        });
        let policy = SamplerPolicy {
            slot: 1,
            texture_binding: 4,
            sampler_binding: 5,
            stages: vec![Stage::Fragment],
            storage: [7, 5],
            mip_count: 1,
            min: SamplingFilter::Linear,
            mag: SamplingFilter::Linear,
            mip: SamplingFilter::Linear,
            address_u: SamplingAddress::ClampToEdge,
            address_v: SamplingAddress::ClampToEdge,
            format: SamplingFormat::Rgba8Unorm,
        };
        assert!(compile_with_sampling(&input, &[]).is_err());
        let mut wrong = policy.clone();
        wrong.sampler_binding = 3;
        assert!(compile_with_sampling(&input, &[wrong]).is_err());
        let program =
            compile_with_sampling(&input, &[policy]).expect("one-mip linear sampling compiles");
        for binding_number in [4, 5] {
            let binding = program
                .fragment
                .bindings
                .iter()
                .find(|binding| binding.group == 0 && binding.binding == binding_number)
                .unwrap_or_else(|| panic!("missing reflected fragment binding {binding_number}"));
            assert!(
                binding.active,
                "fragment binding {binding_number} must be active"
            );
        }
        let module = naga::front::wgsl::parse_str(&program.fragment.wgsl).unwrap();
        assert_hardware_sample(&module, 4);
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let uses = info.get_entry_point(0);
        for binding in &program.fragment.bindings {
            let (handle, _) = module
                .global_variables
                .iter()
                .find(|(_, global)| {
                    global.binding.is_some_and(|resource| {
                        resource.group == binding.group && resource.binding == binding.binding
                    })
                })
                .unwrap();
            assert_eq!(binding.active, !uses[handle].is_empty());
        }
        admit_gpu(&program).expect("finite derived shader admitted on CPU");
    }
}
