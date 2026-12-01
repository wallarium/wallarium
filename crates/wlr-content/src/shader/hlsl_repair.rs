//! HLSL implicit conversions the naga GLSL route rejects, repaired in the
//! normalized GLSL source by the types naga itself inferred (decision `shaders/implicit-casts-naga-types`).
//!
//! WE compiles its dialect as HLSL, which narrows a wider vector to its
//! leading components (`vec3 − vec2` is a `vec2` operation, a `vec4` stored
//! into a `vec3` keeps `.xyz`, a 2D sample takes `.xy` of a wider coordinate)
//! and broadcasts a scalar stored into a vector. GLSL refuses all of these.
//! Instead of a second type checker, the failing shader is parsed and
//! validated by naga; the first repairable error names expressions whose
//! types naga resolved and whose source spans it recorded. One explicit
//! swizzle or constructor is inserted there and the shader is checked again.
//! Shaders naga accepts are never edited.
use naga::{
    Function, Handle, Module, Scalar, Span, TypeInner, VectorSize,
    front::glsl::ParseErrors,
    valid::{EntryPointError, ExpressionError, FunctionError, LocalVariableError, ValidationError},
};

/// Upper bound of repairs per stage; every repair adds a few bytes.
pub(super) const MAX_REPAIRS: usize = 64;

fn width(size: VectorSize) -> u32 {
    size as u32
}

fn swizzle(components: u32) -> &'static str {
    match components {
        1 => ".x",
        2 => ".xy",
        _ => ".xyz",
    }
}

fn constructor(size: VectorSize, scalar: Scalar) -> Option<String> {
    let prefix = match scalar.kind {
        naga::ScalarKind::Float if scalar.width == 4 => "",
        naga::ScalarKind::Sint => "i",
        naga::ScalarKind::Uint => "u",
        naga::ScalarKind::Bool => "b",
        _ => return None,
    };
    Some(format!("{prefix}vec{}", width(size)))
}

/// Wraps `source[span]` as `prefix(…)suffix`; None for a span naga did not
/// record or one that does not address whole characters of the source.
fn wrap(source: &str, span: Span, prefix: &str, suffix: &str) -> Option<String> {
    let range = span.to_range()?;
    if range.start >= range.end
        || !source.is_char_boundary(range.start)
        || !source.is_char_boundary(range.end)
        || range.end > source.len()
    {
        return None;
    }
    let mut out = String::with_capacity(source.len() + prefix.len() + suffix.len() + 2);
    out.push_str(&source[..range.start]);
    out.push_str(prefix);
    out.push('(');
    out.push_str(&source[range.clone()]);
    out.push(')');
    out.push_str(suffix);
    out.push_str(&source[range.end..]);
    Some(out)
}

/// The HLSL conversion of a value into the type of its destination, as a
/// `(prefix, suffix)` pair around the value; None when HLSL would not convert
/// implicitly either (or the kinds differ).
fn conversion(value: &TypeInner, target: &TypeInner) -> Option<(String, &'static str)> {
    match (value, target) {
        (
            TypeInner::Vector { size, scalar },
            TypeInner::Vector {
                size: to,
                scalar: to_scalar,
            },
        ) if scalar == to_scalar && width(*to) < width(*size) => {
            Some((String::new(), swizzle(width(*to))))
        }
        (TypeInner::Vector { scalar, .. }, TypeInner::Scalar(to)) if scalar == to => {
            Some((String::new(), ".x"))
        }
        (TypeInner::Scalar(scalar), TypeInner::Vector { size, scalar: to }) if scalar == to => {
            Some((constructor(*size, *scalar)?, ""))
        }
        _ => None,
    }
}

fn value_type(
    module: &Module,
    function: &Function,
    expression: Handle<naga::Expression>,
) -> Option<TypeInner> {
    let mut typifier = naga::front::Typifier::new();
    let context = naga::proc::ResolveContext::with_locals(
        module,
        &function.local_variables,
        &function.arguments,
    );
    typifier
        .grow(expression, &function.expressions, &context)
        .ok()?;
    Some(typifier.get(expression, &module.types).clone())
}

