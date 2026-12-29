//! Typed manager status snapshot.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Assignment, DesktopMode, ManagerSettings, PlaybackRate, Problem, WallpaperAudio};

/// Manager status: outputs, assigned wallpapers and store state.
///
/// The out-of-queue `status` and subscriptions show snapshots published after
/// complete control-loop iterations, never a half-applied command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Revision of the last saved intent.
    pub revision: u64,
    /// The last store write is not confirmed durable; mutations except `stop` are refused.
    pub durability_unknown: bool,
    /// Cleanup of a previous manager is unconfirmed; mutations need recovery.
    pub previous_owner_unconfirmed: bool,
    /// Last manager-wide error: a stable code and its diagnostic
    /// (decision `protocol/status-error-codes`).
    pub last_error: Option<Problem>,
    /// Desktop policy state.
    pub desktop_policy: DesktopPolicyStatus,
    /// Every output the manager knows, in name order: with an assignment, a
    /// saved state or a process, and every monitor it has seen, connected
    /// now or not (decision `protocol/v2-without-groups`): the manager
    /// remembers monitors, clients do not.
    pub outputs: Vec<OutputStatus>,
    /// One entry per wallpaper the manager keeps a record for, in key order:
    /// every assigned wallpaper (assignments kept by disconnected outputs or
    /// by `stop` still count) and every remembered wallpaper without an
    /// assignment whose saved sound the Store still holds.
    pub wallpapers: Vec<WallpaperStatus>,
    /// Machine-wide settings in effect, written like the desired-state
    /// `manager` section (only non-default keys): power policies,
    /// `shared_processes`, `pointer` and automute.
    pub settings: ManagerSettings,
    /// The settings file. `None`: the service keeps no settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<ConfigStatus>,
    /// Which wallpaper kinds this installation can run, from `install.json`
    /// (decision `packaging/untrusted-path-type-unavailable`).
    pub installation: InstallationStatus,
    /// Internal details for debugging. **Unstable**: may change without a
    /// protocol version change; clients must not build logic on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Value>,
}

/// The person's settings file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigStatus {
    /// Where it is.
    pub path: PathBuf,
    /// Whether it says what the service holds.
    pub state: ConfigState,
    /// Its mistakes; then an earlier text acts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<ConfigProblem>,
    /// Present while the file gives no valid text, and an earlier one acts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_text: Option<EarlierText>,
}

/// An earlier text of the settings acts instead of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EarlierText {
    /// What is wrong with the file.
    pub because: EarlierTextCause,
    /// When the text that acts was saved, in seconds since 1970 (UTC). Absent if
    /// the service has none: then what it showed before stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<u64>,
    /// More about [`EarlierTextCause::Unreadable`] (English, free text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Why the settings file does not act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EarlierTextCause {
    /// It has mistakes: [`ConfigStatus::problems`].
    Mistakes,
    /// It is empty: a save was cut short, or the disk is full.
    Empty,
    /// It was there and is gone.
    Missing,
    /// It cannot be read.
    Unreadable,
}

/// How the settings file and the service agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum ConfigState {
    /// Every accepted change is in the file.
    Saved {},
    /// A choice is written once it is on screen.
    Waiting {},
    /// A change could not be written and is lost at the end of the session.
    Failed {
        /// Why (English, free text).
        reason: String,
    },
}

/// A mistake in the settings file. The value is never a part of it: it may be
/// private.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigProblem {
    /// Line, from 1.
    pub line: usize,
    /// Character of the line, from 1.
    pub column: usize,
    /// Full name of the key, unless the line could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Stable name of the kind (`wrong-value`, `unknown-key`).
    pub code: String,
}

/// Why a wallpaper of the settings file cannot be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbsentWallpaper {
    /// Kind of the reason.
    pub code: AbsentCode,
    /// The wallpaper a preset changes, if that one is missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// More about it (English, free text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Kind of an [`AbsentWallpaper`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AbsentCode {
    /// It is not on this machine.
    NotFound,
    /// It is a preset, and the wallpaper it changes is not here.
    BaseNotFound,
    /// The engine does not run such wallpapers.
    Unsupported,
    /// It is damaged.
    Broken,
}

