//! Conservative typed dead-direct-local pruning and exact uniform-member reads.
//! Named resources, struct members, offsets and spans are never compacted away.
use naga::{
    Block, Expression as E, Function, GlobalVariable, Handle, LocalVariable, Module, Statement as S,
};
use std::collections::{BTreeMap, BTreeSet};

type Expressions = BTreeSet<Handle<E>>;
/// None means an operation outside this narrow analysis, never an assumed pure leaf.
pub(super) fn children(expression: &E) -> Option<Vec<Handle<E>>> {
    Some(match expression {
        E::Literal(_)
        | E::Constant(_)
        | E::Override(_)
        | E::ZeroValue(_)
        | E::FunctionArgument(_)
        | E::GlobalVariable(_)
        | E::LocalVariable(_)
        | E::CallResult(_) => Vec::new(),
        E::Compose { components, .. } => components.to_vec(),
        E::Access { base, index } => vec![*base, *index],
        E::AccessIndex { base, .. } => vec![*base],
        E::Splat { value, .. } => vec![*value],
        E::Swizzle { vector, .. } => vec![*vector],
        E::Load { pointer } => vec![*pointer],
        E::Unary { expr, .. } | E::Derivative { expr, .. } | E::As { expr, .. } => vec![*expr],
        E::Binary { left, right, .. } => vec![*left, *right],
        E::Select {
            condition,
            accept,
            reject,
        } => vec![*condition, *accept, *reject],
        E::Relational { argument, .. } => vec![*argument],
        E::Math {
            arg,
            arg1,
            arg2,
            arg3,
            ..
        } => std::iter::once(*arg)
            .chain(*arg1)
            .chain(*arg2)
            .chain(*arg3)
            .collect(),
        E::ImageSample {
            image,
            sampler,
            coordinate,
            array_index,
            offset,
            level,
            depth_ref,
            ..
        } => {
            let mut v = vec![*image, *sampler, *coordinate];
            v.extend(*array_index);
            v.extend(*offset);
            v.extend(*depth_ref);
            match *level {
                naga::SampleLevel::Auto | naga::SampleLevel::Zero => {}
                naga::SampleLevel::Exact(e) | naga::SampleLevel::Bias(e) => v.push(e),
                naga::SampleLevel::Gradient { x, y } => v.extend([x, y]),
            }
            v
        }
        E::ImageLoad {
            image,
            coordinate,
            array_index,
            sample,
            level,
        } => std::iter::once(*image)
            .chain(std::iter::once(*coordinate))
            .chain(*array_index)
            .chain(*sample)
            .chain(*level)
            .collect(),
        E::ImageQuery { image, query } => {
            let mut v = vec![*image];
            if let naga::ImageQuery::Size { level: Some(level) } = query {
                v.push(*level);
            }
            v
        }
        E::ArrayLength(pointer) => vec![*pointer],
        _ => return None,
    })
}
fn local_root(function: &Function, expression: Handle<E>) -> Option<Handle<LocalVariable>> {
    match function.expressions[expression] {
        E::LocalVariable(local) => Some(local),
        E::Access { base, .. } | E::AccessIndex { base, .. } => local_root(function, base),
        _ => None,
    }
}
struct Roots {
    expressions: Vec<Handle<E>>,
    stores: BTreeMap<Handle<LocalVariable>, Vec<Handle<E>>>,
    opaque: bool,
}
fn roots(function: &Function, block: &Block, result: &mut Roots, depth: u32) -> Result<(), String> {
    if depth > 32 {
        return Err("field liveness block nesting exceeds32".into());
    }
    for statement in block {
        match statement {
            S::Emit(_) | S::Break | S::Continue | S::Return { value: None } | S::Kill => {}
            S::Store { pointer, value } => match function.expressions[*pointer] {
                E::LocalVariable(local) => result.stores.entry(local).or_default().push(*value),
                _ => result.expressions.extend([*pointer, *value]),
            },
            S::Return { value: Some(value) } => result.expressions.push(*value),
            S::Call {
                arguments,
                result: call_result,
                ..
            } => {
                result.expressions.extend(arguments);
                result.expressions.extend(*call_result);
            }
            S::Block(inner) => roots(function, inner, result, depth + 1)?,
            S::If {
                condition,
                accept,
                reject,
            } => {
                result.expressions.push(*condition);
                roots(function, accept, result, depth + 1)?;
                roots(function, reject, result, depth + 1)?;
            }
            S::Switch { selector, cases } => {
                result.expressions.push(*selector);
                for case in cases {
                    roots(function, &case.body, result, depth + 1)?;
                }
            }
            S::Loop {
                body,
                continuing,
                break_if,
            } => {
                result.expressions.extend(*break_if);
                roots(function, body, result, depth + 1)?;
                roots(function, continuing, result, depth + 1)?;
            }
            _ => result.opaque = true,
        }
    }
    Ok(())
}
fn prune_block(
    function: &Function,
    block: &Block,
    live: &BTreeSet<Handle<LocalVariable>>,
) -> Block {
    let mut result = Block::with_capacity(block.len());
    for (statement, span) in block.span_iter() {
        if matches!(statement,S::Store {pointer,..} if matches!(function.expressions[*pointer],E::LocalVariable(local) if !live.contains(&local)))
        {
            continue;
        }
        // The remaining statement is retained with precisely the same control
        // flow/order. Clone owns the replacement body, not a borrow workaround.
        let mut statement = statement.clone();
        match &mut statement {
            S::Block(inner) => *inner = prune_block(function, inner, live),
            S::If { accept, reject, .. } => {
                *accept = prune_block(function, accept, live);
                *reject = prune_block(function, reject, live);
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    case.body = prune_block(function, &case.body, live);
                }
            }
            S::Loop {
                body, continuing, ..
            } => {
                *body = prune_block(function, body, live);
                *continuing = prune_block(function, continuing, live);
            }
            _ => {}
        }
        result.push(statement, *span);
    }
    result
}
fn prune(function: &mut Function) -> Result<bool, String> {
    // Unknown expressions/control are conservative: no local is removed.
    if function
        .expressions
        .iter()
        .any(|(_, e)| children(e).is_none())
    {
        return Ok(false);
    }
    let mut seed = Roots {
        expressions: Vec::new(),
        stores: BTreeMap::new(),
        opaque: false,
    };
    roots(function, &function.body, &mut seed, 0)?;
    if seed.opaque {
        return Ok(false);
    }
    let mut live = BTreeSet::new();
    // Any indirect access or passed pointer escapes the direct-local subset.
    for (_, expression) in function.expressions.iter() {
        if let E::Access { base, .. } | E::AccessIndex { base, .. } = expression
            && let Some(local) = local_root(function, *base)
        {
            live.insert(local);
        }
    }
    fn escaped(function: &Function, block: &Block, live: &mut BTreeSet<Handle<LocalVariable>>) {
        for statement in block {
            match statement {
                S::Call { arguments, .. } => {
                    for &argument in arguments {
                        if let Some(local) = local_root(function, argument) {
                            live.insert(local);
                        }
                    }
                }
                S::Block(b) => escaped(function, b, live),
                S::If { accept, reject, .. } => {
                    escaped(function, accept, live);
                    escaped(function, reject, live);
                }
                S::Switch { cases, .. } => {
                    for case in cases {
                        escaped(function, &case.body, live);
                    }
                }
                S::Loop {
                    body, continuing, ..
                } => {
                    escaped(function, body, live);
                    escaped(function, continuing, live);
                }
                _ => {}
            }
        }
    }
    escaped(function, &function.body, &mut live);
    for &local in &live {
        seed.expressions
            .extend(function.local_variables[local].init);
        if let Some(values) = seed.stores.get(&local) {
            seed.expressions.extend(values);
        }
    }
    let mut expressions = Expressions::new();
    let mut queue = seed.expressions;
    while let Some(handle) = queue.pop() {
        if !expressions.insert(handle) {
            continue;
        }
        let expression = &function.expressions[handle];
        if let E::LocalVariable(local) = *expression
            && live.insert(local)
        {
            queue.extend(function.local_variables[local].init);
            if let Some(values) = seed.stores.get(&local) {
                queue.extend(values);
            }
        }
        queue.extend(children(expression).expect("all expressions checked above"));
    }
    if live.len() == function.local_variables.len() {
        return Ok(false);
    }
    function.body = prune_block(function, &function.body, &live);
    for (local, variable) in function.local_variables.iter_mut() {
        if !live.contains(&local) {
            variable.init = None;
        }
    }
    // Naga compact deliberately keeps named expressions/local initializers;
    // discard only proven dead names so those roots cannot resurrect loads.
    function
        .named_expressions
        .retain(|handle, _| expressions.contains(handle));
    Ok(true)
}
/// Caller validates before this pass; validate again before compact (its contract)
/// and after it. KeepUnused::Yes retains global resource and layout identities.
pub(super) fn prune_dead_locals(module: &mut Module) -> Result<bool, String> {
    let mut changed = false;
    for (_, function) in module.functions.iter_mut() {
        changed |= prune(function)?;
    }
    for entry in &mut module.entry_points {
        changed |= prune(&mut entry.function)?;
    }
    if changed {
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(module)
        .map_err(|e| format!("dead-local precompact validation: {e}"))?;
        naga::compact::compact(module, naga::compact::KeepUnused::Yes);
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(module)
        .map_err(|e| format!("dead-local compact validation: {e}"))?;
    }
    Ok(changed)
}

