//! The SceneScript protocol: what a host hands a scene runtime
//! ([`SceneSetup`]) and what the runtime hands back ([`SceneOutcome`]), with
//! the bounds both sides check.
//!
//! One definition for the content crate, which builds the setup and applies
//! the outcome, and the script crate, which runs it (decision
//! `scenescript/protocol-single-source`). Data only: validation stays with
//! the side that receives untrusted values.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value as Json};

/// Upper bound of a sound layer's linear gain (`ISoundLayer.volume`).
pub const MAX_SOUND_VOLUME: f64 = 4.0;

/// Total authored source accepted for one scene runtime.
pub const MAX_SCENE_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Authored program count accepted for one scene runtime.
pub const MAX_SCENE_PROGRAMS: usize = 512;
/// Authored plus script-created layers.
pub const MAX_SCENE_LAYERS: usize = 4096;
/// Maximum UTF-8 text bytes of one string value.
pub const MAX_SCENE_TEXT_BYTES: usize = 4096;
/// Maximum absolute magnitude of numeric script values.
pub const MAX_SCENE_VALUE: f64 = 1e8;
/// Maximum UTF-8 bytes of one name (layer, effect, property path).
pub const MAX_NAME_BYTES: usize = 512;
/// Effects accepted per layer.
pub const MAX_LAYER_EFFECTS: usize = 64;
/// Frames accepted per texture animation.
pub const MAX_ANIMATION_FRAMES: usize = 512;
/// Diagnostics accepted in one outcome.
pub const MAX_DIAGNOSTICS: usize = 64;
/// Characters of one diagnostic shown by [`SceneOutcome::printable_diagnostics`].
pub const MAX_DIAGNOSTIC_BYTES: usize = 200;

/// Fixed representation of one authored property value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "lowercase")]
pub enum ScriptValue {
    Bool(bool),
    Number(f64),
    Vec2([f64; 2]),
    Vec3([f64; 3]),
    Vec4([f64; 4]),
    Text(String),
}

/// Layer property a program is bound to. A layer-bound program shares its
/// value with `thisLayer.<property>`; a detached program owns its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Binding {
    Origin,
    Scale,
    Angles,
    Alpha,
    Color,
    Visible,
    Text,
    /// `pointsize` of a text layer, shared with `thisLayer.pointsize`.
    Pointsize,
    ParallaxDepth,
    /// `volume` of a sound layer, shared with `thisLayer.volume`.
    Volume,
    Detached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerKind {
    Image,
    Text,
    Particle,
    Sound,
    Other,
}

/// Authored layer state visible to scripts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerInit {
    pub name: String,
    pub kind: LayerKind,
    pub origin: [f64; 3],
    pub scale: [f64; 3],
    pub angles: [f64; 3],
    pub alpha: f64,
    pub color: [f64; 3],
    pub visible: bool,
    pub text: Option<String>,
    /// Authored point size of a text layer, in points.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointsize: Option<f64>,
    pub parallax_depth: [f64; 2],
    pub alignment: String,
    /// Effects of the layer in authored order (`getEffect`).
    #[serde(default)]
    pub effects: Vec<EffectInit>,
    /// Parent layer (`getParent`), an index into [`SceneSetup::layers`].
    #[serde(default)]
    pub parent: Option<u32>,
    /// Shown frame durations in seconds of a sprite-sheet albedo
    /// (`getTextureAnimation`); `None` when the albedo is not animated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_animation: Option<Vec<f64>>,
    /// Authored state of a sound layer (`ISoundLayer`); only for
    /// [`LayerKind::Sound`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<SoundState>,
    /// Authored `solid` of an image layer (`layer.solid`); `None` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solid: Option<bool>,
}

/// Playback state of a sound layer as `ISoundLayer.isPlaying()` sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SoundPlayState {
    Playing,
    /// `pause()`: `play()` resumes.
    Paused,
    /// `stop()` or not started: `play()` starts from the beginning.
    Stopped,
}

/// State of one sound layer: authored in [`LayerInit::sound`], cumulative
/// script state in [`LayerChanges::sound`]. The host derives playback
/// commands from successive states.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SoundState {
    pub state: SoundPlayState,
    /// Linear gain from zero to [`MAX_SOUND_VOLUME`] inclusive.
    pub volume: f64,
    /// Starts from the beginning (wrapping): a restart with an unchanged
    /// `state` is still visible to the host.
    pub starts: u32,
}

