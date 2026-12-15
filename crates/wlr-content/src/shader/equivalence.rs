//! Proves that a supplied shader computes what a reference shader computes.
//!
//! Both programs are specialized by their combos, their stages are executed
//! symbolically and the vertex outputs are substituted into the fragment
//! inputs. The result is one expression per component of the clip position and
//! of the fragment color. Comments, formatting, helper functions, inactive
//! branches and the packing of varyings leave no trace in those expressions, so
//! a refactored shader still matches and a changed computation does not.
//!
//! The answer is one-sided: equal expressions mean equal outputs, while a
//! construct outside the executed subset is reported as a difference.

use std::collections::{BTreeMap, HashMap};

use naga::{
    AddressSpace, BinaryOperator, Binding, Block, BuiltIn, Expression, Function, GlobalVariable,
    Handle, Interpolation, Literal, LocalVariable, MathFunction, Module, SampleLevel, ScalarKind,
    Statement, Type, TypeInner, UnaryOperator,
};

use super::{
    compiler, frontend,
    model::{CompilerRoute, PipelineInput, SourceProgram, SpikeError, Stage},
};

const MAX_NODES: usize = 1 << 16;
const MAX_EDGES: usize = 1 << 20;
const MAX_STEPS: usize = 1 << 18;
const MAX_CALL_DEPTH: usize = 32;
const MAX_COMPONENTS: usize = 4096;

fn unproven(detail: impl Into<String>) -> SpikeError {
    SpikeError::new("equivalence", "unproven", detail)
}

/// Succeeds only when both programs compute the same position and color.
///
/// # Errors
/// Names the first differing output, or the reason the proof was not possible.
pub(super) fn compare(
    supplied: &SourceProgram,
    reference: &SourceProgram,
) -> Result<(), SpikeError> {
    let mut graph = Graph::default();
    let reference = outputs(reference, &mut graph)?;
    let supplied = outputs(supplied, &mut graph)?;
    for (index, (supplied, reference)) in supplied.iter().zip(&reference).enumerate() {
        if supplied != reference {
            let (output, component) = if index < 4 {
                ("position", index)
            } else {
                ("color", index - 4)
            };
            return Err(SpikeError::new(
                "equivalence",
                "different_output",
                format!("{output}.{}", ["x", "y", "z", "w"][component]),
            ));
        }
    }
    Ok(())
}

type Id = u32;

/// A scalar expression. Equal expressions of one graph have equal ids.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    /// Bits of an f32 other than negative zero.
    Float(u32),
    Int(i64),
    Bool(bool),
    Input(String, u32),
    /// Flattened sum with sorted terms; at most one literal.
    Sum(Vec<Id>),
    /// Flattened product with sorted factors; at most one literal.
    Product(Vec<Id>),
    Apply(String, Vec<Id>),
}

#[derive(Default)]
struct Graph {
    ids: HashMap<Node, Id>,
    nodes: Vec<Node>,
    edges: usize,
}

impl Graph {
    fn add(&mut self, node: Node) -> Result<Id, SpikeError> {
        if let Some(&id) = self.ids.get(&node) {
            return Ok(id);
        }
        if let Node::Sum(children) | Node::Product(children) | Node::Apply(_, children) = &node {
            self.edges += children.len();
        }
        if self.nodes.len() >= MAX_NODES || self.edges > MAX_EDGES {
            return Err(unproven("expression limit"));
        }
        let id = Id::try_from(self.nodes.len()).expect("node count is bounded by MAX_NODES");
        self.nodes.push(node.clone());
        self.ids.insert(node, id);
        Ok(id)
    }

    fn node(&self, id: Id) -> &Node {
        &self.nodes[id as usize]
    }

    fn float(&mut self, value: f32) -> Result<Id, SpikeError> {
        // -0.0 + 0.0 is +0.0: one zero keeps both spellings equal.
        self.add(Node::Float((value + 0.0).to_bits()))
    }

    fn apply(&mut self, name: impl Into<String>, arguments: Vec<Id>) -> Result<Id, SpikeError> {
        self.add(Node::Apply(name.into(), arguments))
    }

    fn sum(&mut self, terms: &[Id]) -> Result<Id, SpikeError> {
        let (mut float, mut int) = (0.0_f32, 0_i64);
        let mut rest = Vec::new();
        for &term in terms {
            let flat = match self.node(term) {
                Node::Sum(inner) => inner.clone(),
                _ => vec![term],
            };
            for id in flat {
                match self.node(id) {
                    Node::Float(bits) => float += f32::from_bits(*bits),
                    Node::Int(value) => int = int.wrapping_add(*value),
                    _ => rest.push(id),
                }
            }
        }
        self.charge(rest.len())?;
        self.flat(float, 0.0, int, 0, rest, Node::Sum)
    }

    fn product(&mut self, factors: &[Id]) -> Result<Id, SpikeError> {
        let (mut float, mut int) = (1.0_f32, 1_i64);
        let mut rest = Vec::new();
        for &factor in factors {
            let flat = match self.node(factor) {
                Node::Product(inner) => inner.clone(),
                _ => vec![factor],
            };
            for id in flat {
                match self.node(id) {
                    Node::Float(bits) => float *= f32::from_bits(*bits),
                    Node::Int(value) => int = int.wrapping_mul(*value),
                    _ => rest.push(id),
                }
            }
        }
        if float == 0.0 {
            return self.float(0.0);
        }
        if int == 0 {
            return self.add(Node::Int(0));
        }
        self.charge(rest.len())?;
        self.flat(float, 1.0, int, 1, rest, Node::Product)
    }

