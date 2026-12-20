//! Preparation-only local target version planning. No frame-time graph traversal.
use super::*;
use crate::{
    ImageEffect, LocalHistoryId, LocalPass, LocalTargetCopy, LocalTargetId, TextureSampling,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReadId {
    Frame(LocalTargetId),
    History(LocalHistoryId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Read {
    pub id: ReadId,
    pub extent: [u32; 2],
    pub sampling: TextureSampling,
    pub anisotropy: u16,
}
pub(super) struct Inputs<'plan> {
    pub implicit: Read,
    pub previous: Option<Read>,
    pub named: &'plan BTreeMap<String, Read>,
    pub binds: &'plan BTreeMap<u32, String>,
}
impl Inputs<'_> {
    pub(super) fn resolve(
        &self,
        sampler: &super::super::model::SamplerBinding,
        asset: &str,
    ) -> Result<Option<Read>, ContentError> {
        if let Some(name) = self.binds.get(&sampler.slot) {
            let read = if name == "previous" {
                self.previous
            } else {
                self.named.get(name).copied()
            };
            return read.map(Some).ok_or_else(|| unsupported(asset,
                format!("pass-local slot{} bind {name}: previous outside sequence or local target not yet written", sampler.slot)));
        }
        if sampler.slot == 0 && sampler.asset.is_none() {
            return Ok(Some(self.implicit));
        }
        Ok(None)
    }
}

pub(crate) type LocalTextureResolver<'resolver> = dyn FnMut(usize, u32, &str, &mut usize, &SceneLoadOptions<'_>) -> Result<PassTexture, ContentError>
    + 'resolver;

pub(crate) fn target_extent(
    ingress: [u32; 2],
    scale: f64,
    asset: &str,
) -> Result<[u32; 2], ContentError> {
    if ingress.contains(&0)
        || ingress.iter().any(|side| *side > 8192)
        || !scale.is_finite()
        || scale <= 0.
    {
        return Err(invalid(asset, "invalid local ingress/scale"));
    }
    let mut result = [0; 2];
    for (side, source) in result.iter_mut().zip(ingress) {
        let value = (f64::from(source) / scale).floor().max(1.);
        if !value.is_finite() || value > 8192. {
            return Err(invalid(asset, "local target extent exceeds8192"));
        }
        *side = value as u32;
    }
    Ok(result)
}

