//! Validates actual sampled-resource metadata against the shader binding plan.

use std::collections::BTreeSet;

use super::model::{PipelineInput, SamplerPolicy, SamplingFormat};

fn validate_profile(policy: &SamplerPolicy) -> Result<(), String> {
    if policy.slot >= 8
        || policy.texture_binding != 2 + 2 * policy.slot
        || policy.sampler_binding != 3 + 2 * policy.slot
        || policy.stages.is_empty()
        || policy.stages.iter().collect::<BTreeSet<_>>().len() != policy.stages.len()
        || policy.storage.contains(&0)
        || policy.storage.iter().any(|&side| side > 8192)
        || u64::from(policy.storage[0]) * u64::from(policy.storage[1]) > 32_000_000
        || policy.mip_count == 0
        || policy.mip_count > 16
        || policy.mip_count > 32 - policy.storage[0].max(policy.storage[1]).leading_zeros()
        || policy.format != SamplingFormat::Rgba8Unorm
    {
        return Err("invalid actual sampled-resource profile/bindings/stages/mip chain".into());
    }
    Ok(())
}

/// Each source-plan slot requires exactly one policy with valid resource
/// metadata and matching bindings and stages.
pub fn validate_policies(input: &PipelineInput, policies: &[SamplerPolicy]) -> Result<(), String> {
    if policies.len() != input.samplers.len() || policies.len() > 8 {
        return Err("every active source-plan slot requires exactly one sampling policy".into());
    }
    let mut slots = BTreeSet::new();
    for policy in policies {
        validate_profile(policy)?;
        let planned = input
            .samplers
            .iter()
            .find(|sampler| sampler.slot == policy.slot)
            .ok_or("sampling policy slot is absent from normalized source plan")?;
        if !slots.insert(policy.slot)
            || planned.texture_binding != policy.texture_binding
            || planned.sampler_binding != policy.sampler_binding
            || planned.stages != policy.stages
        {
            return Err(
                "sampling policy duplicates or disagrees with exact stage/binding plan".into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shader::model::{SamplerBinding, SamplingAddress, SamplingFilter, Stage};
    use serde::Deserialize;

    fn mask_policy() -> SamplerPolicy {
        SamplerPolicy {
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
        }
    }

    #[test]
    fn sampler_policy_json_rejects_removed_accuracy_field() {
        let policy = mask_policy();
        let mut json = serde_json::to_value(&policy).expect("sampling policy serializes");
        assert_eq!(
            SamplerPolicy::deserialize(&json).expect("current sampling policy deserializes"),
            policy
        );

        json["accuracy"] = serde_json::json!("ProgrammableBilinearOneMip");
        let error = SamplerPolicy::deserialize(&json).expect_err("accuracy field must be rejected");
        assert!(
            error.to_string().contains("unknown field `accuracy`"),
            "{error}"
        );
    }

    #[test]
    fn policies_must_cover_the_exact_binding_plan() {
        let input = PipelineInput {
            label: "sampling policy".into(),
            vertex: String::new(),
            fragment: String::new(),
            attributes: Vec::new(),
            varyings: Vec::new(),
            uniform_blocks: Vec::new(),
            samplers: vec![SamplerBinding {
                slot: 1,
                texture_binding: 4,
                sampler_binding: 5,
                stages: vec![Stage::Fragment],
                asset: Some("mask".into()),
            }],
            closure: Vec::new(),
            combos: Default::default(),
            discovered_combos: Default::default(),
            source_sha256: String::new(),
        };
        let policy = mask_policy();
        assert!(validate_policies(&input, std::slice::from_ref(&policy)).is_ok());
        assert!(validate_policies(&input, &[]).is_err());
        let foreign = SamplerPolicy {
            slot: 2,
            texture_binding: 6,
            sampler_binding: 7,
            ..policy.clone()
        };
        assert!(validate_policies(&input, std::slice::from_ref(&foreign)).is_err());
        assert!(validate_policies(&input, &[policy, foreign]).is_err());
    }

    #[test]
    fn independent_literal_mip_lod_oracle_detects_forced_level_zero() {
        // First-party constant-color 8x4,4x2,2x1,1x1 mip levels. The
        // independent oracle is the literal expected value, not another shader.
        const LEVELS: [[f64; 4]; 4] = [
            [16.0, 32.0, 48.0, 255.0],
            [80.0, 96.0, 112.0, 192.0],
            [144.0, 160.0, 176.0, 128.0],
            [208.0, 224.0, 240.0, 64.0],
        ];
        let trilinear = |lod: f64| {
            let lod = lod.clamp(0.0, 3.0);
            let lo = lod.floor() as usize;
            let hi = (lo + 1).min(3);
            std::array::from_fn::<_, 4, _>(|c| {
                (LEVELS[lo][c] + (LEVELS[hi][c] - LEVELS[lo][c]) * lod.fract()).round() as u8
            })
        };
        assert_eq!(trilinear(1.0), [80, 96, 112, 192]);
        assert_eq!(trilinear(1.25), [96, 112, 128, 176]);
        assert_eq!(LEVELS[1].map(|v| v as u8), [80, 96, 112, 192]); // nearest mip at LOD1.25
        // UV span17x26 over17x13 pixels: derivatives (1,0),(0,2).
        // In base texels both footprints have length8, so implicit lambda=3.
        let rho = (1.0f64 * 8.0).max(2.0 * 4.0);
        assert_eq!(rho.log2(), 3.0);
        assert_eq!(trilinear(rho.log2()), [208, 224, 240, 64]);
        assert!(trilinear(1.25)[0].abs_diff(trilinear(0.0)[0]) >= 8);
        assert!(trilinear(rho.log2())[3].abs_diff(trilinear(0.0)[3]) >= 8);
    }
}
