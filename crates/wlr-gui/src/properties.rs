//! User properties of a wallpaper as editable and read-only rows.
//!
//! The rows are built only from the typed [`PropertySchema`] list of an
//! `inspect` reply (decision `gui/properties-from-inspect-schema`): the manager reads `project.json` once with
//! `wlr-content`, and the picker neither reads that file for properties nor
//! re-parses the schema as JSON. Each schema becomes a slider, bool, color,
//! combo, text input, static label, read-only path, or unknown type placeholder.
//! Until `inspect` answers there are no rows; [`PropsState`] says why.
//!
//! Visibility conditions (`"showclock.value == true"`) are evaluated with a
//! small expression parser; an expression it cannot read leaves the property
//! visible.

use std::collections::BTreeMap;

use serde_json::Value;
use wlr_control::protocol::{ComboValue, PropertySchema, PropertyValue};

/// Most properties shown for one project.
pub const MAX_PROPERTIES: usize = 256;
/// Most options of one combo.
pub const MAX_OPTIONS: usize = 128;
/// Longest condition expression evaluated (bytes).
const MAX_CONDITION_BYTES: usize = 512;
/// Deepest condition nesting.
const MAX_CONDITION_DEPTH: usize = 16;
/// Longest text-input or path value shown (characters).
const MAX_TEXT_CHARS: usize = 4096;
/// Longest authored path hint or unknown type name shown (characters).
const MAX_TYPE_CHARS: usize = 32;

/// One user property.
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    /// Property key used in `set-property`.
    pub name: String,
    /// Display label (HTML removed, known `ui_` keys translated).
    pub label: String,
    /// Author order.
    pub order: i64,
    /// Visibility condition, if any.
    pub condition: Option<Condition>,
    /// Type and value.
    pub kind: PropertyKind,
    /// The typed authored default for a settable property, when available.
    pub default: Option<PropertyValue>,
}

/// Type and current value of a property.
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyKind {
    /// Number in a range.
    Slider {
        /// Lowest value.
        min: f64,
        /// Highest value.
        max: f64,
        /// Step (0 = continuous).
        step: f64,
        /// Decimal places to show.
        precision: u8,
        /// Whether to show an editable number next to the slider.
        number_field: bool,
        /// Value.
        value: f64,
    },
    /// On/off.
    Bool {
        /// Value.
        value: bool,
    },
    /// RGB color, components 0..=1.
    Color {
        /// Value.
        rgb: [f32; 3],
    },
    /// Choice from a list.
    Combo {
        /// Options in author order.
        options: Vec<ComboOption>,
        /// Index of the current value, if it matches an option.
        selected: Option<usize>,
    },
    /// Free text.
    TextInput {
        /// Value.
        value: String,
    },
    /// Static text or a group heading; nothing to edit.
    Label,
    /// A path value displayed read-only.
    Path {
        /// The kind of path.
        kind: PathKind,
        /// The authored file type or directory mode, when available.
        hint: Option<String>,
        /// The current path, when available.
        value: Option<String>,
    },
    /// A placeholder for an unrecognized authored property type.
    Unknown {
        /// The authored type name.
        type_name: String,
    },
}

/// The path property types recognized by the picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Project file.
    File,
    /// Project directory.
    Directory,
    /// Scene texture reference.
    SceneTexture,
}

/// The editor code used by `PropRow` in `backend.slint`.
pub fn ui_kind(kind: &PropertyKind) -> i32 {
    match kind {
        PropertyKind::Slider { .. } => 0,
        PropertyKind::Bool { .. } => 1,
        PropertyKind::Color { .. } => 2,
        PropertyKind::Combo { .. } => 3,
        PropertyKind::TextInput { .. } => 4,
        PropertyKind::Label => 5,
        PropertyKind::Unknown { .. } => 6,
        PropertyKind::Path { .. } => 7,
    }
}

/// Whether the picker can send user edits of this kind to the manager.
pub fn is_settable(kind: &PropertyKind) -> bool {
    matches!(
        kind,
        PropertyKind::Slider { .. }
            | PropertyKind::Bool { .. }
            | PropertyKind::Color { .. }
            | PropertyKind::Combo { .. }
            | PropertyKind::TextInput { .. }
    )
}

/// One combo option.
#[derive(Debug, Clone, PartialEq)]
pub struct ComboOption {
    /// Display label.
    pub label: String,
    /// Value sent to the manager; `1` and `"1"` are distinct options.
    pub value: ComboValue,
}

/// Why the properties panel shows what it shows (`props-state` in the window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropsState {
    /// The rows come from the manager's schema (possibly none).
    Ready,
    /// `inspect` was sent and has not answered.
    Loading,
    /// No manager connection, so no schema.
    Offline,
    /// Connected, but the manager cannot inspect this wallpaper or failed to.
    Unavailable,
}

impl PropsState {
    /// The state of the properties panel for the selected wallpaper.
    ///
    /// `inspectable` is `false` for kinds the picker never inspects
    /// (application, unknown): they have no properties, which is `Ready`. A
    /// failed inspection is `Unavailable`.
    pub fn of(inspected: bool, inspecting: bool, online: bool, inspectable: bool) -> Self {
        if inspected {
            Self::Ready
        } else if inspecting {
            Self::Loading
        } else if !online {
            Self::Offline
        } else if !inspectable {
            Self::Ready
        } else {
            Self::Unavailable
        }
    }

    /// The code the window uses (`props-state` in `backend.slint`).
    pub fn code(self) -> i32 {
        match self {
            Self::Ready => 0,
            Self::Loading => 1,
            Self::Offline => 2,
            Self::Unavailable => 3,
        }
    }
}