/// Audio settings and playback state shared by all assignments of a wallpaper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperStatus {
    /// Absolute path to the canonical base project directory.
    pub key: PathBuf,
    /// Its name in the settings file, for `change`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Saved audio in canonical form; `{}` represents the defaults.
    pub audio: WallpaperAudio,
    /// Hosted playback state. Absent while the manager hosts no sound for the wallpaper.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sound: Option<SoundStatus>,
}

/// The installation file the manager took its trusted helper paths from and
/// what each wallpaper kind that needs them can do (decisions `packaging/worker-paths-install-property`, `packaging/untrusted-path-type-unavailable`).
/// Video needs no helper and is always available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationStatus {
    /// The `install.json` that was used; `None` when none was found.
    pub source: Option<String>,
    /// Scene: shader and SceneScript workers.
    pub scene: KindStatus,
    /// Web: browser helper and runtime.
    pub web: KindStatus,
}

impl Default for InstallationStatus {
    /// No installation file was found, so neither kind has a trusted helper.
    fn default() -> Self {
        let unavailable = || KindStatus {
            available: false,
            code: Some(UnavailableCode::NoInstallFile),
            reason: None,
        };
        Self {
            source: None,
            scene: unavailable(),
            web: unavailable(),
        }
    }
}

/// Availability of one wallpaper kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindStatus {
    /// Whether wallpapers of this kind can start.
    pub available: bool,
    /// Why not; `None` when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<UnavailableCode>,
    /// Human-readable reason with the file and path; `None` when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Why a wallpaper kind is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnavailableCode {
    /// Neither the user nor the system `install.json` exists.
    NoInstallFile,
    /// The `install.json` found is unreadable, malformed or of another version.
    InstallFileInvalid,
    /// The file has no path for a helper this kind needs.
    PathMissing,
    /// The path does not exist.
    NotFound,
    /// The path failed the trust rules (owner, permissions, file type).
    Untrusted,
    /// The installation names no browser runtime, or it is not there.
    RuntimeMissing,
    /// The browser runtime is another CEF build than the helper works with.
    WrongVersion,
}

/// Desktop policy mode. Source diagnostics are in [`Status::diagnostics`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopPolicyStatus {
    /// Saved policy mode.
    pub mode: DesktopMode,
}

