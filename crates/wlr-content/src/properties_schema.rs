//! Typed user-property schema, typed values and strict value validation.
//!
//! The authored definition stays the source of truth ([`crate::PropertyDefinition`]);
//! this module reads it leniently into a [`PropertySchema`] for display and
//! validates user values strictly: a wrong type, a value outside the authored
//! range, an unknown combo option or an unknown name is rejected with a
//! machine-readable [`RejectionCode`], never clamped or replaced.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Upper bound of a user text value; the project JSON budget is far larger.
const MAX_TEXT_BYTES: usize = 4096;
/// Upper bound of combo options read into a schema (corpus maximum is small).
const MAX_OPTIONS: usize = 1024;

/// Authored property type. Unknown names are kept verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyKind {
    Bool,
    Slider,
    Color,
    Combo,
    /// Free text value (`textinput` in project.json).
    #[serde(rename = "textinput")]
    TextInput,
    File,
    Directory,
    #[serde(rename = "scenetexture")]
    SceneTexture,
    /// Label without a value (`text` in project.json).
    Text,
    /// Section header without a value.
    Group,
    /// Definition without a `type` key (a label in practice).
    Untyped,
    /// Any other authored type name, preserved as written.
    Unknown(String),
}

impl PropertyKind {
    fn parse(authored: &Value) -> Self {
        let Some(name) = authored.get("type") else {
            return Self::Untyped;
        };
        let Some(name) = name.as_str() else {
            return Self::Unknown(name.to_string());
        };
        match name.to_ascii_lowercase().as_str() {
            "bool" => Self::Bool,
            "slider" => Self::Slider,
            "color" => Self::Color,
            "combo" => Self::Combo,
            "textinput" => Self::TextInput,
            "file" => Self::File,
            "directory" => Self::Directory,
            "scenetexture" => Self::SceneTexture,
            "text" => Self::Text,
            "group" => Self::Group,
            _ => Self::Unknown(name.to_owned()),
        }
    }
}

/// Value of one combo option: project.json uses both strings and numbers, and
/// `1` and `"1"` are distinct options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComboValue {
    Number(f64),
    Text(String),
}

impl ComboValue {
    fn from_authored(value: &Value) -> Option<Self> {
        match value {
            Value::String(text) => Some(Self::Text(text.clone())),
            Value::Number(number) => number.as_f64().map(Self::Number),
            _ => None,
        }
    }

    fn matches(&self, authored: &Value) -> bool {
        match (self, authored) {
            (Self::Text(text), Value::String(option)) => text == option,
            (Self::Number(number), Value::Number(option)) => option.as_f64() == Some(*number),
            _ => false,
        }
    }
}

/// One combo option as authored: label and value.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComboOption {
    pub label: Option<String>,
    pub value: ComboValue,
}

/// Typed property value, independent of the authored JSON encoding.
///
/// Serialized as `{"type":"color","value":[1.0,0.0,0.0]}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum PropertyValue {
    Bool(bool),
    /// Slider value.
    Number(f64),
    /// Linear RGB, each component in `0..=1`.
    Color([f32; 3]),
    /// `textinput` value.
    Text(String),
    Combo(ComboValue),
    File(String),
    Directory(String),
    #[serde(rename = "scenetexture")]
    SceneTexture(String),
}

// Equality is structural on the stored bits, so it is a lawful `Eq` (saved
// assignments compare with `Eq`): NaN equals itself, 0.0 and -0.0 differ.
// Validated values are always finite, where this matches numeric equality.
impl PartialEq for ComboValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Text(a), Self::Text(b)) => a == b,
            _ => false,
        }
    }
}
impl Eq for ComboValue {}

impl PartialEq for PropertyValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a.to_bits() == b.to_bits(),
            (Self::Color(a), Self::Color(b)) => a.map(f32::to_bits) == b.map(f32::to_bits),
            (Self::Text(a), Self::Text(b))
            | (Self::File(a), Self::File(b))
            | (Self::Directory(a), Self::Directory(b))
            | (Self::SceneTexture(a), Self::SceneTexture(b)) => a == b,
            (Self::Combo(a), Self::Combo(b)) => a == b,
            _ => false,
        }
    }
}
impl Eq for PropertyValue {}