impl Property {
    /// Converts slider input to a value that fits its range, step and precision.
    pub fn slider_value(&self, input: f64) -> Option<PropertyValue> {
        let PropertyKind::Slider {
            min,
            max,
            step,
            precision,
            ..
        } = self.kind
        else {
            return None;
        };
        if !input.is_finite() {
            return None;
        }
        let scale = 10_f64.powi(i32::from(precision));
        // Converting the nearest grid point back avoids excluding values
        // such as 0.29 when multiplication lands just below 29.
        let first = (min * scale).round();
        let last = (max * scale).round();
        let scaled_min = if first / scale < min {
            first + 1.0
        } else {
            first
        };
        let scaled_max = if last / scale > max { last - 1.0 } else { last };
        if !scaled_min.is_finite() || !scaled_max.is_finite() || scaled_min > scaled_max {
            return None;
        }
        let scaled_input = input.clamp(min, max) * scale;
        let scaled = if step > 0.0 {
            let step = (step * scale).round().max(1.0);
            let steps = ((scaled_max - scaled_min) / step).floor();
            if !step.is_finite() || !steps.is_finite() {
                return None;
            }
            scaled_min
                + ((scaled_input - scaled_min) / step)
                    .round()
                    .clamp(0.0, steps)
                    * step
        } else {
            scaled_input.round()
        };
        scaled
            .is_finite()
            .then(|| PropertyValue::Number(scaled.clamp(scaled_min, scaled_max) / scale))
    }

    /// The current value in the JSON form conditions compare, `None` for labels
    /// and unknown types.
    pub fn value(&self) -> Option<Value> {
        match &self.kind {
            PropertyKind::Slider { value, .. } => {
                serde_json::Number::from_f64(*value).map(Value::Number)
            }
            PropertyKind::Bool { value } => Some(Value::Bool(*value)),
            PropertyKind::Color { rgb } => Some(Value::String(color_to_wire(*rgb))),
            PropertyKind::Combo { options, selected } => selected
                .and_then(|i| options.get(i))
                .map(|option| combo_json(&option.value)),
            PropertyKind::TextInput { value } => Some(Value::String(value.clone())),
            PropertyKind::Path { value, .. } => value.clone().map(Value::String),
            PropertyKind::Label | PropertyKind::Unknown { .. } => None,
        }
    }

    /// The current value as a typed wire value for `set-property`.
    pub fn typed_value(&self) -> Option<PropertyValue> {
        match &self.kind {
            PropertyKind::Slider { value, .. } => Some(PropertyValue::Number(*value)),
            PropertyKind::Bool { value } => Some(PropertyValue::Bool(*value)),
            PropertyKind::Color { rgb } => Some(PropertyValue::Color(*rgb)),
            PropertyKind::Combo { options, selected } => selected
                .and_then(|i| options.get(i))
                .map(|option| PropertyValue::Combo(option.value.clone())),
            PropertyKind::TextInput { value } => Some(PropertyValue::Text(value.clone())),
            PropertyKind::Label | PropertyKind::Unknown { .. } | PropertyKind::Path { .. } => None,
        }
    }

    /// Sets the value; returns `false` (unchanged) when its type does not match
    /// the kind, a number is not finite, or a combo has no such option.
    pub fn set_value(&mut self, new: &PropertyValue) -> bool {
        match (&mut self.kind, new) {
            (PropertyKind::Slider { value, .. }, PropertyValue::Number(number))
                if number.is_finite() =>
            {
                *value = *number;
                true
            }
            (PropertyKind::Bool { value }, PropertyValue::Bool(flag)) => {
                *value = *flag;
                true
            }
            (PropertyKind::Color { rgb }, PropertyValue::Color(color))
                if color.iter().all(|c| c.is_finite()) =>
            {
                *rgb = color.map(|c| c.clamp(0.0, 1.0));
                true
            }
            (PropertyKind::Combo { options, selected }, PropertyValue::Combo(choice)) => {
                match options.iter().position(|option| option.value == *choice) {
                    Some(index) => {
                        *selected = Some(index);
                        true
                    }
                    None => false,
                }
            }
            (PropertyKind::TextInput { value }, PropertyValue::Text(text)) => {
                *value = text.chars().take(MAX_TEXT_CHARS).collect();
                true
            }
            (
                PropertyKind::Path {
                    kind: PathKind::File,
                    value,
                    ..
                },
                PropertyValue::File(text),
            )
            | (
                PropertyKind::Path {
                    kind: PathKind::Directory,
                    value,
                    ..
                },
                PropertyValue::Directory(text),
            )
            | (
                PropertyKind::Path {
                    kind: PathKind::SceneTexture,
                    value,
                    ..
                },
                PropertyValue::SceneTexture(text),
            ) => {
                *value = Some(text.chars().take(MAX_TEXT_CHARS).collect());
                true
            }
            _ => false,
        }
    }
}

/// Applies stored user values (`properties` of an assignment) over `properties`.
///
/// Values of unknown properties or of the wrong type are ignored.
pub fn apply_stored(properties: &mut [Property], stored: &BTreeMap<String, PropertyValue>) {
    for property in properties.iter_mut() {
        if let Some(value) = stored.get(&property.name) {
            property.set_value(value);
        }
    }
}

/// Properties from the typed schemas of an `inspect` reply, in author order,
/// with their effective values when the reply was for an output.
pub fn from_schemas(schemas: &[PropertySchema]) -> Vec<Property> {
    let mut properties: Vec<Property> = schemas
        .iter()
        .take(MAX_PROPERTIES)
        .filter_map(from_schema)
        .collect();
    properties.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.name.cmp(&b.name)));
    properties
}