/// One output in the status. `Default` is an empty stopped output, for
/// building values field by field (tests, fakes).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputStatus {
    /// Output name.
    pub name: String,
    /// Whether the monitor is connected now. A disconnected one keeps its
    /// assignment (`desired`), which applies when it comes back.
    pub connected: bool,
    /// Manufacturer, as the compositor last reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make: Option<String>,
    /// Model, as last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Human-readable description, as last reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Last mode in pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical: Option<super::PhysicalSize>,
    /// Last refresh rate in millihertz.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_mhz: Option<u32>,
    /// Lifecycle stage.
    pub stage: Stage,
    /// Whether the assignment is enabled.
    pub enabled: bool,
    /// Pause reasons.
    pub paused: PauseState,
    /// Last confirmed (successfully activated) assignment.
    pub confirmed: Option<Assignment>,
    /// The wallpaper as the settings file names it (a Workshop number, a
    /// folder, a path), also when it is not on this machine and `desired` is
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wallpaper: Option<String>,
    /// Why `wallpaper` cannot be shown on this machine. The output keeps what it
    /// showed before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absent: Option<AbsentWallpaper>,
    /// Desired assignment.
    pub desired: Option<Assignment>,
    /// Last failure of the output or of the Shared process it runs in, or
    /// the warning that its wallpaper runs without sound
    /// (`audio-disabled-after-failures`; the sound state itself is in
    /// `wallpapers[].sound`): a stable code and its diagnostic (decision
    /// `protocol/status-error-codes`).
    pub last_failure: Option<Problem>,
    /// Why explicit recovery is required, if it is (stage
    /// `recovery-required`): a stable code and its diagnostic.
    pub recovery: Option<Problem>,
    /// Display-session generation; changes with every new display process.
    pub generation: Option<u64>,
    /// The display process the output runs in: a Shared process of the
    /// manager's choice or a separate one (decision `shared/auto-topology`);
    /// absent while none is planned for it (disconnected, stopped, no
    /// assignment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<ProcessStatus>,
    /// Effect of the power policies on this output now; absent while no
    /// display process presents on it (stopped, waiting for the output,
    /// preparing, failed or in recovery).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<PowerState>,
    /// Spacing of presented frames the display process applies now, in
    /// milliseconds: n refresh periods for the output's actual refresh, after
    /// the FPS mode and a power `cap`. Reported by the process, not derived
    /// from the assignment; an output of a Shared process gets its own value,
    /// reported by that process for this output. Absent until it reports (no
    /// process, waiting for the output).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_interval_ms: Option<f64>,
    /// Presented frames per second matching `applied_interval_ms`
    /// (`1000 / applied_interval_ms`, for example 143.999 or 72.0005).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_hz: Option<f64>,
    /// A change the manager carries out by itself is in progress (for
    /// example the wallpaper is being rebuilt after a new assignment); absent
    /// otherwise. `stage` still tells the current lifecycle stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition: Option<Transition>,
    /// Sound analysis of the display process for this output. Absent while
    /// no analysis state is reported. Playback is in `wallpapers[].sound`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioStatus>,
    /// What is worth telling of the page of a web wallpaper; absent while there is
    /// nothing. A Shared process shows one page on all its outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<PageStatus>,
    /// The last assignment of this target that did not reach its first frame
    /// (decision `manager/rollback-before-first-frame`): the previous assignment stays shown and saved. Kept
    /// until the next successful assignment of the same target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_rejected: Option<RejectedAssignment>,
    /// Where the X11 background stands relative to the desktop manager's
    /// window (desktop icons) and what that costs; absent on Wayland and
    /// until the display process reports it (decision `platform/desktop-stacking-profile-event`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<DesktopStacking>,
    /// Playback speed the display process runs the wallpaper's media clock
    /// at now (in a Shared process, the process's). Reported by the
    /// process — with hosted sound, once the new speed is audible — not taken
    /// from the assignment; absent while no process reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_playback_rate: Option<PlaybackRate>,
    /// Frames the display process actually got onto this output over the
    /// last seconds (for an output of a Shared process, this output's, not
    /// the process's). The target is `applied_hz`. Absent until the process
    /// reports (no process, waiting for the output, the first second).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<FrameStats>,
    /// Wallpapers this output showed recently whose processes are kept,
    /// paused and without a surface, to show them again without a launch
    /// (decision `manager/output-change-parked-processes`); most recently
    /// parked first. Absent while there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedWallpaper>,
}

impl OutputStatus {
    /// The manager starts nothing on this output any more until the user asks.
    pub fn launches_stopped(&self) -> bool {
        self.process
            .as_ref()
            .and_then(|process| process.restart.as_ref())
            .is_some_and(|restart| {
                matches!(
                    restart.state,
                    RestartState::Blocked | RestartState::Exhausted
                )
            })
    }
}

/// A wallpaper whose display process is kept after a change of its output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedWallpaper {
    /// Project of the assignment the process showed.
    pub project: PathBuf,
    /// Preset of that assignment, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PathBuf>,
    /// GPU memory of its content by the process's own budget when it
    /// parked, in bytes: an accounted size, not a driver measurement.
    pub gpu_bytes: u64,
}

/// Measured frame rate of one output (decision `protocol/status-frame-stats`):
/// a sliding 5 s window recomputed every second, reported when it moved by
/// at least `max(1 fps, 3 %)` and at most once per 5 s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameStats {
    /// Frames per second, to 0.1: shown on screen for `presentation`,
    /// committed to the surface for `commit`.
    pub fps: f64,
    /// Committed frames per second the compositor replaced before showing
    /// them, to 0.1; only with `presentation`, absent (unknown, not 0) else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discarded_fps: Option<f64>,
    /// What `fps` counts.
    pub source: FrameSource,
}

/// What [`FrameStats::fps`] counts.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FrameSource {
    /// Frames the compositor reports as shown (`wp_presentation`).
    Presentation,
    /// Frames committed to the surface; display is not proven (X11, macOS,
    /// a compositor without `wp_presentation`).
    Commit,
}

closed_code_enum!(FrameSource {
    Presentation => "presentation",
    Commit => "commit",
});

