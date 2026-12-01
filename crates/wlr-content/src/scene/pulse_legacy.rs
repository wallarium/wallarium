//! Closed legacy pulse admission: audio screen is native; time/noise remains authored.
use serde_json::Value;

use super::{array, combo, invalid, number, optional_array, unsupported, vector};
use crate::{AudioPulse, ContentError, assets::Assets};

const VERTEX: &str = "24bd548d86f7487f609b7e63c9fe44296369846a03f8c8ba7fad237ec31aa9bd";
const FRAGMENT: &str = "9d331b3a7fd14fb775fff5fdbfc11de571ff06a71aad426b0512afcf967e0399";
const NAME: &str = "effects/pulse/effect.json";

pub(super) fn load(
    assets: &Assets,
    effect: &Value,
    props: &Value,
    budget: &mut usize,
) -> Result<Option<AudioPulse>, ContentError> {
    if !closure_matches(assets)? {
        return Ok(None);
    }
    for field in [
        "shader",
        "material",
        "blending",
        "depthtest",
        "depthwrite",
        "cullmode",
        "target",
        "bind",
    ] {
        if effect.get(field).is_some() {
            return Err(unsupported(NAME, format!("legacy pulse instance {field}")));
        }
    }
    let passes = array(effect, "passes", NAME)?;
    let [pass] = passes else {
        return Err(unsupported(NAME, "legacy pulse needs one instance pass"));
    };
    for field in [
        "shader",
        "material",
        "blending",
        "depthtest",
        "depthwrite",
        "cullmode",
        "target",
        "bind",
    ] {
        if pass.get(field).is_some() {
            return Err(unsupported(NAME, format!("legacy pulse pass {field}")));
        }
    }
    super::reject_native_texture_imports(pass, props, NAME)?;
    let mut pulse = controls(pass, props)?;
    // No `textures` overrides no slot: MASK stays off, no mask (decision `shaders/pulse-pass-no-slot-override`).
    if pass.get("textures").is_none() {
        return Ok(Some(pulse));
    }
    let textures = array(pass, "textures", NAME)?;
    if textures.len() != 3 || !textures[0].is_null() {
        return Err(unsupported(
            NAME,
            "legacy audio pulse needs current image and three texture slots",
        ));
    }
    // Slot one belongs to the inactive non-audio branch. Slot two's opacity-mask
    // binding follows the existing native pulse mask policy; no arbitrary alias.
    let mask = textures[2]
        .as_str()
        .ok_or_else(|| invalid(NAME, "legacy pulse mask must be a texture name"))?;
    let path = format!("materials/{mask}.tex");
    let bytes = assets.read(&path)?;
    let mut limits = assets.limits;
    limits.decoded_bytes = limits
        .decoded_bytes
        .min(limits.scene_decoded_bytes.saturating_sub(*budget));
    let mut texture = crate::texture::decode_material_texture(&bytes, &path, limits)?;
    if texture.mips.len() != 1
        || texture.info.sampling.address != crate::TextureAddress::ClampToEdge
        || texture.info.sampling.mag != crate::TextureFilter::Linear
    {
        return Err(unsupported(
            &path,
            "legacy pulse mask requires linear clamp sampling",
        ));
    }
    pulse.mask_uv_scale = std::array::from_fn(|axis| {
        texture.info.logical[axis] as f32 / texture.info.storage[axis] as f32
    });
    let mask = texture.take_first_rgba_mip(&path)?;
    *budget = budget
        .checked_add(mask.rgba.len())
        .ok_or_else(|| invalid(&path, "mask budget overflow"))?;
    pulse.mask = Some(mask.into());
    Ok(Some(pulse))
}