fn from_schema(schema: &PropertySchema) -> Option<Property> {
    use wlr_control::protocol::PropertyKind as Kind;
    let name = schema.name.as_str();
    if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
        return None;
    }
    let kind = match &schema.kind {
        Kind::Slider => {
            let finite = |n: Option<f64>| n.filter(|n| n.is_finite());
            let min = finite(schema.min).unwrap_or(0.0);
            let max = finite(schema.max).unwrap_or(100.0).max(min);
            let precision = match (schema.fraction, schema.precision) {
                (Some(false), _) => 0,
                (Some(true), None | Some(0)) => 2,
                (_, Some(precision)) => u8::try_from(precision.min(6)).unwrap_or(6),
                _ => 0,
            };
            let step = finite(schema.step)
                .filter(|step| *step >= 0.0)
                .unwrap_or(if precision > 0 { 0.0 } else { 1.0 });
            PropertyKind::Slider {
                min,
                max,
                step,
                precision,
                number_field: schema.editable == Some(true),
                value: min,
            }
        }
        Kind::Bool => PropertyKind::Bool { value: false },
        Kind::Color => PropertyKind::Color {
            rgb: [1.0, 1.0, 1.0],
        },
        Kind::Combo => PropertyKind::Combo {
            options: schema
                .options
                .iter()
                .take(MAX_OPTIONS)
                .map(|option| ComboOption {
                    label: option
                        .label
                        .as_deref()
                        .map(label_text)
                        .filter(|label| !label.is_empty())
                        .unwrap_or_else(|| combo_label(&option.value)),
                    value: option.value.clone(),
                })
                .collect(),
            selected: None,
        },
        Kind::TextInput => PropertyKind::TextInput {
            value: String::new(),
        },
        Kind::Text | Kind::Group | Kind::Untyped => PropertyKind::Label,
        Kind::File => PropertyKind::Path {
            kind: PathKind::File,
            hint: path_hint(schema.file_type.as_deref()),
            value: None,
        },
        Kind::Directory => PropertyKind::Path {
            kind: PathKind::Directory,
            hint: path_hint(schema.mode.as_deref()),
            value: None,
        },
        Kind::SceneTexture => PropertyKind::Path {
            kind: PathKind::SceneTexture,
            hint: None,
            value: None,
        },
        Kind::Unknown(type_name) => PropertyKind::Unknown {
            type_name: if type_name.is_empty() {
                "?".to_owned()
            } else {
                type_name.chars().take(MAX_TYPE_CHARS).collect()
            },
        },
    };
    let has_value = !matches!(kind, PropertyKind::Label | PropertyKind::Unknown { .. });
    let mut property = Property {
        name: name.to_owned(),
        label: schema
            .text
            .as_deref()
            .map(label_text)
            .filter(|label| !label.is_empty())
            .unwrap_or_else(|| humanize_key(name)),
        order: schema.order.unwrap_or(i64::MAX),
        condition: schema.condition.as_deref().and_then(Condition::parse),
        kind,
        default: None,
    };
    if has_value {
        // Initialize the row with a matching default and retain it for settable kinds.
        if let Some(default) = &schema.default
            && property.set_value(default)
            && is_settable(&property.kind)
        {
            property.default = Some(default.clone());
        }
        // The effective value of the inspected output wins over the default.
        if let Some(value) = &schema.value {
            property.set_value(value);
        }
        if let PropertyKind::Slider {
            min, max, value, ..
        } = &mut property.kind
        {
            *value = value.clamp(*min, *max);
        }
    }
    Some(property)
}

fn path_hint(hint: Option<&str>) -> Option<String> {
    hint.filter(|hint| !hint.is_empty() && !hint.chars().any(char::is_control))
        .map(|hint| hint.chars().take(MAX_TYPE_CHARS).collect())
}

fn combo_json(value: &ComboValue) -> Value {
    match value {
        ComboValue::Number(number) => {
            serde_json::Number::from_f64(*number).map_or(Value::Null, Value::Number)
        }
        ComboValue::Text(text) => Value::String(text.clone()),
    }
}

fn combo_label(value: &ComboValue) -> String {
    match value {
        ComboValue::Number(number) => number.to_string(),
        ComboValue::Text(text) => text.clone(),
    }
}

/// Number of a condition operand (`"2"`, `2` and `true` all compare as numbers).
fn loose_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        _ => None,
    }
    .filter(|number| number.is_finite())
}

/// Condition equality: authored expressions mix `1`, `1.0` and `"1"`, as the
/// JavaScript they come from does. Only conditions use it; combo options are
/// compared strictly ([`ComboValue`]).
fn loose_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x == y,
        _ => match (loose_f64(a), loose_f64(b)) {
            (Some(x), Some(y)) => (x - y).abs() < 1e-9,
            _ => a == b,
        },
    }
}

/// `"r g b"` with components 0..1, as Wallpaper Engine writes colors (the form
/// conditions compare).
pub fn color_to_wire(rgb: [f32; 3]) -> String {
    let fmt = |v: f32| {
        let text = format!("{:.5}", v.clamp(0.0, 1.0));
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    };
    format!("{} {} {}", fmt(rgb[0]), fmt(rgb[1]), fmt(rgb[2]))
}

/// Display text of an authored label: HTML tags removed, entities decoded,
/// line breaks joined with " · ", known `ui_` localization keys translated.
pub fn label_text(raw: &str) -> String {
    let raw: String = raw.chars().take(2048).collect();
    if let Some(known) = known_ui_key(raw.trim()) {
        return known.to_owned();
    }
    let mut text = String::new();
    let mut in_tag = false;
    let mut tag = String::new();
    for c in raw.chars() {
        match (in_tag, c) {
            (false, '<') => {
                in_tag = true;
                tag.clear();
            }
            (true, '>') => {
                in_tag = false;
                let name = tag.trim_start_matches('/').trim().to_ascii_lowercase();
                if name.starts_with("br") || name.starts_with('p') || name.starts_with("div") {
                    text.push('\n');
                }
            }
            (true, c) => tag.push(c),
            (false, c) => text.push(c),
        }
    }
    let text = text
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let lines: Vec<String> = text
        .lines()
        .map(|line| crate::catalog::project::clean_line(line, 160))
        .filter(|line| !line.is_empty())
        .collect();
    let joined = lines.join(" · ");
    if joined.starts_with("ui_") && !joined.contains(' ') {
        humanize_key(joined.trim_start_matches("ui_browse_properties_"))
    } else {
        joined
    }
}

