//! Unknown-field checks for requests and saved assignments and settings.
//!
//! The manager rejects unknown request fields so that misspelled settings
//! produce an error.
//! Most request types are request-only and simply `deny_unknown_fields`; the
//! assignments, wallpaper audio and manager settings also appear in `status`,
//! so they accept unknown fields and the manager checks input keys here,
//! against the field lists serde derives for them.

use std::path::Path;

use serde::{
    Deserialize,
    de::{self, Visitor},
    forward_to_deserialize_any,
};
use serde_json::{Map, Value};

use super::{
    Assignment, IdlePolicy, ManagerAudio, ManagerPower, ManagerSettings, OutputPower, PowerPolicy,
    RecentWallpapers, ShapeError, WallpaperAudio, WallpaperSettings, WebSettings,
    assignment::check_wallpaper_keys,
};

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
static WALLPAPER_AUDIO: Shape = Shape {
    fields: fields::<WallpaperAudio>,
    nested: &[],
};
static WALLPAPER_SETTINGS: Shape = Shape {
    fields: fields::<WallpaperSettings>,
    nested: &[("audio", &WALLPAPER_AUDIO)],
};
static WEB: Shape = Shape {
    fields: fields::<WebSettings>,
    nested: &[],
};
static ASSIGNMENT: Shape = Shape {
    fields: fields::<Assignment>,
    nested: &[("web", &WEB), ("power", &OUTPUT_POWER)],
};
static IDLE: Shape = Shape {
    fields: fields::<IdlePolicy>,
    nested: &[],
};
static MANAGER_POWER: Shape = Shape {
    fields: fields::<ManagerPower>,
    nested: &[("idle", &IDLE), ("locked", &POLICY), ("battery", &POLICY)],
};
static MANAGER_AUDIO: Shape = Shape {
    fields: fields::<ManagerAudio>,
    nested: &[],
};
static RECENT: Shape = Shape {
    fields: fields::<RecentWallpapers>,
    nested: &[],
};
static MANAGER: Shape = Shape {
    fields: fields::<ManagerSettings>,
    nested: &[
        ("power", &MANAGER_POWER),
        ("audio", &MANAGER_AUDIO),
        ("recent", &RECENT),
    ],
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

fn check(value: &Value, shape: &Shape) -> Result<(), ShapeError> {
    if unknown_key(value, shape).is_some() {
        return Err(ShapeError("unknown field in request"));
    }
    Ok(())
}

fn check_assignments(config: &Map<String, Value>) -> Result<(), ShapeError> {
    if let Some(assignments) = config.get("assignments").and_then(Value::as_array) {
        for assignment in assignments {
            check(assignment, &ASSIGNMENT)?;
        }
    }
    Ok(())
}

fn check_wallpapers(container: &Map<String, Value>) -> Result<(), ShapeError> {
    let Some(wallpapers) = container.get("wallpapers") else {
        return Ok(());
    };
    let records = wallpapers
        .as_object()
        .ok_or(ShapeError("wallpapers must be an object"))?;
    check_wallpaper_keys(records.keys().map(Path::new))?;
    for settings in records.values() {
        if !settings.is_object() {
            return Err(ShapeError("each wallpapers entry must be an object"));
        }
        check(settings, &WALLPAPER_SETTINGS)?;
        if settings
            .get("audio")
            .is_some_and(|audio| !audio.is_object())
        {
            return Err(ShapeError("wallpaper audio must be an object"));
        }
    }
    Ok(())
}

/// A JSON pointer, its wire-type check and the error for a mismatch.
type FieldCheck = (&'static str, fn(&Value) -> bool, &'static str);

fn check_manager(manager: &Value) -> Result<(), ShapeError> {
    if !manager.is_object() {
        return Err(ShapeError("manager must be an object"));
    }
    check(manager, &MANAGER)?;
    // An omitted key selects the default. A present key must have its
    // wire type even when serde represents it as an Option.
    let fields: &[FieldCheck] = &[
        (
            "/shared_processes",
            Value::is_boolean,
            "manager.shared_processes must be a boolean",
        ),
        (
            "/pointer",
            Value::is_boolean,
            "manager.pointer must be a boolean",
        ),
        (
            "/audio",
            Value::is_object,
            "manager.audio must be an object",
        ),
        (
            "/audio/automute",
            Value::is_boolean,
            "manager.audio.automute must be a boolean",
        ),
        (
            "/recent",
            Value::is_object,
            "manager.recent must be an object",
        ),
        (
            "/recent/keep",
            Value::is_u64,
            "manager.recent.keep must be an unsigned integer",
        ),
        (
            "/recent/for_s",
            Value::is_u64,
            "manager.recent.for_s must be an unsigned integer",
        ),
        (
            "/power",
            Value::is_object,
            "manager.power must be an object",
        ),
        (
            "/power/idle",
            Value::is_object,
            "manager.power.idle must be an object",
        ),
        (
            "/power/idle/mode",
            Value::is_string,
            "manager.power.idle.mode must be a string",
        ),
        (
            "/power/idle/fps",
            Value::is_u64,
            "manager.power.idle.fps must be an unsigned integer",
        ),
        (
            "/power/idle/after_s",
            Value::is_u64,
            "manager.power.idle.after_s must be an unsigned integer",
        ),
        (
            "/power/locked",
            Value::is_object,
            "manager.power.locked must be an object",
        ),
        (
            "/power/locked/mode",
            Value::is_string,
            "manager.power.locked.mode must be a string",
        ),
        (
            "/power/locked/fps",
            Value::is_u64,
            "manager.power.locked.fps must be an unsigned integer",
        ),
        (
            "/power/battery",
            Value::is_object,
            "manager.power.battery must be an object",
        ),
        (
            "/power/battery/mode",
            Value::is_string,
            "manager.power.battery.mode must be a string",
        ),
        (
            "/power/battery/fps",
            Value::is_u64,
            "manager.power.battery.fps must be an unsigned integer",
        ),
    ];
    for &(pointer, valid, message) in fields {
        if manager.pointer(pointer).is_some_and(|value| !valid(value)) {
            return Err(ShapeError(message));
        }
    }
    Ok(())
}

/// Parses an assignment using the request's strict unknown-field check.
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

/// Parses a complete manager settings section using the request's strict shape check.
///
/// # Errors
/// Rejects unknown keys, invalid field values and sections that are not JSON objects.
pub fn parse_manager_settings(value: Value) -> Result<ManagerSettings, serde_json::Error> {
    use de::Error as _;

    if !value.is_object() {
        return Err(serde_json::Error::custom(
            "manager settings must be an object",
        ));
    }
    check_manager(&value).map_err(serde_json::Error::custom)?;
    serde_json::from_value(value)
}

/// Refuses unknown keys inside the shared structs of a `request` object
/// (assignments, wallpaper settings and manager settings). Request-only types refuse unknown
/// keys themselves during the typed parse.
pub(super) fn check_request(request: &Value) -> Result<(), ShapeError> {
    let Some(request) = request.as_object() else {
        return Ok(());
    };
    // `change` holds none of the shared structs, and its `wallpapers` is a list.
    if request.get("type").and_then(Value::as_str) == Some("change") {
        return Ok(());
    }
    // `set-assignment`: output name to assignment, and the precondition's
    // output name to assignment or `null`.
    for key in ["assignments", "expected_assignment"] {
        if let Some(map) = request.get(key).and_then(Value::as_object) {
            for assignment in map.values().filter(|value| !value.is_null()) {
                check(assignment, &ASSIGNMENT)?;
            }
        }
    }
    check_wallpapers(request)?;
    if request.get("type").and_then(Value::as_str) == Some("set-wallpaper-audio") {
        if request
            .get("wallpaper")
            .and_then(Value::as_str)
            .is_some_and(|wallpaper| !Path::new(wallpaper).is_absolute())
        {
            return Err(ShapeError("wallpaper must be an absolute path"));
        }
        if let Some(audio) = request.get("audio") {
            if !audio.is_object() {
                return Err(ShapeError("audio must be an object"));
            }
            check(audio, &WALLPAPER_AUDIO)?;
        }
        if let Some(audio) = request
            .get("expected_audio")
            .filter(|audio| !audio.is_null())
        {
            if !audio.is_object() {
                return Err(ShapeError("expected_audio must be an object"));
            }
            check(audio, &WALLPAPER_AUDIO)?;
        }
    }
    if let Some(manager) = request.get("manager") {
        check_manager(manager)?;
    }
    if let Some(config) = request.get("config").and_then(Value::as_object) {
        check_assignments(config)?;
        check_wallpapers(config)?;
        if let Some(manager) = config.get("manager") {
            check_manager(manager)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn field_lists_come_from_serde() {
        let assignment = fields::<Assignment>();
        assert!(assignment.contains(&"output") && assignment.contains(&"power"));
        assert!(!assignment.contains(&"audio"));
        assert_eq!(fields::<PowerPolicy>(), ["mode", "fps"]);
        assert_eq!(fields::<WallpaperSettings>(), ["audio"]);
    }

    #[test]
    fn unknown_keys_in_shared_structs_are_refused_at_any_depth() {
        let wallpaper = if cfg!(windows) { "C:/p" } else { "/p" };
        let ok = json!({"type":"set-assignment","assignments":{"A":{"output":"A","project":"/p",
            "power":{"occluded":{"mode":"reduce","fps":5}}}},"expected_assignment":{"A":null},
            "wallpapers":{(wallpaper):{"audio":{"volume":3}}}});
        assert!(check_request(&ok).is_ok());
        for bad in [
            json!({"type":"set-assignment","assignments":{"A":{"output":"A","project":"/p","bogus":1}}}),
            json!({"type":"set-assignment",
                "assignments":{"A":{"output":"A","project":"/p"}},
                "expected_assignment":{"A":{"output":"A","project":"/p","audio":{"bogus":1}}}}),
            json!({"type":"set-assignment","assignments":{"A":{"output":"A","project":"/p",
                "power":{"occluded":{"mode":"reduce","bogus":1}}}}}),
            json!({"type":"apply","config":{"version":1,
                "assignments":[{"output":"A","project":"/p"}],
                "wallpapers":{(wallpaper):{"audio":{"volume":3,"bogus":true}}}}}),
            json!({"type":"set-assignment","wallpapers":{(wallpaper):{"bogus":1}}}),
            json!({"type":"set-wallpaper-audio","wallpaper":wallpaper,
                "audio":{"volume":3},"expected_audio":{"bogus":1}}),
            json!({"type":"set-settings","manager":{"power":{"idle":{"mode":"pause","x":1}}}}),
            json!({"type":"apply","config":{"version":1,"assignments":[],
                "manager":{"bogus":{}}}}),
        ] {
            assert_eq!(
                check_request(&bad),
                Err(ShapeError("unknown field in request")),
                "{bad}"
            );
        }
    }
}