pub(super) fn closure_matches(assets: &Assets) -> Result<bool, ContentError> {
    // Name/instance combos grant no authority to read fixed stage paths. Resolve
    // the winning graph and material first; renamed authored materials retain
    // their original route, precedence and diagnostics without probing pulse.*.
    for (path, expected) in [
        (
            NAME,
            "c3f8959cf9e371a35b9c2829b67173f5bd25764c49ac73696b36159516b999ed",
        ),
        (
            "materials/effects/pulse.json",
            "76a64c2e4e0b72c056b7dc3e35f333ca5fbc3b04b345b3bdccbedd3f2334deee",
        ),
    ] {
        let Some((bytes, _)) =
            assets.read_optional_with_origin_bounded(path, crate::shader::input::STAGE_BYTES)?
        else {
            return Ok(false);
        };
        if crate::shader::input::digest(&bytes) != expected {
            return Ok(false);
        }
    }
    let Some((vertex, _)) = assets.read_optional_with_origin_bounded(
        "shaders/effects/pulse.vert",
        crate::shader::input::STAGE_BYTES,
    )?
    else {
        return Ok(false);
    };
    let vertex = crate::shader::input::digest(&vertex);
    if vertex != VERTEX {
        return Ok(false);
    }
    let Some((fragment, _)) = assets.read_optional_with_origin_bounded(
        "shaders/effects/pulse.frag",
        crate::shader::input::STAGE_BYTES,
    )?
    else {
        return Ok(false);
    };
    if !stage_pair(&vertex, &crate::shader::input::digest(&fragment)) {
        return Ok(false);
    }
    let Some((library, _)) = assets.read_optional_with_origin_bounded(
        "shaders/common_blending.h",
        crate::shader::input::STAGE_BYTES,
    )?
    else {
        return Ok(false);
    };
    Ok(crate::shader::input::digest(&library)
        == "f1cf5473991614784a7feafbd34c65b83a27851bfe9d763ca9c8c3fcbb2dcc6b")
}

/// Makes metadata inference explicit only for this complete source closure.
/// The supplied fragment remains unchanged; its own time/noise/pow/mask and
/// saturation expressions are compiled by the ordinary authored pipeline.
pub(super) fn authored_instance(
    assets: &Assets,
    effect: &Value,
    props: &Value,
) -> Result<Option<Value>, ContentError> {
    if effect.get("file").and_then(Value::as_str) != Some(NAME) {
        return Ok(None);
    }
    let Some(passes) = effect.get("passes").and_then(Value::as_array) else {
        return Ok(None);
    };
    let [pass] = passes.as_slice() else {
        return Ok(None);
    };
    // The pre-existing classifier owns every explicit spelling/value, including
    // case-insensitive sorted override precedence. Only an absent combo needs
    // this legacy source-metadata default inference.
    if pass
        .get("combos")
        .and_then(Value::as_object)
        .is_some_and(|combos| {
            combos
                .keys()
                .any(|key| key.eq_ignore_ascii_case("AUDIOPROCESSING"))
        })
    {
        return Ok(None);
    }
    if !closure_matches(assets)? {
        return Ok(None);
    }
    Ok(Some(explicit_non_audio(effect, props)?))
}

fn explicit_non_audio(effect: &Value, props: &Value) -> Result<Value, ContentError> {
    let passes = array(effect, "passes", NAME)?;
    let [pass] = passes else {
        return Err(unsupported(NAME, "legacy non-audio needs one pass"));
    };
    for value in [effect, pass] {
        for field in [
            "shader",
            "material",
            "blending",
            "depthtest",
            "depthwrite",
            "cullmode",
            "target",
            "bind",
        ] {
            if value.get(field).is_some() {
                return Err(unsupported(
                    NAME,
                    format!("legacy non-audio override {field}"),
                ));
            }
        }
    }
    if let Some(combos) = pass.get("combos") {
        for key in combos
            .as_object()
            .ok_or_else(|| invalid(NAME, "combos must be an object"))?
            .keys()
        {
            if ![
                "AUDIOPROCESSING",
                "BLENDMODE",
                "PULSEALPHA",
                "PULSECOLOR",
                "MASK",
            ]
            .contains(&key.as_str())
            {
                return Err(unsupported(NAME, format!("legacy non-audio combo {key}")));
            }
        }
    }
    if combo(pass, "AUDIOPROCESSING", 0, NAME)? != 0 || combo(pass, "BLENDMODE", 9, NAME)? != 9 {
        return Err(unsupported(
            NAME,
            "legacy non-audio requires channel zero and additive color blending",
        ));
    }
    super::reject_native_texture_imports(pass, props, NAME)?;
    // No `textures` keeps the material slots: noise from its `default`, no mask.
    let textures = optional_array(pass, "textures", NAME)?;
    // The opacity mask slot is optional: without it the editor leaves MASK off.
    let has_mask = textures.get(2).is_some_and(Value::is_string);
    if !textures.is_empty()
        && (!(2..=3).contains(&textures.len())
            || !textures[0].is_null()
            || !textures[1].is_string()
            || textures
                .get(2)
                .is_some_and(|slot| !slot.is_string() && !slot.is_null()))
    {
        return Err(unsupported(
            NAME,
            "legacy non-audio needs current image, noise and optional mask",
        ));
    }
    let mask = combo(pass, "MASK", u32::from(has_mask), NAME)?;
    if mask > 1 {
        return Err(invalid(NAME, "legacy non-audio MASK outside zero or one"));
    }
    // One owned JSON instance copy is needed to add inferred combos; shader,
    // constants, texture bytes, properties and the original instance stay intact.
    let mut explicit = effect.clone();
    let pass = &mut explicit["passes"][0];
    if pass.get("combos").is_none() {
        pass["combos"] = serde_json::json!({});
    }
    pass["combos"]["AUDIOPROCESSING"] = serde_json::json!(0);
    pass["combos"]["MASK"] = serde_json::json!(mask);
    Ok(explicit)
}