/// Wallpaper Engine's built-in property labels.
fn known_ui_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "ui_browse_properties_scheme_color" => crate::tr!("Scheme color"),
        "ui_browse_properties_alignment" => crate::tr!("Alignment"),
        "ui_browse_properties_scaling" => crate::tr!("Scaling"),
        "ui_browse_properties_position" => crate::tr!("Position"),
        "ui_browse_properties_speed" => crate::tr!("Speed"),
        "ui_browse_properties_volume" => crate::tr!("Volume"),
        "ui_browse_properties_rate" => crate::tr!("Playback rate"),
        "ui_browse_properties_clock" => crate::tr!("Clock"),
        "ui_browse_properties_background_color" => crate::tr!("Background color"),
        _ => return None,
    })
}

/// `bgColor_main` → `Bg color main`.
fn humanize_key(key: &str) -> String {
    let mut out = String::new();
    let mut previous_lower = false;
    for c in key.chars() {
        if c == '_' || c == '-' {
            out.push(' ');
            previous_lower = false;
        } else if c.is_uppercase() && previous_lower {
            out.push(' ');
            out.extend(c.to_lowercase());
            previous_lower = false;
        } else {
            out.push(c);
            previous_lower = c.is_lowercase() || c.is_ascii_digit();
        }
    }
    let out = crate::catalog::project::clean_line(&out, 80);
    let mut chars = out.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => out,
    }
}

/// Current values by property name, for evaluating conditions.
pub fn values_by_name(properties: &[Property]) -> BTreeMap<String, Value> {
    properties
        .iter()
        .filter_map(|property| Some((property.name.clone(), property.value()?)))
        .collect()
}

/// A parsed visibility condition.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition(Expr);

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Literal(Value),
    /// `name.value` (or a bare `name`).
    Property(String),
    Not(Box<Expr>),
    Binary(Box<Expr>, Op, Box<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    And,
    Or,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Condition {
    /// Parses an authored condition; `None` if it is not in the supported subset.
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > MAX_CONDITION_BYTES {
            return None;
        }
        let tokens = lex(text)?;
        let mut parser = Parser { tokens, pos: 0 };
        let expr = parser.or(0)?;
        (parser.pos == parser.tokens.len()).then_some(Self(expr))
    }

    /// Whether the condition holds for `values`. Unknown properties read as `null`.
    pub fn holds(&self, values: &BTreeMap<String, Value>) -> bool {
        truthy(&eval(&self.0, values))
    }
}

/// Whether `property` is visible with the current `values`.
pub fn is_visible(property: &Property, values: &BTreeMap<String, Value>) -> bool {
    property
        .condition
        .as_ref()
        .is_none_or(|condition| condition.holds(values))
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Number(f64),
    Str(String),
    Op(&'static str),
    Open,
    Close,
}

fn lex(text: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            tokens.push(Token::Open);
            i += 1;
        } else if c == ')' {
            tokens.push(Token::Close);
            i += 1;
        } else if c == '"' || c == '\'' {
            let end = chars[i + 1..].iter().position(|&d| d == c)? + i + 1;
            tokens.push(Token::Str(chars[i + 1..end].iter().collect()));
            i = end + 1;
        } else if c.is_ascii_digit()
            || (c == '-' && chars.get(i + 1).is_some_and(char::is_ascii_digit))
        {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            tokens.push(Token::Number(
                chars[start..i].iter().collect::<String>().parse().ok()?,
            ));
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
            {
                i += 1;
            }
            tokens.push(Token::Ident(chars[start..i].iter().collect()));
        } else {
            let rest: String = chars[i..chars.len().min(i + 3)].iter().collect();
            let op = [
                "===", "!==", "==", "!=", "<=", ">=", "&&", "||", "<", ">", "!",
            ]
            .into_iter()
            .find(|op| rest.starts_with(op))?;
            tokens.push(Token::Op(op));
            i += op.chars().count();
        }
    }
    Some(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek_op(&self) -> Option<&'static str> {
        match self.tokens.get(self.pos) {
            Some(Token::Op(op)) => Some(op),
            _ => None,
        }
    }

    fn or(&mut self, depth: usize) -> Option<Expr> {
        let mut left = self.and(depth)?;
        while self.peek_op() == Some("||") {
            self.pos += 1;
            let right = self.and(depth)?;
            left = Expr::Binary(Box::new(left), Op::Or, Box::new(right));
        }
        Some(left)
    }

    fn and(&mut self, depth: usize) -> Option<Expr> {
        let mut left = self.comparison(depth)?;
        while self.peek_op() == Some("&&") {
            self.pos += 1;
            let right = self.comparison(depth)?;
            left = Expr::Binary(Box::new(left), Op::And, Box::new(right));
        }
        Some(left)
    }

    fn comparison(&mut self, depth: usize) -> Option<Expr> {
        let left = self.unary(depth)?;
        let op = match self.peek_op() {
            Some("==" | "===") => Op::Eq,
            Some("!=" | "!==") => Op::Ne,
            Some("<") => Op::Lt,
            Some("<=") => Op::Le,
            Some(">") => Op::Gt,
            Some(">=") => Op::Ge,
            _ => return Some(left),
        };
        self.pos += 1;
        let right = self.unary(depth)?;
        Some(Expr::Binary(Box::new(left), op, Box::new(right)))
    }

    fn unary(&mut self, depth: usize) -> Option<Expr> {
        if depth > MAX_CONDITION_DEPTH {
            return None;
        }
        let token = self.tokens.get(self.pos)?.clone();
        self.pos += 1;
        match token {
            Token::Op("!") => Some(Expr::Not(Box::new(self.unary(depth + 1)?))),
            Token::Open => {
                let inner = self.or(depth + 1)?;
                (self.tokens.get(self.pos) == Some(&Token::Close)).then(|| {
                    self.pos += 1;
                    inner
                })
            }
            Token::Number(number) => {
                serde_json::Number::from_f64(number).map(|n| Expr::Literal(Value::Number(n)))
            }
            Token::Str(text) => Some(Expr::Literal(Value::String(text))),
            Token::Ident(ident) => Some(match ident.as_str() {
                "true" => Expr::Literal(Value::Bool(true)),
                "false" => Expr::Literal(Value::Bool(false)),
                "null" | "undefined" => Expr::Literal(Value::Null),
                _ => Expr::Property(ident.strip_suffix(".value").unwrap_or(&ident).to_owned()),
            }),
            Token::Op(_) | Token::Close => None,
        }
    }
}

