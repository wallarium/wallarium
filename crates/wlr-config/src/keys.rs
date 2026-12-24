//! The other way round: what a program holds in the types of the protocol,
//! spelled as keys of the file. A client compares two of these and asks for the
//! difference, so it needs no names or spellings of its own.

use toml_edit::Value;
use wlr_control::protocol::{
    Assignment, ComboValue, DesktopMode, FpsMode, Keys, ManagerSettings, PropertyValue,
    SettingsChange, WallpaperAudio,
};

use crate::{
    settings::{
        InputSection, KeepRecent, KeepRecentFor, MonitorSection, PerformanceSection, PowerSection,
        SoundSection, WallpaperSection,
    },
    value::{Fps, Name, Rule, Seconds, Whole},
};

/// Keys of `[monitor.…]` that say what `assignment` does; `null` for a default.
/// The wallpaper is not among them: an assignment holds its directory, and the
/// file its name.
pub fn monitor_keys(assignment: &Assignment) -> Keys {
    let assignment = assignment.clone().canonical();
    let power = assignment.power.unwrap_or_default();
    let rule = |policy: Option<_>| policy.and_then(Rule::new);
    let fps = match assignment.fps_mode {
        FpsMode::Cap => assignment.fps.and_then(Fps::cap),
        FpsMode::RefreshDivisor => assignment
            .divisor
            .and_then(|divisor| wlr_control::fps::RefreshDivisor::new(divisor.into()))
            .map(Fps::refresh),
    };
    let section = MonitorSection {
        wallpaper: None,
        fps,
        when_covered: rule(power.occluded),
        when_fullscreen: rule(power.fullscreen),
        fit: (!assignment.fit.is_cover()).then_some(assignment.fit),
        position: (!assignment.position.is_center()).then_some(assignment.position),
    };
    let given = section
        .given()
        .map(|setting| (setting.key(), setting.value()));
    let mut keys = keys(MonitorSection::KEYS, given);
    keys.remove("wallpaper");
    keys
}

/// Keys of `[wallpaper.…]` that say what `assignment` does, but for its sound
/// and its properties; `null` for a default.
pub fn wallpaper_keys(assignment: &Assignment) -> Keys {
    let assignment = assignment.clone().canonical();
    let web = assignment.web.unwrap_or_default();
    let section = WallpaperSection {
        speed: assignment.playback_rate,
        mouse: assignment.pointer,
        timezone: web.timezone.and_then(Name::new),
        renderer: web.renderer_policy,
        video_color: (!assignment.video_color.is_gpu()).then_some(assignment.video_color),
        frame_pacing: assignment.presentation_mode,
        ..WallpaperSection::default()
    };
    let given = section
        .given()
        .map(|setting| (setting.key(), setting.value()));
    let mut keys = keys(WallpaperSection::KEYS, given);
    for key in SOUND {
        keys.remove(key);
    }
    keys
}

const SOUND: [&str; 5] = ["volume", "muted", "speaker", "react_to_sound", "listen_to"];

/// Keys of `[wallpaper.…]` that say `audio`; `null` for a default.
pub fn sound_keys(audio: &WallpaperAudio) -> Keys {
    let audio = audio.clone().canonical();
    let section = WallpaperSection {
        volume: audio.volume.and_then(|volume| Whole::new(volume.into())),
        muted: audio.mute,
        speaker: audio.sink.and_then(Name::new),
        react_to_sound: audio.analysis,
        listen_to: audio.source.and_then(Name::new),
        ..WallpaperSection::default()
    };
    keys(
        &SOUND,
        section
            .given()
            .map(|setting| (setting.key(), setting.value())),
    )
}

/// The change that makes the service's own settings say `manager` and `mode`.
pub fn service_keys(manager: &ManagerSettings, mode: DesktopMode) -> SettingsChange {
    let power = manager.power.clone().unwrap_or_default();
    let rule = |policy: Option<_>| policy.and_then(Rule::new);
    let idle = power.idle;
    let power = PowerSection {
        automatic: (mode == DesktopMode::Off).then_some(false),
        idle_after: idle
            .as_ref()
            .and_then(|idle| idle.after_s)
            .and_then(Seconds::new),
        when_idle: rule(idle.map(|idle| idle.policy())),
        when_locked: rule(power.locked),
        on_battery: rule(power.battery),
    };
    let recent = manager.recent.unwrap_or_default();
    let performance = PerformanceSection {
        share_identical: manager.shared_processes,
        keep_recent: recent.keep.and_then(KeepRecent::new),
        keep_recent_for: recent.for_s.and_then(KeepRecentFor::new),
    };
    let sound = SoundSection {
        mute_when_other_apps_play: manager.audio.and_then(|audio| audio.automute),
    };
    let input = InputSection {
        mouse: manager.pointer,
    };
    SettingsChange {
        power: keys(
            PowerSection::KEYS,
            power
                .given()
                .map(|setting| (setting.key(), setting.value())),
        ),
        performance: keys(
            PerformanceSection::KEYS,
            performance
                .given()
                .map(|setting| (setting.key(), setting.value())),
        ),
        sound: keys(
            SoundSection::KEYS,
            sound
                .given()
                .map(|setting| (setting.key(), setting.value())),
        ),
        input: keys(
            InputSection::KEYS,
            input
                .given()
                .map(|setting| (setting.key(), setting.value())),
        ),
        ..SettingsChange::default()
    }
}

/// `value` as the file spells it; `None` for a kind nobody can set.
pub fn property_key(value: &PropertyValue) -> Option<serde_json::Value> {
    Some(match value {
        PropertyValue::Bool(on) => (*on).into(),
        PropertyValue::Number(number) => (*number).into(),
        PropertyValue::Color(color) => color_text(*color).into(),
        PropertyValue::Text(text) => text.as_str().into(),
        PropertyValue::Combo(ComboValue::Number(number)) => (*number).into(),
        PropertyValue::Combo(ComboValue::Text(text)) => text.as_str().into(),
        PropertyValue::File(_) | PropertyValue::Directory(_) | PropertyValue::SceneTexture(_) => {
            return None;
        }
    })
}

/// `#3366cc`, or the three parts of a colour with no such spelling.
fn color_text(color: [f32; 3]) -> String {
    let bytes = color.map(|part| (part * 255.0).round().clamp(0.0, 255.0));
    let exact = |(part, byte): (f32, f32)| (part * 255.0 - byte).abs() < 0.01;
    if color.into_iter().zip(bytes).all(exact) {
        let [red, green, blue] = bytes.map(|byte| byte as u8);
        format!("#{red:02x}{green:02x}{blue:02x}")
    } else {
        let [red, green, blue] = color;
        format!("{red} {green} {blue}")
    }
}

/// Every key of `all`, with its value among `given` or `null`.
fn keys(all: &[&str], given: impl Iterator<Item = (&'static str, Option<Value>)>) -> Keys {
    let mut keys: Keys = all
        .iter()
        .map(|key| ((*key).to_owned(), serde_json::Value::Null))
        .collect();
    for (key, value) in given {
        if let Some(value) = value {
            keys.insert(key.to_owned(), json(&value));
        }
    }
    keys
}

fn json(value: &Value) -> serde_json::Value {
    match value {
        Value::String(text) => text.value().as_str().into(),
        Value::Integer(whole) => (*whole.value()).into(),
        Value::Float(number) => (*number.value()).into(),
        Value::Boolean(on) => (*on.value()).into(),
        Value::Array(values) => values.iter().map(json).collect(),
        Value::Datetime(_) | Value::InlineTable(_) => {
            unreachable!("no key of the file has such a value")
        }
    }
}
