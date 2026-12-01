//! Parser of authored `light` objects and the scene's light settings
//! (`general.ambientcolor`, `skylightcolor`, `lightconfig`).
use serde_json::Value;

use super::{boolean, number, vector};
use crate::lighting::MAX_LIGHTS_PER_KIND;
use crate::{
    ContentError, LightCounts, LightKind, SceneLight, SceneLighting, invalid, unsupported,
};

/// Reads every light object (hidden ones too: they keep their combo slot
/// with zero colour) and the global light settings.
pub(super) fn parse(
    general: &Value,
    objects: &[Value],
    props: &Value,
    asset: &str,
) -> Result<SceneLighting, ContentError> {
    // Upstream defaults both colours to black (WallpaperParser.cpp). Older
    // scenes without lighting write them as `null` (1230691478): no colour.
    let colour = |key: &str| {
        let value = general.get(key).filter(|value| !value.is_null());
        vector(value, [0.0; 3], props, asset)
    };
    let ambient = colour("ambientcolor")?;
    let skylight = colour("skylightcolor")?;
    let mut lights = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        if let Some(kind) = object.get("light") {
            lights.push(light(index, object, kind, props, asset)?);
        }
    }
    let counts = match general.get("lightconfig") {
        None | Some(Value::Null) => LightCounts {
            point: count(&lights, LightKind::Point),
            spot: count(&lights, LightKind::Spot),
            directional: count(&lights, LightKind::Directional),
        },
        Some(config) => {
            let config = config
                .as_object()
                .ok_or_else(|| invalid(asset, "lightconfig must be an object"))?;
            let slots = |key: &str| -> Result<u32, ContentError> {
                match config.get(key) {
                    None | Some(Value::Null) => Ok(0),
                    Some(value) => value
                        .as_u64()
                        .filter(|n| *n <= u64::from(MAX_LIGHTS_PER_KIND))
                        .map(|n| n as u32)
                        .ok_or_else(|| {
                            unsupported(
                                asset,
                                format!("lightconfig {key} outside 0..={MAX_LIGHTS_PER_KIND}"),
                            )
                        }),
                }
            };
            LightCounts {
                point: slots("point")?,
                spot: slots("spot")?,
                directional: slots("directional")?,
            }
        }
    };
    Ok(SceneLighting {
        ambient,
        skylight,
        counts,
        lights,
    })
}

fn count(lights: &[SceneLight], kind: LightKind) -> u32 {
    let n = lights.iter().filter(|light| light.kind == kind).count();
    u32::try_from(n)
        .unwrap_or(u32::MAX)
        .min(MAX_LIGHTS_PER_KIND)
}