fn eval(expr: &Expr, values: &BTreeMap<String, Value>) -> Value {
    match expr {
        Expr::Literal(value) => value.clone(),
        Expr::Property(name) => values.get(name).cloned().unwrap_or(Value::Null),
        Expr::Not(inner) => Value::Bool(!truthy(&eval(inner, values))),
        Expr::Binary(left, op, right) => {
            let a = eval(left, values);
            match op {
                Op::And => {
                    if truthy(&a) {
                        Value::Bool(truthy(&eval(right, values)))
                    } else {
                        Value::Bool(false)
                    }
                }
                Op::Or => Value::Bool(truthy(&a) || truthy(&eval(right, values))),
                Op::Eq => Value::Bool(loose_eq(&a, &eval(right, values))),
                Op::Ne => Value::Bool(!loose_eq(&a, &eval(right, values))),
                Op::Lt | Op::Le | Op::Gt | Op::Ge => {
                    let b = eval(right, values);
                    let (Some(x), Some(y)) = (loose_f64(&a), loose_f64(&b)) else {
                        return Value::Bool(false);
                    };
                    Value::Bool(match op {
                        Op::Lt => x < y,
                        Op::Le => x <= y,
                        Op::Gt => x > y,
                        _ => x >= y,
                    })
                }
            }
        }
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Schemas as the manager sends them (`wlr_content::PropertySchema` JSON).
    fn schemas() -> Vec<PropertySchema> {
        serde_json::from_value(json!([
            {"name": "schemecolor", "kind": "color", "text": "ui_browse_properties_scheme_color",
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "color", "value": [0.5, 0.25, 1.0]}, "raw_default": "0.5 0.25 1",
             "options": [], "order": 0},
            {"name": "speed", "kind": "slider", "text": "<br />Speed<br />速度<br />",
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "number", "value": 3.0}, "raw_default": 3,
             "min": 0.0, "max": 10.0, "options": [], "order": 2},
            {"name": "fade", "kind": "slider", "text": "Fade",
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "number", "value": 0.5}, "raw_default": "0.5",
             "min": 0.0, "max": 1.0, "fraction": true, "options": [], "order": 3},
            {"name": "showclock", "kind": "bool", "text": "Show &amp; tell",
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "bool", "value": false}, "raw_default": null,
             "options": [], "order": 1},
            {"name": "clockstyle", "kind": "combo", "text": "Style",
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "combo", "value": "2"}, "raw_default": "2",
             "options": [{"label": "Digital", "value": 1.0}, {"label": "Analog", "value": "2"}],
             "condition": "showclock.value == true", "order": 4},
            {"name": "caption", "kind": "textinput", "text": null,
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "text", "value": "hi"}, "raw_default": "hi",
             "options": [], "order": 5},
            {"name": "heading", "kind": "text", "text": "<b>About</b>", "default": null,
             "editable": null, "file_type": null, "mode": null,
             "raw_default": null, "options": [], "order": 6},
            {"name": "image", "kind": "file", "text": "Image", "default": null,
             "editable": null, "file_type": null, "mode": null,
             "raw_default": null, "options": [], "order": 7},
            {"name": "weird", "kind": {"unknown": "gradient"}, "text": "W", "default": null,
             "editable": null, "file_type": null, "mode": null,
             "raw_default": null, "options": [], "order": 8}
        ]))
        .expect("schemas")
    }

    #[test]
    fn builds_rows_from_typed_schemas_in_order() {
        let props = from_schemas(&schemas());
        let names: Vec<&str> = props.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "schemecolor",
                "showclock",
                "speed",
                "fade",
                "clockstyle",
                "caption",
                "heading",
                "image",
                "weird"
            ]
        );
        assert_eq!(props[0].label, "Scheme color");
        assert_eq!(
            props[0].kind,
            PropertyKind::Color {
                rgb: [0.5, 0.25, 1.0]
            }
        );
        assert_eq!(props[1].label, "Show & tell");
        assert_eq!(props[1].kind, PropertyKind::Bool { value: false });
        assert_eq!(props[2].label, "Speed · 速度");
        assert!(
            matches!(props[2].kind, PropertyKind::Slider { step, value, .. } if step == 1.0 && value == 3.0)
        );
        assert!(
            matches!(props[3].kind, PropertyKind::Slider { precision: 2, step, value, .. } if step == 0.0 && value == 0.5)
        );
        assert!(
            matches!(&props[4].kind, PropertyKind::Combo { selected: Some(1), options } if options.len() == 2)
        );
        assert_eq!(props[5].label, "Caption");
        assert_eq!(props[6].kind, PropertyKind::Label);
        assert_eq!(props[6].label, "About");
        assert_eq!(
            props[7].kind,
            PropertyKind::Path {
                kind: PathKind::File,
                hint: None,
                value: None,
            }
        );
        assert_eq!(
            props[8].kind,
            PropertyKind::Unknown {
                type_name: "gradient".into()
            }
        );
    }

    #[test]
    fn every_schema_kind_maps_to_its_control() {
        let schemas: Vec<PropertySchema> = serde_json::from_value(json!([
            {"name": "flag", "kind": "bool", "editable": null, "file_type": null, "mode": null, "options": [], "order": 0},
            {"name": "amount", "kind": "slider", "editable": null, "file_type": null, "mode": null, "options": [], "order": 1},
            {"name": "tint", "kind": "color", "editable": null, "file_type": null, "mode": null, "options": [], "order": 2},
            {"name": "choice", "kind": "combo", "editable": null, "file_type": null, "mode": null, "options": [], "order": 3},
            {"name": "caption", "kind": "textinput", "editable": null, "file_type": null, "mode": null, "options": [], "order": 4},
            {"name": "label", "kind": "text", "editable": null, "file_type": null, "mode": null, "options": [], "order": 5},
            {"name": "section", "kind": "group", "editable": null, "file_type": null, "mode": null, "options": [], "order": 6},
            {"name": "untyped", "kind": "untyped", "editable": null, "file_type": null, "mode": null, "options": [], "order": 7},
            {"name": "image", "kind": "file", "editable": null, "file_type": null, "mode": null, "options": [], "order": 8},
            {"name": "folder", "kind": "directory", "editable": null, "file_type": null, "mode": null, "options": [], "order": 9},
            {"name": "texture", "kind": "scenetexture", "editable": null, "file_type": null, "mode": null, "options": [], "order": 10},
            {"name": "gradient", "kind": {"unknown": "gradient"}, "editable": null, "file_type": null, "mode": null, "options": [], "order": 11}
        ]))
        .expect("schemas");
        let kinds: Vec<_> = from_schemas(&schemas)
            .iter()
            .map(|prop| (ui_kind(&prop.kind), is_settable(&prop.kind)))
            .collect();
        assert_eq!(
            kinds,
            [
                (1, true),
                (0, true),
                (2, true),
                (3, true),
                (4, true),
                (5, false),
                (5, false),
                (5, false),
                (7, false),
                (7, false),
                (7, false),
                (6, false),
            ]
        );
    }

    #[test]
    fn an_editable_slider_gets_a_number_field_and_others_do_not() {
        let schemas: Vec<PropertySchema> = serde_json::from_value(json!([
            {"name": "yes", "kind": "slider", "editable": true, "file_type": null, "mode": null, "options": [], "order": 0},
            {"name": "no", "kind": "slider", "editable": false, "file_type": null, "mode": null, "options": [], "order": 1},
            {"name": "unspecified", "kind": "slider", "editable": null, "file_type": null, "mode": null, "options": [], "order": 2}
        ]))
        .expect("schemas");
        let mut props = from_schemas(&schemas);
        assert_eq!(props.len(), 3);
        for (prop, expected) in props.iter_mut().zip([true, false, false]) {
            assert!(matches!(
                prop.kind,
                PropertyKind::Slider { number_field, .. } if number_field == expected
            ));
            assert!(prop.set_value(&PropertyValue::Number(5.0)));
            assert_eq!(prop.typed_value(), Some(PropertyValue::Number(5.0)));
        }
    }

    #[test]
    fn a_file_shows_its_type_and_value_but_is_never_sent() {
        let schemas: Vec<PropertySchema> = serde_json::from_value(json!([
            {"name": "clip", "kind": "file", "file_type": "video", "editable": null, "mode": null, "options": [], "order": 0,
             "default": {"type": "file", "value": "media/a.mp4"}},
            {"name": "folder", "kind": "directory", "mode": "fetchall", "editable": null, "file_type": null, "options": [], "order": 1,
             "default": {"type": "directory", "value": "media/"},
             "value": {"type": "file", "value": "wrong-kind"}},
            {"name": "image", "kind": "file", "editable": null, "file_type": null, "mode": null, "options": [], "order": 2},
            {"name": "other_folder", "kind": "directory", "editable": null, "file_type": null, "mode": null, "options": [], "order": 3},
            {"name": "texture", "kind": "scenetexture", "file_type": "image", "mode": "fetchall",
             "editable": null, "options": [], "order": 4,
             "default": {"type": "scenetexture", "value": "materials/default"},
             "value": {"type": "scenetexture", "value": "materials/texture"}}
        ]))
        .expect("schemas");
        let mut props = from_schemas(&schemas);
        assert_eq!(
            props[0].kind,
            PropertyKind::Path {
                kind: PathKind::File,
                hint: Some("video".into()),
                value: Some("media/a.mp4".into()),
            }
        );
        assert_eq!(props[0].value(), Some(json!("media/a.mp4")));
        assert_eq!(
            props[1].kind,
            PropertyKind::Path {
                kind: PathKind::Directory,
                hint: Some("fetchall".into()),
                value: Some("media/".into()),
            }
        );
        for (prop, expected) in props[2..4]
            .iter()
            .zip([PathKind::File, PathKind::Directory])
        {
            assert!(matches!(
                prop.kind,
                PropertyKind::Path { kind, hint: None, value: None } if kind == expected
            ));
        }
        assert_eq!(
            props[4].kind,
            PropertyKind::Path {
                kind: PathKind::SceneTexture,
                hint: None,
                value: Some("materials/texture".into()),
            }
        );
        assert!(props.iter().all(|prop| prop.typed_value().is_none()));

        let stored = BTreeMap::from([
            ("clip".to_owned(), PropertyValue::File("猫".repeat(4097))),
            (
                "folder".to_owned(),
                PropertyValue::Text("wrong-kind".into()),
            ),
        ]);
        apply_stored(&mut props, &stored);
        assert_eq!(props[0].value(), Some(json!("猫".repeat(4096))));
        assert_eq!(props[1].value(), Some(json!("media/")));
    }

    #[test]
    fn path_hints_are_bounded_and_reject_control_characters() {
        assert_eq!(path_hint(Some("")), None);
        assert_eq!(path_hint(Some("video\n")), None);
        assert_eq!(path_hint(Some(&"猫".repeat(33))), Some("猫".repeat(32)));
    }

    #[test]
    fn an_unknown_kind_is_a_placeholder_with_its_label() {
        let schema: PropertySchema = serde_json::from_value(json!({
            "name": "gradient",
            "kind": {"unknown": "gradient"},
            "text": "Gradient",
            "authored": {"type": "gradient", "text": "Gradient", "stops": [1, 2]},
            "editable": null, "file_type": null, "mode": null,
            "default": {"type": "text", "value": "ignored"},
            "options": []
        }))
        .expect("schema");
        let mut prop = from_schema(&schema).expect("property");
        assert_eq!(prop.label, "Gradient");
        assert_eq!(
            prop.kind,
            PropertyKind::Unknown {
                type_name: "gradient".into(),
            }
        );
        assert_eq!(ui_kind(&prop.kind), 6);
        assert!(!prop.set_value(&PropertyValue::Text("ignored change".into())));
        assert_eq!(prop.default, None);
        assert_eq!(prop.value(), None);
        assert_eq!(prop.typed_value(), None);
        assert!(!is_settable(&prop.kind));
    }

    #[test]
    fn details_declares_typed_property_rows() {
        let details = include_str!("../ui/details.slint");
        for marker in [
            "prop.kind == 6",
            "prop.kind == 7",
            "prop.number-field",
            "changed displayed-value",
        ] {
            assert!(details.contains(marker), "missing {marker}");
        }
        assert!(!details.contains("cannot be edited yet"));
    }

    #[test]
    fn enter_applies_a_value_constrained_by_the_slider_schema() {
        let mut schema = schemas().remove(2);
        schema.min = Some(1.0);
        schema.max = Some(6.0);
        schema.step = Some(2.0);
        schema.fraction = Some(false);
        schema.precision = Some(2);
        let mut property = from_schema(&schema).unwrap();
        let value = property.slider_value("2.5".parse().unwrap()).unwrap();
        assert!(property.set_value(&value));
        assert_eq!(property.typed_value(), Some(PropertyValue::Number(3.0)));
        assert_eq!(
            property.slider_value(-100.0),
            Some(PropertyValue::Number(1.0))
        );
        assert_eq!(
            property.slider_value(100.0),
            Some(PropertyValue::Number(5.0))
        );
        assert_eq!(property.slider_value(f64::NAN), None);

        schema.min = Some(0.0);
        schema.max = Some(0.29);
        schema.step = Some(0.0);
        schema.fraction = Some(true);
        let decimal = from_schema(&schema).unwrap();
        assert_eq!(
            decimal.slider_value(0.153),
            Some(PropertyValue::Number(0.15))
        );
        assert_eq!(
            decimal.slider_value(0.999),
            Some(PropertyValue::Number(0.29))
        );
    }

    #[test]
    fn leaving_the_number_field_restores_the_display_without_committing_the_draft() {
        let details = include_str!("../ui/details.slint");
        let number = details
            .split_once("number := TextField {")
            .unwrap()
            .1
            .split_once("slider := Slider {")
            .unwrap()
            .0;
        assert!(number.contains(
            "accepted(t) => {\n                        Backend.prop-number(prop.name, t);"
        ));
        let (_, restore) = number.split_once("changed has-focus =>").unwrap();
        assert!(restore.contains("if !self.has-focus"));
        assert!(restore.contains("self.text = displayed-value;"));
        assert!(!restore.contains("Backend.prop-"));
    }

    #[test]
    fn combo_options_are_typed_one_and_text_one_differ() {
        let mut props = from_schemas(&schemas());
        assert!(props[4].set_value(&PropertyValue::Combo(ComboValue::Number(1.0))));
        assert_eq!(
            props[4].typed_value(),
            Some(PropertyValue::Combo(ComboValue::Number(1.0)))
        );
        assert!(
            !props[4].set_value(&PropertyValue::Combo(ComboValue::Number(2.0))),
            "2 is not the option \"2\""
        );
        assert!(!props[4].set_value(&PropertyValue::Combo(ComboValue::Text("1".into()))));
    }

    #[test]
    fn set_value_rejects_mismatched_types() {
        let mut props = from_schemas(&schemas());
        assert!(!props[1].set_value(&PropertyValue::Text("yes".into())));
        assert!(props[1].set_value(&PropertyValue::Bool(true)));
        assert!(!props[2].set_value(&PropertyValue::Number(f64::NAN)));
        assert!(props[0].set_value(&PropertyValue::Color([2.0, 0.0, 0.5])));
        assert_eq!(
            props[0].kind,
            PropertyKind::Color {
                rgb: [1.0, 0.0, 0.5]
            }
        );
        assert_eq!(props[0].value(), Some(json!("1 0 0.5")));
        assert!(!props[6].set_value(&PropertyValue::Bool(true)), "label");
        assert_eq!(props[6].value(), None);
    }

    #[test]
    fn effective_value_wins_and_default_is_kept_for_reset() {
        let schema: PropertySchema = serde_json::from_value(json!({
            "name": "alpha", "kind": "slider", "text": "Alpha",
             "editable": null, "file_type": null, "mode": null,
            "default": {"type": "number", "value": 0.25}, "raw_default": 0.25,
            "min": 0.0, "max": 1.0, "step": 0.1, "precision": 2, "fraction": true,
            "options": [], "condition": null, "order": 1,
            "value": {"type": "number", "value": 0.75}, "source": "user"}))
        .expect("schema");
        let props = from_schemas(&[schema]);
        assert!(
            matches!(props[0].kind, PropertyKind::Slider { min, max, step, precision: 2, value, .. } if min == 0.0 && max == 1.0 && step == 0.1 && value == 0.75)
        );
        assert_eq!(props[0].typed_value(), Some(PropertyValue::Number(0.75)));
        assert_eq!(props[0].default, Some(PropertyValue::Number(0.25)));
    }

    #[test]
    fn missing_or_mistyped_default_is_no_default() {
        let list: Vec<PropertySchema> = serde_json::from_value(json!([
            {"name": "a", "kind": "slider", "text": null, "default": null,
             "editable": null, "file_type": null, "mode": null,
             "raw_default": "fast", "min": 2.0, "max": 5.0, "options": [], "order": 0},
            {"name": "b", "kind": "bool", "text": null,
             "editable": null, "file_type": null, "mode": null,
             "default": {"type": "text", "value": "on"}, "raw_default": "on",
             "options": [], "order": 1}
        ]))
        .expect("schemas");
        let props = from_schemas(&list);
        assert!(matches!(props[0].kind, PropertyKind::Slider { value, .. } if value == 2.0));
        assert_eq!(props[0].default, None);
        assert_eq!(props[1].default, None);
    }

    #[test]
    fn stored_values_override_defaults() {
        let mut props = from_schemas(&schemas());
        let stored: BTreeMap<String, PropertyValue> = [
            ("speed".to_owned(), PropertyValue::Number(7.0)),
            ("showclock".to_owned(), PropertyValue::Bool(true)),
            (
                "clockstyle".to_owned(),
                PropertyValue::Combo(ComboValue::Number(1.0)),
            ),
            (
                "schemecolor".to_owned(),
                PropertyValue::Color([0.0, 1.0, 0.0]),
            ),
            ("caption".to_owned(), PropertyValue::Bool(true)),
        ]
        .into();
        apply_stored(&mut props, &stored);
        assert!(matches!(props[2].kind, PropertyKind::Slider { value, .. } if value == 7.0));
        assert_eq!(props[1].kind, PropertyKind::Bool { value: true });
        assert_eq!(props[4].value(), Some(json!(1.0)));
        assert_eq!(
            props[0].kind,
            PropertyKind::Color {
                rgb: [0.0, 1.0, 0.0]
            }
        );
        assert_eq!(props[5].value(), Some(json!("hi")), "wrong type is ignored");
    }

    #[test]
    fn conditions_drive_visibility() {
        let mut props = from_schemas(&schemas());
        props[5].condition = Condition::parse("image.value == 'media/a.png'");
        let values = values_by_name(&props);
        assert!(!is_visible(&props[4], &values), "showclock is false");
        assert!(!is_visible(&props[5], &values), "image is unset");
        props[1].set_value(&PropertyValue::Bool(true));
        props[7].set_value(&PropertyValue::File("media/a.png".into()));
        let values = values_by_name(&props);
        assert!(is_visible(&props[4], &values));
        assert!(is_visible(&props[5], &values));
        props[1].set_value(&PropertyValue::Bool(false));
        assert!(!is_visible(&props[4], &values_by_name(&props)));
    }

    #[test]
    fn props_state_says_why_the_panel_is_empty() {
        assert_eq!(PropsState::of(true, false, false, true), PropsState::Ready);
        assert_eq!(PropsState::of(false, true, true, true), PropsState::Loading);
        assert_eq!(
            PropsState::of(false, false, false, true),
            PropsState::Offline
        );
        assert_eq!(
            PropsState::of(false, false, true, true),
            PropsState::Unavailable
        );
        assert_eq!(PropsState::of(false, false, true, false), PropsState::Ready);
        assert_eq!(PropsState::Loading.code(), 1);
    }

    #[test]
    fn condition_language() {
        let values: BTreeMap<String, Value> = [
            ("a".to_owned(), json!(true)),
            ("n".to_owned(), json!(2)),
            ("s".to_owned(), json!("x")),
        ]
        .into();
        let check = |text: &str| Condition::parse(text).map(|c| c.holds(&values));
        assert_eq!(check("a.value"), Some(true));
        assert_eq!(check("!a.value"), Some(false));
        assert_eq!(check("n.value === 2 && s.value == 'x'"), Some(true));
        assert_eq!(
            check("n.value > 2 || (a.value && !missing.value)"),
            Some(true)
        );
        assert_eq!(check("n.value >= -1 && n.value != \"2\""), Some(false));
        assert_eq!(check("missing.value == null"), Some(true));
        assert_eq!(check("a.value +"), None);
        assert_eq!(check("((((a"), None);
        assert_eq!(check(&"(".repeat(100)), None);
        assert_eq!(check("f(x)"), None);
    }

    #[test]
    fn color_value_comes_from_the_typed_default_not_raw_json() {
        // `#rrggbb` is read by wlr-content; the old JSON re-parse fell back to white.
        let schema: PropertySchema = serde_json::from_value(json!({
            "name": "tint", "kind": "color", "text": "Tint",
             "editable": null, "file_type": null, "mode": null,
            "default": {"type": "color", "value": [1.0, 0.0, 0.0]}, "raw_default": "#ff0000",
            "options": [], "order": 0}))
        .expect("schema");
        let props = from_schemas(&[schema]);
        assert_eq!(
            props[0].kind,
            PropertyKind::Color {
                rgb: [1.0, 0.0, 0.0]
            }
        );
    }

    #[test]
    fn colors_and_labels() {
        assert_eq!(color_to_wire([1.0, 0.5, 0.0]), "1 0.5 0");
        assert_eq!(
            label_text("ui_browse_properties_custom_thing"),
            "Custom thing"
        );
        assert_eq!(humanize_key("bgColor_main"), "Bg color main");
    }
}
