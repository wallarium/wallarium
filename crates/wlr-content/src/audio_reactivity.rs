//! Static audio reactivity: does a wallpaper read the sound spectrum?
//!
//! Decided from the authored files alone (JSON, shader and script text), with
//! no texture decode, shader compile or script run, so the manager can ask it
//! for every assignment and `inspect` can report it (decision `audio/reactivity-static-file-check`). It is a
//! superset of what the prepared scene reads ([`crate::Scene::reads_audio_spectrum`]
//! plus a script reading `engine.registerAudioBuffers`): a wallpaper it calls
//! not reactive never reads the spectrum; one it calls reactive may still
//! read none after preparation (a shader branch a property turns off), and
//! then the display process opens no capture.

use std::path::Path;

use serde_json::Value;

use crate::scene::ScenePart;
use crate::shader::input::{image_instance_for_scan, layered_combos};
use crate::{ContentError, Limits, ProjectKind, ResolvedProject, assets::Assets};

/// SceneScript call that hands a script the spectrum.
const SCRIPT_MARKER: &str = "registerAudioBuffers";
/// Web API that delivers the spectrum to a page.
const WEB_MARKER: &str = "wallpaperRegisterAudioListener";
/// Reserved spectrum uniform prefix of a shader.
const SHADER_MARKER: &str = "g_AudioSpectrum";
/// Combo that gates audio response in the stock effects (`pulse`, `shake`).
const AUDIO_COMBO: &str = "AUDIOPROCESSING";
/// Files read by one analysis; a scene needs a few per object.
const MAX_READS: usize = 2048;
/// Scripts a Web page may reference.
const MAX_WEB_SCRIPTS: usize = 64;
/// Nesting of particle children.
const MAX_PARTICLE_DEPTH: usize = 8;

/// What reads the spectrum, found without preparing the wallpaper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioReader {
    /// A shader declares a spectrum uniform that its combos leave active.
    Shader {
        /// The shader file.
        asset: String,
    },
    /// A particle emitter scales emission by the sound (`audioprocessingmode`).
    Particle {
        /// The particle file.
        asset: String,
    },
    /// A SceneScript calls `engine.registerAudioBuffers`.
    Script,
    /// A Web project declares `general.supportsaudioprocessing`.
    WebFlag,
    /// A Web page calls `wallpaperRegisterAudioListener`.
    WebListener {
        /// The page or script that calls it.
        asset: String,
    },
}

impl std::fmt::Display for AudioReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shader { asset } => write!(f, "shader {asset} reads the spectrum"),
            Self::Particle { asset } => write!(f, "particles {asset} follow the sound"),
            Self::Script => write!(f, "a SceneScript calls {SCRIPT_MARKER}"),
            Self::WebFlag => write!(f, "project declares supportsaudioprocessing"),
            Self::WebListener { asset } => write!(f, "{asset} calls {WEB_MARKER}"),
        }
    }
}

/// Whether a wallpaper reacts to sound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioReactivity {
    /// Something reads the spectrum: the output monitor is analysed for it.
    Reactive(AudioReader),
    /// Nothing reads the spectrum; the reason is for the user.
    NotReactive(&'static str),
}

impl AudioReactivity {
    /// Whether the wallpaper is reactive.
    pub fn is_reactive(&self) -> bool {
        matches!(self, Self::Reactive(_))
    }
}

