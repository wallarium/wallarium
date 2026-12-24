//! Availability and request construction for resetting user property values.

use std::collections::BTreeSet;

use serde_json::Value;
use wlr_control::protocol::{Assignment, Keys, PropertyValue};

use crate::properties::Property;

/// The user property values to remove from each target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reset {
    /// Remove every user property value.
    All,
    /// Remove one user property value by name.
    One(String),
}

/// One target's saved state for a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held<'a> {
    /// Explicit user value, if any.
    pub user: Option<&'a PropertyValue>,
    /// Whether the target has a selected preset.
    pub preset: bool,
}

/// Whether removing a user value could change the property on any target.
///
/// An explicit value is resettable if the target has a preset, the property
/// has no authored default, or the value differs from that default. Numbers
/// use a relative tolerance of 1e-9 and colors use a per-component absolute
/// tolerance of 1e-6. Other values use typed equality.
#[must_use]
pub fn resettable<'a>(
    default: Option<&PropertyValue>,
    held: impl IntoIterator<Item = Held<'a>>,
) -> bool {
    held.into_iter().any(|Held { user, preset }| {
        user.is_some_and(|value| {
            preset || default.is_none_or(|authored| !equivalent(value, authored))
        })
    })
}

fn equivalent(value: &PropertyValue, authored: &PropertyValue) -> bool {
    match (value, authored) {
        (PropertyValue::Number(value), PropertyValue::Number(authored)) => {
            let scale = value.abs().max(authored.abs());
            // Divide by the scale so the tolerance remains usable for subnormal numbers.
            value == authored || (value - authored).abs() / scale <= 1e-9
        }
        (PropertyValue::Color(value), PropertyValue::Color(authored)) => value
            .iter()
            .zip(authored)
            .all(|(value, authored)| (value - authored).abs() <= 1e-6),
        _ => value == authored,
    }
}

/// Names of properties that can be reset on any target, including hidden properties.
#[must_use]
pub fn resettable_names(properties: &[Property], targets: &[&Assignment]) -> BTreeSet<String> {
    properties
        .iter()
        .filter(|property| {
            resettable(
                property.default.as_ref(),
                targets.iter().map(|target| Held {
                    user: target.properties.get(&property.name),
                    preset: target.preset.is_some(),
                }),
            )
        })
        .map(|property| property.name.clone())
        .collect()
}

/// The values `reset` drops on the monitors that hold them (`targets`).
#[must_use]
pub fn dropped(targets: &[&Assignment], reset: &Reset) -> Keys {
    let held = targets.iter().flat_map(|target| target.properties.keys());
    let named = held.filter(|name| match reset {
        Reset::All => true,
        Reset::One(one) => one == *name,
    });
    named.map(|name| (name.clone(), Value::Null)).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::properties::{Condition, PropertyKind, is_visible, values_by_name};

    const UNSET: Held<'static> = Held {
        user: None,
        preset: false,
    };

    fn user(value: &PropertyValue) -> Held<'_> {
        Held {
            user: Some(value),
            preset: false,
        }
    }

    #[test]
    fn unset_targets_do_not_enable_reset() {
        let preset_only = Held {
            user: None,
            preset: true,
        };
        assert!(!resettable(
            Some(&PropertyValue::Number(0.5)),
            [UNSET, preset_only]
        ));
    }

    #[test]
    fn numeric_user_value_is_compared_with_the_authored_default() {
        let default = PropertyValue::Number(0.5);
        assert!(!resettable(Some(&default), [user(&default)]));
        assert!(!resettable(
            Some(&default),
            [user(&PropertyValue::Number(0.5 + 1e-12))]
        ));
        assert!(resettable(
            Some(&default),
            [user(&PropertyValue::Number(0.75))]
        ));
    }

    #[test]
    fn numeric_tolerance_handles_extreme_values() {
        let max = PropertyValue::Number(f64::MAX);
        assert!(!resettable(
            Some(&max),
            [user(&PropertyValue::Number(f64::MAX * (1.0 - 1e-10)))]
        ));
        assert!(resettable(
            Some(&max),
            [user(&PropertyValue::Number(-f64::MAX))]
        ));
        assert!(resettable(
            Some(&PropertyValue::Number(f64::from_bits(1))),
            [user(&PropertyValue::Number(f64::from_bits(2)))]
        ));
    }

    #[test]
    fn mixed_targets_enable_reset_if_any_user_value_differs() {
        let default = PropertyValue::Number(0.5);
        let lower = PropertyValue::Number(0.25);
        let higher = PropertyValue::Number(0.75);
        assert!(resettable(Some(&default), [UNSET, user(&higher)]));
        assert!(resettable(Some(&default), [user(&lower), user(&higher)]));
    }

    #[test]
    fn preset_allows_reset_even_when_user_value_equals_authored_default() {
        let value = PropertyValue::Bool(true);
        assert!(resettable(
            Some(&value),
            [Held {
                user: Some(&value),
                preset: true,
            }]
        ));
    }

    #[test]
    fn a_user_value_without_an_authored_default_can_be_reset() {
        assert!(resettable(None, [user(&PropertyValue::Text("hi".into()))]));
    }

    #[test]
    fn nearly_equal_colors_do_not_enable_reset() {
        let default = PropertyValue::Color([0.5, 0.25, 0.75]);
        let user_color = PropertyValue::Color([0.5 + 1e-7, 0.25 - 1e-7, 0.75]);
        assert!(!resettable(Some(&default), [user(&user_color)]));
    }

    #[test]
    fn names_use_saved_values_from_each_target_and_include_hidden_properties() {
        let first = Assignment::new("DP-1", "/wallpaper");
        let mut second = Assignment::new("HDMI-A-1", "/wallpaper");
        second
            .properties
            .insert("hidden".into(), PropertyValue::Bool(true));
        let properties = [
            Property {
                name: "hidden".into(),
                label: "Hidden".into(),
                order: 0,
                condition: Condition::parse("false"),
                kind: PropertyKind::Bool { value: false },
                default: Some(PropertyValue::Bool(false)),
            },
            Property {
                name: "untouched".into(),
                label: "Untouched".into(),
                order: 1,
                condition: None,
                kind: PropertyKind::Bool { value: false },
                default: Some(PropertyValue::Bool(false)),
            },
            Property {
                name: "heading".into(),
                label: "Heading".into(),
                order: 2,
                condition: None,
                kind: PropertyKind::Label,
                default: None,
            },
        ];

        assert!(!is_visible(&properties[0], &values_by_name(&properties)));
        assert_eq!(
            resettable_names(&properties, &[&first, &second]),
            BTreeSet::from(["hidden".to_owned()])
        );
    }

    #[test]
    fn a_reset_drops_what_any_of_the_monitors_holds() {
        let mut first = Assignment::new("A", "/w/a");
        first
            .properties
            .insert("speed".into(), PropertyValue::Number(2.0));
        let mut second = Assignment::new("B", "/w/a");
        second
            .properties
            .insert("city".into(), PropertyValue::Text("Kazan".into()));
        let targets = [&first, &second];
        let all = dropped(&targets, &Reset::All);
        assert_eq!(json!(all), json!({"city": null, "speed": null}));
        let one = dropped(&targets, &Reset::One("speed".into()));
        assert_eq!(json!(one), json!({"speed": null}));
        assert!(dropped(&targets, &Reset::One("other".into())).is_empty());
        assert!(dropped(&[], &Reset::All).is_empty());
    }
}
