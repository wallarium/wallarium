//! Wire form of manager assignments: the same JSON as the `desired.json` file.
//!
//! These types mirror the format written and read by the manager store
//! (`wlr-app` `config.rs` / `config_shared.rs`): the same keys, the same value
//! spellings, and an absent key meaning the documented default. They check
//! only the wire shape; the manager validates values against the filesystem
//! and the supported settings.

use std::{
    collections::BTreeMap,
    ops::RangeInclusive,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{Fit, PLAYBACK_RATE_VERSION, PlaybackRate, Position, ShapeError};

/// Highest frame rate a desired state accepts: an assignment's `fps` and the
/// `fps` of a `reduce` power policy.
pub const MAX_FPS: u32 = 240;
/// Accepted `fps` values of an assignment and of a `reduce` policy.
pub const FPS_RANGE: RangeInclusive<u32> = 1..=MAX_FPS;
/// Most assignments (outputs) one desired state holds.
pub const MAX_OUTPUTS: usize = 32;
/// Longest assignment `output` name, in bytes.
pub const MAX_OUTPUT_NAME_BYTES: usize = 255;

/// Whether `name` is a valid assignment `output`: 1..=[`MAX_OUTPUT_NAME_BYTES`]
/// bytes of ASCII letters, digits, `-`, `_`, `.` and `:`.
pub fn valid_output_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_OUTPUT_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

/// One output's saved wallpaper selection and settings.
///
/// Optional fields are omitted from the JSON when `None`; the manager then
/// applies its default (fps 30, presentation `source`, hardware browser rendering).
/// A wallpaper that reads pointer input receives it when both switches are on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
    /// Output name as reported by the compositor (`DP-1`).
    pub output: String,
    /// Absolute path to the project directory (or a preset project).
    pub project: PathBuf,
    /// Explicit dependency roots for presets, `[[ID, absolute root], …]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<Dependency>,
    /// Shared Wallpaper Engine assets directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assets: Option<PathBuf>,
    /// Frame rate cap in [`FPS_RANGE`] (default [`Assignment::DEFAULT_FPS`]);
    /// refused with `fps_mode` `refresh-divisor` (desired config version 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// How the frame rate relates to the output refresh rate; `cap` is not written.
    #[serde(default, skip_serializing_if = "FpsMode::is_cap")]
    pub fps_mode: FpsMode,
    /// Refreshes per presented frame, 1..=8: required with `fps_mode`
    /// `refresh-divisor` and refused otherwise (desired config version 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub divisor: Option<u8>,
    /// Presentation policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_mode: Option<PresentationMode>,
    /// Browser options of Web wallpapers. The trusted helper and runtime are
    /// a property of the installation, not of an assignment (desired config
    /// version 5, decision `packaging/worker-paths-install-property`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web: Option<WebSettings>,
    /// Allow this wallpaper to receive pointer input when the manager also allows it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_switch"
    )]
    pub pointer: Option<bool>,
    /// Video color conversion; `gpu` is the default and is not written.
    #[serde(default, skip_serializing_if = "VideoColor::is_gpu")]
    pub video_color: VideoColor,
    /// Preset project applied over `project` (desired config version 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PathBuf>,
    /// User property values over the default and preset ones (version 3).
    /// The manager validates them against the project's property schema.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, PropertyValue>,
    /// Power policies of this output (any version); `None` and absent keys
    /// mean the defaults: occluded `reduce` 15, fullscreen `pause`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<OutputPower>,
    /// How the picture fills the output (desired config version 7); `cover`
    /// is not written.
    #[serde(default, skip_serializing_if = "Fit::is_cover")]
    pub fit: Fit,
    /// Visible part of a `cover` picture (desired config version 7); the
    /// centre is not written. The manager refuses another value with
    /// `contain` or `stretch`.
    #[serde(default, skip_serializing_if = "Position::is_center")]
    pub position: Position,
    /// Speed of the wallpaper's media clock, 0.25..=4 in steps of 0.01
    /// (desired config version 8). `None` and `1` mean normal speed; `1` is
    /// never written and a decoded desired config normalizes it to `None`.
    /// Which kinds accept which range is the manager's check (inspect
    /// reports it).
    #[serde(default, skip_serializing_if = "is_normal_rate")]
    pub playback_rate: Option<PlaybackRate>,
}