/// Decides whether `resolved` reads the sound spectrum (module docs).
///
/// Scene, on the objects that take part in it: a shader of an image, effect or particle material with an active
/// spectrum uniform, a particle emitter with `audioprocessingmode` other than
/// 0, or a script calling `registerAudioBuffers`. Web: the project flag or the
/// listener call in the entry page or the scripts it references. Video: never.
///
/// # Errors
///
/// A file the scene references cannot be read or parsed, or the analysis
/// exceeds its bounds. Callers that must not lose a reactive wallpaper treat
/// an error as reactive.
pub fn audio_reactivity(
    resolved: &ResolvedProject,
    assets_dir: Option<&Path>,
) -> Result<AudioReactivity, ContentError> {
    let project = resolved.project();
    match project.kind() {
        ProjectKind::Video => Ok(AudioReactivity::NotReactive(
            "a video does not read the sound spectrum",
        )),
        ProjectKind::Web => {
            if project.supports_audio_processing() {
                return Ok(AudioReactivity::Reactive(AudioReader::WebFlag));
            }
            let assets = Assets::open(resolved.base_root(), None, Limits::default())?;
            Ok(web_listener(&assets, project.file())?.map_or(
                AudioReactivity::NotReactive("the page registers no audio listener"),
                AudioReactivity::Reactive,
            ))
        }
        ProjectKind::Scene => {
            let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
            let mut walk = SceneWalk {
                assets: &assets,
                reads: 0,
            };
            Ok(walk.scene(resolved, assets_dir)?.map_or(
                AudioReactivity::NotReactive("the scene reads no sound spectrum"),
                AudioReactivity::Reactive,
            ))
        }
    }
}

struct SceneWalk<'a> {
    assets: &'a Assets,
    reads: usize,
}

