//! Model of authored sound objects as scenes and scripts see them
//! (decisions `audio/sound-layer-model`, `audio/deferred-layer-silent-warning`, `audio/script-controlled-layer-text-check`, `audio/isoundlayer-api`, `audio/scene-sound-control-trait`, `audio/compat-corpus-result-scene-sound`). It owns no audio resources: the scene sound player
//! receives encoded ranges as [`crate::SceneSound`], scripts receive their
//! [`SoundState`] through the SceneScript setup, and a playback actor receives
//! [`SoundCommand`]s derived from successive script states.
use serde_json::Value;
use wlr_script_protocol::{SoundPlayState, SoundState};

use crate::SoundPlaybackMode;

/// One visible authored sound object.
#[derive(Clone, Debug, PartialEq)]
pub struct SoundLayer {
    /// Authored object id; [`crate::SceneSound::id`] and script commands use it.
    pub id: u64,
    /// Authored object name (scripts find layers by it).
    pub name: String,
    /// Track assets in authored order. A missing track is dropped with a
    /// warning; a layer whose every track is missing does not exist.
    pub tracks: Vec<String>,
    pub mode: SoundPlaybackMode,
    /// Authored linear gain `0..=4`, multiplied by the host volume.
    pub volume: f32,
    /// The layer does not start at load; only a script `play()` starts it.
    pub start_silent: bool,
    /// Random mode: delay bounds between tracks, seconds.
    pub min_time: f32,
    pub max_time: f32,
    /// Why the scene sound player does not play this layer from load although
    /// it is not start-silent; `None` when it does (or when it is start-silent).
    pub deferred: Option<SoundDeferral>,
}

/// A sounding layer the current scene sound player leaves silent, with a
/// warning. A playback actor that implements it takes the layer over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoundDeferral {
    /// Several tracks in loop or single mode: an ordered playlist.
    Playlist,
    /// A SceneScript starts, stops or pauses it (`play`, `stop`, `pause`,
    /// `isPlaying`), from its own object or by name or index from another
    /// (decision `audio/script-control-whole-scene-scripts`): autoplay without those commands would be wrong.
    ScriptControlled,
}

impl SoundDeferral {
    /// Diagnostic for a host that has no playback actor (decision `audio/not-implemented-warning-until-actor`).
    #[must_use]
    pub fn warning(self) -> &'static str {
        match self {
            Self::Playlist => {
                "multi-track playlist playback is not implemented; the sound layer is silent"
            }
            Self::ScriptControlled => {
                "SceneScript-controlled sound playback is not implemented; the sound layer is silent"
            }
        }
    }
}

/// What a playback actor does to one layer, in order (`ISoundLayer` semantics).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SoundCommand {
    /// Start from the beginning when stopped, resume when paused.
    Play,
    /// Keep the position; `Play` resumes.
    Pause,
    /// Reset the position to the beginning.
    Stop,
    /// New linear gain `0..=4`, multiplied by the host volume.
    SetVolume(f32),
}

/// Commands that turn `previous` into `next`. The script runtime reports
/// cumulative state, so a lost or merged reply cannot desynchronise the
/// actor: it receives the transition between the states it last saw.
#[must_use]
pub fn sound_commands(previous: &SoundState, next: &SoundState) -> Vec<SoundCommand> {
    let mut out = Vec::new();
    // Exact script values: any change is a command.
    if next.volume.to_bits() != previous.volume.to_bits() {
        out.push(SoundCommand::SetVolume(next.volume as f32));
    }
    let was_stopped = previous.state == SoundPlayState::Stopped;
    if next.starts != previous.starts {
        if !was_stopped {
            out.push(SoundCommand::Stop);
        }
        match next.state {
            SoundPlayState::Playing => out.push(SoundCommand::Play),
            SoundPlayState::Paused => out.extend([SoundCommand::Play, SoundCommand::Pause]),
            // Started and stopped again before the reply: only the stop is visible.
            SoundPlayState::Stopped => {}
        }
    } else if next.state != previous.state {
        out.push(match next.state {
            SoundPlayState::Playing => SoundCommand::Play,
            SoundPlayState::Paused => SoundCommand::Pause,
            SoundPlayState::Stopped => SoundCommand::Stop,
        });
    }
    out
}

/// Method names of `ISoundLayer` that control playback.
const CONTROL_CALLS: [&str; 4] = ["isPlaying(", ".play(", ".pause(", ".stop("];
const MAX_SCAN_DEPTH: usize = 8;

/// Sound objects that SceneScript starts, stops or pauses (decision `audio/script-control-whole-scene-scripts`).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScriptControlledSounds {
    /// Per scene object: a script controls this sound object.
    pub objects: Vec<bool>,
    /// A controlling script reaches layers in a way that cannot be resolved
    /// statically; every sound object is then marked.
    pub dynamic: bool,
}

impl ScriptControlledSounds {
    pub(crate) fn controls(&self, object: usize) -> bool {
        self.objects.get(object).copied().unwrap_or(false)
    }
}

/// Whether a scene object is a sound object (the loader's dispatch order).
pub(crate) fn is_sound_object(object: &Value) -> bool {
    let present = |key: &str| object.get(key).is_some_and(|v| !v.is_null());
    object.get("sound").is_some() && !present("image") && !present("text") && !present("particle")
}