impl PropertyValue {
    fn type_name(&self) -> &'static str {
        match self {
            Self::Bool(_) => "bool",
            Self::Number(_) => "number",
            Self::Color(_) => "color",
            Self::Text(_) => "text",
            Self::Combo(_) => "combo",
            Self::File(_) => "file",
            Self::Directory(_) => "directory",
            Self::SceneTexture(_) => "scenetexture",
        }
    }

    /// Canonical command-line text, accepted back by [`PropertySchema::parse_text`].
    #[must_use]
    pub fn to_text(&self) -> String {
        match self {
            Self::Bool(value) => value.to_string(),
            Self::Number(value) => value.to_string(),
            Self::Color([r, g, b]) => format!("{r} {g} {b}"),
            Self::Combo(ComboValue::Number(value)) => value.to_string(),
            Self::Text(text)
            | Self::Combo(ComboValue::Text(text))
            | Self::File(text)
            | Self::Directory(text)
            | Self::SceneTexture(text) => text.clone(),
        }
    }
}

/// Machine-readable reason of a rejected property operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionCode {
    UnknownProperty,
    TypeMismatch,
    OutOfRange,
    NoSuchOption,
    UnknownPreset,
    NotSupported,
}

/// A rejected value or preset: code plus a human-readable explanation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct PropertyRejection {
    pub code: RejectionCode,
    pub message: String,
}

impl PropertyRejection {
    #[must_use]
    pub fn new(code: RejectionCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn unknown(name: &str) -> Self {
        Self::new(
            RejectionCode::UnknownProperty,
            format!("wallpaper has no user property {name:?}"),
        )
    }
}

/// Which layer supplied an effective value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueSource {
    /// Authored default of the base project.
    Default,
    /// The selected preset (or a preset it depends on).
    Preset,
    /// The user's own value stored in the assignment.
    User,
}

/// Result of applying one property change to a running session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApplyOutcome {
    /// Applied to the running session without rebuilding it. With
    /// `note: no_consumer` nothing in the session reads the property (Video,
    /// or a Scene value nothing binds): the value is stored and validated,
    /// and nothing on screen changes, now or after a re-preparation.
    Applied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<AppliedNote>,
    },
    /// Not applied; nothing changed.
    Rejected { reason: PropertyRejection },
    /// Valid, but the running session cannot apply it in place. Nothing changed
    /// in the session; the caller runs the ordinary prepare/activate
    /// transaction, which keeps the old session on failure.
    NeedsReprepare,
}

/// Qualifies an [`ApplyOutcome::Applied`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedNote {
    /// No consumer in the running wallpaper; the value is only stored.
    NoConsumer,
}

impl ApplyOutcome {
    /// Applied to a consumer in the running session.
    #[must_use]
    pub fn applied() -> Self {
        Self::Applied { note: None }
    }

    /// Valid and stored, but nothing in the wallpaper reads it.
    #[must_use]
    pub fn no_consumer() -> Self {
        Self::Applied {
            note: Some(AppliedNote::NoConsumer),
        }
    }

    /// Either `Applied` form: the new value is the session's baseline.
    #[must_use]
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Applied { .. })
    }
}

