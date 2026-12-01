//! Wallpaper user properties on the wire: schema, value source and outcomes.
//!
//! The schema mirrors `wlr_content::PropertySchema` field for field (same JSON),
//! so the manager converts it by serialization; a unit test in the manager
//! guards that the two stay identical.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ComboValue, PropertyValue};

/// Authored property type. Unknown names are kept verbatim as `{"unknown":NAME}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PropertyKind {
    /// Checkbox.
    Bool,
    /// Number within `min..=max`.
    Slider,
    /// Linear RGB color.
    Color,
    /// One of `options`.
    Combo,
    /// Free text value (`textinput` in project.json).
    #[serde(rename = "textinput")]
    TextInput,
    /// Project file (not settable over the protocol yet).
    File,
    /// Project directory (not settable over the protocol yet).
    Directory,
    /// Scene texture reference (not settable over the protocol yet).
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

/// One combo option as authored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComboOption {
    /// Display label.
    pub label: Option<String>,
    /// Option value; `1` and `"1"` are distinct.
    pub value: ComboValue,
}

/// Which layer supplied an effective value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueSource {
    /// Authored default of the base project.
    Default,
    /// The selected preset.
    Preset,
    /// The user's own value saved in the assignment.
    User,
}

/// Schema of one wallpaper property, in project order (decisions
/// `protocol/inspect-typed-property-schema`, `protocol/inspect-property-schema`).
///
/// Every kind shares `text` (label), `default`/`raw_default`, `condition`, and `order`.
/// Slider properties use `min`, `max`, `step`, `precision`, `fraction`, and `editable`.
/// File properties use `file_type` and directory properties use `mode`.
/// These metadata fields serialize as `null` when absent or inapplicable.
/// `options` is an empty array outside `combo`. Only `{"unknown":NAME}` includes
/// the whole `authored` definition.
///
/// `value` and `source` are present only when `inspect` names an output: the
/// effective value of its saved assignment and the layer that supplied it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertySchema {
    /// Property name (the key in project.json).
    pub name: String,
    /// Authored type.
    pub kind: PropertyKind,
    /// Display label (`text`).
    pub text: Option<String>,
    /// Typed authored default; `null` when absent or not readable as `kind`.
    pub default: Option<PropertyValue>,
    /// Authored default exactly as written (also for unknown types).
    pub raw_default: Option<Value>,
    /// Slider minimum.
    pub min: Option<f64>,
    /// Slider maximum.
    pub max: Option<f64>,
    /// Slider step.
    pub step: Option<f64>,
    /// Slider display precision.
    pub precision: Option<u32>,
    /// Slider: `false` means integer values only.
    pub fraction: Option<bool>,
    /// Slider: `true` shows an editable number next to it (`editable`).
    #[serde(deserialize_with = "Option::deserialize")]
    pub editable: Option<bool>,
    /// File: the kind of file to pick, as authored (`fileType`: `image`,
    /// `video`, …; an open set of Wallpaper Engine names).
    #[serde(deserialize_with = "Option::deserialize")]
    pub file_type: Option<String>,
    /// Directory: how the wallpaper reads it, as authored (`mode`:
    /// `fetchall`, `ondemand`, …).
    #[serde(deserialize_with = "Option::deserialize")]
    pub mode: Option<String>,
    /// The whole authored definition, only for a `kind` this schema does not
    /// type (`{"unknown":NAME}`): nothing of an unknown property is lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authored: Option<Value>,
    /// Combo options.
    pub options: Vec<ComboOption>,
    /// Visibility condition, the authored source string.
    pub condition: Option<String>,
    /// Authored display order.
    pub order: Option<i64>,
    /// Effective value on the inspected output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<PropertyValue>,
    /// Layer that supplied `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ValueSource>,
}

/// Machine-readable reason of a rejected value or preset
/// (`error.rejection` of `property-rejected`, and worker outcomes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionCode {
    /// The wallpaper has no such user property.
    UnknownProperty,
    /// The value type does not match the property type.
    TypeMismatch,
    /// Number or color outside the authored range.
    OutOfRange,
    /// Not one of the combo options.
    NoSuchOption,
    /// The preset does not resolve over the project.
    UnknownPreset,
    /// The change is valid but not possible here (Shared member, pending
    /// transaction, live preview of a value that needs re-preparation).
    NotSupported,
}

/// Qualifies an applied live outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedNote {
    /// Nothing in the running wallpaper reads the property; the value is only kept.
    NoConsumer,
}

/// What the running wallpaper did with one sent value (`property-applied`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum LiveOutcome {
    /// Applied without rebuilding the wallpaper.
    Applied {
        /// `no_consumer` when nothing reads the value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<AppliedNote>,
    },
    /// The wallpaper refused it; a committed value still takes effect at the
    /// next preparation.
    Rejected {
        /// Machine-readable reason.
        code: RejectionCode,
        /// Human-readable reason.
        message: String,
    },
    /// The wallpaper cannot apply it in place.
    NeedsReprepare {},
}
