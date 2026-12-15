//! Two source-identified native Tint versions; no arbitrary shader interpretation.
use serde_json::Value;

use super::{
    ContentError, Tint, array, boolean, check_preparation, effect_material_state, imports, invalid,
    text, tint_values_resolved, unsupported,
};
use crate::{SceneLoadOptions, TintMask, TintMaskAmount, assets::Assets};

const NAME: &str = "effects/tint/effect.json";
pub(super) const LIBRARY: &str = "shaders/common_blending.h";
pub(super) const LIBRARY_SHA: &str =
    "f1cf5473991614784a7feafbd34c65b83a27851bfe9d763ca9c8c3fcbb2dcc6b";

/// None means infer MASK from the effective slot-one binding, not from a default asset.
pub(super) fn effective_combos(
    instance: &Value,
    material: &Value,
) -> Result<(u32, Option<u32>), ContentError> {
    for pass in [material, instance] {
        if let Some(combos) = pass.get("combos") {
            let combos = combos
                .as_object()
                .ok_or_else(|| invalid(NAME, "combos must be an object"))?;
            for (key, value) in combos {
                if !["BLENDMODE", "MASK"].contains(&key.as_str()) {
                    return Err(unsupported(NAME, format!("tint combo {key}")));
                }
                if value.as_u64().and_then(|n| u32::try_from(n).ok()).is_none() {
                    return Err(invalid(NAME, format!("combo {key} must be u32")));
                }
            }
        }
        if let Some(values) = pass.get("constantshadervalues") {
            let values = values
                .as_object()
                .ok_or_else(|| invalid(NAME, "constants must be an object"))?;
            for key in values.keys() {
                if !["alpha", "color"].contains(&key.as_str()) {
                    return Err(unsupported(NAME, format!("tint constant {key}")));
                }
            }
        }
        for field in ["target", "bind"] {
            if pass.get(field).is_some() {
                return Err(unsupported(NAME, format!("tint {field}")));
            }
        }
    }
    for field in [
        "shader",
        "material",
        "blending",
        "depthtest",
        "depthwrite",
        "cullmode",
    ] {
        if instance.get(field).is_some() {
            return Err(unsupported(
                NAME,
                format!("native Tint instance {field} override"),
            ));
        }
    }
    let combo = |key: &str| -> Result<Option<u32>, ContentError> {
        instance["combos"]
            .get(key)
            .or_else(|| material["combos"].get(key))
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| invalid(NAME, format!("combo {key} must be u32")))
            })
            .transpose()
    };
    let blend = combo("BLENDMODE")?.unwrap_or(30);
    if !Tint::BLEND_MODES.contains(&blend) {
        return Err(unsupported(NAME, format!("tint blend mode {blend}")));
    }
    let mask = combo("MASK")?;
    if mask.is_some_and(|value| value > 1) {
        return Err(unsupported(NAME, "tint MASK must be 0 or 1"));
    }
    Ok((blend, mask))
}

/// Whether the effective Tint stages and their blending library are one of the
/// two closed native versions. Any other source (a pack's modified `tint.frag`) compiles on the
/// authored route like modified pulse (decision `scene/modified-tint-authored-path`) instead of refusing.
pub(super) fn native_sources(
    assets: &Assets,
    options: &SceneLoadOptions<'_>,
) -> Result<bool, ContentError> {
    let vertex = "shaders/effects/tint.vert";
    let fragment = "shaders/effects/tint.frag";
    check_preparation(Some(options), vertex)?;
    let (vertex_source, _) =
        assets.read_with_origin_bounded(vertex, crate::shader::input::STAGE_BYTES)?;
    check_preparation(Some(options), fragment)?;
    let (fragment_source, _) =
        assets.read_with_origin_bounded(fragment, crate::shader::input::STAGE_BYTES)?;
    check_preparation(Some(options), fragment)?;
    Ok(native_library(assets, Some(options))?
        && super::fingerprint(&vertex_source) == 0x2a7ca2f0d27b7135
        && [0x48f1c28a4c11348c, 0x606220ac2a6e9e52].contains(&super::fingerprint(&fragment_source)))
}

