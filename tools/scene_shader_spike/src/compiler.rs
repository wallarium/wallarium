//! Two compiler routes consuming exactly the same normalized semantic input.
//!
//! This module does not preprocess with shaderc on the Naga GLSL route, assign
//! bindings, rewrite effect names, or pass SPIR-V directly to a GPU driver.

use std::{collections::BTreeMap, time::Instant};

use naga::{AddressSpace, Binding, Handle, Module, ScalarKind, Type, TypeInner};

use crate::model::{
    CompiledProgram, CompiledStage, CompilerRoute, PipelineInput, ReflectedBinding,
    ReflectedLocation, ReflectedMember, SpikeError, Stage, ValueType,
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

fn naga_stage(stage: Stage) -> naga::ShaderStage {
    match stage {
        Stage::Vertex => naga::ShaderStage::Vertex,
        Stage::Fragment => naga::ShaderStage::Fragment,
    }
}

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
        CompilerRoute::ShadercSpirv => shaderc_parse(source, stage),
    }
}

#[cfg(not(feature = "shaderc-backend"))]
fn shaderc_parse(_source: &str, stage: Stage) -> Result<Module, SpikeError> {
    Err(failure(
        stage,
        "shaderc",
        "backend_disabled",
        "build with shaderc-backend to measure branch B".into(),
    ))
}

#[cfg(feature = "shaderc-backend")]
fn shaderc_parse(source: &str, stage: Stage) -> Result<Module, SpikeError> {
    let compiler = shaderc::Compiler::new()
        .map_err(|e| failure(stage, "shaderc", "initialization", e.to_string()))?;
    let mut options = shaderc::CompileOptions::new()
        .map_err(|e| failure(stage, "shaderc", "initialization", e.to_string()))?;
    options.set_target_env(
        shaderc::TargetEnv::Vulkan,
        shaderc::EnvVersion::Vulkan1_0 as u32,
    );
    options.set_target_spirv(shaderc::SpirvVersion::V1_0);
    options.set_source_language(shaderc::SourceLanguage::GLSL);
    options.set_optimization_level(shaderc::OptimizationLevel::Zero);
    options.set_auto_bind_uniforms(false);
    options.set_auto_map_locations(false);
    options.set_invert_y(false);
    let kind = match stage {
        Stage::Vertex => shaderc::ShaderKind::Vertex,
        Stage::Fragment => shaderc::ShaderKind::Fragment,
    };
    let artifact = compiler
        .compile_into_spirv(source, kind, "normalized.glsl", "main", Some(&options))
        .map_err(|e| failure(stage, "shaderc", "compile", e.to_string()))?;
    // The shared GLSL has the intended clip coordinates already. Naga's
    // default SPIR-V Y conversion would make B differ from A here.
    let options = naga::front::spv::Options {
        adjust_coordinate_space: false,
        strict_capabilities: true,
        block_ctx_dump_prefix: None,
    };
    naga::front::spv::Frontend::new(artifact.as_binary().iter().copied(), &options)
        .parse()
        .map_err(|e| failure(stage, "naga_spirv", "parse", e.to_string()))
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
            } if size.get() == array_len => matches_value(module, *base, expected, 1),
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
    let module = parse(source, stage, route)?;
    // No optional device features are enabled by the GPU probe. Validate with
    // the corresponding baseline profile instead of accepting every capability.
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .map_err(|e| failure(stage, "validation", "naga_module", e.to_string()))?;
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
    let uses = info.get_entry_point(entry_index);
    let mut bindings = Vec::new();
    for (handle, global) in module.global_variables.iter() {
        let Some(binding) = global.binding else {
            continue;
        };
        let active = !uses[handle].is_empty();
        let (kind, min_size, members) = match (&global.space, &module.types[global.ty].inner) {
            (AddressSpace::Uniform, TypeInner::Struct { members, span }) => (
                "uniform",
                Some(u64::from(*span)),
                members
                    .iter()
                    .map(|member| ReflectedMember {
                        name: member.name.clone().unwrap_or_default(),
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
            active,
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
    // WGSL is the actual safe GPU handoff. Validate that emitted handoff too.
    let roundtrip = naga::front::wgsl::parse_str(&wgsl)
        .map_err(|e| failure(stage, "wgsl", "roundtrip_parse", e.emit_to_string(&wgsl)))?;
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&roundtrip)
    .map_err(|e| failure(stage, "wgsl", "roundtrip_validation", e.to_string()))?;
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
    for binding in vertex.bindings.iter().chain(&fragment.bindings) {
        if let Some(previous) = bindings.insert((binding.group, binding.binding), binding) {
            if previous.kind != binding.kind
                || previous.min_size != binding.min_size
                || previous.members != binding.members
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

fn profile_block(
    module: &Module,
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
                    accept,
                    stage,
                    function_name,
                    depth + 1,
                    costs,
                )?);
                cost = cost.saturating_add(profile_block(
                    module,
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
                        &case.body,
                        stage,
                        function_name,
                        depth + 1,
                        costs,
                    )?);
                }
            }
            naga::Statement::Call { function, .. } => {
                let called_cost = if let Some(cost) = costs.get(&(function.index(), depth)) {
                    *cost
                } else {
                    let called = &module.functions[*function];
                    let name = called.name.as_deref().unwrap_or("unnamed");
                    let cost = profile_block(module, &called.body, stage, name, depth + 1, costs)?
                        .saturating_add(called.expressions.len() as u64);
                    costs.insert((function.index(), depth), cost);
                    cost
                };
                cost = cost.saturating_add(called_cost);
            }
            naga::Statement::Emit(_)
            | naga::Statement::Store { .. }
            | naga::Statement::Return { .. }
            | naga::Statement::Break => {}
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
