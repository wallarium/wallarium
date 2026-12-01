//! Parser for the explicit deterministic orthographic shake port policy.
use serde_json::Value;

use super::{boolean, number};
use crate::{CameraShake, ContentError, invalid};

pub(super) fn parse(
    general: &Value,
    props: &Value,
    asset: &str,
) -> Result<Option<CameraShake>, ContentError> {
    if !boolean(general.get("camerashake"), false, props, asset)? {
        return Ok(None);
    }
    let value = CameraShake {
        amplitude: number(general.get("camerashakeamplitude"), 0.0, props, asset)?,
        roughness: number(general.get("camerashakeroughness"), 0.0, props, asset)?,
        speed: number(general.get("camerashakespeed"), 0.0, props, asset)?,
    };
    if !(0.0..=64.0).contains(&value.amplitude)
        || !(0.0..=1.0).contains(&value.roughness)
        || !(0.0..=64.0).contains(&value.speed)
    {
        return Err(invalid(
            asset,
            "camera shake outside amplitude/speed 0..64 or roughness 0..1",
        ));
    }
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn defaults_wrappers_properties_and_disabled_metadata() {
        assert_eq!(
            parse(
                &json!({"camerashake":false,"camerashakeamplitude":{"script":"x"}}),
                &Value::Null,
                "scene"
            )
            .unwrap(),
            None
        );
        assert_eq!(
            parse(&json!({"camerashake":true}), &Value::Null, "scene").unwrap(),
            Some(CameraShake {
                amplitude: 0.,
                roughness: 0.,
                speed: 0.
            })
        );
        let props = json!({"amp":{"value":0.5}});
        assert_eq!(parse(&json!({"camerashake":{"value":true},"camerashakeamplitude":{"user":"amp"},"camerashakeroughness":0.1,"camerashakespeed":1.}), &props, "scene").unwrap(), Some(CameraShake { amplitude:0.5, roughness:0.1, speed:1. }));
    }

    #[test]
    fn rejects_scripts_types_and_each_bound() {
        for (key, value) in [
            ("camerashake", json!({"value":true,"script":"x"})),
            ("camerashakeamplitude", json!({"value":0.5,"script":"x"})),
            ("camerashakeroughness", json!(1.01)),
            ("camerashakespeed", json!(-1)),
            ("camerashakeamplitude", json!(64.01)),
            ("camerashakespeed", json!(64.01)),
            ("camerashakeroughness", json!(-0.01)),
            ("camerashakeamplitude", json!("0.5")),
        ] {
            let mut general = json!({"camerashake":true});
            general[key] = value;
            assert!(parse(&general, &Value::Null, "scene").is_err(), "{key}");
        }
    }
}
