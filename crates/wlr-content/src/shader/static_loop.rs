//! Typed, bounded canonical integer-loop expansion. No GLSL text transformation.
//!
//! A loop outside the canonical profile (for example `i <= int(uniform)`) is kept
//! as a runtime loop only when its body is texture-free, call-free and has no
//! nested loop; an injected counter then breaks it after a fixed iteration cap.
//!
//! Naga30 GLSL parser/functions.rs435..537 emits the entry guard and continuing
//! block matched here. Every repeated block retains expression evaluation order
//! and its own Emit scope; expressions/counter arithmetic are never substituted.
use naga::{Block, Expression as E, Function, Handle, LocalVariable, Module, Statement as S};
use std::collections::{BTreeMap, BTreeSet};

use super::ir_remap::Remap;

const MAX_ITERATIONS: u64 = 50;
const MAX_STATEMENTS: u64 = 4096;
/// Texture reads of one invocation. The heaviest stock effect, `shine`, gathers
/// 50 samples in each of five directions.
const MAX_TEXTURE_READS: u64 = 256;
const MAX_OPERATIONS: u64 = 50_000;
const MAX_EXPANDED_CODE_ESTIMATE: u64 = 8 * 1024 * 1024;
/// Runtime iteration cap of a guarded dynamic loop. Engine spectrum loops need
/// at most 64 iterations; larger authored counts are cut at this bound.
const MAX_GUARDED_ITERATIONS: u64 = 256;
/// Cap of a guarded loop that reads textures (parallax occlusion steps: 24..64).
const MAX_GUARDED_TEXTURE_ITERATIONS: u64 = 128;
fn err(reason: &str) -> String {
    format!("bounded canonical loop: {reason}")
}

#[derive(Clone, Copy, Default)]
struct Cost {
    statements: u64,
    operations: u64,
    textures: u64,
}
impl Cost {
    fn add(self, other: Self) -> Result<Self, String> {
        let sum = |a: u64, b: u64| a.checked_add(b).ok_or_else(|| err("cost overflow"));
        Ok(Self {
            statements: sum(self.statements, other.statements)?,
            operations: sum(self.operations, other.operations)?,
            textures: sum(self.textures, other.textures)?,
        })
    }
    fn times(self, count: u64) -> Result<Self, String> {
        let product = |cost: u64| cost.checked_mul(count).ok_or_else(|| err("cost overflow"));
        Ok(Self {
            statements: product(self.statements)?,
            operations: product(self.operations)?,
            textures: product(self.textures)?,
        })
    }
}