fn pointee(module: &Module, pointer: &TypeInner) -> Option<TypeInner> {
    match *pointer {
        TypeInner::Pointer { base, .. } => Some(module.types[base].inner.clone()),
        TypeInner::ValuePointer {
            size: None, scalar, ..
        } => Some(TypeInner::Scalar(scalar)),
        TypeInner::ValuePointer {
            size: Some(size),
            scalar,
            ..
        } => Some(TypeInner::Vector { size, scalar }),
        _ => None,
    }
}

/// One source edit for the first repairable validation error.
pub(super) fn validation(source: &str, module: &Module, error: &ValidationError) -> Option<String> {
    let (function, error) = match error {
        ValidationError::Function { handle, source, .. } => (&module.functions[*handle], source),
        ValidationError::EntryPoint {
            name,
            source: EntryPointError::Function(source),
            ..
        } => (
            &module
                .entry_points
                .iter()
                .find(|ep| &ep.name == name)?
                .function,
            source,
        ),
        _ => return None,
    };
    let span = |expression| function.expressions.get_span(expression);
    match error {
        FunctionError::Expression {
            source:
                ExpressionError::InvalidBinaryOperandTypes {
                    lhs_expr,
                    lhs_type,
                    rhs_expr,
                    rhs_type,
                    ..
                },
            ..
        } => {
            let (
                TypeInner::Vector {
                    size: left,
                    scalar: left_scalar,
                },
                TypeInner::Vector {
                    size: right,
                    scalar: right_scalar,
                },
            ) = (lhs_type, rhs_type)
            else {
                return None;
            };
            if left_scalar != right_scalar || left == right {
                return None;
            }
            // HLSL evaluates the operation at the narrower width.
            let (wider, narrow) = if width(*left) > width(*right) {
                (*lhs_expr, width(*right))
            } else {
                (*rhs_expr, width(*left))
            };
            wrap(source, span(wider), "", swizzle(narrow))
        }
        FunctionError::InvalidStoreTypes { pointer, value } => {
            let target = pointee(module, &value_type(module, function, *pointer)?)?;
            let (prefix, suffix) = conversion(&value_type(module, function, *value)?, &target)?;
            wrap(source, span(*value), &prefix, suffix)
        }
        FunctionError::LocalVariable {
            handle,
            source: LocalVariableError::InitializerType,
            ..
        } => {
            let local = &function.local_variables[*handle];
            let init = local.init?;
            let (prefix, suffix) = conversion(
                &value_type(module, function, init)?,
                &module.types[local.ty].inner,
            )?;
            wrap(source, span(init), &prefix, suffix)
        }
        _ => None,
    }
}

/// One source edit for a 2D sample whose coordinate is wider than `vec2`:
/// naga finds no `texture`/`textureLod` overload, HLSL `tex2D` reads `.xy`.
/// A coordinate already narrowed by this repair is left alone, so a call
/// that still fails stays a parse error.
pub(super) fn parse(source: &str, errors: &ParseErrors) -> Option<String> {
    for error in &errors.errors {
        let message = error.kind.to_string();
        if message != "Unknown function 'texture'" && message != "Unknown function 'textureLod'" {
            continue;
        }
        let range = error.meta.to_range()?;
        let call = source.get(range.clone())?;
        let open = call.find('(')?;
        // Second argument at depth one of the call's own parentheses.
        let mut depth = 0usize;
        let mut commas = Vec::new();
        let mut close = None;
        for (offset, byte) in call.bytes().enumerate().skip(open) {
            match byte {
                b'(' | b'[' => depth += 1,
                b')' | b']' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        close = Some(offset);
                        break;
                    }
                }
                b',' if depth == 1 => commas.push(offset),
                _ => {}
            }
        }
        let close = close?;
        let start = *commas.first()? + 1;
        let end = commas.get(1).copied().unwrap_or(close);
        let argument = call.get(start..end)?.trim();
        if argument.is_empty() || argument.ends_with(").xy") {
            continue;
        }
        let begin = range.start + start;
        let span = Span::new(begin as u32, (range.start + end) as u32);
        return wrap(source, span, "", ".xy");
    }
    None
}
