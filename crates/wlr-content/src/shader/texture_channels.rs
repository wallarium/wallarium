//! Direct typed sample consumers only; not a general channel/dataflow optimizer.
use crate::shader::model::CompiledProgram;
use naga::{Block, Expression as E, Function, Handle, Statement as S};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Observation {
    safe: bool,
    sampled: bool,
}
fn statements(block: &Block, out: &mut BTreeSet<Handle<E>>, depth: usize) -> Option<()> {
    if depth > 32 {
        return None;
    }
    for statement in block.iter() {
        match statement {
            S::Emit(_) | S::Break | S::Continue | S::Kill => {}
            S::Return { value } => out.extend(*value),
            S::Store { pointer, value } => {
                out.insert(*pointer);
                out.insert(*value);
            }
            S::Call { arguments, .. } => out.extend(arguments),
            S::Block(block) => statements(block, out, depth + 1)?,
            S::If {
                condition,
                accept,
                reject,
            } => {
                out.insert(*condition);
                statements(accept, out, depth + 1)?;
                statements(reject, out, depth + 1)?;
            }
            S::Switch { selector, cases } => {
                out.insert(*selector);
                for case in cases {
                    statements(&case.body, out, depth + 1)?;
                }
            }
            S::Loop {
                body,
                continuing,
                break_if,
            } => {
                out.extend(*break_if);
                statements(body, out, depth + 1)?;
                statements(continuing, out, depth + 1)?;
            }
            _ => return None,
        }
    }
    Some(())
}
fn function(
    module: &naga::Module,
    f: &Function,
    states: &mut BTreeMap<u32, Observation>,
) -> Option<()> {
    if f.expressions.len() > 262144 {
        return None;
    }
    let mut direct = BTreeSet::new();
    statements(&f.body, &mut direct, 0)?;
    for (_, local) in f.local_variables.iter() {
        direct.extend(local.init);
    }
    let mut users = vec![Vec::new(); f.expressions.len()];
    for (parent, e) in f.expressions.iter() {
        for child in super::field_usage::children(e)? {
            users.get_mut(child.index())?.push(parent);
        }
    }
    for (handle, e) in f.expressions.iter() {
        let E::GlobalVariable(global) = *e else {
            continue;
        };
        let variable = &module.global_variables[global];
        let Some(binding) = &variable.binding else {
            continue;
        };
        if binding.group != 0 {
            continue;
        }
        let Some(state) = states.get_mut(&binding.binding) else {
            continue;
        };
        if direct.contains(&handle) {
            state.safe = false;
        }
        for &user in &users[handle.index()] {
            match f.expressions[user] {
                E::ImageQuery { image, .. } if image == handle => {}
                E::ImageSample {
                    image,
                    gather: None,
                    depth_ref: None,
                    ..
                }
                | E::ImageLoad { image, .. }
                    if image == handle =>
                {
                    state.sampled = true;
                    if direct.contains(&user) || users[user.index()].iter().any(|&consumer| !matches!(f.expressions[consumer], E::AccessIndex { base,index:0 } if base==user)) {
                        state.safe=false;
                    }
                }
                _ => state.safe = false,
            }
        }
    }
    Some(())
}
fn stage(source: &str) -> Option<BTreeMap<u32, Observation>> {
    if source.len() > 8 * 1024 * 1024 {
        return None;
    }
    let module = naga::front::wgsl::parse_str(source).ok()?;
    let mut states = BTreeMap::new();
    for (_, variable) in module.global_variables.iter() {
        if let Some(binding) = &variable.binding
            && binding.group == 0
            && matches!(
                module.types[variable.ty].inner,
                naga::TypeInner::Image { .. }
            )
        {
            let safe = matches!(
                module.types[variable.ty].inner,
                naga::TypeInner::Image {
                    dim: naga::ImageDimension::D2,
                    arrayed: false,
                    class: naga::ImageClass::Sampled {
                        kind: naga::ScalarKind::Float,
                        multi: false,
                    },
                }
            );
            states.insert(
                binding.binding,
                Observation {
                    safe,
                    sampled: false,
                },
            );
        }
    }
    for (_, f) in module.functions.iter() {
        function(&module, f, &mut states)?;
    }
    for entry in &module.entry_points {
        function(&module, &entry.function, &mut states)?;
    }
    Some(states)
}
pub(super) fn program(program: &CompiledProgram) -> BTreeSet<u32> {
    if program.route != crate::shader::model::CompilerRoute::NagaGlsl {
        return BTreeSet::new();
    }
    let mut combined: BTreeMap<u32, Observation> = BTreeMap::new();
    for compiled in [&program.vertex, &program.fragment] {
        let Some(stage) = stage(&compiled.wgsl) else {
            return BTreeSet::new();
        };
        for (binding, observation) in stage {
            let entry = combined.entry(binding).or_insert(Observation {
                safe: true,
                sampled: false,
            });
            entry.safe &= observation.safe;
            entry.sampled |= observation.sampled;
        }
    }
    combined
        .into_iter()
        .filter_map(|(binding, o)| (o.safe && o.sampled).then_some(binding))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const DECL: &str =
        "@group(0) @binding(1) var tex:texture_2d<f32>; @group(0) @binding(2) var samp:sampler;";
    fn proof(body: &str, helper: &str) -> bool {
        let source = format!(
            "{DECL} {helper} @fragment fn main(@builtin(position)p:vec4<f32>)->@location(0)vec4<f32>{{ let uv=p.xy/vec2(64.); {body} }}"
        );
        let module = naga::front::wgsl::parse_str(&source).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
        let states = stage(&source).expect("bounded known IR");
        states[&1].safe && states[&1].sampled
    }
    #[test]
    fn direct_red_samples_loads_and_queries_preserve_exact_channel_boundary() {
        for body in [
            "return vec4(textureSample(tex,samp,uv).r);",
            "return vec4(textureSampleLevel(tex,samp,uv,1.25).x);",
            "return vec4(textureLoad(tex,vec2<i32>(0),0).r);",
            "let v=textureSample(tex,samp,uv);return vec4(v.r+f32(textureDimensions(tex,1).x+textureNumLevels(tex))*0.001);",
            "return vec4(scalar(textureSample(tex,samp,uv).r));",
        ] {
            assert!(
                proof(body, "fn scalar(x:f32)->f32{return x*0.5;}"),
                "{body}"
            );
        }
        for body in [
            "return textureSample(tex,samp,uv);",
            "return vec4(textureSample(tex,samp,uv).g);",
            "return vec4(textureSample(tex,samp,uv).a);",
            "let v=textureSample(tex,samp,uv);return vec4(v[u32(p.x)%4u]);",
            "var v=textureSample(tex,samp,uv);return vec4(v.r);",
            "return vec4(extract(textureSample(tex,samp,uv)));",
            "return vec4(fetch(tex,samp,uv));",
            "return vec4(textureGather(0,tex,samp,uv).x);",
        ] {
            assert!(
                !proof(
                    body,
                    "fn extract(v:vec4<f32>)->f32{return v.r;} fn fetch(t:texture_2d<f32>,s:sampler,uv:vec2<f32>)->f32{return textureSampleLevel(t,s,uv,0.).r;}"
                ),
                "{body}"
            );
        }
    }
}