/// Hosted playback health and automatic mute for a wallpaper. The picture
/// keeps running if sound is disabled after failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoundStatus {
    /// Plays, struggles, or is off after its failures.
    pub state: AudioState,
    /// Diagnostic of the degradation or of the last failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Milliseconds since the sound entered `state`; absent for `ok`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    /// Recovery attempts (`degraded`) or failures (`disabled`) so far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u32>,
    /// Why desktop policy is muting playback (decision `audio/audio-duck-others`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mute_reason: Option<AudioMuteReason>,
}

/// Sound analysis reported by the display process for an output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStatus {
    /// Sound analysis for an audio-reactive wallpaper (decision `audio/analysis-enabled-by-default`); absent
    /// while not yet known (no display process has reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis_state: Option<AnalysisState>,
}

impl AudioStatus {
    /// The reported analysis state.
    pub fn analysis(state: AnalysisState) -> Self {
        Self {
            analysis_state: Some(state),
        }
    }
}

/// The page of a web wallpaper that is shown: none of this changes the stage of the
/// output. It holds no words of the page, only kinds, project files and origins (decision
/// `web/page-in-status`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageStatus {
    /// The browser ended and is being started again; its last picture stays on screen.
    /// Apart from `problem`: a broken page may lose its browser as well.
    pub restarting: bool,
    /// The first thing that broke in the page since its browser started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<PageProblem>,
    /// The page called on the network, which is closed to wallpapers: the addresses
    /// (scheme, host and port) that may be named, so perhaps none. Absent while it made
    /// no call. A fact, not a problem: a sound wallpaper may do so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_blocked: Option<Vec<String>>,
}

/// What broke in the page of a web wallpaper. The page goes on being shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageProblem {
    /// Stable code.
    pub code: PageProblemCode,
    /// The project's file it is about, by its name in the project; absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Kind of a [`PageProblem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageProblemCode {
    /// A script of the page ended with an error nobody caught.
    ScriptError,
    /// The browser cannot play a video or a sound of the page.
    MediaUnsupported,
}

closed_code_enum!(PageProblemCode {
    ScriptError => "script-error",
    MediaUnsupported => "media-unsupported",
});

/// Why the manager automatically muted a wallpaper's sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioMuteReason {
    /// Another application is playing sound and automute is enabled.
    MutedByOtherApp,
}

/// State of sound analysis (the spectrum of the output monitor) for one
/// output; a Shared process has one capture for all its outputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum AnalysisState {
    /// The display process analyses the output monitor.
    Active,
    /// Analysis is switched off in the wallpaper record (`audio.analysis` is false).
    Off,
    /// Analysis is on, but the wallpaper reads no spectrum: nothing captured.
    NotNeeded,
    /// Analysis is on and wanted, but the monitor cannot be read now (no
    /// sound server, no such monitor); the picture runs without it and the
    /// capture keeps retrying.
    Unavailable {
        /// Stable cause reported by the display process.
        code: AnalysisUnavailableCode,
        /// Diagnostic of the capture (English, free text).
        reason: String,
    },
}

/// The desktop profile of an output (X11, KDE Plasma; elsewhere on Wayland once
/// the background of another program could not be kept below): the desktop
/// manager whose window the background is stacked against, the rule, whether the
/// current stacking holds it and the warnings (all stable codes, not text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopStacking {
    /// `null` without a desktop manager window on the output.
    pub manager: Option<DesktopManager>,
    /// Where the background stands.
    pub rule: StackingRule,
    /// Whether the current stacking order satisfies the rule.
    pub held: bool,
    /// Visible consequences, most important first.
    pub warnings: Vec<StackingWarning>,
}

/// A desktop manager (the program drawing desktop icons) by its code.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DesktopManager {
    /// Cinnamon's `nemo-desktop` (transparent: icons stay visible).
    NemoDesktop,
    /// XFCE's `xfdesktop`.
    Xfdesktop,
    /// MATE's `caja`.
    Caja,
    /// Plasma's `plasmashell` under KWin.
    Plasma,
    /// An unrecognized program draws the desktop icons.
    Unknown,
}

closed_code_enum!(DesktopManager {
    NemoDesktop => "nemo-desktop",
    Xfdesktop => "xfdesktop",
    Caja => "caja",
    Plasma => "plasma",
    Unknown => "unknown",
});

