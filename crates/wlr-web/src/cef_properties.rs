//! Bounded typed Common snapshot projection. No JavaScript source is generated.
use std::collections::BTreeMap;
use std::io::Write;

use serde_json::Value;
use wlr_content::PropertySnapshot;

use crate::WebError;

pub(crate) const MAX_BYTES: usize = 1 << 20;
pub(crate) const MAX_PROPERTIES: usize = 4096;
pub(crate) const MAX_NODES: usize = 32768;
pub(crate) const MAX_DEPTH: usize = 64;
/// Marks a property whose value may say something of the person. It goes with the value to
/// the renderer and never to the page.
const PERSONAL: &str = "personal";

#[derive(Debug)]
pub(crate) struct UserProperties {
    // Original definitions are retained only to reject live schema replacement;
    // external overrides never enter the user callback domain.
    schema: BTreeMap<String, Value>,
    event: BTreeMap<String, Value>,
    encoded: Vec<u8>,
    imports: Option<std::sync::Arc<crate::cef_imports::RetainedImports>>,
}
impl UserProperties {
    pub fn from_snapshot(snapshot: &PropertySnapshot) -> Result<Self, WebError> {
        Self::project(snapshot, None)
    }
    pub fn from_resolved(project: &wlr_content::ResolvedProject) -> Result<Self, WebError> {
        let imports = crate::cef_imports::RetainedImports::open(project)?;
        Self::project(project.properties(), Some(std::sync::Arc::new(imports)))
    }
    pub fn updated(&self, snapshot: &PropertySnapshot) -> Result<Self, WebError> {
        if let Some(imports) = &self.imports {
            imports.check_snapshot(snapshot)?;
        }
        // Real shared ownership: the same anchored files must outlive old/new
        // transfers and recovery, without reopening a pathname or copying pixels.
        Self::project(snapshot, self.imports.as_ref().map(std::sync::Arc::clone))
    }
    pub fn imports(&self) -> Option<&crate::cef_imports::RetainedImports> {
        self.imports.as_deref()
    }
    fn project(
        snapshot: &PropertySnapshot,
        imports: Option<std::sync::Arc<crate::cef_imports::RetainedImports>>,
    ) -> Result<Self, WebError> {
        if snapshot.definitions().len() > MAX_PROPERTIES {
            return Err(WebError::Limit("user property count exceeds4096"));
        }
        let mut nodes = 0;
        for (key, definition) in snapshot.definitions() {
            validate_key(key)?;
            validate_value(definition.authored(), &mut nodes, 0)?;
            if let Some(value) = definition.value() {
                validate_value(value, &mut nodes, 0)?;
            }
        }
        let mut schema = BTreeMap::new();
        let mut event = BTreeMap::new();
        for (key, definition) in snapshot.definitions() {
            let authored = definition.authored();
            let kind = authored.get("type").and_then(Value::as_str);
            let effective = definition.value();
            if kind == Some("directory")
                && authored.get("mode").and_then(Value::as_str) == Some("fetchall")
            {
                return Err(WebError::Unsupported(
                    "directory fetchall requires its dedicated file-list callbacks",
                ));
            }
            let imported = if kind == Some("file") {
                match effective {
                    None | Some(Value::Null) => None,
                    Some(Value::String(raw)) if raw.is_empty() => None,
                    Some(Value::String(raw)) => Some(
                        imports
                            .as_ref()
                            .ok_or(WebError::Unsupported(
                                "nonempty file properties require resolved preset imports",
                            ))?
                            .project_value(key, raw)?,
                    ),
                    _ => {
                        return Err(WebError::Unsupported(
                            "file property requires a string, null or absent value",
                        ));
                    }
                }
            } else {
                if kind == Some("directory")
                    && effective.is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
                {
                    return Err(WebError::Unsupported(
                        "nonempty directory requires dedicated import callbacks",
                    ));
                }
                None
            };
            // Definitions have one private schema-equality consumer. The wire
            // event includes only documented value/selected-text fields, avoiding
            // duplicate option metadata and preserving Common's1MiB byte bound.
            schema.insert(key.clone(), authored.clone());
            let mut property = serde_json::Map::new();
            if let Some(value) = effective {
                if !authored.is_object() {
                    return Err(WebError::Limit(
                        "effective property value requires an authored definition object",
                    ));
                }
                let projected = if let Some(url) = imported {
                    Value::String(url.to_owned())
                } else if kind == Some("bool") {
                    match value {
                        Value::Bool(value) => Value::Bool(*value),
                        // Authored and preset values may be null; upstream reads a
                        // null bool as false (a0ddce58, PropertyParser::parseBoolean).
                        Value::Null => Value::Bool(false),
                        Value::Number(value) if value.as_f64() == Some(0.0) => Value::Bool(false),
                        Value::Number(value) if value.as_f64() == Some(1.0) => Value::Bool(true),
                        _ => {
                            return Err(WebError::Unsupported(
                                "declared bool property requires bool, null or numeric0/1",
                            ));
                        }
                    }
                } else {
                    value.clone()
                };
                // An imported file reaches the page under a name of the engine.
                if imported.is_none()
                    && crate::cef_personal::is_personal(
                        &wlr_content::PropertySchema::from_authored(key, authored).kind,
                        authored,
                        &projected,
                    )
                {
                    property.insert(PERSONAL.into(), Value::Bool(true));
                }
                property.insert("value".into(), projected);
            }
            if kind == Some("combo")
                && let Some(label) = combo_label(authored, effective)?
            {
                property.insert("text".into(), Value::String(label.to_owned()));
            }
            event.insert(key.clone(), Value::Object(property));
        }
        let encoded = encode_event(&event)?;
        Ok(Self {
            schema,
            event,
            encoded,
            imports,
        })
    }
    pub fn bytes(&self) -> &[u8] {
        &self.encoded
    }
    pub fn same_event(&self, next: &Self) -> bool {
        self.event == next.event
    }
    pub fn check_live_schema(&self, next: &Self) -> Result<(), WebError> {
        if self.schema != next.schema {
            return Err(WebError::Unsupported(
                "live user-property definition changes require project relaunch",
            ));
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn changed_event(&self, acknowledged: Option<&Self>) -> Result<Vec<u8>, WebError> {
        if let Some(previous) = acknowledged {
            previous.check_live_schema(self)?;
        }
        encode_difference(&self.event, acknowledged.map(|previous| &previous.event))
    }
}
pub(crate) fn encode_difference(
    event: &BTreeMap<String, Value>,
    acknowledged: Option<&BTreeMap<String, Value>>,
) -> Result<Vec<u8>, WebError> {
    let changed: BTreeMap<_, _> = event
        .iter()
        .filter(|(key, value)| acknowledged.is_none_or(|old| old.get(*key) != Some(*value)))
        .collect();
    let mut output = LimitedOutput::new();
    serde_json::to_writer(&mut output, &changed)
        .map_err(|_| WebError::Limit("encoded user property event exceeds1MiB"))?;
    Ok(output.bytes)
}
fn combo_label<'a>(
    authored: &'a Value,
    effective: Option<&Value>,
) -> Result<Option<&'a str>, WebError> {
    let Some(effective) = effective else {
        return Ok(None);
    };
    let Some(options) = authored.get("options").and_then(Value::as_array) else {
        return Ok(None);
    };
    let mut matched = false;
    let mut label = None;
    for option in options {
        if option.get("value") == Some(effective) {
            if matched {
                return Err(WebError::Limit("ambiguous duplicate combo option value"));
            }
            matched = true;
            label = option.get("label").and_then(Value::as_str);
        }
    }
    Ok(label)
}
pub(crate) fn validate_key(key: &str) -> Result<(), WebError> {
    if key.len() > 1024 {
        return Err(WebError::Limit("user property key exceeds1024bytes"));
    }
    Ok(())
}
fn validate_value(value: &Value, nodes: &mut usize, depth: usize) -> Result<(), WebError> {
    *nodes = nodes
        .checked_add(1)
        .ok_or(WebError::Limit("user property node count overflow"))?;
    if *nodes > MAX_NODES || depth > MAX_DEPTH {
        return Err(WebError::Limit("user property depth/node budget"));
    }
    match value {
        Value::Array(values) => {
            for value in values {
                validate_value(value, nodes, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for (key, value) in values {
                validate_key(key)?;
                validate_value(value, nodes, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}
fn encode_event(event: &BTreeMap<String, Value>) -> Result<Vec<u8>, WebError> {
    let mut output = LimitedOutput::new();
    serde_json::to_writer(&mut output, event)
        .map_err(|_| WebError::Limit("encoded user property event exceeds1MiB"))?;
    Ok(output.bytes)
}
/// Input byte cap precedes serde allocation; depth/node caps precede retention/V8.
/// Parser's own recursion bound also remains enabled. No arbitrary depth bypass.
pub(crate) fn decode_event(bytes: &[u8]) -> Result<BTreeMap<String, Value>, WebError> {
    if bytes.len() > MAX_BYTES {
        return Err(WebError::Limit("user property payload exceeds1MiB"));
    }
    let event: BTreeMap<String, Value> =
        serde_json::from_slice(bytes).map_err(|_| WebError::Limit("invalid user property JSON"))?;
    if event.len() > MAX_PROPERTIES {
        return Err(WebError::Limit("user property count exceeds4096"));
    }
    let mut nodes: usize = 0;
    for (key, value) in &event {
        validate_key(key)?;
        let property = value
            .as_object()
            .ok_or(WebError::Limit("property event entry must be an object"))?;
        if property
            .keys()
            .any(|field| !["value", "text", PERSONAL].contains(&field.as_str()))
            || property.get("text").is_some_and(|text| !text.is_string())
            || property
                .get(PERSONAL)
                .is_some_and(|mark| mark != &Value::Bool(true))
        {
            return Err(WebError::Limit("invalid property event fields"));
        }
        nodes = nodes
            .checked_add(1)
            .ok_or(WebError::Limit("user property node count overflow"))?;
        if nodes > MAX_NODES {
            return Err(WebError::Limit("user property depth/node budget"));
        }
        for value in property.values() {
            // Common's64 levels apply to the effective value, independently of
            // this private callback-envelope object.
            validate_value(value, &mut nodes, 0)?;
        }
    }
    Ok(event)
}
/// Takes the marks off the properties and returns whether there was any.
pub(crate) fn take_personal(event: &mut BTreeMap<String, Value>) -> bool {
    event
        .values_mut()
        .filter_map(Value::as_object_mut)
        .filter_map(|property| property.remove(PERSONAL))
        .count()
        > 0
}
struct LimitedOutput {
    bytes: Vec<u8>,
}
impl LimitedOutput {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }
}
impl Write for LimitedOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_BYTES - self.bytes.len() {
            return Err(std::io::Error::other("user property byte budget"));
        }
        // Avoid geometric growth exceeding the explicit encoded-byte bound.
        let needed = self.bytes.len() + bytes.len();
        if needed > self.bytes.capacity() {
            let capacity = self
                .bytes
                .capacity()
                .max(256)
                .saturating_mul(2)
                .max(needed)
                .min(MAX_BYTES);
            self.bytes.reserve_exact(capacity - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "cef_property_model_tests.rs"]
mod tests;