impl SceneWalk<'_> {
    fn json(&mut self, name: &str) -> Result<Value, ContentError> {
        self.count(name)?;
        self.assets.json(name)
    }

    fn text(&mut self, name: &str) -> Result<Option<String>, ContentError> {
        self.count(name)?;
        let limit = self.assets.limits.asset_bytes;
        Ok(self
            .assets
            .read_optional_with_origin_bounded(name, limit)?
            .map(|(bytes, _)| String::from_utf8_lossy(&bytes).into_owned()))
    }

    fn count(&mut self, name: &str) -> Result<(), ContentError> {
        self.reads += 1;
        if self.reads > MAX_READS {
            return Err(crate::invalid(
                name,
                "audio reactivity analysis exceeds 2048 files",
            ));
        }
        Ok(())
    }

    fn scene(
        &mut self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
    ) -> Result<Option<AudioReader>, ContentError> {
        let (name, props) = (resolved.project().file(), resolved.project().properties());
        let data = self.json(name)?;
        let objects = data
            .get("objects")
            .and_then(Value::as_array)
            .filter(|objects| objects.len() <= 4096)
            .ok_or_else(|| crate::invalid(name, "bounded objects array required"))?;
        // Scripts sit inline in scene.json (properties) and in materials.
        if data
            .as_object()
            .into_iter()
            .flatten()
            .any(|(key, value)| key != "objects" && contains_text(value, SCRIPT_MARKER))
            || objects
                .iter()
                .any(|object| object_reads_audio_script(object, name))
        {
            return Ok(Some(AudioReader::Script));
        }
        let scripts = crate::SceneScriptPlan::read(resolved, assets_dir)?;
        crate::scene::find_in_scene(resolved, self.assets, scripts.as_ref(), |part| match part {
            ScenePart::Object(object) => self.object(object, name, props),
            ScenePart::Effect(effect) => self.effect(effect),
        })
    }

    /// The image or the particles of an object.
    fn object(
        &mut self,
        object: &Value,
        scene: &str,
        props: &Value,
    ) -> Result<Option<AudioReader>, ContentError> {
        if let Some(model) = object.get("image").and_then(Value::as_str) {
            let instance_combos =
                image_instance_for_scan(object, scene).and_then(|instance| instance.get("combos"));
            let model = self.json(model)?;
            if let Some(material) = model.get("material").and_then(Value::as_str)
                && let Some(reader) = self.material(material, |pass| {
                    layered_combos(pass.get("combos"), instance_combos)
                        .get(AUDIO_COMBO)
                        .copied()
                        .and_then(authored_combo_value)
                })?
            {
                return Ok(Some(reader));
            }
        }
        match object.get("particle").and_then(Value::as_str) {
            Some(particle) => self.particle(particle, props, 0),
            None => Ok(None),
        }
    }

    /// An effect instance: its file's passes, each with the instance combos
    /// over the material's.
    fn effect(&mut self, instance: &Value) -> Result<Option<AudioReader>, ContentError> {
        let Some(file) = instance.get("file").and_then(Value::as_str) else {
            return Ok(None);
        };
        let definition = self.json(file)?;
        let overrides = instance.get("passes").and_then(Value::as_array);
        for (index, pass) in definition
            .get("passes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(material) = pass.get("material").and_then(Value::as_str) else {
                continue;
            };
            let combos = overrides
                .and_then(|passes| passes.get(index))
                .and_then(|pass| pass.get("combos"));
            if let Some(reader) = self.material(material, |pass| {
                combo_value(combos).or_else(|| combo_value(pass.get("combos")))
            })? {
                return Ok(Some(reader));
            }
        }
        Ok(None)
    }

    fn material(
        &mut self,
        name: &str,
        combo: impl Fn(&Value) -> Option<f64>,
    ) -> Result<Option<AudioReader>, ContentError> {
        let material = self.json(name)?;
        if contains_text(&material, SCRIPT_MARKER) {
            return Ok(Some(AudioReader::Script));
        }
        for pass in material
            .get("passes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(shader) = pass.get("shader").and_then(Value::as_str) else {
                continue;
            };
            if let Some(reader) = self.shader(shader, combo(pass))? {
                return Ok(Some(reader));
            }
        }
        Ok(None)
    }

    /// A shader reads the spectrum when it declares a spectrum uniform that
    /// is not gated off: a shader gated on `AUDIOPROCESSING` reads it only
    /// when the effective combo (instance, material, then the shader's
    /// `[COMBO]` default) is not 0.
    fn shader(
        &mut self,
        shader: &str,
        combo: Option<f64>,
    ) -> Result<Option<AudioReader>, ContentError> {
        for extension in ["frag", "vert"] {
            let asset = format!("shaders/{shader}.{extension}");
            let Some(source) = self.text(&asset)? else {
                continue;
            };
            if !source.contains(SHADER_MARKER) {
                continue;
            }
            let gated = source.contains(AUDIO_COMBO);
            let active = !gated || combo.or_else(|| combo_default(&source)).unwrap_or(0.) != 0.;
            if active {
                return Ok(Some(AudioReader::Shader { asset }));
            }
        }
        Ok(None)
    }

    fn particle(
        &mut self,
        name: &str,
        props: &Value,
        depth: usize,
    ) -> Result<Option<AudioReader>, ContentError> {
        if depth > MAX_PARTICLE_DEPTH {
            return Err(crate::invalid(name, "particle children nest too deep"));
        }
        let data = self.json(name)?;
        let audio = data
            .get("emitter")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|emitter| match emitter.get("audioprocessingmode") {
                None | Some(Value::Null) => false,
                Some(Value::Number(mode)) => mode.as_f64() != Some(0.),
                // A user property may switch it on; the loader resolves it.
                Some(bound) => bound_number(bound, props).is_none_or(|mode| mode != 0.),
            });
        if audio {
            return Ok(Some(AudioReader::Particle {
                asset: name.to_owned(),
            }));
        }
        for child in data
            .get("children")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(child) = child.get("name").and_then(Value::as_str)
                && let Some(reader) = self.particle(child, props, depth + 1)?
            {
                return Ok(Some(reader));
            }
        }
        Ok(None)
    }
}

fn object_reads_audio_script(object: &Value, scene: &str) -> bool {
    if !crate::scene::is_timeline_image(object) {
        return contains_text(object, SCRIPT_MARKER);
    }
    object
        .as_object()
        .into_iter()
        .flatten()
        .any(|(key, value)| {
            if key == "instance" {
                value
                    .get("constantshadervalues")
                    .is_some_and(|constants| contains_text(constants, SCRIPT_MARKER))
                    && image_instance_for_scan(object, scene).is_some()
            } else {
                contains_text(value, SCRIPT_MARKER)
            }
        })
}

/// `AUDIOPROCESSING` of a combos object, as a number.
fn combo_value(combos: Option<&Value>) -> Option<f64> {
    authored_combo_value(combos?.get(AUDIO_COMBO)?)
}