impl SoundState {
    /// State at load: playing unless start-silent.
    #[must_use]
    pub fn authored(volume: f64, start_silent: bool) -> Self {
        Self {
            state: if start_silent {
                SoundPlayState::Stopped
            } else {
                SoundPlayState::Playing
            },
            volume,
            starts: 0,
        }
    }
}

/// One authored effect of a layer as scripts see it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectInit {
    /// Custom name set in the editor; empty when none.
    pub name: String,
    pub visible: bool,
}

/// One unchanged ES module bound to one authored property.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramInit {
    /// Owner layer (`thisLayer`), an index into [`SceneSetup::layers`].
    pub layer: u32,
    /// Diagnostic path of the bound property, e.g. `objects/3/visible`.
    pub property: String,
    pub binding: Binding,
    pub value: ScriptValue,
    pub source: String,
    /// Resolved `scriptproperties` overrides (JSON scalars, strings or arrays).
    pub properties: Map<String, Json>,
    /// The program is bound to `effects/<n>/visible` of its owner: it shares
    /// that value with `thisLayer.getEffect(n).visible`. Binding is then
    /// [`Binding::Detached`] with a boolean value.
    #[serde(default)]
    pub effect: Option<u32>,
}

/// Everything a scene runtime needs before the first module is evaluated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneSetup {
    pub canvas: [f64; 2],
    pub epoch_millis: u64,
    pub seed: u32,
    pub layers: Vec<LayerInit>,
    pub programs: Vec<ProgramInit>,
    /// Project user properties passed once to `applyUserProperties`.
    pub user_properties: Map<String, Json>,
}

/// Layer created by `thisScene.createLayer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatedLayer {
    /// Authored model path as the script spelled it; the host resolves it.
    pub asset: String,
    /// `__workshopId` exported by the creating module, if any.
    pub workshop: Option<String>,
    /// Authored layer cloned through `getInitialLayerConfig` (decision `particles/initial-layer-config-clone`);
    /// `asset` is then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<u32>,
}

/// Layer properties written by scripts; `None` keeps the authored value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerChanges {
    pub origin: Option<[f64; 3]>,
    pub scale: Option<[f64; 3]>,
    pub angles: Option<[f64; 3]>,
    pub alpha: Option<f64>,
    pub color: Option<[f64; 3]>,
    pub visible: Option<bool>,
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointsize: Option<f64>,
    pub parallax_depth: Option<[f64; 2]>,
    pub alignment: Option<String>,
    /// Effect visibility written through `getEffect(..).visible` or an
    /// `effects/<n>/visible` program, ascending by effect index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<EffectChange>,
    /// Position in seconds of a texture animation detached from the shared
    /// clock (`ITextureAnimation`); `None` while it follows the scene clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texture_animation: Option<f64>,
    /// Cumulative state of a sound layer once a script touched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<SoundState>,
}

/// Visibility of one effect of a layer, by authored index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EffectChange {
    pub index: u32,
    pub visible: bool,
}

impl LayerChanges {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerOutcome {
    pub created: Option<CreatedLayer>,
    pub destroyed: bool,
    pub changes: LayerChanges,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProgramOutcome {
    /// False when the module failed to load or threw (it is then disabled).
    pub live: bool,
    /// New value of a detached program; layer-bound values are in `layers`.
    pub value: Option<ScriptValue>,
}

/// Snapshot of everything scripts changed since preparation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneOutcome {
    /// Authored layers first (setup order), then created layers.
    pub layers: Vec<LayerOutcome>,
    /// Final draw order of live layers, as indices into `layers`.
    pub order: Vec<u32>,
    pub programs: Vec<ProgramOutcome>,
    /// Bounded printable diagnostics (disabled modules, suppressed console).
    pub diagnostics: Vec<String>,
}

impl SceneOutcome {
    /// Diagnostics with control characters replaced, safe for a terminal.
    pub fn printable_diagnostics(&self) -> impl Iterator<Item = String> + '_ {
        self.diagnostics.iter().map(|line| {
            line.chars()
                .take(MAX_DIAGNOSTIC_BYTES)
                .map(|c| if c.is_control() { '?' } else { c })
                .collect()
        })
    }
}