fn is_normal_rate(rate: &Option<PlaybackRate>) -> bool {
    rate.is_none_or(PlaybackRate::is_normal)
}

impl Assignment {
    /// `fps` when the key is absent.
    pub const DEFAULT_FPS: u32 = 30;

    /// The default wallpaper pointer switch.
    pub const DEFAULT_POINTER: bool = true;

    /// The wallpaper pointer switch, or its default when absent.
    pub fn pointer_or_default(&self) -> bool {
        self.pointer.unwrap_or(Self::DEFAULT_POINTER)
    }

    /// An assignment with only the required fields; everything else uses defaults.
    pub fn new(output: impl Into<String>, project: impl Into<PathBuf>) -> Self {
        Self {
            output: output.into(),
            project: project.into(),
            dependencies: Vec::new(),
            assets: None,
            fps: None,
            fps_mode: FpsMode::Cap,
            divisor: None,
            presentation_mode: None,
            web: None,
            pointer: None,
            video_color: VideoColor::Gpu,
            preset: None,
            properties: BTreeMap::new(),
            power: None,
            fit: Fit::Cover,
            position: Position::CENTER,
            playback_rate: None,
        }
    }

    /// The assignment with every value equal to its protocol default left
    /// out: one form for a default written explicitly and the omitted one.
    ///
    /// `fps` [`Assignment::DEFAULT_FPS`], `presentation_mode` `source`,
    /// normal `playback_rate`, the `hardware` browser renderer, the enabled pointer switch and
    /// the default power policies ([`OutputPower::canonical`]) become absent.
    /// Kept as they are: an empty `web` (the manager treats a present
    /// `web` differently from none) and every value
    /// the manager would refuse, so an invalid assignment stays unequal to a
    /// valid one. Idempotent. Clients and the manager compare assignments in
    /// this form (decision `protocol/assignment-precondition`).
    #[must_use]
    pub fn canonical(mut self) -> Self {
        self.pointer = self
            .pointer
            .filter(|&pointer| pointer != Self::DEFAULT_POINTER);
        self.fps = self.fps.filter(|&fps| fps != Self::DEFAULT_FPS);
        self.presentation_mode = self
            .presentation_mode
            .filter(|mode| *mode != PresentationMode::Source);
        self.playback_rate = self.playback_rate.filter(|rate| !rate.is_normal());
        if let Some(web) = &mut self.web {
            web.renderer_policy = web
                .renderer_policy
                .take()
                .filter(|policy| *policy != WebRendererPolicy::Hardware);
        }
        self.power = self
            .power
            .map(OutputPower::canonical)
            .filter(|power| *power != OutputPower::default());
        self
    }

    /// Whether `position` goes with `fit` ([`Fit::accepts_position`]); the
    /// manager refuses the assignment with `invalid-request` otherwise.
    pub fn placement_is_valid(&self) -> bool {
        self.fit.accepts_position(self.position)
    }
}

/// What a power policy does: leave the output alone, cap its presented frame
/// rate, or pause it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PowerMode {
    /// No change.
    Off,
    /// Cap presented frames at `fps` (default
    /// [`PowerPolicy::DEFAULT_REDUCE_FPS`]); clocks and sound keep going.
    Reduce,
    /// The ordinary pause.
    Pause,
}

closed_code_enum!(PowerMode {
    Off => "off",
    Reduce => "reduce",
    Pause => "pause",
});

/// One power policy: `{"mode":"reduce","fps":15}`. `fps` (in [`FPS_RANGE`]) is
/// valid only with `reduce`; the manager checks ranges and that rule.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PowerPolicy {
    /// What the policy does.
    pub mode: PowerMode,
    /// Presentation cap of `reduce`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
}