    fn charge(&mut self, edges: usize) -> Result<(), SpikeError> {
        self.edges += edges;
        if self.edges > MAX_EDGES {
            return Err(unproven("expression limit"));
        }
        Ok(())
    }

    /// Finishes a sum or product. Operands of one operation share a scalar
    /// kind, so only one of the two literal accumulators can be used.
    fn flat(
        &mut self,
        float: f32,
        float_unit: f32,
        int: i64,
        int_unit: i64,
        mut rest: Vec<Id>,
        node: fn(Vec<Id>) -> Node,
    ) -> Result<Id, SpikeError> {
        if int != int_unit {
            rest.push(self.add(Node::Int(int))?);
        } else if float != float_unit {
            rest.push(self.float(float)?);
        } else if rest.is_empty() {
            // Both literals are units: the operand kind is not observable here,
            // because literal integers are folded before they get this far.
            return self.float(float_unit);
        }
        if let [only] = rest[..] {
            return Ok(only);
        }
        rest.sort_unstable();
        self.add(node(rest))
    }

    fn negate(&mut self, value: Id) -> Result<Id, SpikeError> {
        match self.node(value).clone() {
            Node::Int(literal) => self.add(Node::Int(literal.wrapping_neg())),
            Node::Float(bits) => self.float(-f32::from_bits(bits)),
            Node::Apply(name, inner) if name == "negate" => Ok(inner[0]),
            Node::Sum(terms) => {
                let terms = terms
                    .into_iter()
                    .map(|term| self.negate(term))
                    .collect::<Result<Vec<_>, _>>()?;
                self.sum(&terms)
            }
            Node::Product(mut factors) => {
                let literal = factors
                    .iter()
                    .position(|&id| matches!(self.node(id), Node::Float(_) | Node::Int(_)));
                if let Some(index) = literal {
                    factors[index] = self.negate(factors[index])?;
                    self.product(&factors)
                } else if let Some(index) = factors.iter().position(
                    |&id| matches!(self.node(id), Node::Apply(name, _) if name == "negate"),
                ) {
                    factors[index] = self.negate(factors[index])?;
                    self.product(&factors)
                } else {
                    self.apply("negate", vec![value])
                }
            }
            _ => self.apply("negate", vec![value]),
        }
    }

    /// A vertex output read by the fragment stage.
    fn interpolated(&mut self, value: Id) -> Result<Id, SpikeError> {
        match self.node(value) {
            Node::Float(_) | Node::Int(_) | Node::Bool(_) => Ok(value),
            _ => self.apply("interpolate", vec![value]),
        }
    }

    fn select(&mut self, condition: Id, accept: Id, reject: Id) -> Result<Id, SpikeError> {
        if accept == reject {
            return Ok(accept);
        }
        match self.node(condition) {
            Node::Bool(true) => Ok(accept),
            Node::Bool(false) => Ok(reject),
            _ => self.apply("select", vec![condition, accept, reject]),
        }
    }

    fn binary(&mut self, op: BinaryOperator, left: Id, right: Id) -> Result<Id, SpikeError> {
        use BinaryOperator as Op;
        match op {
            Op::Add => {
                if let (Node::Int(a), Node::Int(b)) = (self.node(left), self.node(right)) {
                    let sum = a.wrapping_add(*b);
                    return self.add(Node::Int(sum));
                }
                return self.sum(&[left, right]);
            }
            Op::Subtract => {
                let right = self.negate(right)?;
                return self.binary(Op::Add, left, right);
            }
            Op::Multiply => {
                if let (Node::Int(a), Node::Int(b)) = (self.node(left), self.node(right)) {
                    let product = a.wrapping_mul(*b);
                    return self.add(Node::Int(product));
                }
                return self.product(&[left, right]);
            }
            _ => {}
        }
        let ordering = match (self.node(left), self.node(right)) {
            (Node::Int(a), Node::Int(b)) => Some(a.cmp(b)),
            (Node::Bool(a), Node::Bool(b)) => Some(a.cmp(b)),
            (Node::Float(a), Node::Float(b)) => f32::from_bits(*a).partial_cmp(&f32::from_bits(*b)),
            _ => None,
        };
        let known = match op {
            Op::Equal => ordering.map(std::cmp::Ordering::is_eq),
            Op::NotEqual => ordering.map(std::cmp::Ordering::is_ne),
            Op::Less => ordering.map(std::cmp::Ordering::is_lt),
            Op::LessEqual => ordering.map(std::cmp::Ordering::is_le),
            Op::Greater => ordering.map(std::cmp::Ordering::is_gt),
            Op::GreaterEqual => ordering.map(std::cmp::Ordering::is_ge),
            Op::LogicalAnd => match (self.node(left), self.node(right)) {
                (Node::Bool(false), _) | (_, Node::Bool(false)) => Some(false),
                (Node::Bool(true), _) => return Ok(right),
                (_, Node::Bool(true)) => return Ok(left),
                _ => None,
            },
            Op::LogicalOr => match (self.node(left), self.node(right)) {
                (Node::Bool(true), _) | (_, Node::Bool(true)) => Some(true),
                (Node::Bool(false), _) => return Ok(right),
                (_, Node::Bool(false)) => return Ok(left),
                _ => None,
            },
            _ => None,
        };
        if let Some(value) = known {
            return self.add(Node::Bool(value));
        }
        self.apply(format!("{op:?}"), vec![left, right])
    }
}

#[derive(Clone)]
enum Value {
    Scalar(Id),
    /// Vector components, matrix columns, array elements or struct members.
    Composite(Vec<Value>),
    Pointer(Place),
    Texture(u32),
    Sampler(u32),
}