/// Typed, display-oriented view of one authored definition.
///
/// Slider, file, and directory metadata is populated for the corresponding kind.
/// Missing, malformed, or inapplicable scalar metadata is `None`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertySchema {
    pub name: String,
    pub kind: PropertyKind,
    /// Display label (`text`).
    pub text: Option<String>,
    /// Typed authored default; None when absent or not readable as `kind`.
    pub default: Option<PropertyValue>,
    /// Authored default exactly as written (also for unknown types).
    pub raw_default: Option<Value>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
    pub precision: Option<u32>,
    /// Slider: `false` means integer values only.
    pub fraction: Option<bool>,
    /// Slider: `true` shows an editable number next to it.
    pub editable: Option<bool>,
    /// File: the kind of file to pick, as authored (`fileType`).
    pub file_type: Option<String>,
    /// Directory: how the wallpaper reads it, as authored (`mode`).
    pub mode: Option<String>,
    /// The whole authored definition, only for [`PropertyKind::Unknown`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored: Option<Value>,
    /// Combo options. Empty for other kinds.
    pub options: Vec<ComboOption>,
    /// Visibility condition, kept as the authored source string.
    pub condition: Option<String>,
    pub order: Option<i64>,
    /// Authored combo values, verbatim, parallel to `options`.
    #[serde(skip)]
    authored_options: Vec<Value>,
}

fn number(authored: &Value, key: &str) -> Option<f64> {
    authored
        .get(key)
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
}

impl PropertySchema {
    /// Reads one authored definition. Never fails.
    #[must_use]
    pub fn from_authored(name: &str, authored: &Value) -> Self {
        let kind = PropertyKind::parse(authored);
        let raw_default = authored.get("value");
        let mut schema = Self {
            name: name.to_owned(),
            default: typed_default(&kind, raw_default),
            raw_default: raw_default.cloned(),
            kind,
            text: authored
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned),
            min: None,
            max: None,
            step: None,
            precision: None,
            fraction: None,
            editable: None,
            file_type: None,
            mode: None,
            authored: None,
            options: Vec::new(),
            condition: authored
                .get("condition")
                .and_then(Value::as_str)
                .map(str::to_owned),
            order: authored.get("order").and_then(Value::as_i64),
            authored_options: Vec::new(),
        };

        match &schema.kind {
            PropertyKind::Slider => {
                schema.min = number(authored, "min");
                schema.max = number(authored, "max");
                schema.step = number(authored, "step");
                schema.precision = authored
                    .get("precision")
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok());
                schema.fraction = authored.get("fraction").and_then(Value::as_bool);
                schema.editable = authored.get("editable").and_then(Value::as_bool);
            }
            PropertyKind::Combo => {
                for option in authored
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .take(MAX_OPTIONS)
                {
                    let Some(raw) = option.get("value") else {
                        continue;
                    };
                    let Some(value) = ComboValue::from_authored(raw) else {
                        continue;
                    };
                    schema.options.push(ComboOption {
                        label: option
                            .get("label")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        value,
                    });
                    schema.authored_options.push(raw.clone());
                }
            }
            PropertyKind::File => {
                schema.file_type = authored
                    .get("fileType")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            PropertyKind::Directory => {
                schema.mode = authored
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            PropertyKind::Unknown(_) => schema.authored = Some(authored.clone()),
            _ => {}
        }

        schema
    }

    /// Reads an authored JSON value (an effective value of
    /// [`crate::PropertyDefinition::value`]) as this schema's typed value, the
    /// same way the authored default is read. None when it is not readable as
    /// this kind (or the kind has no value).
    #[must_use]
    pub fn typed_value(&self, authored: &Value) -> Option<PropertyValue> {
        typed_default(&self.kind, Some(authored))
    }