impl PowerPolicy {
    /// `fps` of `reduce` when the key is absent.
    pub const DEFAULT_REDUCE_FPS: u32 = 15;
    /// `{"mode":"off"}`.
    pub const OFF: Self = Self {
        mode: PowerMode::Off,
        fps: None,
    };
    /// `{"mode":"pause"}`.
    pub const PAUSE: Self = Self {
        mode: PowerMode::Pause,
        fps: None,
    };

    /// `{"mode":"reduce","fps":fps}`.
    pub const fn reduce(fps: u32) -> Self {
        Self {
            mode: PowerMode::Reduce,
            fps: Some(fps),
        }
    }

    /// The policy with a `reduce` cap equal to
    /// [`PowerPolicy::DEFAULT_REDUCE_FPS`] left out. `fps` beside another
    /// mode is invalid and stays.
    #[must_use]
    pub fn canonical(mut self) -> Self {
        if self.mode == PowerMode::Reduce {
            self.fps = self.fps.filter(|&fps| fps != Self::DEFAULT_REDUCE_FPS);
        }
        self
    }

    /// The presentation cap of a `reduce` policy with the default applied;
    /// `None` for every other mode.
    pub fn reduce_fps(&self) -> Option<u32> {
        (self.mode == PowerMode::Reduce).then(|| self.fps.unwrap_or(Self::DEFAULT_REDUCE_FPS))
    }
}

/// `power` of an assignment. An absent key means its default
/// ([`OutputPower::DEFAULT_OCCLUDED`], [`OutputPower::DEFAULT_FULLSCREEN`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OutputPower {
    /// Windows cover almost the whole output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occluded: Option<PowerPolicy>,
    /// A fullscreen window covers the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fullscreen: Option<PowerPolicy>,
}

impl OutputPower {
    /// `occluded` when the key is absent: `reduce` 15.
    pub const DEFAULT_OCCLUDED: PowerPolicy = PowerPolicy::reduce(PowerPolicy::DEFAULT_REDUCE_FPS);
    /// `fullscreen` when the key is absent: `pause`.
    pub const DEFAULT_FULLSCREEN: PowerPolicy = PowerPolicy::PAUSE;

    /// The policies with each one equal to its default left out
    /// ([`PowerPolicy::canonical`] on both sides).
    #[must_use]
    pub fn canonical(self) -> Self {
        let keep = |policy: Option<PowerPolicy>, default: PowerPolicy| {
            policy
                .map(PowerPolicy::canonical)
                .filter(|policy| *policy != default.canonical())
        };
        Self {
            occluded: keep(self.occluded, Self::DEFAULT_OCCLUDED),
            fullscreen: keep(self.fullscreen, Self::DEFAULT_FULLSCREEN),
        }
    }

    /// `occluded`, or its default when absent.
    pub fn occluded_or_default(&self) -> PowerPolicy {
        self.occluded.clone().unwrap_or(Self::DEFAULT_OCCLUDED)
    }

    /// `fullscreen`, or its default when absent.
    pub fn fullscreen_or_default(&self) -> PowerPolicy {
        self.fullscreen.clone().unwrap_or(Self::DEFAULT_FULLSCREEN)
    }
}

/// The idle policy: a [`PowerPolicy`] plus the idle timeout.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IdlePolicy {
    /// What the policy does.
    pub mode: PowerMode,
    /// Presentation cap of `reduce`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// Seconds without user input, in [`IdlePolicy::AFTER_S_RANGE`] (default
    /// [`IdlePolicy::DEFAULT_AFTER_S`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_s: Option<u32>,
}

impl IdlePolicy {
    /// `after_s` when the key is absent.
    pub const DEFAULT_AFTER_S: u32 = 600;
    /// Accepted `after_s` values.
    pub const AFTER_S_RANGE: RangeInclusive<u32> = 30..=86_400;

    /// `after_s`, or its default when absent.
    pub fn after_s_or_default(&self) -> u32 {
        self.after_s.unwrap_or(Self::DEFAULT_AFTER_S)
    }

    /// The policy without the timeout.
    pub fn policy(&self) -> PowerPolicy {
        PowerPolicy {
            mode: self.mode.clone(),
            fps: self.fps,
        }
    }
}