#[derive(Clone)]
struct Place {
    root: Root,
    path: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Root {
    Global(Handle<GlobalVariable>),
    Local {
        frame: usize,
        variable: Handle<LocalVariable>,
    },
}

#[derive(Clone, Default)]
struct Memory {
    globals: BTreeMap<Handle<GlobalVariable>, Value>,
    frames: Vec<BTreeMap<Handle<LocalVariable>, Value>>,
}

impl Memory {
    fn at(&mut self, place: &Place) -> Result<&mut Value, SpikeError> {
        let root = match place.root {
            Root::Global(global) => self.globals.get_mut(&global),
            Root::Local { frame, variable } => self
                .frames
                .get_mut(frame)
                .and_then(|frame| frame.get_mut(&variable)),
        };
        let mut value = root.ok_or_else(|| unproven("variable outside its scope"))?;
        for &index in &place.path {
            value = match value {
                Value::Composite(members) => members.get_mut(index),
                _ => None,
            }
            .ok_or_else(|| unproven("member outside its variable"))?;
        }
        Ok(value)
    }
}

enum Flow {
    Next,
    Return(Option<Value>),
}

struct Frame<'m> {
    function: &'m Function,
    arguments: Vec<Value>,
    values: HashMap<Handle<Expression>, Value>,
    index: usize,
}

struct Machine<'m, 'g> {
    module: &'m Module,
    graph: &'g mut Graph,
    memory: Memory,
    steps: usize,
}

/// Position, then fragment color.
fn outputs(source: &SourceProgram, graph: &mut Graph) -> Result<[Id; 8], SpikeError> {
    let input = frontend::prepare(source)?;
    let vertex = run_stage(&input, Stage::Vertex, graph, &BTreeMap::new())?;
    let mut varyings = BTreeMap::new();
    for (slot, value) in &vertex {
        if let Slot::Location(location) = slot {
            varyings.insert(*location, map(value, &mut |id| graph.interpolated(id))?);
        }
    }
    let fragment = run_stage(&input, Stage::Fragment, graph, &varyings)?;
    let position = vertex.get(&Slot::Position);
    let color = fragment.get(&Slot::Location(0));
    let mut result = Vec::with_capacity(8);
    for value in [position, color] {
        let components = value
            .ok_or_else(|| unproven("missing stage output"))
            .and_then(scalars)?;
        if components.len() != 4 {
            return Err(unproven("stage output is not a vec4"));
        }
        result.extend(components);
    }
    Ok(result
        .try_into()
        .expect("two outputs of four components were collected"))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Position,
    Location(u32),
}

fn run_stage(
    input: &PipelineInput,
    stage: Stage,
    graph: &mut Graph,
    varyings: &BTreeMap<u32, Value>,
) -> Result<BTreeMap<Slot, Value>, SpikeError> {
    let source = match stage {
        Stage::Vertex => &input.vertex,
        Stage::Fragment => &input.fragment,
    };
    let (module, _) = compiler::parse_and_validate(source, stage, CompilerRoute::NagaGlsl)?;
    let [entry] = &module.entry_points[..] else {
        return Err(unproven("more than one entry point"));
    };
    let mut machine = Machine {
        module: &module,
        graph,
        memory: Memory::default(),
        steps: 0,
    };
    for (handle, global) in module.global_variables.iter() {
        let value = machine.global(global, input, stage)?;
        machine.memory.globals.insert(handle, value);
    }
    let mut arguments = Vec::new();
    for argument in &entry.function.arguments {
        arguments.push(machine.stage_input(
            argument.ty,
            argument.binding.as_ref(),
            &|location| match stage {
                Stage::Vertex => None,
                Stage::Fragment => varyings.get(&location).cloned(),
            },
            input,
        )?);
    }
    let returned = machine
        .call(&entry.function, arguments)?
        .ok_or_else(|| unproven("entry point returns nothing"))?;
    let result = entry
        .function
        .result
        .as_ref()
        .ok_or_else(|| unproven("entry point returns nothing"))?;
    let mut slots = BTreeMap::new();
    let mut record = |binding: Option<&Binding>, value: Value| {
        match binding {
            Some(Binding::BuiltIn(BuiltIn::Position { .. })) => {
                slots.insert(Slot::Position, value);
            }
            Some(Binding::Location { location, .. }) => {
                slots.insert(Slot::Location(*location), value);
            }
            _ => return Err(unproven("unknown stage output")),
        }
        Ok(())
    };
    match (&module.types[result.ty].inner, returned) {
        (TypeInner::Struct { members, .. }, Value::Composite(values)) => {
            for (member, value) in members.iter().zip(values) {
                record(member.binding.as_ref(), value)?;
            }
        }
        (_, value) => record(result.binding.as_ref(), value)?,
    }
    Ok(slots)
}

fn map(
    value: &Value,
    apply: &mut impl FnMut(Id) -> Result<Id, SpikeError>,
) -> Result<Value, SpikeError> {
    match value {
        Value::Scalar(id) => apply(*id).map(Value::Scalar),
        Value::Composite(members) => members
            .iter()
            .map(|member| map(member, apply))
            .collect::<Result<_, _>>()
            .map(Value::Composite),
        _ => Err(unproven("resource used as a number")),
    }
}

fn scalar(value: &Value) -> Result<Id, SpikeError> {
    match value {
        Value::Scalar(id) => Ok(*id),
        _ => Err(unproven("expected a scalar")),
    }
}