    /// Checks `value` against this schema and returns its authored JSON form
    /// (what the project's `value` field would contain).
    ///
    /// # Errors
    /// Wrong type, out-of-range number or color, oversized text, unknown combo
    /// option, or a type whose user values are not supported (labels, groups,
    /// files, directories, scene textures, unknown types).
    pub fn validate(&self, value: &PropertyValue) -> Result<Value, PropertyRejection> {
        let mismatch = || {
            PropertyRejection::new(
                RejectionCode::TypeMismatch,
                format!(
                    "property {:?} is {}, got a {} value",
                    self.name,
                    self.kind_name(),
                    value.type_name()
                ),
            )
        };
        match (&self.kind, value) {
            (PropertyKind::Bool, PropertyValue::Bool(flag)) => Ok(Value::Bool(*flag)),
            (PropertyKind::Slider, PropertyValue::Number(number)) => {
                self.check_slider(*number)?;
                Ok(serde_json::Number::from_f64(*number)
                    .map(Value::Number)
                    .expect("slider value checked finite"))
            }
            (PropertyKind::Color, PropertyValue::Color(rgb)) => {
                if !rgb.iter().all(|c| c.is_finite() && (0.0..=1.0).contains(c)) {
                    return Err(PropertyRejection::new(
                        RejectionCode::OutOfRange,
                        format!(
                            "color {:?}: every component must be in 0..1, got {rgb:?}",
                            self.name
                        ),
                    ));
                }
                Ok(Value::String(format!("{} {} {}", rgb[0], rgb[1], rgb[2])))
            }
            (PropertyKind::TextInput, PropertyValue::Text(text)) => {
                if text.len() > MAX_TEXT_BYTES {
                    return Err(PropertyRejection::new(
                        RejectionCode::OutOfRange,
                        format!("text {:?} exceeds {MAX_TEXT_BYTES} bytes", self.name),
                    ));
                }
                Ok(Value::String(text.clone()))
            }
            (PropertyKind::Combo, PropertyValue::Combo(choice)) => self.check_combo(choice),
            (
                PropertyKind::File
                | PropertyKind::Directory
                | PropertyKind::SceneTexture
                | PropertyKind::Text
                | PropertyKind::Group
                | PropertyKind::Untyped
                | PropertyKind::Unknown(_),
                _,
            ) => Err(PropertyRejection::new(
                RejectionCode::NotSupported,
                format!(
                    "user values of {} property {:?} are not supported",
                    self.kind_name(),
                    self.name
                ),
            )),
            _ => Err(mismatch()),
        }
    }

    /// Parses command-line text according to this schema's type, then validates it.
    ///
    /// Bool: `true`/`false`. Slider: a decimal number. Color: three numbers in
    /// `0..1` separated by spaces or commas, or `#RRGGBB`. Combo: the option
    /// value as written. Text: verbatim.
    ///
    /// # Errors
    /// Text not readable as this type, or any [`validate`](Self::validate) rejection.
    pub fn parse_text(&self, text: &str) -> Result<PropertyValue, PropertyRejection> {
        let mismatch = |expected: &str| {
            PropertyRejection::new(
                RejectionCode::TypeMismatch,
                format!("property {:?} expects {expected}, got {text:?}", self.name),
            )
        };
        let value = match &self.kind {
            PropertyKind::Bool => match text {
                "true" => PropertyValue::Bool(true),
                "false" => PropertyValue::Bool(false),
                _ => return Err(mismatch("true or false")),
            },
            PropertyKind::Slider => PropertyValue::Number(
                text.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .ok_or_else(|| mismatch("a finite number"))?,
            ),
            PropertyKind::Color => {
                PropertyValue::Color(parse_color(text).ok_or_else(|| {
                    mismatch("a color \"R G B\" with components in 0..1 or #RRGGBB")
                })?)
            }
            PropertyKind::TextInput => PropertyValue::Text(text.to_owned()),
            PropertyKind::Combo => {
                let choice = self
                    .options
                    .iter()
                    .map(|option| &option.value)
                    .find(|option| match option {
                        ComboValue::Text(value) => value == text,
                        ComboValue::Number(value) => text.parse::<f64>().ok() == Some(*value),
                    })
                    .cloned()
                    .ok_or_else(|| self.no_option(text))?;
                PropertyValue::Combo(choice)
            }
            PropertyKind::File => PropertyValue::File(text.to_owned()),
            PropertyKind::Directory => PropertyValue::Directory(text.to_owned()),
            PropertyKind::SceneTexture => PropertyValue::SceneTexture(text.to_owned()),
            _ => PropertyValue::Text(text.to_owned()),
        };
        self.validate(&value)?;
        Ok(value)
    }