/// `manager.power`: machine-wide policies. An absent key means its default
/// ([`ManagerPower::DEFAULT_IDLE`], [`ManagerPower::DEFAULT_LOCKED`],
/// [`ManagerPower::DEFAULT_BATTERY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerPower {
    /// No user input for `after_s` seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<IdlePolicy>,
    /// The session is locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked: Option<PowerPolicy>,
    /// The machine runs on battery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery: Option<PowerPolicy>,
}

impl ManagerPower {
    /// `idle` when the key is absent: `pause` after
    /// [`IdlePolicy::DEFAULT_AFTER_S`] seconds.
    pub const DEFAULT_IDLE: IdlePolicy = IdlePolicy {
        mode: PowerMode::Pause,
        fps: None,
        after_s: Some(IdlePolicy::DEFAULT_AFTER_S),
    };
    /// `locked` when the key is absent: `pause`.
    pub const DEFAULT_LOCKED: PowerPolicy = PowerPolicy::PAUSE;
    /// `battery` when the key is absent: `off`.
    pub const DEFAULT_BATTERY: PowerPolicy = PowerPolicy::OFF;

    /// `idle`, or its default when absent. A present `idle` without
    /// `after_s` keeps `None` there: [`IdlePolicy::after_s_or_default`].
    pub fn idle_or_default(&self) -> IdlePolicy {
        self.idle.clone().unwrap_or(Self::DEFAULT_IDLE)
    }

    /// `locked`, or its default when absent.
    pub fn locked_or_default(&self) -> PowerPolicy {
        self.locked.clone().unwrap_or(Self::DEFAULT_LOCKED)
    }

    /// `battery`, or its default when absent.
    pub fn battery_or_default(&self) -> PowerPolicy {
        self.battery.clone().unwrap_or(Self::DEFAULT_BATTERY)
    }
}

/// Machine-wide audio settings in `manager.audio` (decision `audio/audio-duck-others`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerAudio {
    /// Mute wallpaper audio while another application plays sound (decision `audio/audio-duck-others`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_switch"
    )]
    pub automute: Option<bool>,
}

fn deserialize_switch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

impl ManagerAudio {
    /// Automute defaults to enabled (decision `audio/audio-duck-others`).
    pub const DEFAULT_AUTOMUTE: bool = true;

    /// The configured automute setting, or its default when absent.
    pub fn automute_or_default(&self) -> bool {
        self.automute.unwrap_or(Self::DEFAULT_AUTOMUTE)
    }
}

/// Recently shown wallpapers kept ready in `manager.recent` (decision
/// `manager/recent-wallpapers-setting`): how many processes stay without a
/// surface after a change, and for how long after the last change. The
/// memory bounds of the manager hold whatever is set here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RecentWallpapers {
    /// Wallpapers kept in all, on every monitor together; 0 keeps none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<u32>,
    /// Seconds after the last change until all of them go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_s: Option<u32>,
}

impl RecentWallpapers {
    /// `keep` when the key is absent: one wallpaper per workspace on eight.
    pub const DEFAULT_KEEP: u32 = 8;
    /// Values `keep` accepts.
    pub const KEEP_RANGE: std::ops::RangeInclusive<u32> = 0..=32;
    /// `for_s` when the key is absent.
    pub const DEFAULT_FOR_S: u32 = 600;
    /// Values `for_s` accepts: a minute to a day.
    pub const FOR_S_RANGE: std::ops::RangeInclusive<u32> = 60..=86_400;

    /// `keep`, or its default when absent.
    pub fn keep_or_default(&self) -> u32 {
        self.keep.unwrap_or(Self::DEFAULT_KEEP)
    }

    /// `for_s`, or its default when absent.
    pub fn for_s_or_default(&self) -> u32 {
        self.for_s.unwrap_or(Self::DEFAULT_FOR_S)
    }
}

