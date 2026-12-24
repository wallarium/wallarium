//! Unknown-field checks for assignments.
//!
//! An assignment also appears in `status`, so its type accepts unknown fields.
//! Where it is input, its keys are checked here, against the field lists serde
//! derives, so that a misspelled one is an error.

use serde::{
    Deserialize,
    de::{self, Visitor},
    forward_to_deserialize_any,
};
use serde_json::Value;

use super::{Assignment, OutputPower, PowerPolicy, WebSettings};

/// The JSON keys serde accepts for the struct `T` (its `deserialize_struct`
/// field list). `T` must be a plain derived struct.
fn fields<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    struct Probe<'a>(&'a mut &'static [&'static str]);

    impl<'de> de::Deserializer<'de> for Probe<'_> {
        type Error = de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("field probe"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(de::Error::custom("field probe"))
        }

        forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut names: &'static [&'static str] = &[];
    // The probe always fails after recording the list.
    let _ = T::deserialize(Probe(&mut names));
    names
}

/// A shared struct: its field list and the shared structs nested in it.
struct Shape {
    fields: fn() -> &'static [&'static str],
    nested: &'static [(&'static str, &'static Shape)],
}

static POLICY: Shape = Shape {
    fields: fields::<PowerPolicy>,
    nested: &[],
};
static OUTPUT_POWER: Shape = Shape {
    fields: fields::<OutputPower>,
    nested: &[("occluded", &POLICY), ("fullscreen", &POLICY)],
};
static WEB: Shape = Shape {
    fields: fields::<WebSettings>,
    nested: &[],
};
static ASSIGNMENT: Shape = Shape {
    fields: fields::<Assignment>,
    nested: &[("web", &WEB), ("power", &OUTPUT_POWER)],
};
struct UnknownKey<'a> {
    parent: Option<String>,
    key: &'a str,
}

fn unknown_key<'a>(value: &'a Value, shape: &Shape) -> Option<UnknownKey<'a>> {
    let object = value.as_object()?;
    let known = (shape.fields)();
    if let Some(key) = object.keys().find(|key| !known.contains(&key.as_str())) {
        return Some(UnknownKey { parent: None, key });
    }
    shape.nested.iter().find_map(|(key, nested)| {
        let mut unknown = unknown_key(object.get(*key)?, nested)?;
        unknown.parent = Some(match unknown.parent {
            Some(parent) => format!("{key}.{parent}"),
            None => (*key).to_owned(),
        });
        Some(unknown)
    })
}

/// Parses an assignment and refuses unknown keys at any depth.
///
/// # Errors
/// Rejects unknown keys, values that do not match the wire types and assignments
/// that are not JSON objects.
pub fn parse_assignment(value: Value) -> Result<Assignment, serde_json::Error> {
    use de::Error as _;

    if !value.is_object() {
        return Err(serde_json::Error::custom("expected a config object"));
    }
    if let Some(UnknownKey { parent, key }) = unknown_key(&value, &ASSIGNMENT) {
        let message = match parent {
            Some(parent) => format!("{parent}: unknown field {key:?}"),
            None => format!("unknown config field {key:?}"),
        };
        return Err(serde_json::Error::custom(message));
    }
    serde_json::from_value(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_lists_come_from_serde() {
        let assignment = fields::<Assignment>();
        assert!(assignment.contains(&"output") && assignment.contains(&"power"));
        assert!(!assignment.contains(&"audio"));
        assert_eq!(fields::<PowerPolicy>(), ["mode", "fps"]);
    }
}