    fn kind_name(&self) -> String {
        match &self.kind {
            PropertyKind::Unknown(name) => format!("unknown type {name:?}"),
            kind => serde_json::to_value(kind)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default(),
        }
    }

    fn check_slider(&self, number: f64) -> Result<(), PropertyRejection> {
        let range = |message: String| PropertyRejection::new(RejectionCode::OutOfRange, message);
        if !number.is_finite() {
            return Err(range(format!("slider {:?} must be finite", self.name)));
        }
        if self.min.is_some_and(|min| number < min) || self.max.is_some_and(|max| number > max) {
            return Err(range(format!(
                "slider {:?} value {number} is outside {}..{}",
                self.name,
                self.min.map_or("-inf".into(), |n| n.to_string()),
                self.max.map_or("inf".into(), |n| n.to_string()),
            )));
        }
        if self.fraction == Some(false) && number.fract() != 0.0 {
            return Err(PropertyRejection::new(
                RejectionCode::TypeMismatch,
                format!("slider {:?} accepts whole numbers only", self.name),
            ));
        }
        Ok(())
    }

    fn check_combo(&self, choice: &ComboValue) -> Result<Value, PropertyRejection> {
        // Return the authored option value verbatim so `1` and `"1"` stay distinct.
        self.authored_options
            .iter()
            .find(|value| choice.matches(value))
            .cloned()
            .ok_or_else(|| {
                self.no_option(&match choice {
                    ComboValue::Number(n) => n.to_string(),
                    ComboValue::Text(text) => format!("{text:?}"),
                })
            })
    }

    fn no_option(&self, given: &str) -> PropertyRejection {
        let known: Vec<String> = self
            .options
            .iter()
            .map(|option| match &option.value {
                ComboValue::Text(text) => format!("{text:?}"),
                ComboValue::Number(n) => n.to_string(),
            })
            .collect();
        PropertyRejection::new(
            RejectionCode::NoSuchOption,
            format!(
                "combo {:?} has no option {given}; options: {}",
                self.name,
                known.join(", ")
            ),
        )
    }
}

/// Authored values are read the way the loaders read them: `null` bool is false.
fn typed_default(kind: &PropertyKind, value: Option<&Value>) -> Option<PropertyValue> {
    match kind {
        PropertyKind::Bool => match value {
            None | Some(Value::Null) => Some(PropertyValue::Bool(false)),
            Some(Value::Bool(flag)) => Some(PropertyValue::Bool(*flag)),
            Some(Value::Number(n)) => n.as_f64().map(|n| PropertyValue::Bool(n != 0.0)),
            _ => None,
        },
        PropertyKind::Slider => value?.as_f64().map(PropertyValue::Number),
        PropertyKind::Color => match value? {
            Value::String(text) => parse_color(text).map(PropertyValue::Color),
            _ => None,
        },
        PropertyKind::Combo => ComboValue::from_authored(value?).map(PropertyValue::Combo),
        PropertyKind::TextInput => value?.as_str().map(|t| PropertyValue::Text(t.to_owned())),
        PropertyKind::File => value?.as_str().map(|t| PropertyValue::File(t.to_owned())),
        PropertyKind::Directory => value?
            .as_str()
            .map(|t| PropertyValue::Directory(t.to_owned())),
        PropertyKind::SceneTexture => value?
            .as_str()
            .map(|t| PropertyValue::SceneTexture(t.to_owned())),
        _ => None,
    }
}

fn parse_color(text: &str) -> Option<[f32; 3]> {
    if let Some(hex) = text.strip_prefix('#') {
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |i: usize| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .ok()
                .map(|v| f32::from(v) / 255.0)
        };
        return Some([channel(0)?, channel(2)?, channel(4)?]);
    }
    let mut parts = text
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<f32>().ok().filter(|n| n.is_finite()));
    let rgb = [parts.next()??, parts.next()??, parts.next()??];
    // Authored colors may carry a fourth (alpha) component; user text may not.
    parts.next().is_none().then_some(rgb)
}

#[cfg(test)]
#[path = "properties_schema_tests.rs"]
mod tests;