/// Stable cause of unavailable sound analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AnalysisUnavailableCode {
    /// The sound server has no default output (sink) to follow.
    NoDefaultSink,
    /// The output or its monitor could not be opened or read.
    MonitorOpenFailed,
    /// No sound server: connecting failed or this platform has no backend.
    BackendUnavailable,
}

/// State of hosted sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioState {
    /// Sound plays.
    Ok,
    /// The audio output struggles and is being recovered; the picture runs.
    Degraded,
    /// Sound failed and is off (`audio-disabled-after-failures`); the
    /// picture keeps running. A new apply, start, recover or `set-wallpaper-audio` brings it back.
    Disabled,
}

/// Where the background stands relative to the desktop manager's window.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StackingRule {
    /// Right below it: its icons stay visible.
    BelowManager,
    /// Above it: its icons are covered.
    AboveManager,
    /// No desktop manager window: at the bottom of the stack.
    Bottom,
    /// Above the backgrounds of other programs in the same Wayland layer.
    AboveBackgrounds,
}

closed_code_enum!(StackingRule {
    BelowManager => "below-manager",
    AboveManager => "above-manager",
    Bottom => "bottom",
    AboveBackgrounds => "above-backgrounds",
});

/// A visible consequence of the stacking, by its code.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StackingWarning {
    /// The background covers the desktop manager's icons.
    DesktopIconsHidden,
    /// The background covers a desktop window of an unknown program.
    UnknownDesktopManager,
    /// The stacking breaks the rule and the restack budget is spent: the
    /// engine no longer tries (a restack still on its way is no warning).
    StackingNotHeld,
}

closed_code_enum!(StackingWarning {
    DesktopIconsHidden => "desktop-icons-hidden",
    UnknownDesktopManager => "unknown-desktop-manager",
    StackingNotHeld => "stacking-not-held",
});

/// What the power policies do to an output now and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerState {
    /// Full rate, capped, or paused.
    pub effect: PowerEffect,
    /// Presented-frame cap while `effect` is `cap`.
    pub cap: Option<u32>,
    /// Active reasons behind the effect: `manual`, `fullscreen`, `occluded`,
    /// `idle`, `locked`, `battery`.
    pub reasons: Vec<String>,
    /// Human-readable summary: `running`, `reduced: occluded`, `paused: idle`.
    pub summary: String,
}

/// Effect of the power policies on one output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PowerEffect {
    /// Full rate.
    Run,
    /// Presented frames capped; clocks and sound keep going.
    Cap,
    /// Paused.
    Pause,
}

/// Pause reasons of an output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PauseState {
    /// Paused by `pause`.
    pub manual: bool,
    /// Paused by the desktop policy (for example fullscreen).
    pub automatic: bool,
}

/// The display process of an output (decisions `shared/auto-topology`,
/// `protocol/v2-without-groups`). Outputs with the same `id` share one
/// process; which outputs share is the manager's choice, never a client's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessStatus {
    /// Shared with other outputs, or separate.
    pub kind: ProcessKind,
    /// Opaque id of the process, the same for every output in it; stable
    /// while the process lives. Only for comparing outputs: not an address.
    pub id: ProcessId,
    /// The other outputs in the same process, in name order; empty for a
    /// separate process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peers: Vec<String>,
    /// Why the output runs separately; only for `separate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SeparateReason>,
    /// Bounded automatic restart of a Shared process that failed; absent
    /// while it runs without recent failures or the user stopped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<ProcessRestart>,
}

/// Opaque id of a display process in the status.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProcessId(pub String);

/// Whether an output shares its display process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProcessKind {
    /// One process shows this output and its `peers`.
    Shared,
    /// The output has a process of its own.
    Separate,
}

/// Why an output runs in a process of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SeparateReason {
    /// `manager.shared_processes` is off.
    Disabled,
    /// No other output shows the same wallpaper.
    Alone,
    /// Other outputs show the same wallpaper with another recipe (preset,
    /// properties, placement, sound, speed, …).
    RecipeDiffers,
    /// The content reads the pointer and pointer input is on for it.
    Pointer,
    /// A Shared process cannot show this kind of wallpaper (Web and other
    /// kinds besides Scene and Video, Web settings).
    UnsupportedKind,
    /// Preparing the wallpaper for a Shared process failed for a reason of
    /// the content (decision `shared/post-prepare-refusals-not-static`); it
    /// stays separate until the content or the engine changes.
    RefusedAfterPrepare,
    /// A Shared process did not show the wallpaper here; it stays separate
    /// until a wallpaper is chosen again for this output.
    SharedProcessFailed,
    /// This installation cannot run Shared processes (no delegated scope).
    NoDelegation,
}