pub(crate) fn target_anisotropy(
    sampling: TextureSampling,
    asset: &str,
) -> Result<u16, ContentError> {
    use crate::TextureFilter::{Linear, Nearest};
    match (sampling.mag, sampling.min, sampling.mip) {
        (Linear, Linear, Linear) => Ok(8),
        (Nearest, Nearest, Nearest) => Ok(1),
        _ => Err(unsupported(
            asset,
            "local FBO requires uniform original-source filtering",
        )),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "local preparation retains existing scene state and explicit per-draw host authority"
)]
pub(crate) fn load_graph_with_texture_resolver(
    assets: &Assets,
    instance: &Value,
    props: &Value,
    options: &SceneLoadOptions<'_>,
    ingress_extent: [u32; 2],
    layer_extent: [u32; 2],
    sampling: TextureSampling,
    target_sampling: TextureSampling,
    input_anisotropy: u16,
    force_local: bool,
    after_local_graph: bool,
    mut source_copy: Option<SourceCopy>,
    object_rgba: Option<ObjectBuiltins>,
    scope: u32,
    budget: &mut usize,
    resolve_texture: &mut LocalTextureResolver<'_>,
) -> Result<Vec<ImageEffect>, ContentError> {
    let asset = instance["file"].as_str().unwrap_or("effect");
    check_preparation(options, asset)?;
    let mut graph = super::super::input::load_local_effect(assets, instance, props, options)
        .map_err(|error| super::super::input::local_effect_error(asset, error))?;
    let pixel_quad = after_local_graph
        && graph.targets.is_empty()
        && graph.history_copy.is_none()
        && matches!(graph.draws.as_slice(), [draw] if draw.target.is_none() && draw.binds.is_empty());
    graph.local |= force_local;
    if scope >= 32 {
        return Err(invalid(asset, "local effect scope exceeds32 effects"));
    }
    // Every declared target is checked before the first worker Prepare.
    for &scale in graph.targets.values() {
        target_extent(layer_extent, scale, asset)?;
    }
    let mut named = BTreeMap::new();
    let history = graph
        .history_copy
        .as_ref()
        .map(|copy| {
            let target = graph
                .targets
                .keys()
                .position(|name| name == &copy.destination)
                .ok_or_else(|| invalid(asset, "history declaration missing"))?;
            let id = LocalHistoryId {
                scope,
                target: target as u32,
            };
            let extent = target_extent(layer_extent, graph.targets[&copy.destination], asset)?;
            Ok::<_, ContentError>((id, extent))
        })
        .transpose()?;
    let mut current = Read {
        id: ReadId::Frame(LocalTargetId { scope, version: 0 }),
        extent: ingress_extent,
        sampling,
        anisotropy: input_anisotropy,
    };
    let output_anisotropy = target_anisotropy(target_sampling, asset)?;
    if let (Some(copy), Some((id, extent))) = (&graph.history_copy, history) {
        named.insert(
            copy.destination.clone(),
            Read {
                id: ReadId::History(id),
                extent,
                sampling: target_sampling,
                anisotropy: target_anisotropy(target_sampling, asset)?,
            },
        );
    }
    let mut previous = None;
    let mut result = Vec::with_capacity(graph.draws.len());
    for (index, draw) in graph.draws.into_iter().enumerate() {
        check_preparation(options, asset)?;
        // Open BEFORE resolving any active bind of the first targeted draw.
        if draw.target.is_some() && previous.is_none() {
            previous = Some(current);
        }
        let output_scale = draw
            .target
            .as_ref()
            .map(|name| {
                graph
                    .targets
                    .get(name)
                    .copied()
                    .ok_or_else(|| invalid(asset, "target declaration missing"))
            })
            .transpose()?;
        let output_extent = match output_scale {
            Some(scale) => target_extent(layer_extent, scale, asset)?,
            None => layer_extent,
        };
        let inputs = Inputs {
            implicit: current,
            previous,
            named: &named,
            binds: &draw.binds,
        };
        let local = LocalPass {
            scope,
            draw: (index + usize::from(history.is_some() && index > 0)) as u32,
            ingress_extent,
            output_sampling: target_sampling,
            pixel_quad,
        };
        let mut pass = prepare(
            assets,
            draw.source,
            options,
            Preparation {
                context: if graph.local {
                    PassContext::LocalEffect(local)
                } else {
                    PassContext::Effect
                },
                extent: output_extent,
                current_extent: current.extent,
                color: object_rgba,
                current_sampling: Some(sampling),
                source_copy: source_copy.take(),
                local: graph.local.then_some(&inputs),
                snapshot: None,
                lighting: None,
                owner: crate::ScriptOwner::Effect {
                    effect: scope,
                    pass: index as u32,
                },
            },
            budget,
            &mut |slot, name, budget, options| resolve_texture(index, slot, name, budget, options),
        )?;
        pass.output_scale = output_scale;
        if let Some(name) = draw.target {
            current = Read {
                id: ReadId::Frame(
                    local
                        .output()
                        .ok_or_else(|| invalid(asset, "local version overflow"))?,
                ),
                extent: output_extent,
                sampling: target_sampling,
                anisotropy: output_anisotropy,
            };
            named.insert(name, current);
        } else {
            current = Read {
                id: ReadId::Frame(
                    local
                        .output()
                        .ok_or_else(|| invalid(asset, "local version overflow"))?,
                ),
                extent: output_extent,
                sampling: target_sampling,
                anisotropy: output_anisotropy,
            };
            previous = None;
        }
        result.push(ImageEffect::AuthoredPass(Box::new(pass)));
        if index == 0
            && let (Some(copy), Some((destination, extent))) = (&graph.history_copy, history)
        {
            let source = named
                .get(&copy.source)
                .ok_or_else(|| invalid(asset, "copy source not produced"))?;
            let ReadId::Frame(source_id) = source.id else {
                return Err(invalid(asset, "copy source is not scratch"));
            };
            if source.extent != extent {
                return Err(invalid(asset, "history copy extent differs from source"));
            }
            result.push(ImageEffect::LocalCopy(LocalTargetCopy {
                local: LocalPass { draw: 1, ..local },
                source: source_id,
                destination,
                extent,
            }));
        }
    }
    check_preparation(options, asset)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::super::model::{SamplerBinding, Stage};
    use super::*;
    fn sampler(slot: u32) -> SamplerBinding {
        SamplerBinding {
            slot,
            texture_binding: 2 + slot * 2,
            sampler_binding: 3 + slot * 2,
            stages: vec![Stage::Fragment],
            asset: None,
        }
    }
    #[test]
    fn scale_is_finite_checked_and_subpixel_is_one() {
        assert_eq!(target_extent([7, 5], 2., "f").unwrap(), [3, 2]);
        assert_eq!(target_extent([1, 1], 4., "f").unwrap(), [1, 1]);
        for scale in [0., -1., f64::NAN, f64::INFINITY, f64::MIN_POSITIVE] {
            assert!(target_extent([7, 5], scale, "f").is_err());
        }
    }
    #[test]
    fn explicit_bind_replaces_alias_and_previous_is_sequence_snapshot_not_latest() {
        let sampling = TextureSampling {
            address: crate::TextureAddress::ClampToEdge,
            mag: crate::TextureFilter::Nearest,
            min: crate::TextureFilter::Nearest,
            mip: crate::TextureFilter::Nearest,
        };
        let ingress = Read {
            id: ReadId::Frame(LocalTargetId {
                scope: 3,
                version: 0,
            }),
            extent: [7, 5],
            sampling,
            anisotropy: 1,
        };
        let latest = Read {
            id: ReadId::Frame(LocalTargetId {
                scope: 3,
                version: 3,
            }),
            extent: [1, 1],
            sampling,
            anisotropy: 1,
        };
        let named = BTreeMap::from([("A".into(), latest)]);
        let binds = BTreeMap::from([(0, "A".into()), (2, "previous".into())]);
        let inputs = Inputs {
            implicit: latest,
            previous: Some(ingress),
            named: &named,
            binds: &binds,
        };
        let mut alias = sampler(2);
        alias.asset = Some("_rt_scene_forbidden".into());
        assert_eq!(
            inputs.resolve(&alias, "effect pass3").unwrap(),
            Some(ingress)
        );
        assert_eq!(
            inputs.resolve(&sampler(0), "effect pass3").unwrap(),
            Some(latest)
        );
        let outside = Inputs {
            previous: None,
            ..inputs
        };
        assert!(
            outside
                .resolve(&alias, "effect pass4")
                .unwrap_err()
                .to_string()
                .contains("slot2")
        );
        let unknown = BTreeMap::from([(0, "never-written".into())]);
        let unknown = Inputs {
            implicit: ingress,
            previous: Some(ingress),
            named: &named,
            binds: &unknown,
        };
        assert!(unknown.resolve(&sampler(0), "effect pass0").is_err());
    }
}
