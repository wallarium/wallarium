//! A change of the settings, key by key.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Keys of a section of `config.toml` with new values, named and spelled as in
/// the file. An absent key stays as it is; `null` is the default.
pub type Keys = BTreeMap<String, Value>;

/// What to change in the settings. The service decides in which section of the
/// file a value goes; it accepts all of it or nothing.
///
/// `[window]` and `[library]` are not here: the application writes them itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsChange {
    /// Per monitor.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub monitors: Vec<MonitorsChange>,
    /// Per wallpaper.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wallpapers: Vec<WallpaperChange>,
    /// `[power]`.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub power: Keys,
    /// `[sound]`.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub sound: Keys,
    /// `[input]`.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub input: Keys,
    /// `[performance]`.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub performance: Keys,
}

/// The same keys for several monitors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MonitorsChange {
    /// Connectors.
    pub outputs: Vec<String>,
    /// Keys of `[monitor.…]`.
    pub set: Keys,
}

/// Keys of one wallpaper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WallpaperChange {
    /// The wallpaper as the file names it: a Workshop number, a folder, a path.
    pub wallpaper: Value,
    /// Keys of `[wallpaper.…]`; the same on every monitor.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub set: Keys,
    /// Its own properties.
    #[serde(default, skip_serializing_if = "Keys::is_empty")]
    pub properties: Keys,
    /// Connectors the `properties` are for; absent: every monitor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
}

impl SettingsChange {
    /// Whether nothing is asked for.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Connectors a wallpaper is chosen for, in the order of the request.
    pub fn wallpaper_chosen_for(&self) -> impl Iterator<Item = &str> {
        self.monitors
            .iter()
            .filter(|monitors| monitors.set.contains_key("wallpaper"))
            .flat_map(|monitors| monitors.outputs.iter().map(String::as_str))
    }
}

/// A key of a change that does not fit (`change-refused`). The value is never a
/// part of it: it may be private.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedKey {
    /// Its full name as in the file (`monitor.DP-1.fps`).
    pub key: String,
    /// Stable name of the reason (`wrong-value`, `unknown-monitor`).
    pub code: String,
    /// The known key it resembles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similar: Option<String>,
}