/// Components of a scalar or vector.
fn scalars(value: &Value) -> Result<Vec<Id>, SpikeError> {
    match value {
        Value::Composite(members) => members.iter().map(scalar).collect(),
        _ => scalar(value).map(|id| vec![id]),
    }
}

fn vector(ids: Vec<Id>) -> Value {
    Value::Composite(ids.into_iter().map(Value::Scalar).collect())
}

/// Columns of a matrix; None for a scalar or vector.
fn columns(value: &Value) -> Option<Result<Vec<Vec<Id>>, SpikeError>> {
    match value {
        Value::Composite(members) if matches!(members.first(), Some(Value::Composite(_))) => {
            Some(members.iter().map(scalars).collect())
        }
        _ => None,
    }
}

impl<'m> Machine<'m, '_> {
    fn step(&mut self) -> Result<(), SpikeError> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(unproven("execution limit"));
        }
        Ok(())
    }

    /// Builds a value of type `ty`, asking `leaf` for each scalar in order.
    fn build(
        &mut self,
        ty: Handle<Type>,
        count: &mut usize,
        leaf: &mut impl FnMut(&mut Graph, ScalarKind, u32) -> Result<Id, SpikeError>,
    ) -> Result<Value, SpikeError> {
        let mut next = |graph: &mut Graph, kind| {
            if *count >= MAX_COMPONENTS {
                return Err(unproven("variable size limit"));
            }
            let index = u32::try_from(*count).expect("bounded by MAX_COMPONENTS");
            *count += 1;
            leaf(graph, kind, index).map(Value::Scalar)
        };
        match &self.module.types[ty].inner {
            TypeInner::Scalar(scalar) => next(self.graph, scalar.kind),
            TypeInner::Vector { size, scalar } => (0..*size as usize)
                .map(|_| next(self.graph, scalar.kind))
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            TypeInner::Matrix {
                columns,
                rows,
                scalar,
            } => (0..*columns as usize)
                .map(|_| {
                    (0..*rows as usize)
                        .map(|_| next(self.graph, scalar.kind))
                        .collect::<Result<_, _>>()
                        .map(Value::Composite)
                })
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            TypeInner::Array {
                base,
                size: naga::ArraySize::Constant(length),
                ..
            } => {
                let (base, length) = (*base, length.get() as usize);
                if length > MAX_COMPONENTS {
                    return Err(unproven("variable size limit"));
                }
                (0..length)
                    .map(|_| self.build(base, count, leaf))
                    .collect::<Result<_, _>>()
                    .map(Value::Composite)
            }
            TypeInner::Struct { members, .. } => members
                .iter()
                .map(|member| self.build(member.ty, count, leaf))
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            _ => Err(unproven("unsupported type")),
        }
    }

    /// WGSL zero-initializes a variable that has no initializer.
    fn zero(&mut self, ty: Handle<Type>) -> Result<Value, SpikeError> {
        self.build(ty, &mut 0, &mut |graph, kind, _| match kind {
            ScalarKind::Float => graph.float(0.0),
            ScalarKind::Bool => graph.add(Node::Bool(false)),
            _ => graph.add(Node::Int(0)),
        })
    }

    fn named(&mut self, ty: Handle<Type>, name: &str) -> Result<Value, SpikeError> {
        self.build(ty, &mut 0, &mut |graph, _, index| {
            graph.add(Node::Input(name.to_owned(), index))
        })
    }

    fn global(
        &mut self,
        global: &GlobalVariable,
        input: &PipelineInput,
        stage: Stage,
    ) -> Result<Value, SpikeError> {
        match global.space {
            AddressSpace::Private => match global.init {
                Some(init) => self.constant(init),
                None => self.zero(global.ty),
            },
            AddressSpace::Uniform => {
                let TypeInner::Struct { members, .. } = &self.module.types[global.ty].inner else {
                    return Err(unproven("uniform outside a block"));
                };
                let block = input
                    .uniform_blocks
                    .iter()
                    .find(|block| block.stage == stage);
                let mut values = Vec::with_capacity(members.len());
                for member in members {
                    let name = member.name.as_deref().unwrap_or_default();
                    let field = block
                        .and_then(|block| block.fields.iter().find(|field| field.name == name))
                        .ok_or_else(|| unproven(format!("unknown uniform {name}")))?;
                    // The material key and the default decide which value the
                    // uniform receives, so they are part of its identity.
                    let identity = format!("uniform {name} {:?} {:?}", field.material, field.value);
                    values.push(self.named(member.ty, &identity)?);
                }
                Ok(Value::Composite(values))
            }
            AddressSpace::Handle => {
                let binding = global
                    .binding
                    .as_ref()
                    .ok_or_else(|| unproven("resource without a binding"))?
                    .binding;
                let sampler = matches!(
                    self.module.types[global.ty].inner,
                    TypeInner::Sampler { .. }
                );
                input
                    .samplers
                    .iter()
                    .find_map(|slot| {
                        if sampler && slot.sampler_binding == binding {
                            Some(Value::Sampler(slot.slot))
                        } else if !sampler && slot.texture_binding == binding {
                            Some(Value::Texture(slot.slot))
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| unproven("unknown resource"))
            }
            _ => Err(unproven("unsupported variable")),
        }
    }

    fn stage_input(
        &mut self,
        ty: Handle<Type>,
        binding: Option<&Binding>,
        linked: &dyn Fn(u32) -> Option<Value>,
        input: &PipelineInput,
    ) -> Result<Value, SpikeError> {
        match binding {
            Some(Binding::Location {
                location,
                interpolation,
                ..
            }) => {
                if let Some(value) = linked(*location) {
                    if !matches!(interpolation, None | Some(Interpolation::Perspective)) {
                        return Err(unproven("unsupported interpolation"));
                    }
                    // A narrower fragment input reads the leading components.
                    let width = match &self.module.types[ty].inner {
                        TypeInner::Vector { size, .. } => Some(*size as usize),
                        TypeInner::Scalar(_) => None,
                        _ => return Err(unproven("unsupported varying type")),
                    };
                    let mut components = scalars(&value)?;
                    return match width {
                        Some(width) if width <= components.len() => {
                            components.truncate(width);
                            Ok(vector(components))
                        }
                        None => Ok(Value::Scalar(components[0])),
                        Some(_) => Err(unproven("varying wider than its producer")),
                    };
                }
                let attribute = input
                    .attributes
                    .iter()
                    .find(|attribute| attribute.location == *location)
                    .ok_or_else(|| unproven("unknown stage input"))?;
                self.named(ty, &format!("attribute {}", attribute.name))
            }
            Some(Binding::BuiltIn(builtin)) => self.named(ty, &format!("builtin {builtin:?}")),
            None => {
                let TypeInner::Struct { members, .. } = &self.module.types[ty].inner else {
                    return Err(unproven("stage input without a binding"));
                };
                members
                    .iter()
                    .map(|member| {
                        self.stage_input(member.ty, member.binding.as_ref(), linked, input)
                    })
                    .collect::<Result<_, _>>()
                    .map(Value::Composite)
            }
        }
    }

    fn literal(&mut self, literal: Literal) -> Result<Value, SpikeError> {
        match literal {
            Literal::F32(value) => self.graph.float(value),
            Literal::I32(value) => self.graph.add(Node::Int(value.into())),
            Literal::U32(value) => self.graph.add(Node::Int(value.into())),
            Literal::Bool(value) => self.graph.add(Node::Bool(value)),
            _ => Err(unproven("unsupported literal")),
        }
        .map(Value::Scalar)
    }

    fn constant(&mut self, handle: Handle<Expression>) -> Result<Value, SpikeError> {
        self.step()?;
        match &self.module.global_expressions[handle] {
            Expression::Literal(literal) => self.literal(*literal),
            Expression::Constant(constant) => self.constant(self.module.constants[*constant].init),
            Expression::ZeroValue(ty) => self.zero(*ty),
            Expression::Compose { ty, components } => {
                let values = components
                    .iter()
                    .map(|&component| self.constant(component))
                    .collect::<Result<_, _>>()?;
                self.compose(*ty, values)
            }
            Expression::Splat { size, value } => {
                let value = self.constant(*value)?;
                Ok(Value::Composite(vec![value; *size as usize]))
            }
            _ => Err(unproven("unsupported constant")),
        }
    }

    /// Vector composition accepts vector parts; other types take one value per member.
    fn compose(&self, ty: Handle<Type>, values: Vec<Value>) -> Result<Value, SpikeError> {
        if matches!(self.module.types[ty].inner, TypeInner::Vector { .. }) {
            let mut components = Vec::new();
            for value in &values {
                components.extend(scalars(value)?);
            }
            return Ok(vector(components));
        }
        Ok(Value::Composite(values))
    }

    fn call(
        &mut self,
        function: &'m Function,
        arguments: Vec<Value>,
    ) -> Result<Option<Value>, SpikeError> {
        let index = self.memory.frames.len();
        if index >= MAX_CALL_DEPTH {
            return Err(unproven("call depth"));
        }
        self.memory.frames.push(BTreeMap::new());
        let mut frame = Frame {
            function,
            arguments,
            values: HashMap::new(),
            index,
        };
        for (variable, local) in function.local_variables.iter() {
            let value = match local.init {
                Some(init) => self.value(&mut frame, init)?,
                None => self.zero(local.ty)?,
            };
            self.memory.frames[index].insert(variable, value);
        }
        let flow = self.block(&mut frame, &function.body)?;
        self.memory.frames.pop();
        Ok(match flow {
            Flow::Next => None,
            Flow::Return(value) => value,
        })
    }

    fn block(&mut self, frame: &mut Frame<'m>, block: &'m Block) -> Result<Flow, SpikeError> {
        for statement in block {
            self.step()?;
            match statement {
                Statement::Emit(range) => {
                    for handle in range.clone() {
                        // Loads observe memory at the point of emission.
                        let value = self.evaluate(frame, handle)?;
                        frame.values.insert(handle, value);
                    }
                }
                Statement::Block(inner) => {
                    if let flow @ Flow::Return(_) = self.block(frame, inner)? {
                        return Ok(flow);
                    }
                }
                Statement::If {
                    condition,
                    accept,
                    reject,
                } => {
                    let condition = scalar(&self.value(frame, *condition)?)?;
                    let flow = match self.graph.node(condition) {
                        Node::Bool(true) => self.block(frame, accept)?,
                        Node::Bool(false) => self.block(frame, reject)?,
                        _ => self.branch(frame, condition, accept, reject)?,
                    };
                    if let Flow::Return(_) = flow {
                        return Ok(flow);
                    }
                }
                Statement::Return { value } => {
                    let value = value.map(|value| self.value(frame, value)).transpose()?;
                    return Ok(Flow::Return(value));
                }
                Statement::Store { pointer, value } => {
                    let value = self.value(frame, *value)?;
                    let Value::Pointer(place) = self.value(frame, *pointer)? else {
                        return Err(unproven("store outside a variable"));
                    };
                    *self.memory.at(&place)? = value;
                }
                Statement::Call {
                    function,
                    arguments,
                    result,
                } => {
                    let arguments = arguments
                        .iter()
                        .map(|&argument| self.value(frame, argument))
                        .collect::<Result<_, _>>()?;
                    let returned = self.call(&self.module.functions[*function], arguments)?;
                    if let Some(result) = result {
                        let value = returned.ok_or_else(|| unproven("function returns nothing"))?;
                        frame.values.insert(*result, value);
                    }
                }
                _ => return Err(unproven("unsupported statement")),
            }
        }
        Ok(Flow::Next)
    }

    /// Executes both sides of a data-dependent branch and selects every result.
    fn branch(
        &mut self,
        frame: &mut Frame<'m>,
        condition: Id,
        accept: &'m Block,
        reject: &'m Block,
    ) -> Result<Flow, SpikeError> {
        let before = self.memory.clone();
        let accepted = self.block(frame, accept)?;
        let accepted_memory = std::mem::replace(&mut self.memory, before);
        let rejected = self.block(frame, reject)?;
        let flow = match (accepted, rejected) {
            (Flow::Next, Flow::Next) => Flow::Next,
            (Flow::Return(None), Flow::Return(None)) => Flow::Return(None),
            (Flow::Return(Some(accept)), Flow::Return(Some(reject))) => {
                Flow::Return(Some(self.merge(condition, &accept, &reject)?))
            }
            _ => return Err(unproven("early return in a data-dependent branch")),
        };
        let mut merged = std::mem::take(&mut self.memory);
        for (handle, value) in &mut merged.globals {
            *value = self.merge(condition, &accepted_memory.globals[handle], value)?;
        }
        for (frame, accepted) in merged.frames.iter_mut().zip(&accepted_memory.frames) {
            for (handle, value) in frame {
                *value = self.merge(condition, &accepted[handle], value)?;
            }
        }
        self.memory = merged;
        Ok(flow)
    }

    fn merge(
        &mut self,
        condition: Id,
        accept: &Value,
        reject: &Value,
    ) -> Result<Value, SpikeError> {
        match (accept, reject) {
            (Value::Scalar(accept), Value::Scalar(reject)) => self
                .graph
                .select(condition, *accept, *reject)
                .map(Value::Scalar),
            (Value::Composite(accept), Value::Composite(reject))
                if accept.len() == reject.len() =>
            {
                accept
                    .iter()
                    .zip(reject)
                    .map(|(accept, reject)| self.merge(condition, accept, reject))
                    .collect::<Result<_, _>>()
                    .map(Value::Composite)
            }
            (Value::Texture(accept), Value::Texture(reject)) if accept == reject => {
                Ok(Value::Texture(*accept))
            }
            (Value::Sampler(accept), Value::Sampler(reject)) if accept == reject => {
                Ok(Value::Sampler(*accept))
            }
            _ => Err(unproven("data-dependent resource")),
        }
    }

    fn value(
        &mut self,
        frame: &mut Frame<'m>,
        handle: Handle<Expression>,
    ) -> Result<Value, SpikeError> {
        if let Some(value) = frame.values.get(&handle) {
            return Ok(value.clone());
        }
        if matches!(frame.function.expressions[handle], Expression::Load { .. }) {
            return Err(unproven("load outside its emission"));
        }
        self.evaluate(frame, handle)
    }

    fn evaluate(
        &mut self,
        frame: &mut Frame<'m>,
        handle: Handle<Expression>,
    ) -> Result<Value, SpikeError> {
        self.step()?;
        match &frame.function.expressions[handle] {
            Expression::Literal(literal) => self.literal(*literal),
            Expression::Constant(constant) => self.constant(self.module.constants[*constant].init),
            Expression::ZeroValue(ty) => self.zero(*ty),
            Expression::Compose { ty, components } => {
                let values = components
                    .iter()
                    .map(|&component| self.value(frame, component))
                    .collect::<Result<_, _>>()?;
                self.compose(*ty, values)
            }
            Expression::Splat { size, value } => {
                let value = self.value(frame, *value)?;
                Ok(Value::Composite(vec![value; *size as usize]))
            }
            Expression::Swizzle {
                size,
                vector: base,
                pattern,
            } => {
                let base = scalars(&self.value(frame, *base)?)?;
                Ok(vector(
                    pattern[..*size as usize]
                        .iter()
                        .map(|component| base[*component as usize])
                        .collect(),
                ))
            }
            Expression::Access { base, index } => {
                let index = scalar(&self.value(frame, *index)?)?;
                let Node::Int(index) = *self.graph.node(index) else {
                    return Err(unproven("data-dependent index"));
                };
                let index =
                    usize::try_from(index).map_err(|_| unproven("member outside its variable"))?;
                let base = self.value(frame, *base)?;
                self.member(base, index)
            }
            Expression::AccessIndex { base, index } => {
                let base = self.value(frame, *base)?;
                self.member(base, *index as usize)
            }
            Expression::FunctionArgument(index) => frame
                .arguments
                .get(*index as usize)
                .cloned()
                .ok_or_else(|| unproven("missing argument")),
            Expression::GlobalVariable(global) => {
                let value = &self.memory.globals[global];
                Ok(match value {
                    Value::Texture(_) | Value::Sampler(_) => value.clone(),
                    _ => Value::Pointer(Place {
                        root: Root::Global(*global),
                        path: Vec::new(),
                    }),
                })
            }
            Expression::LocalVariable(variable) => Ok(Value::Pointer(Place {
                root: Root::Local {
                    frame: frame.index,
                    variable: *variable,
                },
                path: Vec::new(),
            })),
            Expression::Load { pointer } => {
                let Value::Pointer(place) = self.value(frame, *pointer)? else {
                    return Err(unproven("load outside a variable"));
                };
                Ok(self.memory.at(&place)?.clone())
            }
            Expression::ImageSample {
                image,
                sampler,
                gather: None,
                coordinate,
                array_index: None,
                offset: None,
                level,
                depth_ref: None,
                clamp_to_edge: false,
            } => {
                let Value::Texture(image) = self.value(frame, *image)? else {
                    return Err(unproven("sampled value is not a texture"));
                };
                let Value::Sampler(sampler) = self.value(frame, *sampler)? else {
                    return Err(unproven("sampling without a sampler"));
                };
                let mut arguments = scalars(&self.value(frame, *coordinate)?)?;
                let mut level_arguments = |machine: &mut Self, handles: &[Handle<Expression>]| {
                    for &handle in handles {
                        arguments.extend(scalars(&machine.value(frame, handle)?)?);
                    }
                    Ok::<_, SpikeError>(())
                };
                let kind = match level {
                    SampleLevel::Auto => "auto",
                    SampleLevel::Zero => "zero",
                    SampleLevel::Exact(level) => {
                        level_arguments(self, &[*level])?;
                        "exact"
                    }
                    SampleLevel::Bias(bias) => {
                        level_arguments(self, &[*bias])?;
                        "bias"
                    }
                    SampleLevel::Gradient { x, y } => {
                        level_arguments(self, &[*x, *y])?;
                        "gradient"
                    }
                };
                (0..4)
                    .map(|component| {
                        self.graph.apply(
                            format!("sample {image} {sampler} {kind} {component}"),
                            arguments.clone(),
                        )
                    })
                    .collect::<Result<_, _>>()
                    .map(vector)
            }
            Expression::Unary { op, expr } => {
                let value = self.value(frame, *expr)?;
                let graph = &mut *self.graph;
                map(&value, &mut |id| match op {
                    UnaryOperator::Negate => graph.negate(id),
                    UnaryOperator::LogicalNot => {
                        if let Node::Bool(value) = *graph.node(id) {
                            graph.add(Node::Bool(!value))
                        } else {
                            graph.apply("not", vec![id])
                        }
                    }
                    UnaryOperator::BitwiseNot => graph.apply("complement", vec![id]),
                })
            }
            Expression::Binary { op, left, right } => {
                let left = self.value(frame, *left)?;
                let right = self.value(frame, *right)?;
                self.binary(*op, &left, &right)
            }
            Expression::Select {
                condition,
                accept,
                reject,
            } => {
                let condition = self.value(frame, *condition)?;
                let accept = self.value(frame, *accept)?;
                let reject = self.value(frame, *reject)?;
                if let Value::Scalar(condition) = condition {
                    return self.merge(condition, &accept, &reject);
                }
                let (accept, reject) = (scalars(&accept)?, scalars(&reject)?);
                scalars(&condition)?
                    .into_iter()
                    .zip(accept.into_iter().zip(reject))
                    .map(|(condition, (accept, reject))| {
                        self.graph.select(condition, accept, reject)
                    })
                    .collect::<Result<_, _>>()
                    .map(vector)
            }
            Expression::Derivative { axis, ctrl, expr } => {
                let value = self.value(frame, *expr)?;
                map(&value, &mut |id| {
                    self.graph
                        .apply(format!("derivative {axis:?} {ctrl:?}"), vec![id])
                })
            }
            Expression::Relational { fun, argument } => {
                let value = scalars(&self.value(frame, *argument)?)?;
                self.graph
                    .apply(format!("{fun:?}"), value)
                    .map(Value::Scalar)
            }
            Expression::Math {
                fun,
                arg,
                arg1,
                arg2,
                arg3,
            } => {
                let mut arguments = vec![self.value(frame, *arg)?];
                for argument in [arg1, arg2, arg3].into_iter().flatten() {
                    arguments.push(self.value(frame, *argument)?);
                }
                self.math(*fun, &arguments)
            }
            Expression::As {
                expr,
                kind,
                convert: Some(4),
            } => {
                let value = self.value(frame, *expr)?;
                map(&value, &mut |id| match (self.graph.node(id), kind) {
                    (Node::Float(_), ScalarKind::Float) | (Node::Int(_), ScalarKind::Sint) => {
                        Ok(id)
                    }
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "the shader conversion rounds the same way"
                    )]
                    (&Node::Int(value), ScalarKind::Float) => self.graph.float(value as f32),
                    _ => self.graph.apply(format!("as {kind:?}"), vec![id]),
                })
            }
            _ => Err(unproven("unsupported expression")),
        }
    }

    fn member(&self, base: Value, index: usize) -> Result<Value, SpikeError> {
        match base {
            Value::Pointer(mut place) => {
                place.path.push(index);
                Ok(Value::Pointer(place))
            }
            Value::Composite(members) => members
                .into_iter()
                .nth(index)
                .ok_or_else(|| unproven("member outside its value")),
            _ => Err(unproven("member of a scalar")),
        }
    }

    fn dot(
        &mut self,
        left: impl IntoIterator<Item = Id>,
        right: impl IntoIterator<Item = Id>,
    ) -> Result<Id, SpikeError> {
        let terms = left
            .into_iter()
            .zip(right)
            .map(|(left, right)| self.graph.product(&[left, right]))
            .collect::<Result<Vec<_>, _>>()?;
        self.graph.sum(&terms)
    }

    fn binary(
        &mut self,
        op: BinaryOperator,
        left: &Value,
        right: &Value,
    ) -> Result<Value, SpikeError> {
        if op == BinaryOperator::Multiply {
            let row = |matrix: &[Vec<Id>], row: usize| -> Vec<Id> {
                matrix.iter().map(|column| column[row]).collect()
            };
            match (columns(left).transpose()?, columns(right).transpose()?) {
                (Some(left), Some(right)) => {
                    return right
                        .iter()
                        .map(|column| {
                            (0..left[0].len())
                                .map(|index| self.dot(row(&left, index), column.iter().copied()))
                                .collect::<Result<_, _>>()
                                .map(vector)
                        })
                        .collect::<Result<_, _>>()
                        .map(Value::Composite);
                }
                (Some(left), None) if matches!(right, Value::Composite(_)) => {
                    let right = scalars(right)?;
                    return (0..left[0].len())
                        .map(|index| self.dot(row(&left, index), right.iter().copied()))
                        .collect::<Result<_, _>>()
                        .map(vector);
                }
                (None, Some(right)) if matches!(left, Value::Composite(_)) => {
                    let left = scalars(left)?;
                    return right
                        .into_iter()
                        .map(|column| self.dot(left.iter().copied(), column))
                        .collect::<Result<_, _>>()
                        .map(vector);
                }
                _ => {}
            }
        }
        self.elementwise(left, right, op)
    }

    fn elementwise(
        &mut self,
        left: &Value,
        right: &Value,
        op: BinaryOperator,
    ) -> Result<Value, SpikeError> {
        match (left, right) {
            (Value::Scalar(left), Value::Scalar(right)) => {
                self.graph.binary(op, *left, *right).map(Value::Scalar)
            }
            (Value::Composite(left), Value::Composite(right)) if left.len() == right.len() => left
                .iter()
                .zip(right)
                .map(|(left, right)| self.elementwise(left, right, op))
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            (Value::Composite(left), Value::Scalar(_)) => left
                .iter()
                .map(|left| self.elementwise(left, right, op))
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            (Value::Scalar(_), Value::Composite(right)) => right
                .iter()
                .map(|right| self.elementwise(left, right, op))
                .collect::<Result<_, _>>()
                .map(Value::Composite),
            _ => Err(unproven("operands of different shapes")),
        }
    }

    fn math(&mut self, fun: MathFunction, arguments: &[Value]) -> Result<Value, SpikeError> {
        use MathFunction as Fun;
        if fun == Fun::Transpose {
            let matrix = columns(&arguments[0])
                .transpose()?
                .ok_or_else(|| unproven("transpose of a vector"))?;
            return Ok(Value::Composite(
                (0..matrix[0].len())
                    .map(|row| vector(matrix.iter().map(|column| column[row]).collect()))
                    .collect(),
            ));
        }
        let vectors = arguments
            .iter()
            .map(scalars)
            .collect::<Result<Vec<_>, _>>()?;
        let width = vectors[0].len();
        match fun {
            Fun::Abs
            | Fun::Min
            | Fun::Max
            | Fun::Clamp
            | Fun::Saturate
            | Fun::Cos
            | Fun::Cosh
            | Fun::Sin
            | Fun::Sinh
            | Fun::Tan
            | Fun::Tanh
            | Fun::Acos
            | Fun::Asin
            | Fun::Atan
            | Fun::Atan2
            | Fun::Asinh
            | Fun::Acosh
            | Fun::Atanh
            | Fun::Radians
            | Fun::Degrees
            | Fun::Ceil
            | Fun::Floor
            | Fun::Round
            | Fun::Fract
            | Fun::Trunc
            | Fun::Exp
            | Fun::Exp2
            | Fun::Log
            | Fun::Log2
            | Fun::Pow
            | Fun::Sign
            | Fun::Fma
            | Fun::Mix
            | Fun::Step
            | Fun::SmoothStep
            | Fun::Sqrt
            | Fun::InverseSqrt => {
                let components = (0..width)
                    .map(|index| {
                        let mut operands = vectors
                            .iter()
                            .map(|vector| vector.get(index).or(vector.first()).copied())
                            .collect::<Option<Vec<_>>>()
                            .ok_or_else(|| unproven("empty operand"))?;
                        if matches!(fun, Fun::Min | Fun::Max) {
                            operands.sort_unstable();
                        }
                        self.graph.apply(format!("{fun:?}"), operands)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(match arguments[0] {
                    Value::Scalar(_) => Value::Scalar(components[0]),
                    _ => vector(components),
                })
            }
            Fun::Dot => self
                .dot(vectors[0].iter().copied(), vectors[1].iter().copied())
                .map(Value::Scalar),
            Fun::Cross => {
                let (a, b) = (&vectors[0], &vectors[1]);
                (0..3)
                    .map(|index| {
                        let (next, last) = ((index + 1) % 3, (index + 2) % 3);
                        let left = self.graph.product(&[a[next], b[last]])?;
                        let right = self.graph.product(&[a[last], b[next]])?;
                        self.graph.binary(BinaryOperator::Subtract, left, right)
                    })
                    .collect::<Result<_, _>>()
                    .map(vector)
            }
            Fun::Length | Fun::Distance | Fun::Determinant => self
                .graph
                .apply(format!("{fun:?} {width}"), vectors.concat())
                .map(Value::Scalar),
            Fun::Normalize | Fun::Reflect | Fun::Refract | Fun::FaceForward => (0..width)
                .map(|index| {
                    self.graph
                        .apply(format!("{fun:?} {width} {index}"), vectors.concat())
                })
                .collect::<Result<_, _>>()
                .map(vector),
            _ => Err(unproven("unsupported function")),
        }
    }
}

#[cfg(test)]
#[path = "equivalence_tests.rs"]
mod tests;