/// The top-level `manager` section of a desired state: machine-wide settings.
///
/// In `apply`, an absent section leaves the manager's settings unchanged; a
/// present one is complete (`{}` resets every policy to its default).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerSettings {
    /// Machine-wide power policies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<ManagerPower>,
    /// "One process for identical wallpapers" (desired version
    /// [`SHARED_PROCESSES_VERSION`], decision `shared/auto-topology`): outputs
    /// showing the same wallpaper with the same recipe share one Shared
    /// process the manager chooses. Absent means
    /// [`ManagerSettings::DEFAULT_SHARED_PROCESSES`]; the manager writes only
    /// `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_processes: Option<bool>,
    /// Allow wallpapers to receive pointer input. The manager writes only `false`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_switch"
    )]
    pub pointer: Option<bool>,
    /// Machine-wide audio settings (decision `audio/audio-duck-others`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<ManagerAudio>,
    /// Recently shown wallpapers kept ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent: Option<RecentWallpapers>,
}

impl ManagerSettings {
    /// `shared_processes` when the key is absent: on (user decision in
    /// `shared/auto-topology`).
    pub const DEFAULT_SHARED_PROCESSES: bool = true;

    /// `shared_processes`, or its default when absent.
    pub fn shared_processes_or_default(&self) -> bool {
        self.shared_processes
            .unwrap_or(Self::DEFAULT_SHARED_PROCESSES)
    }

    /// The default machine-wide pointer switch.
    pub const DEFAULT_POINTER: bool = true;

    /// The machine-wide pointer switch, or its default when absent.
    pub fn pointer_or_default(&self) -> bool {
        self.pointer.unwrap_or(Self::DEFAULT_POINTER)
    }

    /// The configured automute setting, or its default when absent.
    pub fn automute_or_default(&self) -> bool {
        self.audio.as_ref().map_or(
            ManagerAudio::DEFAULT_AUTOMUTE,
            ManagerAudio::automute_or_default,
        )
    }
}

/// A typed property value: `{"type":"color","value":[1.0,0.0,0.0]}`.
///
/// The same JSON as the manager store (`wlr_content::PropertyValue`); equality
/// is on the stored bits, so `NaN == NaN` and `0.0 != -0.0`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum PropertyValue {
    /// `bool` property.
    Bool(bool),
    /// Slider value.
    Number(f64),
    /// Linear RGB, each component in `0..=1`.
    Color([f32; 3]),
    /// `textinput` value.
    Text(String),
    /// Selected combo option.
    Combo(ComboValue),
    /// Project-relative file.
    File(String),
    /// Project-relative directory.
    Directory(String),
    /// Scene texture reference.
    #[serde(rename = "scenetexture")]
    SceneTexture(String),
}

/// A combo option value; `1` and `"1"` are distinct options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ComboValue {
    /// Numeric option.
    Number(f64),
    /// Text option.
    Text(String),
}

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
            (Self::Color(a), Self::Color(b)) => {
                a.iter().zip(b).all(|(a, b)| a.to_bits() == b.to_bits())
            }
            (Self::Combo(a), Self::Combo(b)) => a == b,
            (Self::Text(a), Self::Text(b))
            | (Self::File(a), Self::File(b))
            | (Self::Directory(a), Self::Directory(b))
            | (Self::SceneTexture(a), Self::SceneTexture(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for PropertyValue {}

/// A preset dependency root, serialized as the two-element array `[ID, root]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "(String, PathBuf)", into = "(String, PathBuf)")]
pub struct Dependency {
    /// Workshop dependency ID referenced by the preset project.
    pub id: String,
    /// Absolute root directory of that dependency.
    pub root: PathBuf,
}

impl From<(String, PathBuf)> for Dependency {
    fn from((id, root): (String, PathBuf)) -> Self {
        Self { id, root }
    }
}

impl From<Dependency> for (String, PathBuf) {
    fn from(dependency: Dependency) -> Self {
        (dependency.id, dependency.root)
    }
}

/// `fps_mode`: how the fps value relates to the output refresh rate.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum FpsMode {
    /// `fps` is the upper bound of the average frame rate, with about 1% tolerance
    /// for panel clock error (up to about 1.01% above the cap). This is the
    /// default mode and is omitted from the JSON. A cap of 100 on a 144 Hz
    /// output averages 100 frames per second (decision `protocol/v2-without-groups`).
    #[default]
    Cap,
    /// Every n-th refresh, where n is `divisor`.
    RefreshDivisor,
}

closed_code_enum!(FpsMode {
    Cap => "cap",
    RefreshDivisor => "refresh-divisor",
});

impl FpsMode {
    /// Whether this is the default [`FpsMode::Cap`].
    pub fn is_cap(&self) -> bool {
        *self == Self::Cap
    }
}

/// `video_color`: where Video wallpapers convert color.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum VideoColor {
    /// GPU conversion of eligible frames (default; omitted from the JSON).
    #[default]
    Gpu,
    /// CPU RGBA conversion.
    Cpu,
}