fn authored_combo_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(value) => value.as_f64(),
        Value::String(value) => value.trim().parse().ok(),
        Value::Bool(value) => Some(f64::from(u8::from(*value))),
        _ => None,
    }
}

/// The `default` of the shader's `// [COMBO] {"combo":"AUDIOPROCESSING",…}`.
fn combo_default(source: &str) -> Option<f64> {
    source
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("// [COMBO]"))
        .filter_map(|json| serde_json::from_str::<Value>(json.trim()).ok())
        .find(|combo| combo.get("combo").and_then(Value::as_str) == Some(AUDIO_COMBO))
        .and_then(|combo| combo.get("default").and_then(Value::as_f64))
}

/// A property-bound number (`{"user": name, "value": v}`): the user value
/// when the property exists, else the authored value.
fn bound_number(value: &Value, props: &Value) -> Option<f64> {
    let user = match value.get("user")? {
        Value::String(name) => Some(name.as_str()),
        Value::Object(user) => user.get("name").and_then(Value::as_str),
        _ => None,
    };
    user.and_then(|name| props.get(name)?.get("value"))
        .or_else(|| value.get("value"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        })
}

/// Whether any string in `value` contains `needle` (bounded by serde_json's
/// own recursion limit at parse time).
fn contains_text(value: &Value, needle: &str) -> bool {
    match value {
        Value::String(text) => text.contains(needle),
        Value::Array(items) => items.iter().any(|item| contains_text(item, needle)),
        Value::Object(map) => map.values().any(|item| contains_text(item, needle)),
        _ => false,
    }
}

/// The page or a script it references by a relative `src` that calls the
/// listener API. Remote scripts are not fetched (the page runs offline).
fn web_listener(assets: &Assets, entry: &str) -> Result<Option<AudioReader>, ContentError> {
    let limit = assets.limits.asset_bytes;
    let Some((page, _)) = assets.read_optional_with_origin_bounded(entry, limit)? else {
        return Ok(None);
    };
    let page = String::from_utf8_lossy(&page);
    if page.contains(WEB_MARKER) {
        return Ok(Some(AudioReader::WebListener {
            asset: entry.to_owned(),
        }));
    }
    let base = entry.rsplit_once('/').map_or("", |(dir, _)| dir);
    for source in script_sources(&page).take(MAX_WEB_SCRIPTS) {
        let Some(name) = relative_script(base, source) else {
            continue;
        };
        // A missing or unsafe script is the browser's problem, not ours.
        let Ok(Some((script, _))) = assets.read_optional_with_origin_bounded(&name, limit) else {
            continue;
        };
        if String::from_utf8_lossy(&script).contains(WEB_MARKER) {
            return Ok(Some(AudioReader::WebListener { asset: name }));
        }
    }
    Ok(None)
}

/// `src` values of `<script …>` tags, in order.
fn script_sources(page: &str) -> impl Iterator<Item = &str> {
    let lower = page.to_ascii_lowercase();
    let starts: Vec<usize> = lower.match_indices("<script").map(|(at, _)| at).collect();
    starts.into_iter().filter_map(move |start| {
        let tag_end = page[start..].find('>')? + start;
        let tag = &page[start..tag_end];
        let at = tag.to_ascii_lowercase().find("src=")? + 4;
        let rest = &tag[at..];
        let (quote, rest) = match rest.chars().next()? {
            quote @ ('"' | '\'') => (Some(quote), &rest[1..]),
            _ => (None, rest),
        };
        let end = match quote {
            Some(quote) => rest.find(quote)?,
            None => rest
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len()),
        };
        Some(&rest[..end])
    })
}

/// A package-relative name for a relative script `src`; `None` for remote,
/// absolute or escaping references.
fn relative_script(base: &str, source: &str) -> Option<String> {
    let source = source.split(['?', '#']).next()?.trim();
    if source.is_empty() || source.contains("://") || source.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in source.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
#[path = "audio_reactivity_tests.rs"]
mod tests;