fn light(
    index: usize,
    object: &Value,
    kind: &Value,
    props: &Value,
    asset: &str,
) -> Result<SceneLight, ContentError> {
    let kind = match kind.as_str() {
        Some("point") => LightKind::LegacyPoint,
        Some("lpoint") => LightKind::Point,
        Some("lspot") => LightKind::Spot,
        Some("ldirectional") => LightKind::Directional,
        Some(other) => {
            return Err(unsupported(
                asset,
                format!("light type {}", other.escape_debug()),
            ));
        }
        None => return Err(invalid(asset, "light type must be a string")),
    };
    // Volumetric shafts are drawn geometry of their own, not material lighting.
    if boolean(object.get("castvolumetrics"), false, props, asset)? {
        return Err(unsupported(asset, "volumetric light"));
    }
    let angles = vector(object.get("angles"), [0.0; 3], props, asset)?;
    if angles[0] != 0.0 || angles[1] != 0.0 {
        return Err(unsupported(asset, "light rotation about X or Y"));
    }
    let light = SceneLight {
        object: index,
        kind,
        color: vector(object.get("color"), [1.0; 3], props, asset)?,
        intensity: number(object.get("intensity"), 1.0, props, asset)?,
        radius: number(object.get("radius"), 0.0, props, asset)?,
        exponent: number(object.get("exponent"), 1.0, props, asset)?,
        origin: vector(object.get("origin"), [0.0; 3], props, asset)?,
        angle: angles[2],
        inner_cone: number(object.get("innercone"), 0.0, props, asset)?,
        outer_cone: number(object.get("outercone"), 0.0, props, asset)?,
        visible: boolean(object.get("visible"), true, props, asset)?,
    };
    if light.radius < 0.0 {
        return Err(invalid(asset, "light radius must not be negative"));
    }
    if kind == LightKind::Spot {
        let cone = 0.0..=180.0;
        if !cone.contains(&light.inner_cone)
            || !cone.contains(&light.outer_cone)
            || light.inner_cone >= light.outer_cone
        {
            // The shader's smoothstep between the cone cosines is undefined
            // when the inner cone is not narrower than the outer one.
            return Err(unsupported(
                asset,
                "spot cone requires 0 <= inner < outer <= 180 degrees",
            ));
        }
    }
    Ok(light)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spot() -> Value {
        json!({
            "id": 154,
            "light": "lspot",
            "angles": "0.00000 -0.00000 -2.54682",
            "color": {"user": "colorlight", "value": "1 1 1"},
            "intensity": 4.87,
            "radius": 2048.0,
            "exponent": 2.0,
            "innercone": 44.83,
            "outercone": 67.13,
            "origin": "4134.5 2319.6 565.0",
            "visible": {"user": "light", "value": true},
            "castshadow": false
        })
    }

    #[test]
    fn spot_light_reads_user_bound_colour_and_visibility_and_lightconfig_slots() {
        let props = json!({"colorlight": {"value": "1 0.5 0"}, "light": {"value": false}});
        let general = json!({"ambientcolor": "0.3 0.3 0.3", "skylightcolor": "0.1 0.2 0.3",
            "lightconfig": {"spot": 2}});
        let objects = [json!({"id": 1, "image": "models/x.json"}), spot()];
        let lighting = parse(&general, &objects, &props, "scene.json").unwrap();
        assert_eq!(lighting.ambient, [0.3, 0.3, 0.3]);
        assert_eq!(lighting.skylight, [0.1, 0.2, 0.3]);
        assert_eq!(
            lighting.counts,
            LightCounts {
                point: 0,
                spot: 2,
                directional: 0
            }
        );
        let light = &lighting.lights[0];
        assert_eq!(light.object, 1);
        assert_eq!(light.kind, LightKind::Spot);
        assert_eq!(light.color, [1.0, 0.5, 0.0]);
        assert!(!light.visible);
        assert_eq!(light.origin, [4134.5, 2319.6, 565.0]);
        assert!((light.angle + 2.54682).abs() < 1e-6);
    }

    #[test]
    fn null_ambient_and_skylight_colours_are_black_as_when_absent() {
        let general = json!({"ambientcolor": null, "skylightcolor": null, "lightconfig": null});
        let lighting = parse(&general, &[], &Value::Null, "scene.json").unwrap();
        assert_eq!(lighting.ambient, [0.0; 3]);
        assert_eq!(lighting.skylight, [0.0; 3]);
    }

    #[test]
    fn counts_follow_the_lights_without_lightconfig_and_legacy_points_take_no_slot() {
        let objects = [
            json!({"light": "point", "radius": 10.0}),
            json!({"light": "lpoint", "radius": 10.0}),
            json!({"light": "ldirectional"}),
        ];
        let lighting = parse(&json!({}), &objects, &Value::Null, "scene.json").unwrap();
        assert_eq!(lighting.ambient, [0.0; 3]);
        assert_eq!(
            lighting.counts,
            LightCounts {
                point: 1,
                spot: 0,
                directional: 1
            }
        );
        assert_eq!(lighting.lights[0].kind, LightKind::LegacyPoint);
        assert_eq!(lighting.lights[0].intensity, 1.0);
    }

    #[test]
    fn unknown_kinds_volumetrics_tilted_lights_and_bad_cones_are_explicit() {
        let general = json!({});
        let unsupported_feature = |object: Value| {
            parse(&general, &[object], &Value::Null, "scene.json")
                .unwrap_err()
                .to_string()
        };
        assert!(unsupported_feature(json!({"light": "ltube"})).contains("light type ltube"));
        assert!(
            unsupported_feature(json!({"light": "lpoint", "castvolumetrics": true}))
                .contains("volumetric")
        );
        assert!(
            unsupported_feature(json!({"light": "lpoint", "angles": "0.5 0 0"}))
                .contains("rotation")
        );
        let mut cone = spot();
        cone["innercone"] = json!(70.0);
        assert!(unsupported_feature(cone).contains("spot cone"));
        assert!(
            parse(
                &json!({"lightconfig": {"spot": 9}}),
                &[],
                &Value::Null,
                "scene.json"
            )
            .unwrap_err()
            .to_string()
            .contains("lightconfig spot")
        );
        assert!(parse(&general, &[json!({"light": 3})], &Value::Null, "scene.json").is_err());
    }
}
