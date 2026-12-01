//! Authored property definitions and bounded immutable effective values.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::{
    ContentError, PropertyRejection, PropertySchema, PropertyValue, RejectionCode, invalid,
};

// Observed schemas contain 368 entries/~81 KiB; leave explicit headroom without
// allowing project metadata's entire 4 MiB budget to multiply across snapshots.
const SNAPSHOT_BYTES: usize = 1 << 20;
const PROPERTY_COUNT: usize = 4096;
const VALUE_DEPTH: usize = 64;
const VALUE_NODES: usize = 32768;

/// Original definition metadata alongside its independently selected effective value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyDefinition {
    authored: Value,
    effective_value: Option<Value>,
}

impl PropertyDefinition {
    /// Returns the original authored definition, including options and default value.
    pub fn authored(&self) -> &Value {
        &self.authored
    }

    /// Distinguishes absent values from explicitly authored or overridden JSON null.
    pub fn value(&self) -> Option<&Value> {
        self.effective_value.as_ref()
    }
}

/// Owned definitions and values; non-schema overrides occupy a separate domain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertySnapshot {
    definitions: BTreeMap<String, PropertyDefinition>,
    external_overrides: BTreeMap<String, Value>,
}

impl PropertySnapshot {
    /// Returns user definitions with raw authored metadata and effective values.
    pub fn definitions(&self) -> &BTreeMap<String, PropertyDefinition> {
        &self.definitions
    }

    /// Returns host or unknown overrides that do not belong to the base schema.
    pub fn external_overrides(&self) -> &BTreeMap<String, Value> {
        &self.external_overrides
    }

    /// Typed schema of one user definition; None for an unknown name.
    #[must_use]
    pub fn schema(&self, name: &str) -> Option<PropertySchema> {
        self.definitions
            .get(name)
            .map(|definition| PropertySchema::from_authored(name, &definition.authored))
    }

    /// Typed schemas of every user definition, in authored `order`, then by name.
    #[must_use]
    pub fn schemas(&self) -> Vec<PropertySchema> {
        let mut schemas: Vec<_> = self
            .definitions
            .iter()
            .map(|(name, definition)| PropertySchema::from_authored(name, &definition.authored))
            .collect();
        schemas.sort_by(|a, b| {
            (a.order.is_none(), a.order, &a.name).cmp(&(b.order.is_none(), b.order, &b.name))
        });
        schemas
    }

    /// Validates one user value against its authored definition and returns
    /// its authored JSON form.
    ///
    /// # Errors
    /// Unknown name or any [`PropertySchema::validate`] rejection.
    pub fn validate_user_value(
        &self,
        name: &str,
        value: &PropertyValue,
    ) -> Result<Value, PropertyRejection> {
        self.schema(name)
            .ok_or_else(|| PropertyRejection::unknown(name))?
            .validate(value)
    }