/// What a cost stands for. Expansion clones a loop once in its function, however
/// often that function is called; an invocation pays for every call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Measure {
    /// Code of the expanded module.
    Size,
    /// Work of one invocation, with every branch taken and every kept loop
    /// running to its cap.
    Work,
}
impl Measure {
    fn check(self, cost: Cost) -> Result<Cost, String> {
        match self {
            Self::Size => {
                if cost.statements > MAX_STATEMENTS || cost.operations > MAX_OPERATIONS {
                    return Err(err(
                        "expanded code exceeds 4096 statements or 50000 operations",
                    ));
                }
                // Conservative generated-code/owned-statement allowance under the
                // identifier bound below, in addition to the existing final8MiB WGSL cap.
                if cost.operations * 512 + cost.statements * 256 > MAX_EXPANDED_CODE_ESTIMATE {
                    return Err(err("pre-expansion code estimate exceeds8MiB"));
                }
            }
            Self::Work => {
                if cost.operations > MAX_OPERATIONS {
                    return Err(err("one invocation exceeds 50000 operations"));
                }
                if cost.textures > MAX_TEXTURE_READS {
                    return Err(err("one invocation exceeds 256 texture reads"));
                }
            }
        }
        Ok(cost)
    }
}
fn pointer(function: &Function, handle: Handle<E>) -> Option<Handle<LocalVariable>> {
    match function.expressions[handle] {
        E::LocalVariable(local) => Some(local),
        E::Access { base, .. } | E::AccessIndex { base, .. } => pointer(function, base),
        _ => None,
    }
}
fn accesses(
    function: &Function,
    block: &Block,
    local: Handle<LocalVariable>,
    depth: u32,
) -> Result<(usize, bool), String> {
    if depth > 32 {
        return Err(err("nesting exceeds32"));
    }
    let mut stores = 0usize;
    let mut escaped = false;
    for statement in block {
        match statement {
            S::Store {
                pointer: target, ..
            } if pointer(function, *target) == Some(local) => stores += 1,
            S::Call { arguments, .. } => {
                escaped |= arguments
                    .iter()
                    .any(|&argument| pointer(function, argument) == Some(local))
            }
            S::Block(inner) => {
                let (n, e) = accesses(function, inner, local, depth + 1)?;
                stores += n;
                escaped |= e;
            }
            S::If { accept, reject, .. } => {
                for inner in [accept, reject] {
                    let (n, e) = accesses(function, inner, local, depth + 1)?;
                    stores += n;
                    escaped |= e;
                }
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    let (n, e) = accesses(function, &case.body, local, depth + 1)?;
                    stores += n;
                    escaped |= e;
                }
            }
            S::Loop {
                body, continuing, ..
            } => {
                for inner in [body, continuing] {
                    let (n, e) = accesses(function, inner, local, depth + 1)?;
                    stores += n;
                    escaped |= e;
                }
            }
            _ => {}
        }
    }
    Ok((stores, escaped))
}
fn global_i32(module: &Module, handle: Handle<E>, depth: u32) -> Option<i32> {
    if depth > 16 {
        return None;
    }
    match module.global_expressions[handle] {
        E::Literal(naga::Literal::I32(value)) => Some(value),
        E::Literal(naga::Literal::U32(value)) => i32::try_from(value).ok(),
        E::Constant(constant) => global_i32(module, module.constants[constant].init, depth + 1),
        _ => None,
    }
}
fn constant_i32(
    module: &Module,
    function: &Function,
    handle: Handle<E>,
    depth: u32,
) -> Result<i32, String> {
    if depth > 16 {
        return Err(err("constant nesting exceeds16"));
    }
    match function.expressions[handle] {
        E::Literal(naga::Literal::I32(value)) => Ok(value),
        // `for (uint l = 0u; l < CASTU(N); ++l)` (genericimage3 light loops).
        E::Literal(naga::Literal::U32(value)) => {
            i32::try_from(value).map_err(|_| err("u32 bound exceeds i32"))
        }
        E::Constant(constant) => global_i32(module, module.constants[constant].init, 0)
            .ok_or_else(|| err("bound constant must be evaluated i32")),
        E::Load { pointer: target } => {
            let local = pointer(function, target).ok_or_else(|| err("dynamic loop bound"))?;
            let (stores, escaped) = accesses(function, &function.body, local, 0)?;
            if stores != 0 || escaped {
                return Err(err("bound local is mutable or aliased"));
            }
            let init = function.local_variables[local]
                .init
                .ok_or_else(|| err("uninitialized bound local"))?;
            constant_i32(module, function, init, depth + 1)
        }
        _ => Err(err("initializer/bound must be static i32")),
    }
}
fn load_of(function: &Function, handle: Handle<E>, local: Handle<LocalVariable>) -> bool {
    matches!(function.expressions[handle],E::Load { pointer:target } if pointer(function,target)==Some(local))
}
fn pure_statement(module: &Module, statement: &S, depth: u32) -> Result<(), String> {
    if depth > 32 {
        return Err(err("loop body nesting exceeds32"));
    }
    match statement {
        S::Emit(_) | S::Store { .. } => Ok(()),
        S::Call { function, .. } => {
            let mut functions = BTreeSet::new();
            let mut nested = false;
            reachable(
                module,
                &module.functions[*function].body,
                &mut functions,
                &mut nested,
                0,
            )?;
            if nested {
                return Err(err("loop body calls another loop"));
            }
            Ok(())
        }
        S::Block(body) => {
            for statement in body {
                pure_statement(module, statement, depth + 1)?;
            }
            Ok(())
        }
        S::If { accept, reject, .. } => {
            for body in [accept, reject] {
                for statement in body {
                    pure_statement(module, statement, depth + 1)?;
                }
            }
            Ok(())
        }
        _ => Err(err(
            "loop body has nested loop, break/continue/return or unsupported control/side effect",
        )),
    }
}
#[derive(Clone, Copy)]
struct Plan {
    count: u64,
    guard: usize,
}
#[derive(Clone, Copy)]
enum LoopPlan {
    /// Canonical literal-bound loop: expanded into `count` straight blocks.
    Unroll(Plan),
    /// Dynamic loop: kept, with an injected iteration cap. A loop that reads
    /// textures has the lower cap and its implicit-LOD samples become LOD 0.
    Guard { cap: u64 },
}
fn loop_plan(
    module: &Module,
    function: &Function,
    body: &Block,
    continuing: &Block,
    break_if: Option<Handle<E>>,
) -> Result<LoopPlan, String> {
    match proof(module, function, body, continuing, break_if) {
        Ok(plan) => Ok(LoopPlan::Unroll(plan)),
        // The canonical diagnostic stays primary: guarding is a narrower fallback.
        Err(canonical) => {
            let mut textures = false;
            for block in [body, continuing] {
                textures |= guarded_block(function, block, 0).map_err(|_| canonical.clone())?;
            }
            Ok(LoopPlan::Guard {
                cap: if textures {
                    MAX_GUARDED_TEXTURE_ITERATIONS
                } else {
                    MAX_GUARDED_ITERATIONS
                },
            })
        }
    }
}
/// A guarded loop has no derivatives or side effects: no derivative expression,
/// call, nested loop or barrier. Texture reads are admitted (returns `true`)
/// when none needs a bias: an implicit-LOD sample is made explicit LOD 0 by
/// [`explicit_lod`], because a derivative in a loop with a per-invocation trip
/// count is undefined (WGSL uniformity; HLSL forces unrolling instead).
fn guarded_block(function: &Function, block: &Block, depth: u32) -> Result<bool, String> {
    if depth > 32 {
        return Err(err("guarded loop nesting exceeds32"));
    }
    let mut textures = false;
    for statement in block {
        match statement {
            S::Emit(range) => {
                for handle in range.clone() {
                    match function.expressions[handle] {
                        E::ImageSample {
                            level: naga::SampleLevel::Bias(_),
                            ..
                        }
                        | E::Derivative { .. }
                        | E::CallResult(_) => {
                            return Err(err("guarded loop has a derivative, bias or call"));
                        }
                        E::ImageSample { .. } | E::ImageLoad { .. } | E::ImageQuery { .. } => {
                            textures = true;
                        }
                        _ => {}
                    }
                }
            }
            S::Store { .. } | S::Break | S::Continue => {}
            S::Block(inner) => textures |= guarded_block(function, inner, depth + 1)?,
            S::If { accept, reject, .. } => {
                textures |= guarded_block(function, accept, depth + 1)?;
                textures |= guarded_block(function, reject, depth + 1)?;
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    textures |= guarded_block(function, &case.body, depth + 1)?;
                }
            }
            _ => return Err(err("guarded loop has a call, nested loop or side effect")),
        }
    }
    Ok(textures)
}
/// Rewrites every implicit-LOD sample emitted in an admitted guarded block to
/// explicit LOD 0. Emitted expressions belong to exactly one statement, so the
/// in-place arena change affects only this loop.
fn explicit_lod(function: &mut Function, block: &Block) {
    for statement in block {
        match statement {
            S::Emit(range) => {
                for handle in range.clone() {
                    if let E::ImageSample { level, .. } = &mut function.expressions[handle]
                        && matches!(level, naga::SampleLevel::Auto)
                    {
                        *level = naga::SampleLevel::Zero;
                    }
                }
            }
            S::Block(inner) => explicit_lod(function, inner),
            S::If { accept, reject, .. } => {
                explicit_lod(function, accept);
                explicit_lod(function, reject);
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    explicit_lod(function, &case.body);
                }
            }
            _ => {}
        }
    }
}
/// Prepends `if (guard >= cap) { break; } guard = guard + 1;` to a kept loop.
fn guard_loop(
    destination: &mut Function,
    i32_ty: Handle<naga::Type>,
    body: &Block,
    continuing: &Block,
    break_if: Option<Handle<E>>,
    span: naga::Span,
    cap: u64,
) -> S {
    explicit_lod(destination, body);
    explicit_lod(destination, continuing);
    let zero = destination
        .expressions
        .append(E::Literal(naga::Literal::I32(0)), span);
    let local = destination.local_variables.append(
        LocalVariable {
            name: Some("_we_loop_guard".into()),
            ty: i32_ty,
            init: Some(zero),
        },
        span,
    );
    let pointer = destination
        .expressions
        .append(E::LocalVariable(local), span);
    let cap = destination.expressions.append(
        E::Literal(naga::Literal::I32(
            i32::try_from(cap).expect("guard caps are small constants"),
        )),
        span,
    );
    let one = destination
        .expressions
        .append(E::Literal(naga::Literal::I32(1)), span);
    let load = destination.expressions.append(E::Load { pointer }, span);
    let exhausted = destination.expressions.append(
        E::Binary {
            op: naga::BinaryOperator::GreaterEqual,
            left: load,
            right: cap,
        },
        span,
    );
    let next = destination.expressions.append(
        E::Binary {
            op: naga::BinaryOperator::Add,
            left: load,
            right: one,
        },
        span,
    );
    let mut guarded = Block::with_capacity(body.len() + 3);
    guarded.push(S::Emit(naga::Range::new_from_bounds(load, next)), span);
    guarded.push(
        S::If {
            condition: exhausted,
            accept: Block::from_vec(vec![S::Break]),
            reject: Block::new(),
        },
        span,
    );
    guarded.push(
        S::Store {
            pointer,
            value: next,
        },
        span,
    );
    for (statement, statement_span) in body.span_iter() {
        guarded.push(statement.clone(), *statement_span);
    }
    S::Loop {
        body: guarded,
        continuing: continuing.clone(),
        break_if,
    }
}
fn proof(
    module: &Module,
    function: &Function,
    body: &Block,
    continuing: &Block,
    break_if: Option<Handle<E>>,
) -> Result<Plan, String> {
    if break_if.is_some() {
        return Err(err("break_if is not canonical for-loop"));
    }
    let guard = body
        .iter()
        .position(|statement| !matches!(statement, S::Emit(_)))
        .ok_or_else(|| err("missing loop-entry guard"))?;
    let S::If {
        condition,
        accept,
        reject,
    } = &body[guard]
    else {
        return Err(err("missing canonical entry If"));
    };
    if !matches!(&accept[..], [S::Break]) || !reject.is_empty() {
        return Err(err("entry guard must only break"));
    }
    let E::Unary {
        op: naga::UnaryOperator::LogicalNot,
        expr,
    } = function.expressions[*condition]
    else {
        return Err(err("entry guard must negate less-than"));
    };
    let E::Binary {
        op: naga::BinaryOperator::Less,
        left,
        right,
    } = function.expressions[expr]
    else {
        return Err(err("entry comparison must be i<literalBound"));
    };
    let E::Load {
        pointer: counter_pointer,
    } = function.expressions[left]
    else {
        return Err(err("counter must be local scalar load"));
    };
    let counter =
        pointer(function, counter_pointer).ok_or_else(|| err("counter must be a local"))?;
    // A u32 counter counts the same non-negative range; the expansion keeps
    // its typed loads and increments, only the bounds are read as integers.
    if !matches!(
        module.types[function.local_variables[counter].ty].inner,
        naga::TypeInner::Scalar(naga::Scalar {
            kind: naga::ScalarKind::Sint | naga::ScalarKind::Uint,
            width: 4
        })
    ) {
        return Err(err("counter must be scalar i32 or u32"));
    }
    let init = function.local_variables[counter]
        .init
        .ok_or_else(|| err("counter needs constant declaration initializer"))?;
    let start = constant_i32(module, function, init, 0)?;
    let end = constant_i32(module, function, right, 0)?;
    let count = (i64::from(end) - i64::from(start)).max(0) as u64;
    if count > MAX_ITERATIONS
        || i64::from(start)
            .checked_add(count as i64)
            .and_then(|n| i32::try_from(n).ok())
            .is_none()
    {
        return Err(err("iteration count exceeds50 or induction overflows i32"));
    }
    let (stores, escaped) = accesses(function, &function.body, counter, 0)?;
    if stores != 1 || escaped {
        return Err(err("counter has body/external mutation or pointer alias"));
    }
    let mut increment = false;
    for statement in continuing {
        match statement {
            S::Emit(_) => {}
            S::Store {
                pointer: target,
                value,
            } if pointer(function, *target) == Some(counter) && !increment => {
                let E::Binary {
                    op: naga::BinaryOperator::Add,
                    left,
                    right,
                } = function.expressions[*value]
                else {
                    return Err(err("continuing must increment by one"));
                };
                if !load_of(function, left, counter)
                    || constant_i32(module, function, right, 0)? != 1
                {
                    return Err(err("continuing must be ++counter"));
                }
                increment = true;
            }
            _ => return Err(err("unsupported continuing block")),
        }
    }
    if !increment {
        return Err(err("missing unit increment"));
    }
    for (index, statement) in body.iter().enumerate() {
        if index == guard {
            continue;
        }
        pure_statement(module, statement, 0)?;
    }
    let mut owned = BTreeSet::new();
    owned_expressions(body, &mut owned);
    owned_expressions(continuing, &mut owned);
    if owned
        .iter()
        .any(|handle| !remappable(&function.expressions[*handle]))
    {
        return Err(err("unsupported expression remap in canonical loop"));
    }
    Ok(Plan { count, guard })
}
fn reachable(
    module: &Module,
    block: &Block,
    functions: &mut BTreeSet<Handle<Function>>,
    has_loop: &mut bool,
    depth: u32,
) -> Result<(), String> {
    if depth > 32 {
        return Err(err("call/block nesting exceeds32"));
    }
    for statement in block {
        match statement {
            S::Call { function, .. } if functions.insert(*function) => reachable(
                module,
                &module.functions[*function].body,
                functions,
                has_loop,
                depth + 1,
            )?,
            S::Block(inner) => reachable(module, inner, functions, has_loop, depth + 1)?,
            S::If { accept, reject, .. } => {
                for inner in [accept, reject] {
                    reachable(module, inner, functions, has_loop, depth + 1)?;
                }
            }
            S::Switch { cases, .. } => {
                for case in cases {
                    reachable(module, &case.body, functions, has_loop, depth + 1)?;
                }
            }
            S::Loop {
                body, continuing, ..
            } => {
                *has_loop = true;
                for inner in [body, continuing] {
                    reachable(module, inner, functions, has_loop, depth + 1)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}
struct Budget<'module> {
    module: &'module Module,
    measure: Measure,
    cache: BTreeMap<Handle<Function>, Cost>,
    active: BTreeSet<Handle<Function>>,
}
impl Budget<'_> {
    fn function(&mut self, handle: Handle<Function>) -> Result<Cost, String> {
        if let Some(cost) = self.cache.get(&handle) {
            return Ok(*cost);
        }
        if self.active.len() >= 32 || !self.active.insert(handle) {
            return Err(err("recursive/deep call graph"));
        }
        let module = self.module;
        let function = &module.functions[handle];
        let cost = self.block(function, &function.body, 0)?.add(Cost {
            operations: function.expressions.len() as u64,
            ..Cost::default()
        })?;
        self.active.remove(&handle);
        self.cache.insert(handle, cost);
        Ok(cost)
    }
    fn block(&mut self, function: &Function, block: &Block, depth: u32) -> Result<Cost, String> {
        if depth > 32 {
            return Err(err("block nesting exceeds32"));
        }
        let mut cost = Cost::default();
        for statement in block {
            cost = self
                .measure
                .check(cost.add(self.statement(function, statement, depth)?)?)?;
        }
        Ok(cost)
    }
    fn statement(
        &mut self,
        function: &Function,
        statement: &S,
        depth: u32,
    ) -> Result<Cost, String> {
        let mut cost = Cost {
            statements: 1,
            operations: 1,
            textures: 0,
        };
        let inner = match statement {
            S::Emit(range) => {
                let mut result = Cost::default();
                for handle in range.clone() {
                    let textures = match function.expressions[handle] {
                        E::ImageSample { .. } | E::ImageLoad { .. } => 1,
                        _ => 0,
                    };
                    result = result.add(Cost {
                        operations: 1,
                        textures,
                        ..Cost::default()
                    })?;
                }
                result
            }
            S::Call { function, .. } if self.measure == Measure::Work => {
                self.function(*function)?
            }
            S::Block(inner) => self.block(function, inner, depth + 1)?,
            S::If { accept, reject, .. } => self
                .block(function, accept, depth + 1)?
                .add(self.block(function, reject, depth + 1)?)?,
            S::Switch { cases, .. } => {
                let mut result = Cost::default();
                for case in cases {
                    result = result.add(self.block(function, &case.body, depth + 1)?)?;
                }
                result
            }
            S::Loop {
                body,
                continuing,
                break_if,
            } => {
                let (count, skip) =
                    match loop_plan(self.module, function, body, continuing, *break_if)? {
                        LoopPlan::Unroll(plan) => (plan.count, Some(plan.guard)),
                        // Charged at its cap plus the injected guard statements.
                        LoopPlan::Guard { cap } => (cap, None),
                    };
                let mut iteration = Cost {
                    statements: 1,
                    operations: 1,
                    textures: 0,
                }; // lexical iteration block
                if skip.is_none() {
                    iteration = iteration.add(Cost {
                        statements: 3,
                        operations: 3,
                        textures: 0,
                    })?;
                }
                for (index, statement) in body.iter().enumerate() {
                    if Some(index) != skip {
                        iteration =
                            iteration.add(self.statement(function, statement, depth + 1)?)?;
                    }
                }
                iteration = iteration.add(self.block(function, continuing, depth + 1)?)?;
                cost = Cost::default();
                match (skip, self.measure) {
                    // A kept loop is emitted once.
                    (None, Measure::Size) => iteration,
                    _ => iteration.times(count)?,
                }
            }
            _ => Cost::default(),
        };
        self.measure.check(cost.add(inner)?)
    }
}
fn owned_expressions(body: &Block, output: &mut BTreeSet<Handle<E>>) {
    for statement in body {
        match statement {
            S::Emit(range) => output.extend(range.clone()),
            S::Call {
                result: Some(result),
                ..
            } => {
                output.insert(*result);
            }
            S::Block(inner) => owned_expressions(inner, output),
            S::If { accept, reject, .. } => {
                owned_expressions(accept, output);
                owned_expressions(reject, output);
            }
            _ => {}
        }
    }
}
fn remappable(expression: &E) -> bool {
    matches!(
        expression,
        E::Literal(_)
            | E::Constant(_)
            | E::Override(_)
            | E::ZeroValue(_)
            | E::Compose { .. }
            | E::Access { .. }
            | E::AccessIndex { .. }
            | E::Splat { .. }
            | E::Swizzle { .. }
            | E::FunctionArgument(_)
            | E::GlobalVariable(_)
            | E::LocalVariable(_)
            | E::Load { .. }
            | E::ImageSample { .. }
            | E::ImageLoad { .. }
            | E::ImageQuery { .. }
            | E::Unary { .. }
            | E::Binary { .. }
            | E::Select { .. }
            | E::Derivative { .. }
            | E::Relational { .. }
            | E::Math { .. }
            | E::As { .. }
            | E::CallResult(_)
            | E::ArrayLength(_)
    )
}
fn rewrite(
    module: &Module,
    i32_ty: Handle<naga::Type>,
    source: &Function,
    destination: &mut Function,
    body: &Block,
    orphans: &mut BTreeSet<Handle<E>>,
) -> Result<Block, String> {
    let mut result = Block::with_capacity(body.len());
    for (statement, span) in body.span_iter() {
        if let S::Loop {
            body,
            continuing,
            break_if,
        } = statement
        {
            let plan = match loop_plan(module, source, body, continuing, *break_if)? {
                LoopPlan::Unroll(plan) => plan,
                LoopPlan::Guard { cap } => {
                    let guarded =
                        guard_loop(destination, i32_ty, body, continuing, *break_if, *span, cap);
                    result.push(guarded, *span);
                    continue;
                }
            };
            let mut owned = BTreeSet::new();
            owned_expressions(body, &mut owned);
            owned_expressions(continuing, &mut owned);
            orphans.extend(&owned);
            for _ in 0..plan.count {
                let mut map = Remap::default();
                // Arena handles are SSA-ordered. Children already have their
                // fresh handles before parents/Emit ranges are copied.
                for &old in &owned {
                    let expression = map.expression(&source.expressions[old])?;
                    let fresh = destination
                        .expressions
                        .append(expression, source.expressions.get_span(old));
                    map.insert(old, fresh);
                }
                let mut iteration = map.block(body, Some(plan.guard))?;
                iteration.extend_block(map.block(continuing, None)?);
                result.push(S::Block(iteration), *span);
            }
        } else {
            let mut statement = statement.clone();
            match &mut statement {
                S::Block(inner) => {
                    *inner = rewrite(module, i32_ty, source, destination, inner, orphans)?
                }
                S::If { accept, reject, .. } => {
                    *accept = rewrite(module, i32_ty, source, destination, accept, orphans)?;
                    *reject = rewrite(module, i32_ty, source, destination, reject, orphans)?;
                }
                S::Switch { cases, .. } => {
                    for case in cases {
                        case.body =
                            rewrite(module, i32_ty, source, destination, &case.body, orphans)?;
                    }
                }
                _ => {}
            }
            result.push(statement, *span);
        }
    }
    Ok(result)
}
fn rewrite_function(
    module: &Module,
    i32_ty: Handle<naga::Type>,
    source: &Function,
) -> Result<Function, String> {
    // One owned replacement is prepared only after aggregate expansion admission.
    let mut result = source.clone();
    let mut orphans = BTreeSet::new();
    result.body = rewrite(
        module,
        i32_ty,
        source,
        &mut result,
        &source.body,
        &mut orphans,
    )?;
    result
        .named_expressions
        .retain(|handle, _| !orphans.contains(handle));
    for old in orphans {
        if let E::CallResult(function) = source.expressions[old] {
            let ty = module.functions[function]
                .result
                .as_ref()
                .ok_or_else(|| err("CallResult without result type"))?
                .ty;
            // This original result has no remaining statement/expression root:
            // every iteration owns fresh edges. It must cease to be a special
            // result even for zero trips. The unread typed zero is removed by
            // subsequent dead-expression compaction, never used as a shader stub.
            result.expressions[old] = E::ZeroValue(ty);
        }
    }
    Ok(result)
}

pub(super) fn lower(module: &mut Module) -> Result<bool, String> {
    let mut functions = BTreeSet::new();
    let mut has_loop = false;
    for entry in &module.entry_points {
        reachable(
            module,
            &entry.function.body,
            &mut functions,
            &mut has_loop,
            0,
        )?;
    }
    let budget = |measure| Budget {
        module,
        measure,
        cache: BTreeMap::new(),
        active: BTreeSet::new(),
    };
    let arena = |function: &Function| Cost {
        operations: function.expressions.len() as u64,
        ..Cost::default()
    };
    // Calls multiply work without any loop.
    let mut work = budget(Measure::Work);
    for entry in &module.entry_points {
        let body = work.block(&entry.function, &entry.function.body, 0)?;
        Measure::Work.check(body.add(arena(&entry.function))?)?;
    }
    if !has_loop {
        return Ok(false);
    }
    // Long generated names can defeat a per-operation byte estimate. This is a
    // narrow static-loop profile, not a new limit on existing loop-free programs.
    for function in functions
        .iter()
        .map(|handle| &module.functions[*handle])
        .chain(module.entry_points.iter().map(|entry| &entry.function))
    {
        if function.name.as_ref().is_some_and(|name| name.len() > 128)
            || function
                .local_variables
                .iter()
                .any(|(_, local)| local.name.as_ref().is_some_and(|name| name.len() > 128))
            || function
                .arguments
                .iter()
                .any(|argument| argument.name.as_ref().is_some_and(|name| name.len() > 128))
            || function
                .named_expressions
                .values()
                .any(|name| name.len() > 128)
        {
            return Err(err("expanded function/local identifier exceeds128 bytes"));
        }
    }
    if module.global_variables.iter().any(|(_,global)|global.name.as_ref().is_some_and(|name|name.len()>128))
        ||module.constants.iter().any(|(_,constant)|constant.name.as_ref().is_some_and(|name|name.len()>128))
        ||module.types.iter().any(|(_,ty)|ty.name.as_ref().is_some_and(|name|name.len()>128)
            ||matches!(&ty.inner,naga::TypeInner::Struct { members,.. } if members.iter().any(|member|member.name.as_ref().is_some_and(|name|name.len()>128)))) {
        return Err(err("expanded global/type/member identifier exceeds128 bytes"));
    }
    let mut size = budget(Measure::Size);
    let mut expanded = Cost::default();
    for handle in &functions {
        expanded = Measure::Size.check(expanded.add(size.function(*handle)?)?)?;
    }
    for entry in &module.entry_points {
        let body = size.block(&entry.function, &entry.function.body, 0)?;
        expanded = Measure::Size.check(expanded.add(body)?.add(arena(&entry.function))?)?;
    }
    // No statement/block cloning happens until every reachable expansion budget passes.
    // Guard counters are scalar i32; an unused type is discarded by compaction.
    let i32_ty = module.types.insert(
        naga::Type {
            name: None,
            inner: naga::TypeInner::Scalar(naga::Scalar::I32),
        },
        naga::Span::UNDEFINED,
    );
    let mut rewritten = Vec::new();
    for handle in functions {
        rewritten.push((
            handle,
            rewrite_function(module, i32_ty, &module.functions[handle])?,
        ));
    }
    let entries = module
        .entry_points
        .iter()
        .map(|entry| rewrite_function(module, i32_ty, &entry.function))
        .collect::<Result<Vec<_>, _>>()?;
    for (handle, function) in rewritten {
        module.functions[handle] = function;
    }
    for (entry, function) in module.entry_points.iter_mut().zip(entries) {
        entry.function = function;
    }
    // Special zero-trip CallResults were retired to unread typed expressions.
    // Validate before compact (its documented precondition), then discard all
    // dead original expression edges without changing resource/layout identities.
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(module)
    .map_err(|error| err(&format!("expanded IR validation: {error}")))?;
    naga::compact::compact(module, naga::compact::KeepUnused::Yes);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(body: &str) -> Module {
        let source = format!(
            "#version 450\nlayout(location=0) out vec4 color;\n{body}\nvoid main(){{color=vec4(float(probe()));}}"
        );
        let module = naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
                &source,
            )
            .unwrap();
        validate(&module);
        module
    }
    fn validate(module: &Module) {
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(module)
        .unwrap();
        let wgsl =
            naga::back::wgsl::write_string(module, &info, naga::back::wgsl::WriterFlags::empty())
                .unwrap();
        let restored = naga::front::wgsl::parse_str(&wgsl).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&restored)
        .unwrap();
    }
    fn probe(module: &Module) -> &Function {
        module
            .functions
            .iter()
            .map(|(_, f)| f)
            .find(|f| f.name.as_deref() == Some("probe"))
            .unwrap()
    }
    // Independent test-only scalar execution model. Emit caches are lexical:
    // a Store does not retroactively change an already-emitted Load snapshot.
    struct Machine<'ir> {
        module: &'ir Module,
        function: &'ir Function,
        locals: BTreeMap<Handle<LocalVariable>, i64>,
        counter_writes: Vec<i64>,
    }
    #[derive(Debug, PartialEq)]
    enum Flow {
        Next,
        Break,
        Continue,
        Return(i64),
    }
    impl Machine<'_> {
        fn value(&self, handle: Handle<E>, cache: &BTreeMap<Handle<E>, i64>) -> i64 {
            if let Some(value) = cache.get(&handle) {
                return *value;
            }
            match self.function.expressions[handle] {
                E::Literal(naga::Literal::I32(value)) => i64::from(value),
                E::Literal(naga::Literal::Bool(value)) => i64::from(value),
                E::Constant(c) => {
                    i64::from(global_i32(self.module, self.module.constants[c].init, 0).unwrap())
                }
                E::ZeroValue(_) => 0,
                E::Load { pointer: target } => {
                    self.locals[&pointer(self.function, target).unwrap()]
                }
                E::Unary {
                    op: naga::UnaryOperator::LogicalNot,
                    expr,
                } => i64::from(self.value(expr, cache) == 0),
                E::Binary { op, left, right } => {
                    let a = self.value(left, cache);
                    let b = self.value(right, cache);
                    match op {
                        naga::BinaryOperator::Add => a + b,
                        naga::BinaryOperator::Subtract => a - b,
                        naga::BinaryOperator::Less => i64::from(a < b),
                        naga::BinaryOperator::LessEqual => i64::from(a <= b),
                        naga::BinaryOperator::GreaterEqual => i64::from(a >= b),
                        _ => panic!("test arithmetic {op:?}"),
                    }
                }
                E::As { expr, .. } => self.value(expr, cache),
                ref expression => panic!("test expression {expression:?}"),
            }
        }
        fn block(&mut self, block: &Block, parent: &BTreeMap<Handle<E>, i64>) -> Flow {
            // A deliberate independent lexical snapshot; test state remains one
            // mutable set of locals across scopes, as in the authored program.
            let mut cache = parent.clone();
            for statement in block {
                let flow = match statement {
                    S::Emit(range) => {
                        for handle in range.clone() {
                            let value = self.value(handle, &cache);
                            cache.insert(handle, value);
                        }
                        Flow::Next
                    }
                    S::Store {
                        pointer: target,
                        value,
                    } => {
                        let local = pointer(self.function, *target).unwrap();
                        let value = self.value(*value, &cache);
                        self.locals.insert(local, value);
                        if self.function.local_variables[local].name.as_deref() == Some("i") {
                            self.counter_writes.push(value);
                        }
                        Flow::Next
                    }
                    S::Call {
                        function,
                        arguments,
                        result,
                    } => {
                        assert!(
                            arguments.is_empty(),
                            "this independent scalar control uses only no-argument helpers"
                        );
                        let function = &self.module.functions[*function];
                        let mut called = Machine {
                            module: self.module,
                            function,
                            locals: BTreeMap::new(),
                            counter_writes: Vec::new(),
                        };
                        for (local, variable) in function.local_variables.iter() {
                            let value = variable
                                .init
                                .map_or(0, |init| called.value(init, &BTreeMap::new()));
                            called.locals.insert(local, value);
                        }
                        let Flow::Return(value) = called.block(&function.body, &BTreeMap::new())
                        else {
                            panic!("helper result missing");
                        };
                        if let Some(result) = result {
                            cache.insert(*result, value);
                        }
                        Flow::Next
                    }
                    S::Block(inner) => self.block(inner, &cache),
                    S::If {
                        condition,
                        accept,
                        reject,
                    } => self.block(
                        if self.value(*condition, &cache) != 0 {
                            accept
                        } else {
                            reject
                        },
                        &cache,
                    ),
                    S::Loop {
                        body,
                        continuing,
                        break_if: None,
                    } => {
                        let mut result = Flow::Next;
                        let mut stopped = false;
                        for _ in 0..=MAX_GUARDED_ITERATIONS + 1 {
                            match self.block(body, &cache) {
                                Flow::Break => {
                                    stopped = true;
                                    break;
                                }
                                flow @ Flow::Return(_) => {
                                    result = flow;
                                    stopped = true;
                                    break;
                                }
                                Flow::Next | Flow::Continue => {}
                            }
                            assert_eq!(self.block(continuing, &cache), Flow::Next);
                        }
                        assert!(stopped, "test loop must stop within its guard");
                        result
                    }
                    S::Break => Flow::Break,
                    S::Continue => Flow::Continue,
                    S::Return { value: Some(value) } => Flow::Return(self.value(*value, &cache)),
                    other => panic!("test statement {other:?}"),
                };
                if flow != Flow::Next {
                    return flow;
                }
            }
            Flow::Next
        }
    }
    fn execute(module: &Module) -> (i64, Vec<i64>) {
        let function = probe(module);
        let mut machine = Machine {
            module,
            function,
            locals: BTreeMap::new(),
            counter_writes: Vec::new(),
        };
        for (local, variable) in function.local_variables.iter() {
            let value = variable
                .init
                .map_or(0, |init| machine.value(init, &BTreeMap::new()));
            machine.locals.insert(local, value);
        }
        let Flow::Return(value) = machine.block(&function.body, &BTreeMap::new()) else {
            panic!("missing result");
        };
        (value, machine.counter_writes)
    }
    #[test]
    fn canonical_counts_preserve_counter_final_value_order_and_emit_snapshots() {
        for (count, expected) in [(0, 0), (1, 1), (4, 10), (50, 1275)] {
            let mut module = parse(&format!(
                "int probe(){{int i=0;int sum=0;for(;i<{count};++i){{sum+=i;}}return sum+i;}}"
            ));
            let before = execute(&module);
            assert_eq!(
                before,
                (expected, (1..=count).map(i64::from).collect::<Vec<_>>())
            );
            assert!(lower(&mut module).unwrap());
            validate(&module);
            assert_eq!(execute(&module), before);
            let mut functions = BTreeSet::new();
            let mut loops = false;
            reachable(
                &module,
                &module.entry_points[0].function.body,
                &mut functions,
                &mut loops,
                0,
            )
            .unwrap();
            assert!(!loops);
        }
        let mut declared =
            parse("int probe(){int sum=0;for(int i=0;i<4;++i){int old=sum;sum=old+i;}return sum;}");
        assert!(lower(&mut declared).unwrap());
        validate(&declared);
        assert_eq!(execute(&declared).0, 6);
    }
    #[test]
    fn unsupported_induction_control_and_alias_fail_without_mutating_ir() {
        // Non-canonical loops with a return, nested loop or call cannot be guarded.
        for source in [
            "int probe(){for(int i=0;i<4;++i){if(i<2)return i;}return 0;}",
            "int probe(){int s=0;for(int i=0;i<4;++i){for(int j=0;j<2;++j){s+=i+j;}}return s;}",
            "void alias(inout int x){x+=1;} int probe(){for(int i=0;i<4;++i){alias(i);}return 0;}",
            "int bound(int n){int s=0;for(int i=0;i<n;++i){if(i<0)return 0;s+=i;}return s;} int probe(){return bound(4);}",
        ] {
            let mut module = parse(source);
            let before = format!("{module:?}");
            assert!(lower(&mut module).is_err(), "accepted {source}");
            assert_eq!(
                format!("{module:?}"),
                before,
                "failed lowering partially modified input"
            );
        }
    }
    #[test]
    fn dynamic_texture_free_loops_keep_their_semantics_under_an_iteration_guard() {
        // (source, value of the original program). Every loop is outside the
        // canonical profile but texture-, call- and nesting-free.
        for (source, expected) in [
            (
                "int probe(){int s=0;for(int i=0;i<51;++i){s+=i;}return s;}",
                1275,
            ),
            (
                "int probe(){int s=0;for(int i=0;i<=4;++i){s+=i;}return s;}",
                10,
            ),
            (
                "int probe(){int s=0;for(int i=0;i<4;++i){i+=1;s+=i;}return s;}",
                4,
            ),
            (
                "int probe(){int s=0;for(int i=0;i<4;++i){if(i<2)break;s+=i;}return s;}",
                0,
            ),
            (
                "int probe(){int s=0;for(int i=0;i<4;++i){if(i<2)continue;s+=i;}return s;}",
                5,
            ),
            (
                "int probe(){int n=4;int s=0;for(int i=1;i<=n;++i){s+=i;}return s;}",
                10,
            ),
        ] {
            let mut module = parse(source);
            let before = execute(&module).0;
            assert_eq!(before, expected, "{source}");
            assert!(lower(&mut module).unwrap(), "{source}");
            validate(&module);
            assert_eq!(execute(&module).0, expected, "{source}");
        }
        // A runaway count stops at the cap instead of hanging the device.
        let mut runaway = parse("int probe(){int s=0;for(int i=0;i<4;--i){s+=1;}return s;}");
        assert!(lower(&mut runaway).unwrap());
        validate(&runaway);
        assert_eq!(execute(&runaway).0, MAX_GUARDED_ITERATIONS as i64);
    }

    fn fragment(body: &str) -> Module {
        let source = format!(
            "#version 450\nlayout(binding=2) uniform texture2D tex;layout(binding=3) uniform sampler samp;layout(location=0) out vec4 color;layout(location=0) in float n;\n{body}"
        );
        naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
                &source,
            )
            .unwrap()
    }
    fn samples(function: &Function) -> Vec<naga::SampleLevel> {
        function
            .expressions
            .iter()
            .filter_map(|(_, expression)| match expression {
                E::ImageSample { level, .. } => Some(*level),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn dynamic_loops_reading_textures_sample_lod0_under_the_lower_cap() {
        // depthparallax shape: a data-dependent exit and a sample per step.
        let mut module = fragment(
            "void main(){vec2 uv=vec2(0.5);float d=texture(sampler2D(tex,samp),uv).r;float l=1.0;\
             for(float i=0.0;l>d&&i<n;i++){uv-=vec2(0.01);d=texture(sampler2D(tex,samp),uv).r;l-=0.05;}\
             color=vec4(d)+texture(sampler2D(tex,samp),uv);}",
        );
        assert!(lower(&mut module).unwrap());
        validate(&module);
        // Naga keeps the GLSL body in a function the entry point calls.
        let main = module
            .functions
            .iter()
            .map(|(_, function)| function)
            .find(|function| function.name.as_deref() == Some("main"))
            .unwrap();
        let levels = samples(main);
        // Only the in-loop sample loses its implicit derivative.
        assert_eq!(
            levels
                .iter()
                .filter(|level| matches!(level, naga::SampleLevel::Zero))
                .count(),
            1,
            "{levels:?}"
        );
        assert_eq!(
            levels
                .iter()
                .filter(|level| matches!(level, naga::SampleLevel::Auto))
                .count(),
            2,
            "{levels:?}"
        );
        let caps: Vec<_> = main
            .expressions
            .iter()
            .filter_map(|(_, expression)| match expression {
                E::Literal(naga::Literal::I32(value)) => Some(*value),
                _ => None,
            })
            .collect();
        assert!(
            caps.contains(&(MAX_GUARDED_TEXTURE_ITERATIONS as i32)),
            "{caps:?}"
        );
    }

    #[test]
    fn dynamic_loops_with_derivatives_bias_or_heavy_sampling_stay_refused() {
        for body in [
            "void main(){vec4 s=vec4(0);for(int i=0;i<int(n);++i){s+=dFdx(vec4(n));}color=s;}",
            "void main(){vec4 s=vec4(0);for(int i=0;i<int(n);++i){s+=texture(sampler2D(tex,samp),vec2(0.5),1.0);}color=s;}",
            // Three samples per step at the cap are 384 reads.
            "void main(){vec4 s=vec4(0);for(int i=0;i<int(n);++i){s+=texture(sampler2D(tex,samp),vec2(0.5))+texture(sampler2D(tex,samp),vec2(0.25))+texture(sampler2D(tex,samp),vec2(0.1));}color=s;}",
        ] {
            let mut module = fragment(body);
            let before = format!("{module:?}");
            let error = lower(&mut module).unwrap_err();
            assert!(error.starts_with("bounded canonical loop"), "{error}");
            assert_eq!(format!("{module:?}"), before);
        }
    }

    #[test]
    fn a_called_loop_is_expanded_once_and_its_reads_count_per_call() {
        // The shape of the stock `shine` effect: one gathering helper called for
        // every ray direction, up to 50 samples each.
        let gather = |calls: usize, samples: usize| {
            let sum = vec!["gather(vec2(0.1))"; calls].join("+");
            fragment(&format!(
                "vec4 gather(vec2 direction){{vec4 s=vec4(0);vec2 uv=vec2(0.5);float drop=float({samples}-1);\
                 direction=direction*n/drop;for(int i=0;i<{samples};++i){{\
                 vec4 read=texture(sampler2D(tex,samp),uv);uv-=direction;s+=read*(float(i)/drop);}}return s;}}\
                 void main(){{color={sum};}}"
            ))
        };
        let mut module = gather(5, 50);
        assert!(lower(&mut module).unwrap());
        validate(&module);
        let expanded: usize = module.functions.iter().map(|(_, f)| samples(f).len()).sum();
        assert_eq!(expanded, 50, "five calls share one expansion");

        let mut module = gather(6, 50);
        let before = format!("{module:?}");
        let error = lower(&mut module).unwrap_err();
        assert!(error.contains("256 texture reads"), "{error}");
        assert_eq!(format!("{module:?}"), before);
    }

    #[test]
    fn kept_loops_and_calls_add_up_to_the_work_of_one_invocation() {
        let kept = "for(int i=0;i<int(n);++i){s+=texture(sampler2D(tex,samp),vec2(float(i)));}";
        let sequence = |loops: usize| {
            fragment(&format!(
                "void main(){{vec4 s=vec4(0);{}color=s;}}",
                kept.repeat(loops)
            ))
        };
        let mut module = sequence(2);
        assert!(lower(&mut module).unwrap());
        validate(&module);
        let called =
            format!("vec4 g(){{vec4 s=vec4(0);{kept}return s;}}void main(){{color=g()+g()+g();}}");
        // Ten calls on each of nine levels: 10^8 reads without any loop.
        let mut tree = String::from("vec4 f0(){return texture(sampler2D(tex,samp),vec2(n));}");
        for level in 1..9 {
            let sum = vec![format!("f{}()", level - 1); 10].join("+");
            tree += &format!("vec4 f{level}(){{return {sum};}}");
        }
        tree += "void main(){color=f8();}";
        for mut module in [
            sequence(3),
            sequence(200),
            fragment(&called),
            fragment(&tree),
        ] {
            let before = format!("{module:?}");
            let error = lower(&mut module).unwrap_err();
            assert!(error.contains("one invocation exceeds"), "{error}");
            assert_eq!(format!("{module:?}"), before);
        }
    }

    #[test]
    fn zero_one_two_trip_helper_results_have_fresh_emit_scopes_and_roundtrip() {
        fn collect(block: &Block, results: &mut Vec<Handle<E>>) {
            for statement in block {
                match statement {
                    S::Call {
                        result: Some(result),
                        ..
                    } => results.push(*result),
                    S::Block(inner) => collect(inner, results),
                    S::If { accept, reject, .. } => {
                        collect(accept, results);
                        collect(reject, results);
                    }
                    _ => {}
                }
            }
        }
        for count in [0, 1, 2] {
            let mut module = parse(&format!(
                "int one(){{return 1;}} int probe(){{int sum=0;for(int i=0;i<{count};++i){{int next=one();sum+=next;}}return sum;}}"
            ));
            let handle = module
                .functions
                .iter()
                .find(|(_, f)| f.name.as_deref() == Some("probe"))
                .unwrap()
                .0;
            let special = module.functions[handle]
                .expressions
                .iter()
                .find_map(|(h, e)| matches!(e, E::CallResult(_)).then_some(h))
                .unwrap();
            module.functions[handle]
                .named_expressions
                .insert(special, "named_iteration_result".into());
            validate(&module);
            let expected = (
                count as i64,
                (1..=count).map(|n| n as i64).collect::<Vec<_>>(),
            );
            assert_eq!(execute(&module), expected);
            assert!(lower(&mut module).unwrap());
            // This runs the entire post-lowering Naga validator and WGSL writer,
            // reparse and validator, not merely a no-Loop structural assertion.
            validate(&module);
            assert_eq!(
                execute(&module),
                expected,
                "literal scalar result must remain0/1/2"
            );
            let function = probe(&module);
            let mut calls = Vec::new();
            collect(&function.body, &mut calls);
            assert_eq!(calls.len(), count);
            assert_eq!(
                calls.iter().copied().collect::<BTreeSet<_>>().len(),
                count,
                "every CallResult has exactly one producing call"
            );
            assert_eq!(
                function
                    .expressions
                    .iter()
                    .filter(|(_, e)| matches!(e, E::CallResult(_)))
                    .count(),
                count,
                "no orphan old special result remains even for zero trips"
            );
            assert!(
                !function
                    .named_expressions
                    .values()
                    .any(|name| name == "named_iteration_result"),
                "old sibling-scope bake name cannot survive"
            );
        }
    }
}