fn known_shader(
    assets: &Assets,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<TintMaskAmount, ContentError> {
    let vertex = "shaders/effects/tint.vert";
    let fragment = "shaders/effects/tint.frag";
    check_preparation(options, vertex)?;
    super::verify_identity(
        &assets.read(vertex)?,
        &[0x2a7ca2f0d27b7135],
        vertex,
        "modified shader has no native implementation",
    )?;
    check_preparation(options, fragment)?;
    let bytes = assets.read(fragment)?;
    let amount = match super::fingerprint(&bytes) {
        0x48f1c28a4c11348c => TintMaskAmount::ReplaceAlpha,
        0x606220ac2a6e9e52 => TintMaskAmount::MultiplyAlpha,
        _ => {
            return Err(unsupported(
                fragment,
                "modified shader has no native implementation",
            ));
        }
    };
    // The native blend equations use the pinned built-in blending library. The
    // two closed stage sources do not grant authority to replace dependencies.
    // An effect-local shared root may omit the helper because native WGSL does
    // not compile GLSL; a present shared helper must be the pinned library.
    if !native_library(assets, options)? {
        return Err(unsupported(
            LIBRARY,
            "custom native Tint dependency override",
        ));
    }
    Ok(amount)
}

/// Whether the blending library the stages would include is the built-in one.
fn native_library(
    assets: &Assets,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<bool, ContentError> {
    check_preparation(options, LIBRARY)?;
    let library =
        assets.read_optional_with_origin_bounded(LIBRARY, crate::shader::input::STAGE_BYTES)?;
    check_preparation(options, LIBRARY)?;
    Ok(library.is_none_or(|(bytes, origin)| {
        origin == "shared" && crate::shader::input::digest(&bytes) == LIBRARY_SHA
    }))
}

pub(super) fn load(
    assets: &Assets,
    effect: &Value,
    props: &Value,
    imports: &mut imports::TextureImports<'_>,
    budget: &mut usize,
    options: Option<&SceneLoadOptions<'_>>,
) -> Result<(Tint, Option<String>), ContentError> {
    let amount = known_shader(assets, options)?;
    let (plan, material, material_name) =
        imports::BindingPlan::native_effect(assets, effect, props, options)?;
    assets.diagnose_pass_constant_animations(&material_name, &material);
    let material_pass = &array(&material, "passes", &material_name)?[0];
    if text(material_pass, "shader", &material_name)? != "effects/tint" {
        return Err(unsupported(&material_name, "modified tint material"));
    }
    effect_material_state(material_pass, &material_name)?;
    let instances = array(effect, "passes", NAME)?;
    if instances.len() != 1 {
        return Err(unsupported(NAME, "tint pass count other than one"));
    }
    let pass = &instances[0];
    let (_, explicit_mask) = effective_combos(pass, material_pass)?;
    plan.tint_slots()?;
    let enabled = boolean(effect.get("visible"), true, props, NAME)?;
    let active_mask = explicit_mask.unwrap_or(u32::from(plan.has_binding(1))) == 1;
    let (mut tint, script) = tint_values_resolved(effect, pass, material_pass, props, NAME)?;
    if enabled && active_mask {
        let default = (amount == TintMaskAmount::ReplaceAlpha).then_some("util/white");
        let source = plan.resolve_tint_mask(imports, assets, default, budget, options)?;
        tint.mask = Some(TintMask { source, amount });
    }
    plan.verify(assets, options)?;
    Ok((tint, script))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn effective_combo_precedence_and_strict_supported_domain() {
        let material = serde_json::json!({"combos":{"BLENDMODE":0,"MASK":1}});
        assert_eq!(
            effective_combos(&Value::Null, &material).unwrap(),
            (0, Some(1))
        );
        assert_eq!(
            effective_combos(&serde_json::json!({"combos":{"MASK":0}}), &material).unwrap(),
            (0, Some(0))
        );
        // The shader default (BLENDMODE absent everywhere) is the Tint mode 30.
        assert_eq!(
            effective_combos(&Value::Null, &Value::Null).unwrap(),
            (30, None)
        );
        assert_eq!(
            effective_combos(&serde_json::json!({"combos":{"BLENDMODE":31}}), &material).unwrap(),
            (31, Some(1))
        );
        assert_eq!(
            effective_combos(&serde_json::json!({"combos":{"BLENDMODE":26}}), &material).unwrap(),
            (26, Some(1))
        );
        for bad in [
            serde_json::json!({"combos":{"MASK":2}}),
            serde_json::json!({"combos":{"BLENDMODE":33}}),
            serde_json::json!({"combos":{"UNKNOWN":0}}),
            serde_json::json!({"combos":{"MASK":-1}}),
            serde_json::json!({"constantshadervalues":{"unused":0}}),
        ] {
            assert!(effective_combos(&bad, &material).is_err());
        }
    }
    #[test]
    fn material_defaults_and_instance_values_keep_color_module_semantics() {
        let effect = serde_json::json!({"passes":[{"combos":{"BLENDMODE":0},"constantshadervalues":{"alpha":0.5}}]});
        let material =
            serde_json::json!({"constantshadervalues":{"alpha":0.25,"color":"0.75 0.5 0.25"}});
        let (tint, script) =
            tint_values_resolved(&effect, &effect["passes"][0], &material, &Value::Null, NAME)
                .unwrap();
        assert_eq!(tint.alpha, 0.5);
        assert_eq!(tint.color, [0.75, 0.5, 0.25]);
        assert!(tint.mask.is_none());
        assert!(script.is_none());
    }
}