fn stage_pair(vertex: &str, fragment: &str) -> bool {
    vertex == VERTEX && fragment == FRAGMENT
}

fn controls(pass: &Value, props: &Value) -> Result<AudioPulse, ContentError> {
    if let Some(combos) = pass.get("combos") {
        for key in combos
            .as_object()
            .ok_or_else(|| invalid(NAME, "combos must be an object"))?
            .keys()
        {
            if !["AUDIOPROCESSING", "BLENDMODE", "PULSEALPHA", "PULSECOLOR"].contains(&key.as_str())
            {
                return Err(unsupported(NAME, format!("legacy pulse combo {key}")));
            }
        }
    }
    let channel = combo(pass, "AUDIOPROCESSING", 0, NAME)?;
    if channel == 0 {
        return Err(unsupported(
            NAME,
            "legacy non-audio pulse requires authored preparation",
        ));
    }
    if !(1..=3).contains(&channel) || combo(pass, "BLENDMODE", 9, NAME)? != 7 {
        return Err(unsupported(
            NAME,
            "legacy audio pulse requires screen blending and channel 1..3",
        ));
    }
    let color = combo(pass, "PULSECOLOR", 1, NAME)?;
    let alpha = combo(pass, "PULSEALPHA", 0, NAME)?;
    if color > 1 || alpha > 1 {
        return Err(invalid(
            NAME,
            "legacy pulse boolean combo outside zero or one",
        ));
    }
    let values = &pass["constantshadervalues"];
    let key = |name: &str| format!("ui_editor_properties_{name}");
    let scalar = |name: &str, default| number(values.get(key(name)), default, props, NAME);
    let low = scalar("frequency_min", 0.)?;
    let high = scalar("frequency_max", 1.)?;
    let bounds = vector(values.get(key("audio_bounds")), [0.5, 1.5], props, NAME)?;
    let exponent = scalar("audio_exponent", 1.)?;
    let amount = scalar("audio_amount", 1.)?;
    if low.fract() != 0.
        || high.fract() != 0.
        || low < 0.
        || high < low
        || high > 15.
        || bounds[0] >= bounds[1]
        || !(0. ..=4.).contains(&exponent)
        || !(0. ..=2.).contains(&amount)
    {
        return Err(invalid(
            NAME,
            "legacy pulse response outside bounded ordered bands/parameters",
        ));
    }
    Ok(AudioPulse {
        mask_uv_scale: [1.; 2],
        mask: None,
        channel,
        frequencies: [low as usize, high as usize],
        bounds,
        exponent,
        amount,
        blend_mode: 7,
        tints: [
            vector(values.get(key("tint_low")), [1.; 3], props, NAME)?,
            vector(values.get(key("tint_high")), [1.; 3], props, NAME)?,
        ],
        pulse_color: color == 1,
        pulse_alpha: alpha == 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn complete_pair_and_active_ui_aliases_are_required() {
        assert!(stage_pair(VERTEX, FRAGMENT));
        assert!(!stage_pair(VERTEX, "changed"));
        assert!(!stage_pair("changed", FRAGMENT));
        let pass = json!({"combos":{"AUDIOPROCESSING":3,"BLENDMODE":7},"constantshadervalues":{
            "ui_editor_properties_frequency_min":0,"ui_editor_properties_frequency_max":0,
            "ui_editor_properties_audio_bounds":"0.5 1.5","ui_editor_properties_audio_exponent":0.5,
            "ui_editor_properties_audio_amount":2,"ui_editor_properties_tint_low":"1 0.9176470588235294 0.9176470588235294",
            "ui_editor_properties_tint_high":"0.6901960784313725 0 0","ui_editor_properties_pulse_bounds":"0 0"}});
        let pulse = controls(&pass, &Value::Null).unwrap();
        assert_eq!(pulse.frequencies, [0, 0]);
        assert_eq!(pulse.bounds, [0.5, 1.5]);
        assert_eq!(pulse.exponent, 0.5);
        assert_eq!(pulse.amount, 2.);
        assert_eq!(pulse.blend_mode, 7);
        assert_eq!(pulse.channel, 3);
        assert!(pulse.pulse_color);
        assert!(!pulse.pulse_alpha);
    }
    #[test]
    fn no_guessed_channel_default_or_unknown_combo() {
        for pass in [
            json!({"combos":{"BLENDMODE":9}}),
            json!({"combos":{"AUDIOPROCESSING":3,"BLENDMODE":7,"MASK":0}}),
            json!({"combos":{"AUDIOPROCESSING":3,"BLENDMODE":7},"constantshadervalues":{"ui_editor_properties_frequency_max":16}}),
        ] {
            assert!(controls(&pass, &Value::Null).is_err());
        }
    }
    #[test]
    fn non_audio_adapter_preserves_source_inputs_and_material_defaults() {
        let original = serde_json::json!({"file":NAME,"passes":[{
            "combos":{"BLENDMODE":9},"textures":[null,"util/noise","selected-mask"],
            "constantshadervalues":{"ui_editor_properties_noise_amount":0.2,"ui_editor_properties_noise_speed":0.5,"ui_editor_properties_power":1,"ui_editor_properties_pulse_amount":0,"ui_editor_properties_pulse_phase":5,"ui_editor_properties_pulse_speed":10}
        }]});
        let explicit = explicit_non_audio(&original, &Value::Null).unwrap();
        assert_eq!(explicit["passes"][0]["combos"]["AUDIOPROCESSING"], 0);
        assert_eq!(explicit["passes"][0]["combos"]["MASK"], 1);
        let mut expected = original.clone();
        expected["passes"][0]["combos"]["AUDIOPROCESSING"] = serde_json::json!(0);
        expected["passes"][0]["combos"]["MASK"] = serde_json::json!(1);
        assert_eq!(
            explicit, expected,
            "only two inferred combo values may change"
        );
        assert!(
            original["passes"][0]["combos"]
                .get("AUDIOPROCESSING")
                .is_none()
        );
        let mut disabled_mask = original.clone();
        disabled_mask["passes"][0]["combos"]["MASK"] = serde_json::json!(0);
        assert_eq!(
            explicit_non_audio(&disabled_mask, &Value::Null).unwrap()["passes"][0]["combos"]["MASK"],
            0
        );
        let mut audio = original.clone();
        audio["passes"][0]["combos"]["AUDIOPROCESSING"] = serde_json::json!(3);
        assert!(explicit_non_audio(&audio, &Value::Null).is_err());
        let mut foreign = original;
        foreign["passes"][0]["combos"]["audioProcessing"] = serde_json::json!(0);
        assert!(explicit_non_audio(&foreign, &Value::Null).is_err());
    }

    /// 2866203962 shape: a pass without `textures` keeps the material slots.
    #[test]
    fn non_audio_adapter_without_texture_overrides_keeps_material_defaults() {
        let bare = json!({"file":NAME,"passes":[{"combos":{"BLENDMODE":9},
            "constantshadervalues":{"ui_editor_properties_pulse_speed":1.35}}]});
        let explicit = explicit_non_audio(&bare, &Value::Null).unwrap();
        assert_eq!(explicit["passes"][0]["combos"]["MASK"], 0);
        assert!(explicit["passes"][0].get("textures").is_none());
        let null = json!({"file":NAME,"passes":[{"combos":{"BLENDMODE":9},"textures":null}]});
        assert!(explicit_non_audio(&null, &Value::Null).is_err());
    }

    #[test]
    fn non_audio_adapter_without_mask_slot_disables_mask() {
        let unmasked = json!({"file":NAME,"passes":[{
            "textures":[null,"util/noise"],
            "constantshadervalues":{"ui_editor_properties_pulse_amount":0.44}
        }]});
        let explicit = explicit_non_audio(&unmasked, &Value::Null).unwrap();
        assert_eq!(explicit["passes"][0]["combos"]["AUDIOPROCESSING"], 0);
        assert_eq!(explicit["passes"][0]["combos"]["MASK"], 0);
        let mut nulled = unmasked.clone();
        nulled["passes"][0]["textures"] = json!([null, "util/noise", null]);
        assert_eq!(
            explicit_non_audio(&nulled, &Value::Null).unwrap()["passes"][0]["combos"]["MASK"],
            0
        );
        let mut missing_noise = unmasked;
        missing_noise["passes"][0]["textures"] = json!([null]);
        assert!(explicit_non_audio(&missing_noise, &Value::Null).is_err());
    }

    #[test]
    fn renamed_graph_and_explicit_audio_routes_do_not_probe_legacy_stages() {
        struct Directory(std::path::PathBuf);
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Directory(std::env::temp_dir().join(format!(
                "wlr-legacy-pulse-route-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            )));
        std::fs::create_dir_all(root.0.join("effects/pulse")).unwrap();
        std::fs::write(
            root.0.join("effects/pulse/effect.json"),
            br#"{"passes":[{"material":"materials/renamed.json"}]}"#,
        )
        .unwrap();
        let assets = Assets::open(&root.0, None, crate::Limits::default()).unwrap();
        // No materials/renamed.json, materials/effects/pulse.json or pulse stages
        // exist. New classification must preserve the earlier planner's authority.
        for combos in [
            json!({}),
            json!({"AUDIOPROCESSING":0}),
            json!({"audioProcessing":0,"AUDIOPROCESSING":1}),
            json!({"audioprocessing":"old-diagnostic-owner"}),
        ] {
            let effect = json!({"file":NAME,"passes":[{"combos":combos}]});
            assert!(
                authored_instance(&assets, &effect, &Value::Null)
                    .unwrap()
                    .is_none()
            );
            assert!(
                load(&assets, &effect, &Value::Null, &mut 0)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[ignore = "exact private selected package; central bounded CPU source gate"]
    fn selected_legacy_pulse_closure_and_non_audio_frontend() {
        let root = std::path::PathBuf::from(
            std::env::var_os("WLR_CAM03_PROJECT").expect("selected exact fixture"),
        );
        let shared = std::env::var_os("WLR_CAM03_ASSETS").map(std::path::PathBuf::from);
        let assets = Assets::open(&root, shared.as_deref(), crate::Limits::default()).unwrap();
        let metadata = crate::load_project(&root).unwrap();
        let scene_bytes = assets.read("scene.json").unwrap();
        assert_eq!(
            crate::shader::input::digest(&scene_bytes),
            "937ec11092a411afd4f5a4254246104b6ec48f44bc236786512646e96a71bb70"
        );
        let data: Value = serde_json::from_slice(&scene_bytes).unwrap();
        let effects = data["objects"][0]["effects"].as_array().unwrap();
        let pulse: Vec<_> = effects.iter().filter(|e| e["file"] == NAME).collect();
        assert_eq!(pulse.len(), 2);
        assert!(closure_matches(&assets).unwrap());
        let mut budget = 0;
        let native = load(&assets, pulse[0], metadata.properties(), &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(native.mask_uv_scale, [0.625, 0.52734375]);
        assert_eq!(native.channel, 3);
        assert_eq!(native.blend_mode, 7);
        let normalized = authored_instance(&assets, pulse[1], metadata.properties())
            .unwrap()
            .unwrap();
        let options = crate::SceneLoadOptions {
            shader_host: &crate::shader::worker::NoCompileHost,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
            cancel: &|| false,
        };
        let source = crate::shader::input::load_effect(
            &assets,
            &normalized,
            metadata.properties(),
            &options,
        )
        .unwrap();
        let input = crate::shader::frontend::prepare(&source).unwrap();
        assert_eq!(input.combos["AUDIOPROCESSING"], 0);
        assert_eq!(input.combos["MASK"], 1);
        assert_eq!(
            input.samplers.iter().map(|s| s.slot).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(
            !input
                .uniform_blocks
                .iter()
                .flat_map(|b| &b.fields)
                .any(|f| f.name.starts_with("g_AudioSpectrum"))
        );
    }
}
