//! Bounded, typed snapshots shared by the host, browser and renderer.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::WebError;

pub(crate) const MAX_BYTES: usize = 512 * 1024;
const MAX_TEXT_BYTES: usize = 256;
const DATA_PREFIX: &str = "data:image/png;base64,";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
// Leave room for the seven escaped text fields, envelope, numbers and palette.
const MAX_PNG_BYTES: usize = (MAX_BYTES - 8192) / 4 * 3;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CefMediaPlayback {
    #[default]
    Stopped = 0,
    Playing = 1,
    Paused = 2,
}

#[derive(Clone, Debug, Default)]
pub struct CefMediaProperties {
    pub title: String,
    pub artist: String,
    pub sub_title: String,
    pub album_title: String,
    pub album_artist: String,
    pub genres: String,
    pub content_type: String,
}

#[derive(Clone, Debug, Default)]
pub struct CefMediaThumbnail {
    data_url: String,
    colors: [[u8; 3]; 5],
}

impl CefMediaThumbnail {
    /// Constructs a thumbnail from already decoded and size-checked cover art.
    /// An absent or oversized cover uses the empty thumbnail and palette.
    pub fn from_png(png: &[u8], colors: [[u8; 3]; 5]) -> Self {
        if !png.starts_with(PNG_SIGNATURE) || png.len() > MAX_PNG_BYTES {
            return Self::default();
        }
        let mut data_url = String::from(DATA_PREFIX);
        STANDARD.encode_string(png, &mut data_url);
        Self { data_url, colors }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CefMediaSnapshot {
    pub enabled: bool,
    pub playback: CefMediaPlayback,
    pub properties: CefMediaProperties,
    pub thumbnail: CefMediaThumbnail,
    pub position: f64,
    pub duration: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Kind {
    Status,
    Properties,
    Thumbnail,
    Playback,
    Timeline,
}

impl Kind {
    pub const ALL: [Self; 5] = [
        Self::Status,
        Self::Properties,
        Self::Thumbnail,
        Self::Playback,
        Self::Timeline,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Status => "wallpaperRegisterMediaStatusListener",
            Self::Properties => "wallpaperRegisterMediaPropertiesListener",
            Self::Thumbnail => "wallpaperRegisterMediaThumbnailListener",
            Self::Playback => "wallpaperRegisterMediaPlaybackListener",
            Self::Timeline => "wallpaperRegisterMediaTimelineListener",
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub revision: u64,
    parts: [Value; 5],
}

const PROPERTIES: [&str; 7] = [
    "title",
    "artist",
    "subTitle",
    "albumTitle",
    "albumArtist",
    "genres",
    "contentType",
];
const COLORS: [&str; 5] = [
    "primaryColor",
    "secondaryColor",
    "tertiaryColor",
    "textColor",
    "highContrastColor",
];

impl CefMediaSnapshot {
    pub(crate) fn encode(self, revision: u64) -> Result<Vec<u8>, WebError> {
        let properties = self.properties;
        let properties = PROPERTIES
            .into_iter()
            .zip([
                properties.title,
                properties.artist,
                properties.sub_title,
                properties.album_title,
                properties.album_artist,
                properties.genres,
                properties.content_type,
            ])
            .map(|(key, value)| (key.to_owned(), Value::String(value)))
            .collect();
        let mut thumbnail: serde_json::Map<String, Value> = COLORS
            .into_iter()
            .zip(self.thumbnail.colors)
            .map(|(key, [r, g, b])| (key.to_owned(), json!(format!("rgb({r}, {g}, {b})"))))
            .collect();
        thumbnail.insert("thumbnail".into(), Value::String(self.thumbnail.data_url));
        let snapshot = Snapshot {
            revision,
            parts: [
                json!({ "enabled": self.enabled }),
                Value::Object(properties),
                Value::Object(thumbnail),
                json!({ "state": self.playback as u8 }),
                json!({ "position": self.position, "duration": self.duration }),
            ],
        };
        snapshot.validate()?;
        let envelope = Value::Object(serde_json::Map::from_iter([
            ("revision".into(), Value::from(revision)),
            ("parts".into(), Value::Array(Vec::from(snapshot.parts))),
        ]));
        let bytes =
            serde_json::to_vec(&envelope).map_err(|_| WebError::Limit("media JSON encoding"))?;
        if bytes.len() > MAX_BYTES {
            return Err(WebError::Limit("media JSON byte budget"));
        }
        Ok(bytes)
    }
}

impl Snapshot {
    pub fn decode(bytes: &[u8], revision: u64) -> Result<Self, WebError> {
        if bytes.len() > MAX_BYTES {
            return Err(WebError::Limit("media JSON byte budget"));
        }
        let Value::Object(mut envelope) =
            serde_json::from_slice(bytes).map_err(|_| WebError::Limit("invalid media JSON"))?
        else {
            return Err(WebError::Limit("invalid media envelope"));
        };
        if envelope.len() != 2
            || envelope.remove("revision").and_then(|v| v.as_u64()) != Some(revision)
        {
            return Err(WebError::Limit("invalid media revision"));
        }
        let Some(Value::Array(parts)) = envelope.remove("parts") else {
            return Err(WebError::Limit("missing media parts"));
        };
        let snapshot = Self {
            revision,
            parts: parts
                .try_into()
                .map_err(|_| WebError::Limit("invalid media part count"))?,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    pub fn part(&self, kind: Kind) -> &Value {
        &self.parts[kind as usize]
    }

    /// Whether the part says what the person listens to or watches.
    pub fn is_personal(&self, kind: Kind) -> bool {
        let part = self.part(kind);
        match kind {
            Kind::Status | Kind::Playback | Kind::Timeline => false,
            Kind::Properties => PROPERTIES.iter().any(|key| part[key] != ""),
            Kind::Thumbnail => part["thumbnail"] != "",
        }
    }

    fn validate(&self) -> Result<(), WebError> {
        let [status, properties, thumbnail, playback, timeline] = &self.parts;
        let text = |value: &Value| {
            value.as_str().is_some_and(|text| {
                text.len() <= MAX_TEXT_BYTES && !text.chars().any(char::is_control)
            })
        };
        let seconds = |value: &Value| {
            value
                .as_f64()
                .is_some_and(|value| value.is_finite() && value >= 0.0)
        };
        if self.revision == 0
            || !fields(status, &["enabled"], Value::is_boolean)
            || !fields(properties, &PROPERTIES, text)
            || thumbnail
                .as_object()
                .is_none_or(|object| object.len() != COLORS.len() + 1)
            || !COLORS.iter().all(|key| {
                thumbnail
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(css_rgb)
            })
            || !thumbnail["thumbnail"].as_str().is_some_and(data_url)
            || !fields(playback, &["state"], |v| matches!(v.as_u64(), Some(0..=2)))
            || !fields(timeline, &["position", "duration"], seconds)
        {
            return Err(WebError::Limit("invalid media snapshot"));
        }
        Ok(())
    }
}

fn fields(value: &Value, keys: &[&str], check: impl Fn(&Value) -> bool) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == keys.len() && keys.iter().all(|&key| object.get(key).is_some_and(&check))
    })
}

fn css_rgb(value: &str) -> bool {
    let Some(channels) = value
        .strip_prefix("rgb(")
        .and_then(|value| value.strip_suffix(')'))
    else {
        return false;
    };
    let mut channels = channels.split(", ");
    (0..3).all(|_| {
        channels.next().is_some_and(|channel| {
            !channel.is_empty()
                && channel.bytes().all(|byte| byte.is_ascii_digit())
                && channel.parse::<u8>().is_ok()
        })
    }) && channels.next().is_none()
}

fn data_url(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let Some(encoded) = value.strip_prefix(DATA_PREFIX) else {
        return false;
    };
    let body = encoded.trim_end_matches('=');
    let padding = encoded.len() - body.len();
    encoded.len() <= MAX_PNG_BYTES.div_ceil(3) * 4
        && encoded.len().is_multiple_of(4)
        && padding <= 2
        && body.starts_with("iVBORw0KGg")
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
}

#[cfg(test)]
#[path = "cef_media_tests.rs"]
mod tests;