    /// Returns a copy with user values laid over the current effective values.
    /// Every value is validated before any is applied; on error nothing changes.
    ///
    /// # Errors
    /// The first rejected value, or the snapshot byte/node budget.
    pub fn with_user_values<'a>(
        &self,
        values: impl IntoIterator<Item = (&'a String, &'a PropertyValue)>,
    ) -> Result<Self, PropertyRejection> {
        let mut next = self.clone();
        for (name, value) in values {
            let authored = self.validate_user_value(name, value)?;
            next.definitions
                .get_mut(name)
                .expect("validated name has a definition")
                .effective_value = Some(authored);
        }
        next.check_budget().map_err(|error| {
            PropertyRejection::new(RejectionCode::OutOfRange, error.to_string())
        })?;
        Ok(next)
    }

    pub(crate) fn from_project_data(data: &Value) -> Result<Self, ContentError> {
        let properties = data
            .get("general")
            .and_then(|value| value.get("properties"));
        let mut snapshot = Self {
            definitions: BTreeMap::new(),
            external_overrides: BTreeMap::new(),
        };
        if let Some(properties) = properties.filter(|value| !value.is_null()) {
            let properties = properties.as_object().ok_or_else(|| {
                invalid(
                    "project.json",
                    "general.properties must be an object or null",
                )
            })?;
            if properties.len() > PROPERTY_COUNT {
                return Err(invalid("project.json", "property count exceeds 4096"));
            }
            // Bound input before cloning definitions or effective defaults.
            validate_value(properties_value(data), &mut 0, 0)?;
            let mut bytes = 0;
            for (key, authored) in properties {
                bytes += encoded_key_len(key)? + encoded_len(authored)? + 32;
                if let Some(value) = authored.get("value") {
                    bytes += encoded_len(value)?;
                }
                if bytes > SNAPSHOT_BYTES {
                    return Err(invalid("project.json", "property snapshot exceeds 1 MiB"));
                }
            }
            for (key, authored) in properties {
                snapshot.definitions.insert(
                    key.clone(),
                    PropertyDefinition {
                        authored: authored.clone(),
                        effective_value: authored.get("value").cloned(),
                    },
                );
            }
        }
        snapshot.check_budget()?;
        Ok(snapshot)
    }

    pub(crate) fn apply(&mut self, overrides: &Value) -> Result<(), ContentError> {
        let overrides = overrides.as_object().ok_or_else(|| {
            invalid(
                "project.json",
                "preset must be a flat property-value object",
            )
        })?;
        if overrides.len() > PROPERTY_COUNT {
            return Err(invalid("project.json", "preset key count exceeds 4096"));
        }
        // Validate the complete overlay while borrowing input, before cloning it.
        let mut bytes = 0;
        let mut nodes = 0;
        for (key, definition) in &self.definitions {
            bytes += encoded_key_len(key)? + encoded_len(&definition.authored)? + 32;
            validate_value(&definition.authored, &mut nodes, 0)?;
            if let Some(value) = overrides.get(key).or(definition.value()) {
                bytes += encoded_len(value)?;
                validate_value(value, &mut nodes, 0)?;
            }
        }
        for (key, value) in self
            .external_overrides
            .iter()
            .filter(|(key, _)| !overrides.contains_key(*key))
            .chain(
                overrides
                    .iter()
                    .filter(|(key, _)| !self.definitions.contains_key(*key)),
            )
        {
            bytes += encoded_key_len(key)? + encoded_len(value)? + 8;
            validate_value(value, &mut nodes, 0)?;
        }
        if bytes > SNAPSHOT_BYTES {
            return Err(invalid("project.json", "property snapshot exceeds 1 MiB"));
        }
        for (key, value) in overrides {
            if key.len() > 1024 {
                return Err(invalid("project.json", "property key exceeds 1024 bytes"));
            }
            validate_value(value, &mut 0, 0)?;
            if let Some(definition) = self.definitions.get_mut(key) {
                definition.effective_value = Some(value.clone());
            } else {
                self.external_overrides.insert(key.clone(), value.clone());
            }
        }
        self.check_budget()
    }

    pub(crate) fn project_into(&self, data: &mut Value) -> Result<(), ContentError> {
        for (key, definition) in &self.definitions {
            if let Some(value) = &definition.effective_value {
                let target = data["general"]["properties"][key]
                    .as_object_mut()
                    .ok_or_else(|| {
                        invalid("project.json", "effective definition is not an object")
                    })?;
                target.insert("value".into(), value.clone());
            }
        }
        if encoded_len(data)? > crate::Limits::default().json_bytes {
            return Err(invalid(
                "project.json",
                "effective project exceeds JSON byte limit",
            ));
        }
        Ok(())
    }

    fn check_budget(&self) -> Result<(), ContentError> {
        if self.definitions.len() + self.external_overrides.len() > PROPERTY_COUNT {
            return Err(invalid(
                "project.json",
                "combined property count exceeds 4096",
            ));
        }
        let mut bytes = 0usize;
        let mut nodes = 0;
        for (key, definition) in &self.definitions {
            bytes += encoded_key_len(key)? + 32;
            bytes += encoded_len(&definition.authored)?;
            validate_value(&definition.authored, &mut nodes, 0)?;
            if let Some(value) = &definition.effective_value {
                bytes += encoded_len(value)?;
                validate_value(value, &mut nodes, 0)?;
            }
        }
        for (key, value) in &self.external_overrides {
            bytes += encoded_key_len(key)? + encoded_len(value)? + 8;
            validate_value(value, &mut nodes, 0)?;
        }
        if bytes > SNAPSHOT_BYTES {
            return Err(invalid("project.json", "property snapshot exceeds 1 MiB"));
        }
        Ok(())
    }
}

fn properties_value(data: &Value) -> &Value {
    &data["general"]["properties"]
}