closed_code_enum!(VideoColor {
    Gpu => "gpu",
    Cpu => "cpu",
});

impl VideoColor {
    /// Whether this is the default [`VideoColor::Gpu`].
    pub fn is_gpu(&self) -> bool {
        *self == Self::Gpu
    }
}

/// `presentation_mode`: frame pacing policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PresentationMode {
    /// Present at the source cadence up to the fps cap.
    Source,
    /// Present at a fixed rate equal to the fps cap.
    Fixed,
}

closed_code_enum!(PresentationMode {
    Source => "source",
    Fixed => "fixed",
});

/// `web.renderer_policy`: browser rendering backend.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WebRendererPolicy {
    /// CPU rendering in the browser.
    Software,
    /// GPU rendering in the browser (default).
    Hardware,
}

closed_code_enum!(WebRendererPolicy {
    Software => "software",
    Hardware => "hardware",
});

/// Audio settings shared by all assignments of a wallpaper. Absent keys
/// use defaults (volume 0, unmuted, analysis [`WallpaperAudio::DEFAULT_ANALYSIS`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperAudio {
    /// Volume 0..=100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    /// Mute flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    /// Playback sink name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sink: Option<String>,
    /// Sound analysis for audio-reactive wallpapers. Absent means on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<bool>,
    /// Output monitor the analysis reads (a monitor name); absent means
    /// `default-monitor`, the monitor of the default output. Never a microphone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl WallpaperAudio {
    /// `analysis` when the key is absent: on.
    pub const DEFAULT_ANALYSIS: bool = true;

    /// `volume` 0, `mute` off and `analysis`
    /// [`WallpaperAudio::DEFAULT_ANALYSIS`] left out; `sink` and `source` stay.
    #[must_use]
    pub fn canonical(mut self) -> Self {
        self.volume = self.volume.filter(|&volume| volume != 0);
        self.mute = self.mute.filter(|&mute| mute);
        self.analysis = self
            .analysis
            .filter(|&analysis| analysis != Self::DEFAULT_ANALYSIS);
        self
    }

    /// `analysis`, or its default when absent.
    pub fn analysis_or_default(&self) -> bool {
        self.analysis.unwrap_or(Self::DEFAULT_ANALYSIS)
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Saved settings for one wallpaper (decision `audio/sound-belongs-to-wallpaper`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperSettings {
    /// Audio playback and analysis. An absent `audio` uses its defaults.
    #[serde(default, skip_serializing_if = "WallpaperAudio::is_default")]
    pub audio: WallpaperAudio,
}

impl WallpaperSettings {
    /// The settings with default audio values left out.
    #[must_use]
    pub fn canonical(self) -> Self {
        Self {
            audio: self.audio.canonical(),
        }
    }
}

/// `web` object of an assignment: browser options. Absent keys use defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSettings {
    /// Time zone passed to the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// Browser rendering backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renderer_policy: Option<WebRendererPolicy>,
}

/// A whole desired state, as accepted by `apply`: the `desired.json` form of
/// the current version [`DESIRED_VERSION`] only.
///
/// Assignments are per output; which outputs share a display process is the
/// manager's choice (decision `shared/auto-topology`), so there are no
/// groups. Any other version and a `groups` key are refused, on the wire and
/// in files alike (decision `architecture/no-backward-compatibility`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawDesiredConfig", into = "RawDesiredConfig")]
pub struct DesiredConfig {
    /// Per-output assignments.
    pub assignments: Vec<Assignment>,
    /// Wallpaper settings keyed by the absolute, canonical base project directory.
    /// Workshop presets use their base project's key. The manager resolves
    /// the keys and refuses any key without an assignment with `invalid-request`.
    /// An explicit empty record resets the saved sound to its defaults.
    pub wallpapers: BTreeMap<PathBuf, WallpaperSettings>,
    /// Machine-wide settings; `None` leaves them unchanged in `apply`.
    pub manager: Option<ManagerSettings>,
}

impl DesiredConfig {
    /// The assignments.
    pub fn assignments(&self) -> &[Assignment] {
        &self.assignments
    }

    /// The wallpaper settings.
    pub fn wallpapers(&self) -> &BTreeMap<PathBuf, WallpaperSettings> {
        &self.wallpapers
    }

    /// The `manager` section.
    pub fn manager(&self) -> Option<&ManagerSettings> {
        self.manager.as_ref()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDesiredConfig {
    version: u32,
    assignments: Vec<Assignment>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    wallpapers: BTreeMap<PathBuf, WallpaperSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manager: Option<ManagerSettings>,
}

/// The only desired configuration version accepted by protocol 3.
pub const DESIRED_VERSION: u32 = WALLPAPER_AUDIO_VERSION;

/// Desired version 11 stores sound by base project in `wallpapers`
/// (decision `audio/sound-belongs-to-wallpaper`).
pub const WALLPAPER_AUDIO_VERSION: u32 = POINTER_TOGGLE_VERSION + 1;

/// Desired version 10 adds the machine-wide and per-wallpaper `pointer` switches.
pub const POINTER_TOGGLE_VERSION: u32 = SHARED_PROCESSES_VERSION + 1;

/// Desired version 9 (decision `shared/auto-topology`): no `groups`,
/// `manager.shared_processes` (absent reads as on).
pub const SHARED_PROCESSES_VERSION: u32 = PLAYBACK_RATE_VERSION + 1;

pub(super) fn check_wallpaper_keys<'a>(
    mut keys: impl ExactSizeIterator<Item = &'a Path>,
) -> Result<(), ShapeError> {
    if keys.len() > MAX_OUTPUTS {
        return Err(ShapeError(
            "wallpapers must not have more entries than the assignment limit (32)",
        ));
    }
    if !keys.all(Path::is_absolute) {
        return Err(ShapeError("wallpaper keys must be absolute paths"));
    }
    Ok(())
}

impl TryFrom<RawDesiredConfig> for DesiredConfig {
    type Error = ShapeError;

    fn try_from(raw: RawDesiredConfig) -> Result<Self, ShapeError> {
        // One version only (decision `architecture/no-backward-compatibility`).
        if raw.version != DESIRED_VERSION {
            return Err(ShapeError(
                "the control protocol takes only the current desired config version",
            ));
        }
        check_wallpaper_keys(raw.wallpapers.keys().map(PathBuf::as_path))?;
        let wallpapers = raw
            .wallpapers
            .into_iter()
            .map(|(key, settings)| (key, settings.canonical()))
            .collect();
        let mut assignments = raw.assignments;
        for assignment in &mut assignments {
            assignment.pointer = assignment
                .pointer
                .filter(|&pointer| pointer != Assignment::DEFAULT_POINTER);
            if assignment
                .playback_rate
                .is_some_and(PlaybackRate::is_normal)
            {
                assignment.playback_rate = None;
            }
        }
        Ok(Self {
            assignments,
            wallpapers,
            manager: raw.manager,
        })
    }
}

impl From<DesiredConfig> for RawDesiredConfig {
    fn from(config: DesiredConfig) -> Self {
        Self {
            version: DESIRED_VERSION,
            assignments: config.assignments,
            wallpapers: config
                .wallpapers
                .into_iter()
                .map(|(key, settings)| (key, settings.canonical()))
                .collect(),
            manager: config.manager,
        }
    }
}