/// Scene-wide textual analysis of SceneScript sound control. Only scripts
/// that call a playback method (`isPlaying(`, `.play(`, `.pause(`, `.stop(`)
/// count; such a script controls
/// - its own object (`thisLayer`), when that is a sound object;
/// - every layer it names: `getLayer('<name>')` (first object with that name,
///   as `thisScene.getLayer` resolves it) or `getLayer(<index>)`;
/// - every sound object, when it enumerates layers (`enumerateLayers(`) or
///   passes `getLayer` anything but a literal: then `dynamic` is set.
///
/// Texture animations share the method names; a script that only plays an
/// animation and names image layers marks no sound object.
pub(crate) fn script_controlled_sounds(objects: &[Value]) -> ScriptControlledSounds {
    let sounds: Vec<bool> = objects.iter().map(is_sound_object).collect();
    let mut result = ScriptControlledSounds {
        objects: vec![false; objects.len()],
        dynamic: false,
    };
    for (index, object) in objects.iter().enumerate() {
        let mut sources = Vec::new();
        collect_scripts(object, 0, &mut sources);
        for source in sources {
            if !CONTROL_CALLS.iter().any(|call| source.contains(call)) {
                continue;
            }
            if sounds[index] {
                result.objects[index] = true;
            }
            let references = layer_references(source);
            result.dynamic |= references.dynamic;
            for target in references.names {
                let found = match target {
                    LayerRef::Name(name) => objects
                        .iter()
                        .position(|o| o.get("name").and_then(Value::as_str) == Some(name)),
                    LayerRef::Index(index) => (index < objects.len()).then_some(index),
                };
                if let Some(found) = found.filter(|found| sounds[*found]) {
                    result.objects[found] = true;
                }
            }
        }
    }
    if result.dynamic {
        for (slot, sound) in result.objects.iter_mut().zip(&sounds) {
            *slot |= *sound;
        }
    }
    result
}

/// Whether a sound object's own script is switched off at load by a
/// conditional script property (decision `audio/script-disabled-layer-starts-silent`). Corpus pattern (2311315748):
/// each track's script has `play` bound to `{"user": {"name": "bgm",
/// "condition": "<n>"}}` and stops its track while the combo selects another
/// one. Such a track starts silent, so a playback actor never starts it
/// before the first script update; the script starts it with `play()` when
/// the condition holds. Plain (unconditional) properties do not gate.
pub(crate) fn gated_off_by_condition(object: &Value, props: &Value) -> bool {
    fn scan(value: &Value, props: &Value, depth: usize) -> bool {
        if depth > MAX_SCAN_DEPTH {
            return false;
        }
        match value {
            Value::Object(map) => {
                let gated = map.get("script").is_some_and(Value::is_string)
                    && map
                        .get("scriptproperties")
                        .and_then(Value::as_object)
                        .is_some_and(|properties| {
                            properties.values().any(|property| {
                                crate::scene::conditional_binding_is_false(property, props)
                            })
                        });
                gated || map.values().any(|v| scan(v, props, depth + 1))
            }
            Value::Array(items) => items.iter().any(|v| scan(v, props, depth + 1)),
            _ => false,
        }
    }
    is_sound_object(object) && scan(object, props, 0)
}

/// One warning per load when the analysis had to mark every sound object.
pub(crate) fn warn_dynamic(asset: &str) {
    crate::warning::warn(
        asset,
        "SceneScript reaches layers dynamically (enumerateLayers or a computed getLayer); \
         every sound object is treated as script-controlled",
    );
}

fn collect_scripts<'a>(value: &'a Value, depth: usize, out: &mut Vec<&'a str>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(source) = map.get("script").and_then(Value::as_str) {
                out.push(source);
            }
            for child in map.values() {
                collect_scripts(child, depth + 1, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_scripts(child, depth + 1, out);
            }
        }
        _ => {}
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LayerRef<'a> {
    Name(&'a str),
    Index(usize),
}

#[derive(Debug, Default, PartialEq, Eq)]
struct LayerReferences<'a> {
    names: Vec<LayerRef<'a>>,
    dynamic: bool,
}

/// Literal layer references of one script source; anything else is dynamic.
fn layer_references(source: &str) -> LayerReferences<'_> {
    let mut out = LayerReferences {
        dynamic: source.contains("enumerateLayers("),
        ..LayerReferences::default()
    };
    let mut rest = source;
    while let Some(at) = rest.find("getLayer") {
        rest = &rest[at + "getLayer".len()..];
        // `getLayerIndex`, `getLayerCount`: other members.
        let Some(args) = rest.trim_start().strip_prefix('(') else {
            continue;
        };
        let args = args.trim_start();
        match args.chars().next() {
            Some(quote @ ('\'' | '"' | '`')) => {
                let body = &args[1..];
                match body.find(quote) {
                    Some(end)
                        if !body[..end].contains('\\')
                            && !(quote == '`' && body[..end].contains("${")) =>
                    {
                        out.names.push(LayerRef::Name(&body[..end]));
                    }
                    _ => out.dynamic = true,
                }
            }
            Some(digit) if digit.is_ascii_digit() => {
                let digits = args.bytes().take_while(u8::is_ascii_digit).count();
                let tail = args[digits..].trim_start();
                match args[..digits].parse() {
                    Ok(index) if tail.starts_with(')') => out.names.push(LayerRef::Index(index)),
                    _ => out.dynamic = true,
                }
            }
            _ => out.dynamic = true,
        }
    }
    out
}

#[cfg(test)]
#[path = "sound_layer_tests.rs"]
mod tests;