pub(super) type Fields = BTreeMap<Handle<GlobalVariable>, BTreeSet<u32>>;
fn all_fields(module: &Module, global: Handle<GlobalVariable>, fields: &mut Fields) {
    if module.global_variables[global].space == naga::AddressSpace::Uniform
        && let naga::TypeInner::Struct { members, .. } =
            &module.types[module.global_variables[global].ty].inner
    {
        fields
            .entry(global)
            .or_default()
            .extend(0..members.len() as u32);
    }
}
/// A dynamic step anywhere makes the whole aggregate live, even when a known
/// outer member could allow a narrower result. This is intentionally conservative.
fn uniform_pointer(
    function: &Function,
    handle: Handle<E>,
) -> Option<(Handle<GlobalVariable>, Option<u32>)> {
    let mut current = handle;
    let mut indexes = Vec::new();
    let mut dynamic = false;
    loop {
        match function.expressions[current] {
            E::AccessIndex { base, index } => {
                indexes.push(index);
                current = base;
            }
            E::Access { base, .. } => {
                dynamic = true;
                current = base;
            }
            E::GlobalVariable(global) => {
                return Some((
                    global,
                    if dynamic {
                        None
                    } else {
                        indexes.last().copied()
                    },
                ));
            }
            _ => return None,
        }
    }
}
// A by-value f32 scalar/vector/matrix from one direct uniform member cannot carry
// its block pointer into a helper. Struct/array/pointer loads stay conservative.
fn plain_uniform_load(
    module: &Module,
    function: &Function,
    expression: Handle<E>,
) -> Option<(Handle<GlobalVariable>, u32)> {
    let E::Load { pointer } = function.expressions[expression] else {
        return None;
    };
    let E::AccessIndex { base, index } = function.expressions[pointer] else {
        return None;
    };
    let E::GlobalVariable(global) = function.expressions[base] else {
        return None;
    };
    let variable = &module.global_variables[global];
    if variable.space != naga::AddressSpace::Uniform {
        return None;
    }
    let naga::TypeInner::Struct { members, .. } = &module.types[variable.ty].inner else {
        return None;
    };
    let member = members.get(index as usize)?;
    if matches!(module.types[member.ty].inner, naga::TypeInner::Scalar(scalar) | naga::TypeInner::Vector { scalar, .. } | naga::TypeInner::Matrix { scalar, .. }
        if scalar.kind == naga::ScalarKind::Float && scalar.width == 4)
    {
        Some((global, index))
    } else {
        None
    }
}