closed_code_enum!(SeparateReason {
    Disabled => "disabled",
    Alone => "alone",
    RecipeDiffers => "recipe-differs",
    Pointer => "pointer",
    UnsupportedKind => "unsupported-kind",
    RefusedAfterPrepare => "refused-after-prepare",
    SharedProcessFailed => "shared-process-failed",
    NoDelegation => "no-delegation",
});

/// An accepted assignment the manager rolled back because its wallpaper did
/// not reach the first frame (decision `manager/rollback-before-first-frame`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedAssignment {
    /// The output the assignment was for.
    pub target: super::Target,
    /// Project of the rejected assignment.
    pub project: String,
    /// Preset of the rejected assignment, if it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<std::path::PathBuf>,
    /// Why it was rejected.
    pub code: RejectedCode,
    /// Diagnostic of the failure.
    pub message: String,
    /// Revision of the saved rollback to the previous assignment.
    pub revision: u64,
    /// Milliseconds since the rejection.
    pub since_ms: u64,
}

/// Why an accepted change ended with a failed transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RejectedCode {
    /// The new wallpaper failed before its first frame.
    ActivationFailed,
    /// The new wallpaper did not get ready in time; the previous one stayed
    /// (decision `shared/group-make-before-break`).
    ActivationTimeout,
    /// The output needs `recover` before it can show the change. Its assignment
    /// stays desired. Only used in a failed `transaction` event.
    RecoveryRequired,
    /// A newer accepted revision or manager shutdown interrupted this attempt.
    /// Shutdown preserves the desired assignment for the next start. Only used
    /// in a failed `transaction` event and never written to `last_rejected`.
    Superseded,
}

/// A change in progress that the manager carries out by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Transition {
    /// The previous display process is retiring and the new one starts as
    /// soon as it is gone; no further command is needed.
    Reconfiguring,
}

/// Bounded automatic restart of a Shared process that failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessRestart {
    /// What the restart policy does now.
    pub state: RestartState,
    /// Project of the process: the wallpaper whose process keeps failing.
    pub project: String,
    /// Failures in a row since the last stable run.
    pub failures: u32,
    /// Failures in a row that end automatic restart.
    pub limit: u32,
    /// Failures within the last hour, stable runs included.
    pub window_failures: u32,
    /// Failures within one hour that end automatic restart.
    pub window_limit: u32,
    /// Delay before the next attempt while `state` is `waiting`.
    pub retry_delay_ms: Option<u64>,
    /// The last failure: a stable code and its diagnostic.
    pub reason: Option<Problem>,
}

/// State of the automatic restart of a Shared process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartState {
    /// The failed process, its scope and audio are still ending.
    Retiring,
    /// Waiting for the backoff delay before the next attempt.
    Waiting,
    /// A new process was started and has not yet run stably.
    Restarted,
    /// The limit is reached; automatic restart stopped until `recover`.
    Exhausted,
    /// The manager starts nothing more by itself: the new process failed
    /// before its first frame, could not be started, or did not prove its end.
    /// The stage tells which command helps: `recover` or a new `apply` for
    /// `recovery-required`, also `start` for `stopped`.
    Blocked,
}

/// Lifecycle stage of an output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    /// No display process.
    #[default]
    Stopped,
    /// The assignment waits for the output to appear.
    WaitingForOutput,
    /// Project parsing and checks.
    PreparingContent,
    /// Resource and probe-frame preparation.
    Preparing,
    /// Candidate ready, waiting for activation.
    Prepared,
    /// Activation and replacement of the previous wallpaper.
    Activating,
    /// First frame submitted to the surface (submitted, scanout not proven).
    Active,
    /// Display process is stopping.
    Retiring,
    /// Failure; the previous working assignment is kept.
    Failed,
    /// Explicit `recover` is needed.
    RecoveryRequired,
}