fn encoded_key_len(key: &str) -> Result<usize, ContentError> {
    serde_json::to_vec(key)
        .map(|bytes| bytes.len())
        .map_err(|error| invalid("project.json", format!("property key JSON: {error}")))
}

fn encoded_len(value: &Value) -> Result<usize, ContentError> {
    serde_json::to_vec(value)
        .map(|bytes| bytes.len())
        .map_err(|error| invalid("project.json", format!("property JSON: {error}")))
}

fn validate_value(value: &Value, nodes: &mut usize, depth: usize) -> Result<(), ContentError> {
    *nodes += 1;
    if depth > VALUE_DEPTH || *nodes > VALUE_NODES {
        return Err(invalid(
            "project.json",
            "property depth/node budget exceeded",
        ));
    }
    match value {
        Value::Array(values) => {
            for value in values {
                validate_value(value, nodes, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                if key.len() > 1024 {
                    return Err(invalid("project.json", "property key exceeds 1024 bytes"));
                }
                validate_value(value, nodes, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_defaults_missing_null_ui_and_override_metadata_are_distinct() {
        let data = json!({"general":{"properties":{
            "label":{"text":"section"},
            "missing":{"type":"bool"},
            "null":{"value":null},
            "numeric_bool":{"type":"bool","value":1},
            "combo":{"type":"combo","value":1,"options":[{"value":1,"label":"number"},{"value":"1","label":"text"}]}
        }}});
        let mut snapshot = PropertySnapshot::from_project_data(&data).unwrap();
        assert_eq!(snapshot.definitions()["label"].value(), None);
        assert_eq!(snapshot.definitions()["missing"].value(), None);
        assert_eq!(snapshot.definitions()["null"].value(), Some(&Value::Null));
        assert_eq!(
            snapshot.definitions()["numeric_bool"].value(),
            Some(&json!(1))
        );
        snapshot
            .apply(&json!({"combo":"1","numeric_bool":false,"audioprocessing":true}))
            .unwrap();
        assert_eq!(snapshot.definitions()["combo"].value(), Some(&json!("1")));
        assert_eq!(
            snapshot.definitions()["combo"].authored(),
            &data["general"]["properties"]["combo"]
        );
        assert_eq!(snapshot.external_overrides()["audioprocessing"], true);
        let mut effective = data.clone();
        snapshot.project_into(&mut effective).unwrap();
        assert_eq!(effective["general"]["properties"]["combo"]["value"], "1");
        assert_eq!(
            effective["general"]["properties"]["combo"]["options"],
            data["general"]["properties"]["combo"]["options"]
        );
        assert!(
            effective["general"]["properties"]["label"]
                .get("value")
                .is_none()
        );
        assert_eq!(
            data["general"]["properties"]["combo"]["value"], 1,
            "authored metadata remains immutable"
        );
    }

    #[test]
    fn bounded_raw_overrides_do_not_guess_consumer_type_semantics() {
        let mut snapshot = PropertySnapshot::from_project_data(&json!({"general":{"properties":{
            "choice":{"type":"combo","value":1,"options":[{"value":1}]}
        }}}))
        .unwrap();
        snapshot.apply(&json!({"choice":{"raw":null}})).unwrap();
        assert_eq!(
            snapshot.definitions()["choice"].value(),
            Some(&json!({"raw":null}))
        );
    }

    #[test]
    fn budgets_accept_observed_schema_scale_and_reject_excessive_inputs() {
        let definitions: serde_json::Map<String, Value> = (0..368).map(|index| {
            (format!("property{index}"), json!({"type":"combo","value":index,"text":"label".repeat(20),"options":[{"value":index,"label":"raw"}]}))
        }).collect();
        let mut snapshot =
            PropertySnapshot::from_project_data(&json!({"general":{"properties":definitions}}))
                .unwrap();
        assert_eq!(snapshot.definitions().len(), 368);
        assert!(snapshot.apply(&json!([])).is_err());
        assert!(
            snapshot
                .apply(&json!({"huge":"x".repeat(SNAPSHOT_BYTES)}))
                .is_err()
        );
        let mut nested = Value::Null;
        for _ in 0..66 {
            nested = json!([nested]);
        }
        assert!(snapshot.apply(&json!({"deep":nested})).is_err());
        assert!(
            PropertySnapshot::from_project_data(&json!({"general":{"properties":[]}})).is_err()
        );
    }
}