fn calls(block: &Block, output: &mut Vec<Handle<Function>>) {
    for statement in block {
        match statement {
            S::Call { function, .. } => output.push(*function),
            S::Block(b) => calls(b, output),
            S::If { accept, reject, .. } => {
                calls(accept, output);
                calls(reject, output);
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    calls(&case.body, output);
                }
            }
            S::Loop {
                body, continuing, ..
            } => {
                calls(body, output);
                calls(continuing, output);
            }
            _ => {}
        }
    }
}
fn scan(module: &Module, function: &Function, fields: &mut Fields) -> Result<(), String> {
    // An opaque expression or any dynamic aggregate access retains every
    // declared uniform field. We do not guess aliases back through local copies.
    if function.expressions.iter().any(|(_, expression)| {
        children(expression).is_none() || matches!(expression, E::Access { .. })
    }) {
        for (global, _) in module.global_variables.iter() {
            all_fields(module, global, fields);
        }
        return Ok(());
    }
    for (_, expression) in function.expressions.iter() {
        if let E::Load { pointer } = *expression
            && let Some((global, member)) = uniform_pointer(function, pointer)
            && module.global_variables[global].space == naga::AddressSpace::Uniform
        {
            if let Some(member) = member {
                fields.entry(global).or_default().insert(member);
            } else {
                all_fields(module, global, fields);
            }
        }
    }
    // Whole values/pointers flowing into a call keep their entire uniform
    // aggregate, including local copies. Only a proven direct by-value f32 scalar/vector/matrix load
    // stops at its member; no argument specialization or pointer alias is guessed.
    let mut stored = Roots {
        expressions: Vec::new(),
        stores: BTreeMap::new(),
        opaque: false,
    };
    roots(function, &function.body, &mut stored, 0)?;
    if stored.opaque {
        for (global, _) in module.global_variables.iter() {
            all_fields(module, global, fields);
        }
        return Ok(());
    }
    fn call_args(
        module: &Module,
        function: &Function,
        block: &Block,
        stores: &BTreeMap<Handle<LocalVariable>, Vec<Handle<E>>>,
        fields: &mut Fields,
    ) {
        for statement in block {
            match statement {
                S::Call { arguments, .. } => {
                    let mut queue = arguments.to_vec();
                    let mut seen = Expressions::new();
                    while let Some(h) = queue.pop() {
                        if !seen.insert(h) {
                            continue;
                        }
                        if let Some((global, member)) = plain_uniform_load(module, function, h) {
                            fields.entry(global).or_default().insert(member);
                            continue;
                        }
                        match function.expressions[h] {
                            E::GlobalVariable(global) => all_fields(module, global, fields),
                            E::LocalVariable(local) => {
                                queue.extend(function.local_variables[local].init);
                                if let Some(values) = stores.get(&local) {
                                    queue.extend(values);
                                }
                            }
                            _ => {}
                        }
                        queue.extend(children(&function.expressions[h]).unwrap_or_default());
                    }
                }
                S::Block(b) => call_args(module, function, b, stores, fields),
                S::If { accept, reject, .. } => {
                    call_args(module, function, accept, stores, fields);
                    call_args(module, function, reject, stores, fields);
                }
                S::Switch { cases, .. } => {
                    for case in cases {
                        call_args(module, function, &case.body, stores, fields);
                    }
                }
                S::Loop {
                    body, continuing, ..
                } => {
                    call_args(module, function, body, stores, fields);
                    call_args(module, function, continuing, stores, fields);
                }
                _ => {}
            }
        }
    }
    call_args(module, function, &function.body, &stored.stores, fields);
    Ok(())
}
pub(super) fn uniform_fields(module: &Module) -> Result<Fields, String> {
    let mut fields = Fields::new();
    let mut pending = Vec::new();
    let mut seen = BTreeSet::new();
    for entry in &module.entry_points {
        scan(module, &entry.function, &mut fields)?;
        calls(&entry.function.body, &mut pending);
    }
    while let Some(handle) = pending.pop() {
        if !seen.insert(handle) {
            continue;
        }
        let function = &module.functions[handle];
        scan(module, function, &mut fields)?;
        calls(&function.body, &mut pending);
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn validated(source: &str) -> Module {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        module
    }
    const PREFIX: &str = "struct Uniforms { missing:mat4x4<f32>, color:vec4<f32>, eye:vec4<f32> }; @group(0) @binding(0) var<uniform> data:Uniforms;";
    fn reads(body: &str) -> BTreeSet<u32> {
        let mut module = validated(&format!(
            "{PREFIX} @fragment fn main()->@location(0) vec4<f32> {{{body}}}"
        ));
        prune_dead_locals(&mut module).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let wgsl =
            naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
                .unwrap();
        let roundtrip = validated(&wgsl);
        let fields = uniform_fields(&roundtrip).unwrap();
        let global = roundtrip
            .global_variables
            .iter()
            .find(|(_, global)| global.binding.is_some())
            .unwrap()
            .0;
        fields.get(&global).cloned().unwrap_or_default()
    }
    #[test]
    fn direct_dead_initializers_names_and_dependency_chain_are_removed_but_layout_survives() {
        assert_eq!(
            reads(
                "var world=data.missing*vec4<f32>(1.0); var view=data.eye-world; return data.color;"
            ),
            BTreeSet::from([1])
        );
        assert_eq!(
            reads(
                "var world=data.missing*vec4<f32>(1.0); var view=data.eye-world; return data.color+view;"
            ),
            BTreeSet::from([0, 1, 2])
        );
    }
    #[test]
    fn whole_uniform_load_and_dynamic_index_keep_entire_aggregate_live() {
        assert_eq!(
            reads("let whole=data; return whole.color;"),
            BTreeSet::from([0, 1, 2])
        );
        assert_eq!(
            reads("return data.missing[u32(data.color.x)];"),
            BTreeSet::from([0, 1, 2])
        );
    }
    #[test]
    fn plain_value_call_is_precise_but_whole_uniform_call_keeps_all_members() {
        let scalar = "struct U{clock:f32,missing:vec4<f32>};@group(0) @binding(0) var<uniform> data:U; fn helper(value:f32)->vec4<f32>{return vec4<f32>(value);}@fragment fn main()->@location(0) vec4<f32>{let phase=data.clock;return helper(phase);}";
        let vector = "struct U{clock:f32,center:vec2<f32>,missing:vec4<f32>};@group(0) @binding(0) var<uniform> data:U; fn helper(value:vec2<f32>)->vec4<f32>{return vec4<f32>(value,0.0,1.0);}@fragment fn main()->@location(0) vec4<f32>{let center=data.center;return helper(center);}";
        let aggregate = "struct U{clock:f32,missing:vec4<f32>};@group(0) @binding(0) var<uniform> data:U; fn helper(value:U)->vec4<f32>{return vec4<f32>(value.clock);}@fragment fn main()->@location(0) vec4<f32>{return helper(data);}";
        for (source, expected) in [
            (scalar, BTreeSet::from([0])),
            (vector, BTreeSet::from([1])),
            (aggregate, BTreeSet::from([0, 1])),
        ] {
            let module = validated(source);
            let global = module
                .global_variables
                .iter()
                .find(|(_, g)| g.binding.is_some())
                .unwrap()
                .0;
            assert_eq!(
                uniform_fields(&module).unwrap().get(&global),
                Some(&expected)
            );
        }
    }
}
