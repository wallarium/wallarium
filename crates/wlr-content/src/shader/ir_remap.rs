//! Copies naga IR while moving expression handles to their replacements.
use naga::{Block, Expression as E, Handle, Statement as S};
use std::collections::BTreeMap;

/// Where each expression of the source function went. A handle that was not
/// moved stays itself.
#[derive(Default)]
pub(super) struct Remap {
    expressions: BTreeMap<Handle<E>, Handle<E>>,
    /// First expression an Emit must cover when helpers precede the replacement.
    emit_starts: BTreeMap<Handle<E>, Handle<E>>,
}

impl Remap {
    pub(super) fn insert(&mut self, old: Handle<E>, new: Handle<E>) {
        self.expressions.insert(old, new);
    }

    /// Like [`Self::insert`], for a replacement preceded by its own operands,
    /// the first of which is `start`.
    pub(super) fn insert_with_operands(
        &mut self,
        old: Handle<E>,
        start: Handle<E>,
        new: Handle<E>,
    ) {
        self.expressions.insert(old, new);
        self.emit_starts.insert(old, start);
    }

    pub(super) fn replaced(&self, handle: Handle<E>) -> Handle<E> {
        self.expressions.get(&handle).copied().unwrap_or(handle)
    }

    /// Copy of `expression` whose operands are the replacements. Global, type,
    /// local and function handles stay identities.
    pub(super) fn expression(&self, expression: &E) -> Result<E, String> {
        let change = |handle: &mut Handle<E>| *handle = self.replaced(*handle);
        let mut result = expression.clone();
        match &mut result {
            E::Literal(_)
            | E::Constant(_)
            | E::Override(_)
            | E::ZeroValue(_)
            | E::FunctionArgument(_)
            | E::GlobalVariable(_)
            | E::LocalVariable(_)
            | E::CallResult(_) => {}
            E::Compose { components, .. } => {
                for component in components {
                    change(component);
                }
            }
            E::Access { base, index } => {
                change(base);
                change(index);
            }
            E::AccessIndex { base, .. } => change(base),
            E::Splat { value, .. } => change(value),
            E::Swizzle { vector, .. } => change(vector),
            E::Load { pointer } => change(pointer),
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
                change(image);
                change(sampler);
                change(coordinate);
                for h in array_index
                    .iter_mut()
                    .chain(offset.iter_mut())
                    .chain(depth_ref.iter_mut())
                {
                    change(h);
                }
                match level {
                    naga::SampleLevel::Auto | naga::SampleLevel::Zero => {}
                    naga::SampleLevel::Exact(h) | naga::SampleLevel::Bias(h) => change(h),
                    naga::SampleLevel::Gradient { x, y } => {
                        change(x);
                        change(y);
                    }
                }
            }
            E::ImageLoad {
                image,
                coordinate,
                array_index,
                sample,
                level,
            } => {
                change(image);
                change(coordinate);
                for h in array_index
                    .iter_mut()
                    .chain(sample.iter_mut())
                    .chain(level.iter_mut())
                {
                    change(h);
                }
            }
            E::ImageQuery { image, query } => {
                change(image);
                if let naga::ImageQuery::Size { level: Some(h) } = query {
                    change(h);
                }
            }
            E::Unary { expr, .. } | E::Derivative { expr, .. } | E::As { expr, .. } => change(expr),
            E::Binary { left, right, .. } => {
                change(left);
                change(right);
            }
            E::Select {
                condition,
                accept,
                reject,
            } => {
                change(condition);
                change(accept);
                change(reject);
            }
            E::Relational { argument, .. } => change(argument),
            E::Math {
                arg,
                arg1,
                arg2,
                arg3,
                ..
            } => {
                change(arg);
                for h in arg1
                    .iter_mut()
                    .chain(arg2.iter_mut())
                    .chain(arg3.iter_mut())
                {
                    change(h);
                }
            }
            E::ArrayLength(h) => change(h),
            _ => return Err("unsupported expression in IR rewrite".into()),
        }
        Ok(result)
    }

    /// Copy of `body` without its top-level statement `skip`.
    pub(super) fn block(&self, body: &Block, skip: Option<usize>) -> Result<Block, String> {
        let change = |handle: &mut Handle<E>| *handle = self.replaced(*handle);
        let mut result = Block::with_capacity(body.len());
        for (index, (statement, span)) in body.span_iter().enumerate() {
            if skip == Some(index) {
                continue;
            }
            let mut statement = statement.clone();
            match &mut statement {
                S::Emit(range) => {
                    let mut old = range.clone();
                    if let Some(first) = old.next() {
                        let last = old.last().unwrap_or(first);
                        *range = naga::Range::new_from_bounds(
                            self.emit_starts
                                .get(&first)
                                .copied()
                                .unwrap_or_else(|| self.replaced(first)),
                            self.replaced(last),
                        );
                    }
                }
                S::Store { pointer, value } => {
                    change(pointer);
                    change(value);
                }
                S::Call {
                    arguments, result, ..
                } => {
                    for argument in arguments {
                        change(argument);
                    }
                    if let Some(result) = result {
                        change(result);
                    }
                }
                S::Block(inner) => *inner = self.block(inner, None)?,
                S::If {
                    condition,
                    accept,
                    reject,
                } => {
                    change(condition);
                    *accept = self.block(accept, None)?;
                    *reject = self.block(reject, None)?;
                }
                S::Switch { selector, cases } => {
                    change(selector);
                    for case in cases {
                        case.body = self.block(&case.body, None)?;
                    }
                }
                S::Loop {
                    body,
                    continuing,
                    break_if,
                } => {
                    *body = self.block(body, None)?;
                    *continuing = self.block(continuing, None)?;
                    if let Some(condition) = break_if {
                        change(condition);
                    }
                }
                S::Return { value } => {
                    if let Some(value) = value {
                        change(value);
                    }
                }
                S::Break | S::Continue | S::Kill => {}
                _ => return Err("unsupported statement in IR rewrite".into()),
            }
            result.push(statement, *span);
        }
        Ok(result)
    }
}
