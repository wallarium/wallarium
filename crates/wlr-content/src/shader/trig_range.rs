//! Keeps trigonometry inside the range GPUs must evaluate.
//!
//! Vulkan bounds the error of sin/cos only for arguments in [-pi, pi], while
//! authored effects pass `speed * g_Time`, which grows for as long as the
//! wallpaper runs. Intel hardware turns a smooth wave into sharp-edged steps
//! past 2^16 quarter turns. Each argument therefore loses its whole turns first
//! (decision `shaders/trig-argument-range`).
use super::ir_remap::Remap;
use naga::{
    Arena, BinaryOperator, Expression as E, Function, Handle, Literal, MathFunction, Module, Span,
};

/// 2*pi in three parts (Cody-Waite). The first two have 5 significant bits, so
/// their products and both subtractions are exact up to 2^19 turns: a week of
/// scene time at speed 5.
const TURN: [f32; 3] = [6.25, 0.033_203_125, -1.781_782e-5];

fn reduced(function: MathFunction) -> bool {
    matches!(
        function,
        MathFunction::Sin | MathFunction::Cos | MathFunction::Tan
    )
}

/// Returns whether the module changed; it must be validated again then.
pub(super) fn lower(module: &mut Module) -> Result<bool, String> {
    let mut changed = false;
    let functions = module.functions.iter_mut().map(|(_, function)| function);
    let entries = module.entry_points.iter_mut().map(|e| &mut e.function);
    for function in functions.chain(entries) {
        if function
            .expressions
            .iter()
            .any(|(_, e)| matches!(e, E::Math { fun, .. } if reduced(*fun)))
        {
            *function = rewrite(function)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Appends `arg` without its whole turns. Returns the first and last of the
/// appended expressions. Scalars and vectors take the same scalar factors.
fn reduce(
    arena: &mut Arena<E>,
    span: Span,
    arg: Handle<E>,
    per_turn: Handle<E>,
    turn: [Handle<E>; 3],
) -> (Handle<E>, Handle<E>) {
    let binary =
        |arena: &mut Arena<E>, op, left, right| arena.append(E::Binary { op, left, right }, span);
    let scaled = binary(arena, BinaryOperator::Multiply, arg, per_turn);
    let turns = arena.append(
        E::Math {
            fun: MathFunction::Round,
            arg: scaled,
            arg1: None,
            arg2: None,
            arg3: None,
        },
        span,
    );
    let mut rest = arg;
    for part in turn {
        let whole = binary(arena, BinaryOperator::Multiply, turns, part);
        rest = binary(arena, BinaryOperator::Subtract, rest, whole);
    }
    (scaled, rest)
}

fn rewrite(source: &Function) -> Result<Function, String> {
    let mut arena = Arena::new();
    // Literals are never emitted: they must stay outside every Emit range.
    let mut literal = |value: f32| arena.append(E::Literal(Literal::F32(value)), Span::UNDEFINED);
    let per_turn = literal(std::f32::consts::TAU.recip());
    let turn = TURN.map(literal);
    let mut map = Remap::default();
    for (old, expression) in source.expressions.iter() {
        let span = source.expressions.get_span(old);
        let mut expression = map.expression(expression)?;
        if let E::Math { fun, arg, .. } = &mut expression
            && reduced(*fun)
        {
            let (start, rest) = reduce(&mut arena, span, *arg, per_turn, turn);
            *arg = rest;
            map.insert_with_operands(old, start, arena.append(expression, span));
        } else {
            map.insert(old, arena.append(expression, span));
        }
    }
    let mut result = source.clone();
    result.expressions = arena;
    for (_, local) in result.local_variables.iter_mut() {
        local.init = local.init.map(|init| map.replaced(init));
    }
    result.named_expressions = source
        .named_expressions
        .iter()
        .map(|(&handle, name)| (map.replaced(handle), name.clone()))
        .collect();
    result.body = map.block(&source.body, None)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trigonometry under every statement the GLSL frontend nests.
    #[test]
    fn rewritten_control_flow_stays_valid_and_every_argument_is_reduced() {
        let source = "#version 450
layout(location=0) in vec3 p; layout(location=0) out vec4 color;
float pick(int n){ switch(n){ case 0: return sin(p.x); default: break; } return tan(p.y); }
void main(){
  float base=0.5; vec3 sum=vec3(0.0);
  for(int i=0;i<int(p.z);++i){ if(sin(p.x*float(i))>base){ continue; } sum+=cos(p*float(i)); }
  if(sum.x>9.0){ discard; }
  color=vec4(sum,pick(int(p.x))+sin(cos(p.y)));
}";
        let mut module = naga::front::glsl::Frontend::default()
            .parse(
                &naga::front::glsl::Options::from(naga::ShaderStage::Fragment),
                source,
            )
            .unwrap();
        assert!(lower(&mut module).unwrap());
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let functions = module.functions.iter().map(|(_, function)| function);
        let mut calls = 0;
        for function in functions.chain(module.entry_points.iter().map(|e| &e.function)) {
            for (_, expression) in function.expressions.iter() {
                if let E::Math { fun, arg, .. } = expression
                    && reduced(*fun)
                {
                    calls += 1;
                    assert!(matches!(
                        function.expressions[*arg],
                        E::Binary {
                            op: BinaryOperator::Subtract,
                            ..
                        }
                    ));
                }
            }
        }
        assert_eq!(calls, 6);
    }

    #[test]
    fn a_module_without_trigonometry_is_left_alone() {
        let mut module =
            naga::front::wgsl::parse_str("fn f(x:f32)->f32{return round(x);}").unwrap();
        assert!(!lower(&mut module).unwrap());
    }
}
