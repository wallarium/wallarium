//! A stand-in manager for developing and demonstrating the picker without the engine.
//!
//! Serves control protocol 4 (`docs/behavior/control.md`) on its own socket with
//! the shared `wlr-control` types: handshake, `status`, `subscribe`, `list-outputs`
//! (two monitors), `inspect` (reads `project.json`), `set-assignment` (with
//! `wallpapers`), `set-wallpaper-audio`, `apply` (independent outputs only),
//! `remove-assignment`, `start`, `stop`, `recover`,
//! `pause`, `resume`, `desktop-policy`, `set-property`,
//! `select-preset`, `reset-properties`, `revert-preview` and `set-settings`
//! (properties and presets address an output). Any other command is refused
//! `not-supported`. Nothing is displayed: stages advance on timers
//! (`preparing-content` → `preparing` → `activating` → `active`); a project
//! whose path contains `fail` ends in `failed`. The `transaction` event
//! `committed` comes with `active` (the first frame), one per output, not
//! with `accepted`. A newer command that replaces or stops a pending change
//! ends its accepted revision with `failed/superseded`.
//!
//! `change` keeps a settings text in memory and reads, edits and applies it with
//! `wlr-config`, as the service does with the file; the older commands work
//! beside it. Names are looked up in the Steam libraries and in `--library DIR`.
//! A name that leads nowhere is `absent`, and the monitor keeps what it showed. `--refuse` refuses it too.
//!
//! Display processes (decision `shared/auto-topology`), as the status shows
//! them: a command merges the outputs it touches whose assignments have the
//! same recipe (project, preset, properties, presentation, placement,
//! speed, …; not fps and not sound, which belongs to the wallpaper) into one
//! Shared process, at most four per
//! process (five split 3 + 2). Web runs separate (`unsupported-kind`). The
//! fake treats every Scene and preset as reading the pointer and runs it separately
//! when both mouse switches are on (`pointer`). Turning `shared_processes`
//! off separates everything (`disabled`). A lone wallpaper reports `alone`
//! and the same wallpaper with another recipe reports `recipe-differs`.
//! `--disconnected OUT` keeps OUT known with its assignment but unplugged
//! (`connected: false`); `forget-output` forgets such a monitor.
//! `--reply-delay-ms N` delays replies to `forget-output`, `remove-assignment`,
//! `stop` and `start` by N milliseconds.
//! `--separate` starts with `shared_processes` off. `--pointer-off` starts
//! with the global mouse switch off. A hello of another protocol version
//! is refused `unsupported-protocol` with `supported` 4..4.
//!
//! Sound belongs to the wallpaper (`status.wallpapers`, keyed by the canonical
//! base project): `set-wallpaper-audio` checks `expected_audio`, answers
//! `applied: stored` when no enabled connected monitor shows the wallpaper and
//! otherwise `transaction` with one `committed` per such monitor (`live` for a
//! volume between two nonzero values or mute, `first-frame` else). A record goes
//! with the last assignment of its wallpaper. `--volume OUT=PERCENT` starts the
//! wallpaper shown on OUT at that volume; `--sound degraded|disabled|muted`
//! reports that playback state for every wallpaper that plays.
//!
//! ```sh
//! export WLR_CONTROL_SOCKET=/tmp/wlr-fake/manager.sock   # must be a temporary directory
//! cargo run -p wlr-gui --example fake_manager -- [--one-output] [PROJECT…]
//! cargo run -p wlr-gui --bin wallarium-picker
//! ```
//!
//! Without projects the first Workshop items found in the Steam library are
//! assigned to the monitors (`--outputs N`: 1–5, two by default). `inspect`
//! reports the wallpaper’s supported placement modes like the manager.
//! `fit`/`position` are checked like the manager: `position` only with
//! `cover`, a mode the project does not take is refused `invalid-request`.
//! A `set-assignment` whose `expected_assignment` is not the output's
//! assignment (compared normalized, like the manager) is refused `conflict`
//! with the current one in `error.assignment`.
//! `--external-change OUT=SECONDS` changes the volume of the wallpaper shown
//! on OUT to 77 % after that many seconds, as a CLI would.
//! `--reconfiguring OUTPUT[:PERIOD_MS]` starts OUT in a reconfiguring transition.
//! With a period, the transition toggles every PERIOD_MS and publishes status.
//! `--restart OUTPUT=STATE` shows a failed wallpaper in that state of its automatic
//! restart: `retiring`, `waiting` and `restarted` start again by themselves, `exhausted` needs
//! `recover`, `blocked` is stopped until the person starts it.
//!
//! Sound analysis (`--analysis MODE`): without it a running Scene or Web
//! wallpaper reports `audio.analysis_state` `active` and a Video `not-needed`
//! (and `inspect` says `audio_reactive: unsupported` for Video); `active`,
//! `not-needed` (also `audio_reactive: unsupported` for every wallpaper) and
//! `unavailable` force that state; `off` starts every wallpaper with
//! `audio.analysis: false`. A wallpaper with analysis off always reports `off`.
//! `--rejected OUT` starts with a `last_rejected` record of that output
//! (`--rejected-code CODE` accepts `activation-failed` (default) or
//! `activation-timeout`).
//! A project whose path contains `reject` is rolled back like the manager
//! does when a wallpaper fails before its first frame: the previous
//! assignment comes back, the status carries `last_rejected` and a
//! `transaction` event `failed` is sent for the output. The record goes once
//! a later assignment of the same output shows its first frame.

use std::{
    collections::BTreeMap,
    io,
    num::NonZeroU64,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Sender},
    },
    thread,
    time::Duration,
};

use anyhow::{Context, bail};
use serde_json::Value;
use wlr_control::protocol::{
    AnalysisState, AudioMuteReason, AudioState, AudioStatus, FrameSource, FrameStats, SoundStatus,
    WallpaperAudio, WallpaperAudioApplied, WallpaperStatus,
};
use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{
        AbsentCode, AbsentWallpaper, Assignment, ClientFrame, DesktopMode, DesktopPolicyStatus,
        DesktopStacking, ErrorBody, ErrorCode, Event, Fit, FitSupport, IdlePolicy, Inspect,
        LiveOutcome, LogicalGeometry, ManagerPower, ManagerSettings, Offer, OutputInfo,
        OutputStatus, PageStatus, PauseState, PhysicalSize, PlaybackRateSupport, PowerEffect,
        PowerMode, PowerPolicy, PowerState, Problem, ProblemCode, ProcessId, ProcessKind,
        ProcessRestart, ProcessStatus, ProjectKind, PropertyOutcome, PropertySchema,
        RejectedAssignment, RejectedCode, Reply, Request, RestartState, SeparateReason,
        ServerFrame, ServerHello, SettingsChange, SharedSupport, Stage, Status, Support, Target,
        TransactionPhase, Transform, Transition, Verdict, WallpaperCapabilities,
    },
};
use wlr_gui::catalog::project::{ProjectType, read_project};
use wlr_gui::wallpaper_audio::key_of;
use wlr_host_env::steam;

#[path = "fake_manager/change.rs"]
mod change;

use change::{Folders, Held, Plan, Saved};
use wlr_config::{Absent, Planned};

struct OutputState {
    desired: Assignment,
    confirmed: Option<Assignment>,
    stage: Stage,
    enabled: bool,
    paused: bool,
    generation: Option<u64>,
    failure: Option<Problem>,
    /// Why an explicit `recover` is needed (stage `recovery-required`).
    recovery: Option<Problem>,
    /// The automatic restart after a failure (`--restart`).
    restart: Option<RestartState>,
}

struct State {
    revision: u64,
    seq: u64,
    desktop: DesktopMode,
    outputs: Vec<OutputInfo>,
    assignments: BTreeMap<String, OutputState>,
    subscribers: Vec<Sender<Event>>,
    next_generation: u64,
    manager: ManagerSettings,
    /// Refuse every `apply`, `set-assignment` and `change` with this code and message.
    refuse: Option<(ErrorCode, String)>,
    /// X11 desktop profiles by output (`--desktop OUT=JSON`, platform X11 desktop-profile decision).
    desktop_profiles: BTreeMap<String, DesktopStacking>,
    pages: BTreeMap<String, PageStatus>,
    /// `last_rejected` of outputs, by name.
    rejected_outputs: BTreeMap<String, RejectedAssignment>,
    /// Every monitor seen, connected now or not, in desktop order.
    seen: Vec<OutputInfo>,
    /// The display process of each output (opaque id), set by the commands.
    process: BTreeMap<String, String>,
    next_process: u64,
    /// Accepted revisions still owed a terminal event, including unplugged outputs.
    owed: BTreeMap<String, u64>,
    /// Sound of each assigned or remembered wallpaper, by key
    /// (`desired.wallpapers`).
    wallpapers: BTreeMap<PathBuf, WallpaperAudio>,
    /// Playback state reported for every playing wallpaper (`--sound`).
    sound: Option<SoundFlag>,
    /// Where `change` finds wallpapers and what names they have.
    folders: Folders,
    /// The settings `change` edits.
    saved: Saved,
    /// Wallpapers chosen for a monitor and not found, by output.
    absent: BTreeMap<String, (String, AbsentWallpaper)>,
}

/// What `--sound` makes every playing wallpaper report.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SoundFlag {
    Degraded,
    Disabled,
    MutedByOtherApp,
}

type Shared = Arc<Mutex<State>>;

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1000);

struct ReconfiguringOutput {
    active: AtomicBool,
    period: Option<Duration>,
}

static RECONFIGURING: OnceLock<BTreeMap<String, ReconfiguringOutput>> = OnceLock::new();

fn main() -> anyhow::Result<()> {
    let mut one_output = false;
    let mut refuse = None;
    let mut divisor = false;
    let mut fit_mode = Fit::Cover;
    let mut external_change: Option<(String, u64)> = None;
    let mut unplugged = false;
    let mut disconnected: Vec<String> = Vec::new();
    let mut reply_delay = Duration::ZERO;
    let mut separate = false;
    let mut pointer_off = false;
    let mut recovery_outputs: Vec<String> = Vec::new();
    let mut failed_outputs: Vec<String> = Vec::new();
    let mut output_count = 2usize;
    let mut rejected_outputs: Vec<String> = Vec::new();
    let mut rejected_code = RejectedCode::ActivationFailed;
    let mut reconfiguring_outputs = BTreeMap::new();
    let mut restarts: BTreeMap<String, RestartState> = BTreeMap::new();
    let mut projects: Vec<PathBuf> = Vec::new();
    let mut library: Vec<PathBuf> = Vec::new();
    let mut start_rates: BTreeMap<String, wlr_control::protocol::PlaybackRate> = BTreeMap::new();
    let mut start_fps: BTreeMap<String, u32> = BTreeMap::new();
    let mut start_volume: BTreeMap<String, u8> = BTreeMap::new();
    let mut socket: Option<PathBuf> = None;
    let mut analysis = Analysis::ByKind;
    let mut sound: Option<SoundFlag> = None;
    let mut desktop_profiles: BTreeMap<String, DesktopStacking> = BTreeMap::new();
    let mut pages: BTreeMap<String, PageStatus> = BTreeMap::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--one-output" => one_output = true,
            // Monitors on the desktop: 0–5 (0: `list-outputs` is empty).
            "--outputs" => {
                output_count = args.next().context("--outputs needs a number")?.parse()?;
                if output_count > 5 {
                    bail!("--outputs takes 0 to 5");
                }
            }
            // Initial assignments use the refresh-divisor frame-rate mode.
            "--divisor" => divisor = true,
            // Initial assignments use this placement mode: --fit-mode contain.
            "--fit-mode" => {
                let mode = args.next().context("--fit-mode needs a mode")?;
                fit_mode = serde_json::from_value(Value::String(mode))?;
            }
            "--external-change" => {
                let spec = args.next().context("--external-change needs OUT=SECONDS")?;
                let (output, secs) = spec
                    .split_once('=')
                    .context("--external-change needs OUT=SECONDS")?;
                external_change = Some((output.to_owned(), secs.parse()?));
            }
            // HDMI-A-1 keeps its assignment but is unplugged (waiting-for-output).
            "--unplugged" => unplugged = true,
            // A known monitor that is unplugged, keeping its assignment.
            "--disconnected" => {
                disconnected.push(args.next().context("--disconnected needs an output")?)
            }
            "--reply-delay-ms" => {
                let ms = args.next().context("--reply-delay-ms needs a number")?;
                reply_delay = Duration::from_millis(ms.parse()?);
            }
            // `shared_processes` off: every output in a process of its own.
            "--separate" => separate = true,
            // `manager.pointer` off: wallpapers get no mouse input.
            "--pointer-off" => pointer_off = true,
            "--recovery" => {
                recovery_outputs.push(args.next().context("--recovery needs an output")?)
            }
            "--failed" => failed_outputs.push(args.next().context("--failed needs an output")?),
            // An initial playback rate: --rate OUTPUT=1.5 (not checked against the kind).
            "--rate" => {
                let spec = args.next().context("--rate needs OUT=RATE")?;
                let (output, rate) = spec.split_once('=').context("--rate needs OUT=RATE")?;
                start_rates.insert(output.into(), rate.parse().map_err(anyhow::Error::from)?);
            }
            // An initial frame-rate cap: --fps OUTPUT=30.
            "--fps" => {
                let spec = args.next().context("--fps needs OUT=FPS")?;
                let (output, fps) = spec.split_once('=').context("--fps needs OUT=FPS")?;
                start_fps.insert(output.into(), fps.parse()?);
            }
            // An initial volume: --volume OUTPUT=40.
            "--volume" => {
                let spec = args.next().context("--volume needs OUT=PERCENT")?;
                let (output, volume) =
                    spec.split_once('=').context("--volume needs OUT=PERCENT")?;
                start_volume.insert(output.into(), volume.parse()?);
            }
            // Refuse apply, set-assignment and change: --refuse CODE MESSAGE.
            "--refuse" => {
                let code = args.next().context("--refuse needs a code")?;
                let code: ErrorCode = serde_json::from_value(Value::String(code))?;
                let message = args.next().context("--refuse needs a message")?;
                refuse = Some((code, message));
            }
            // Sound analysis: active, off, not-needed, unavailable.
            "--sound" => {
                let state = args.next().context("--sound needs a state")?;
                sound = Some(match state.as_str() {
                    "degraded" => SoundFlag::Degraded,
                    "disabled" => SoundFlag::Disabled,
                    "muted" => SoundFlag::MutedByOtherApp,
                    other => bail!("--sound takes degraded, disabled or muted, not {other}"),
                });
            }
            "--analysis" => {
                let mode = args.next().context("--analysis needs a mode")?;
                analysis = match mode.as_str() {
                    "active" => Analysis::Active,
                    "off" => Analysis::Off,
                    "not-needed" => Analysis::NotNeeded,
                    "unavailable" => Analysis::Unavailable,
                    other => bail!(
                        "--analysis takes active, off, not-needed or unavailable, not {other}"
                    ),
                };
            }
            "--rejected" => {
                rejected_outputs.push(args.next().context("--rejected needs an output")?)
            }
            "--rejected-code" => {
                let code = args.next().context("--rejected-code needs a code")?;
                rejected_code = match serde_json::from_value(Value::String(code))? {
                    code @ (RejectedCode::ActivationFailed | RejectedCode::ActivationTimeout) => {
                        code
                    }
                    RejectedCode::RecoveryRequired | RejectedCode::Superseded => {
                        bail!("--rejected-code requires activation-failed or activation-timeout")
                    }
                };
            }
            "--reconfiguring" => {
                let spec = args
                    .next()
                    .context("--reconfiguring needs OUTPUT[:PERIOD_MS]")?;
                let (output, period) = match spec.split_once(':') {
                    Some((output, millis)) => {
                        let millis: NonZeroU64 = millis.parse().with_context(|| {
                            format!("--reconfiguring {spec}: PERIOD_MS must be a positive integer")
                        })?;
                        (output, Some(Duration::from_millis(millis.get())))
                    }
                    None => (spec.as_str(), None),
                };
                reconfiguring_outputs.insert(
                    output.to_owned(),
                    ReconfiguringOutput {
                        active: AtomicBool::new(true),
                        period,
                    },
                );
            }
            "--restart" => {
                let spec = args.next().context("--restart needs OUTPUT=STATE")?;
                let (output, state) = spec
                    .split_once('=')
                    .context("--restart needs OUTPUT=STATE")?;
                let state = serde_json::from_value(Value::String(state.to_owned()))?;
                restarts.insert(output.to_owned(), state);
            }
            // A folder whose wallpapers `change` finds by name (repeatable).
            "--library" => {
                library.push(args.next().context("--library needs a folder")?.into());
            }
            "--socket" => socket = Some(args.next().context("--socket needs a path")?.into()),
            // X11 desktop profile of an output: --desktop OUT='{"manager":…,"warnings":[…]}'.
            "--desktop" => {
                let spec = args.next().context("--desktop needs OUT=JSON")?;
                let (output, json) = spec.split_once('=').context("--desktop needs OUT=JSON")?;
                desktop_profiles.insert(output.into(), serde_json::from_str(json)?);
            }
            // Web page of an output: --web-page OUT='{"restarting":false,"problem":{…}}'.
            "--web-page" => {
                let spec = args.next().context("--web-page needs OUT=JSON")?;
                let (output, json) = spec.split_once('=').context("--web-page needs OUT=JSON")?;
                pages.insert(output.into(), serde_json::from_str(json)?);
            }
            "-h" | "--help" => {
                println!(
                    "usage: fake_manager [--socket PATH] [--library DIR]… [--one-output] [--outputs N] [--divisor] [--fit-mode MODE] [--unplugged] [--disconnected OUT] [--reply-delay-ms N] [--separate] [--pointer-off] [--fps OUT=FPS] [--volume OUT=PERCENT] [--recovery OUT] [--failed OUT] [--rate OUT=RATE] [--refuse CODE MESSAGE] [--analysis active|off|not-needed|unavailable] [--sound degraded|disabled|muted] [--desktop OUT=JSON] [--web-page OUT=JSON] [--rejected OUT] [--rejected-code CODE] [--reconfiguring OUTPUT[:PERIOD_MS]]… [--restart OUTPUT=STATE]… [PROJECT…]\n\
                     --reply-delay-ms N delays replies to forget-output, remove-assignment, stop and start by N milliseconds.\n\
                     --recovery OUT: OUT waits for recover after its process failed before the first frame (script worker missing); --failed OUT: OUT failed.\n\
                     --reconfiguring OUTPUT[:PERIOD_MS]: Start reconfiguring on OUTPUT. Keep it on, or toggle it every PERIOD_MS milliseconds. Repeat for more outputs.\n\
                     The socket (--socket or $WLR_CONTROL_SOCKET) must be in a temporary directory."
                );
                return Ok(());
            }
            other if other.starts_with('-') => bail!("unknown option {other}"),
            other => projects.push(PathBuf::from(other)),
        }
    }
    // Only an explicit, temporary socket: never the live manager's (decision `gui/binary-names-pid-stop`).
    let socket = socket
        .or_else(|| std::env::var_os("WLR_CONTROL_SOCKET").map(PathBuf::from))
        .context(
            "give the socket to serve: --socket PATH or WLR_CONTROL_SOCKET (a temporary directory)",
        )?;
    ANALYSIS
        .set(analysis)
        .expect("the analysis mode is set once, before serving");
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    wlr_gui::safety::check_stand_in_socket(&socket, runtime_dir.as_deref())?;
    if UnixStream::connect(&socket).is_ok() {
        bail!(
            "{} already has a listener; refusing to replace it",
            socket.display()
        );
    }
    if one_output {
        output_count = 1;
    }
    if projects.is_empty() {
        projects = default_projects(output_count);
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let folders = Folders {
        steam: home
            .as_deref()
            .map(|home| steam::discover(&steam::steam_roots(home)))
            .unwrap_or_default(),
        own: library,
        home,
    };
    let outputs: Vec<OutputInfo> = [
        output(
            "eDP-1",
            "BOE 0x0BCA (laptop)",
            (0, 180, 2304, 1440),
            (2880, 1800),
            1.25,
            120_000,
        ),
        output(
            "HDMI-A-1",
            "Dell U2723QE",
            (2304, 0, 2560, 1440),
            (2560, 1440),
            1.0,
            59_951,
        ),
        output(
            "DP-1",
            "LG 27GP850",
            (4864, 0, 2560, 1440),
            (2560, 1440),
            1.0,
            143_998,
        ),
        output(
            "DP-2",
            "Dell P2419H",
            (2304, 1440, 1920, 1080),
            (1920, 1080),
            1.0,
            60_000,
        ),
        output(
            "DP-3",
            "Dell P2419H",
            (4224, 1440, 1920, 1080),
            (1920, 1080),
            1.0,
            60_000,
        ),
    ]
    .into_iter()
    .take(output_count)
    .collect();
    let mut state = State {
        revision: 1,
        seq: 1,
        desktop: DesktopMode::Auto,
        assignments: BTreeMap::new(),
        subscribers: Vec::new(),
        next_generation: 1,
        refuse,
        desktop_profiles,
        pages,
        rejected_outputs: BTreeMap::new(),
        seen: outputs.clone(),
        outputs,
        process: BTreeMap::new(),
        next_process: 1,
        owed: BTreeMap::new(),
        wallpapers: BTreeMap::new(),
        sound,
        folders,
        saved: Saved::default(),
        absent: BTreeMap::new(),
        manager: ManagerSettings {
            shared_processes: separate.then_some(false),
            pointer: pointer_off.then_some(false),
            power: Some(ManagerPower {
                idle: Some(IdlePolicy {
                    mode: PowerMode::Pause,
                    fps: None,
                    after_s: Some(900),
                }),
                locked: None,
                battery: Some(PowerPolicy {
                    mode: PowerMode::Reduce,
                    fps: Some(20),
                }),
            }),
            ..ManagerSettings::default()
        },
    };
    for (info, project) in state.outputs.clone().iter().zip(&projects) {
        let mut assignment = Assignment::new(info.name.clone(), project.clone());
        assignment.fps = Some(start_fps.get(&info.name).copied().unwrap_or(60));
        if let Some(volume) = start_volume.get(&info.name) {
            state.wallpapers.entry(key_of(project)).or_default().volume = Some(*volume);
        }
        if analysis == Analysis::Off {
            state
                .wallpapers
                .entry(key_of(project))
                .or_default()
                .analysis = Some(false);
        }
        assignment.fit = fit_mode.clone();
        assignment.playback_rate = start_rates.get(&info.name).copied();
        if divisor {
            assignment.fps_mode = wlr_control::protocol::FpsMode::RefreshDivisor;
            assignment.fps = None;
            assignment.divisor = Some(2);
        }
        let generation = state.next_generation;
        state.next_generation += 1;
        state.assignments.insert(
            info.name.clone(),
            OutputState {
                confirmed: Some(assignment.clone()),
                desired: assignment,
                stage: Stage::Active,
                enabled: true,
                paused: false,
                generation: Some(generation),
                failure: None,
                recovery: None,
                restart: None,
            },
        );
    }
    if unplugged {
        disconnected.push("HDMI-A-1".into());
    }
    for name in &disconnected {
        state.outputs.retain(|o| &o.name != name);
        if let Some(out) = state.assignments.get_mut(name) {
            out.stage = Stage::WaitingForOutput;
            out.generation = None;
        }
    }
    let everyone: Vec<String> = state.assignments.keys().cloned().collect();
    plan_processes(&mut state, &everyone);
    // The manager's texts (wlr-app `main.rs`) for the faults.
    for name in &recovery_outputs {
        let out = state
            .assignments
            .get_mut(name)
            .with_context(|| format!("--recovery {name}: no such assignment"))?;
        out.stage = Stage::RecoveryRequired;
        out.generation = None;
        let problem = Problem::new(
            ProblemCode::ScriptWorkerMissing,
            format!(
                "the process of project {} failed before its first frame, a restart would repeat it; last failure: scene property modules require an explicit --script-worker; inspection does not execute scripts; fix the cause, then run `manager recover`",
                out.desired.project.display()
            ),
        );
        out.failure = Some(problem.clone());
        out.recovery = Some(problem);
    }
    for name in &failed_outputs {
        let out = state
            .assignments
            .get_mut(name)
            .with_context(|| format!("--failed {name}: no such assignment"))?;
        out.stage = Stage::Failed;
        out.generation = None;
        out.failure = Some(Problem::new(
            ProblemCode::ActivationFailed,
            "shader effects/blur/main.frag did not compile: 'texSample2D' undeclared identifier at line 42",
        ));
    }
    for (name, restart) in restarts {
        let out = state
            .assignments
            .get_mut(&name)
            .with_context(|| format!("--restart {name}: no such assignment"))?;
        let message = "display process ended: signal 11 (SIGSEGV)";
        out.failure = Some(Problem::new(ProblemCode::ProcessExited, message));
        out.generation = None;
        out.stage = match restart {
            RestartState::Restarted => Stage::Preparing,
            RestartState::Blocked => Stage::Stopped,
            _ => Stage::Failed,
        };
        let given_up = match restart {
            RestartState::Exhausted => Some(ProblemCode::RestartExhausted),
            RestartState::Retiring
            | RestartState::Waiting
            | RestartState::Restarted
            | RestartState::Blocked => None,
        };
        if let Some(code) = given_up {
            out.stage = Stage::RecoveryRequired;
            out.recovery = Some(Problem::new(code, message));
        }
        out.restart = Some(restart);
    }
    for name in rejected_outputs {
        let out = state
            .assignments
            .get(&name)
            .with_context(|| format!("--rejected {name}: no such assignment"))?;
        let record = rejection(
            &name,
            &rejected_project(&state, &out.desired.project),
            rejected_code,
            state.revision,
        );
        state.rejected_outputs.insert(name, record);
    }
    for name in reconfiguring_outputs.keys() {
        if !state.assignments.contains_key(name) {
            bail!("--reconfiguring {name}: no such assignment");
        }
    }
    let reconfiguring_outputs = RECONFIGURING.get_or_init(|| reconfiguring_outputs);
    let shared: Shared = Arc::new(Mutex::new(state));
    if let Some((output, secs)) = external_change {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(secs));
            let mut state = shared.lock().expect("state lock");
            if let Some(key) = state
                .assignments
                .get(&output)
                .map(|out| key_of(&out.desired.project))
            {
                state.wallpapers.entry(key).or_default().volume = Some(77);
            }
            state.revision += 1;
            broadcast_status(&mut state);
            eprintln!("fake manager: {output} changed elsewhere (volume 77 %)");
        });
    }

    if let Some(dir) = socket.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let _ = std::fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("binding {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    for output in reconfiguring_outputs.values() {
        if let Some(period) = output.period {
            let shared = Arc::clone(&shared);
            thread::spawn(move || {
                loop {
                    thread::sleep(period);
                    // Serialize the toggle and its published snapshot with other status reads.
                    let mut state = shared.lock().expect("fake manager state lock poisoned");
                    output.active.fetch_xor(true, Ordering::Relaxed);
                    broadcast_status(&mut state);
                }
            });
        }
    }
    eprintln!(
        "fake manager listening on {} ({} capabilities, {} projects)",
        socket.display(),
        wlr_gui::link::REQUIRED_CAPABILITIES.len(),
        projects.len()
    );
    for stream in listener.incoming() {
        let stream = stream?;
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            if let Err(error) = serve(stream, &shared, reply_delay) {
                eprintln!("connection: {error:#}");
            }
        });
    }
    Ok(())
}

fn default_projects(count: usize) -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let workshop = Path::new(&home).join(".local/share/Steam/steamapps/workshop/content/431960");
    let Ok(read) = std::fs::read_dir(workshop) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = read
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| {
            read_project(dir)
                .is_ok_and(|meta| matches!(meta.kind, ProjectType::Scene | ProjectType::Video))
        })
        .collect();
    dirs.sort();
    dirs.truncate(count);
    dirs
}

fn output(
    name: &str,
    description: &str,
    (x, y, width, height): (i32, i32, u32, u32),
    (pw, ph): (u32, u32),
    scale: f64,
    refresh_mhz: u32,
) -> OutputInfo {
    OutputInfo {
        name: name.into(),
        description: Some(description.into()),
        make: None,
        model: None,
        logical: Some(LogicalGeometry {
            x,
            y,
            width,
            height,
        }),
        physical: Some(PhysicalSize {
            width: pw,
            height: ph,
        }),
        scale,
        refresh_mhz: Some(refresh_mhz),
        transform: Transform::Normal,
    }
}

/// What `--analysis` makes the stand-in report about sound analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Analysis {
    /// Scene and Web `active`, Video `not-needed` (the manager's static check).
    ByKind,
    /// Every running wallpaper `active`.
    Active,
    /// Every assignment starts with `audio.analysis: false`.
    Off,
    /// No wallpaper reads the spectrum: `not-needed`, `audio_reactive: unsupported`.
    NotNeeded,
    /// The output monitor cannot be read.
    Unavailable,
}

static ANALYSIS: OnceLock<Analysis> = OnceLock::new();

fn analysis_mode() -> Analysis {
    ANALYSIS.get().copied().unwrap_or(Analysis::ByKind)
}

/// `inspect` with `audio_reactive` as `--analysis not-needed` wants it.
fn with_audio_reactive(mut inspect: Inspect) -> Inspect {
    if analysis_mode() == Analysis::NotNeeded {
        inspect.capabilities.audio_reactive = Support::Unsupported {
            reason:
                "no image, effect or particle shader and no SceneScript reads the sound spectrum"
                    .into(),
        };
    }
    inspect
}

/// The analysis state a display process of `out` would report: none without
/// a process, `off` when its wallpaper's sound switched analysis off.
fn analysis_of(state: &State, out: &OutputState) -> Option<AnalysisState> {
    if !matches!(
        out.stage,
        Stage::Prepared | Stage::Activating | Stage::Active
    ) {
        return None;
    }
    if !audio_of(state, &key_of(&out.desired.project)).analysis_or_default() {
        return Some(AnalysisState::Off);
    }
    Some(match analysis_mode() {
        Analysis::Active => AnalysisState::Active,
        Analysis::NotNeeded => AnalysisState::NotNeeded,
        Analysis::Unavailable => AnalysisState::Unavailable {
            code: wlr_control::protocol::AnalysisUnavailableCode::BackendUnavailable,
            reason: "the monitor of the default output cannot be opened: Connection refused (no PulseAudio server)".into(),
        },
        Analysis::ByKind | Analysis::Off => {
            let video = read_project(&out.desired.project)
                .is_ok_and(|meta| matches!(meta.kind, ProjectType::Video));
            if video {
                AnalysisState::NotNeeded
            } else {
                AnalysisState::Active
            }
        }
    })
}

/// The status with `audio.analysis_state` of the outputs and the sound of
/// each assigned wallpaper.
fn status(state: &State) -> Status {
    let mut status = rejected_status(state);
    for output in &mut status.outputs {
        output.audio = state
            .assignments
            .get(&output.name)
            .and_then(|out| analysis_of(state, out))
            .map(AudioStatus::analysis);
    }
    status.wallpapers = wallpaper_keys(state)
        .into_iter()
        .map(|key| {
            let audio = state
                .wallpapers
                .get(&key)
                .cloned()
                .unwrap_or_default()
                .canonical();
            let sound = sound_of(state, &key, &audio);
            WallpaperStatus {
                name: state.folders.name_of(&Assignment::new("", key.clone())),
                key,
                audio,
                sound,
            }
        })
        .collect();
    status
}

/// The keys of assigned wallpapers and remembered sound, in key order.
fn wallpaper_keys(state: &State) -> Vec<PathBuf> {
    let keys: std::collections::BTreeSet<PathBuf> = state
        .assignments
        .values()
        .map(|out| key_of(&out.desired.project))
        .chain(state.wallpapers.keys().cloned())
        .collect();
    keys.into_iter().collect()
}

/// The audio record of `key` (defaults when none is saved).
fn audio_of(state: &State, key: &Path) -> WallpaperAudio {
    state.wallpapers.get(key).cloned().unwrap_or_default()
}

fn save_audio(state: &mut State, key: PathBuf, audio: WallpaperAudio) {
    let audio = audio.canonical();
    if audio == WallpaperAudio::default() {
        state.wallpapers.remove(&key);
    } else {
        state.wallpapers.insert(key, audio);
    }
}

/// Playback of a wallpaper that an active monitor shows; `--sound` decides
/// its state.
fn sound_of(state: &State, key: &Path, audio: &WallpaperAudio) -> Option<SoundStatus> {
    let playing = state.assignments.values().any(|out| {
        out.enabled && out.stage == Stage::Active && key_of(&out.desired.project) == key
    });
    if !playing {
        return None;
    }
    let audible = audio.volume.unwrap_or(0) > 0 && !audio.mute.unwrap_or(false);
    let (playback, reason, attempts) = match state.sound {
        Some(SoundFlag::Degraded) => (
            AudioState::Degraded,
            Some("underrun on the playback stream".to_owned()),
            Some(2),
        ),
        Some(SoundFlag::Disabled) => (
            AudioState::Disabled,
            Some("the sound server closed the stream (fake failure)".to_owned()),
            Some(3),
        ),
        Some(SoundFlag::MutedByOtherApp) | None => (AudioState::Ok, None, None),
    };
    // Automute silences only audible wallpapers.
    let muted = audible && state.sound == Some(SoundFlag::MutedByOtherApp);
    Some(SoundStatus {
        state: playback,
        reason,
        since_ms: (playback != AudioState::Ok).then_some(4_000),
        attempts,
        mute_reason: muted.then_some(AudioMuteReason::MutedByOtherApp),
    })
}

/// The project the rejected assignment pretends to have been: one another
/// output shows (so the window finds its title), else a neighbour folder.
fn rejected_project(state: &State, project: &Path) -> PathBuf {
    state
        .assignments
        .values()
        .map(|out| &out.desired.project)
        .find(|other| other.as_path() != project)
        .cloned()
        .unwrap_or_else(|| project.with_file_name("3141592653"))
}

/// A `last_rejected` record of `output` as the manager writes it.
fn rejection(
    output: &str,
    project: &Path,
    code: RejectedCode,
    revision: u64,
) -> RejectedAssignment {
    let message = format!(
        "the display process of project {} exited before its first frame: scene shader 'effects/waterripple' did not link (fake failure)",
        project.display()
    );
    RejectedAssignment {
        target: Target::Output(output.to_owned()),
        project: project.display().to_string(),
        preset: None,
        code,
        message,
        revision,
        since_ms: 0,
    }
}

/// The bare status with the `last_rejected` records of the outputs.
fn rejected_status(state: &State) -> Status {
    let mut status = bare_status(state);
    for output in &mut status.outputs {
        output.last_rejected = state.rejected_outputs.get(&output.name).cloned();
    }
    status
}

fn bare_status(state: &State) -> Status {
    // Every monitor seen, then assigned outputs never seen (by name).
    let mut names: Vec<String> = state.seen.iter().map(|o| o.name.clone()).collect();
    for name in state.assignments.keys() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    Status {
        revision: state.revision,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: DesktopPolicyStatus {
            mode: state.desktop,
        },
        settings: state.manager.clone(),
        outputs: names
            .iter()
            .map(|name| {
                let info = state.seen.iter().find(|o| &o.name == name);
                let connected = state.outputs.iter().any(|o| &o.name == name);
                let mut status = OutputStatus {
                    name: name.clone(),
                    connected,
                    make: info.and_then(|i| i.make.clone()),
                    model: info.and_then(|i| i.model.clone()),
                    description: info.and_then(|i| i.description.clone()),
                    physical: info.and_then(|i| i.physical),
                    refresh_mhz: info.and_then(|i| i.refresh_mhz),
                    stage: Stage::Stopped,
                    ..OutputStatus::default()
                };
                if let Some((wallpaper, why)) = state.absent.get(name).cloned() {
                    (status.wallpaper, status.absent) = (Some(wallpaper), Some(why));
                }
                let Some(out) = state.assignments.get(name) else {
                    return status;
                };
                let shown = || state.folders.name_of(&out.desired);
                status.wallpaper = status.wallpaper.or_else(shown);
                status.stage = out.stage;
                status.transition = RECONFIGURING
                    .get()
                    .and_then(|outputs| outputs.get(name))
                    .filter(|output| output.active.load(Ordering::Relaxed))
                    .map(|_| Transition::Reconfiguring);
                status.enabled = out.enabled;
                status.paused = PauseState {
                    manual: out.paused,
                    automatic: false,
                };
                status.confirmed = out.confirmed.clone();
                status.desired = Some(out.desired.clone());
                status.last_failure = out.failure.clone();
                status.recovery = out.recovery.clone();
                status.generation = out.generation;
                // Like the manager: no power effect without a presenting process.
                status.power = matches!(
                    out.stage,
                    Stage::Prepared | Stage::Activating | Stage::Active
                )
                .then(|| power_state(name, out));
                // What a worker would report: the refresh of the output divided
                // as the engine does (no fact for idle outputs).
                status.applied_hz = applied_hz(state, name, out);
                status.applied_interval_ms = status.applied_hz.map(|hz| 1000.0 / hz);
                status.frames = status
                    .applied_hz
                    .filter(|_| connected)
                    .map(|hz| frames(hz, out.paused));
                // As a worker reports it once on screen (--desktop).
                status.desktop = state.desktop_profiles.get(name).cloned();
                status.page = state.pages.get(name).cloned();
                status.process = process_of(state, name);
                if let (Some(process), Some(restart)) = (&mut status.process, out.restart) {
                    process.restart = Some(ProcessRestart {
                        state: restart,
                        project: out.desired.project.display().to_string(),
                        failures: 1,
                        limit: 5,
                        window_failures: 1,
                        window_limit: 10,
                        retry_delay_ms: (restart == RestartState::Waiting).then_some(4000),
                        reason: out.failure.clone(),
                    });
                }
                status
            })
            .collect(),
        wallpapers: Vec::new(),
        config: None,
        installation: Default::default(),
        diagnostics: None,
    }
}

/// The common settings for assignments that can share a process.
fn recipe(assignment: &Assignment) -> Assignment {
    let mut recipe = assignment.clone();
    recipe.output = String::new();
    recipe.fps = None;
    recipe.fps_mode = wlr_control::protocol::FpsMode::Cap;
    recipe.divisor = None;
    let mut recipe = recipe.canonical();
    // Power policies are per output too.
    recipe.power = None;
    // Admission already checked that the wallpaper receives no pointer input.
    recipe.pointer = None;
    recipe
}

/// Why `assignment` never shares a process, before any comparison.
fn never_shares(state: &State, assignment: &Assignment) -> Option<SeparateReason> {
    if !state.manager.shared_processes_or_default() {
        return Some(SeparateReason::Disabled);
    }
    let kind = read_project(&assignment.project).ok().map(|meta| meta.kind);
    if kind == Some(ProjectType::Web) || assignment.web.is_some() {
        return Some(SeparateReason::UnsupportedKind);
    }
    if state.manager.pointer_or_default()
        && assignment.pointer_or_default()
        && matches!(kind, Some(ProjectType::Scene | ProjectType::Preset))
    {
        return Some(SeparateReason::Pointer);
    }
    None
}

/// Plans the processes of the outputs a command touched: equal recipes among
/// them share one process (at most four; more are split evenly), the rest
/// run alone. Untouched outputs keep their process.
fn plan_processes(state: &mut State, touched: &[String]) {
    for name in touched {
        state.process.remove(name);
    }
    let mut groups: Vec<(Assignment, Vec<String>)> = Vec::new();
    for name in touched {
        let Some(out) = state.assignments.get(name) else {
            continue;
        };
        let live = out.enabled && state.outputs.iter().any(|o| &o.name == name);
        if !live {
            continue;
        }
        if never_shares(state, &out.desired).is_some() {
            state.process.insert(name.clone(), format!("output:{name}"));
            continue;
        }
        let key = recipe(&out.desired);
        match groups.iter_mut().find(|(r, _)| *r == key) {
            Some((_, members)) => members.push(name.clone()),
            None => groups.push((key, vec![name.clone()])),
        }
    }
    for (_, members) in groups {
        if members.len() == 1 {
            state
                .process
                .insert(members[0].clone(), format!("output:{}", members[0]));
            continue;
        }
        // Even parts of at most four: 5 → 3 + 2.
        let parts = members.len().div_ceil(4);
        let size = members.len().div_ceil(parts);
        for chunk in members.chunks(size) {
            if chunk.len() == 1 {
                state
                    .process
                    .insert(chunk[0].clone(), format!("output:{}", chunk[0]));
                continue;
            }
            let id = format!("shared:{}", state.next_process);
            state.next_process += 1;
            for name in chunk {
                state.process.insert(name.clone(), id.clone());
            }
        }
    }
}

/// `process` of `name` in the status: absent without a planned process.
fn process_of(state: &State, name: &str) -> Option<ProcessStatus> {
    let id = state.process.get(name)?;
    let out = state.assignments.get(name)?;
    if !out.enabled || !state.outputs.iter().any(|o| o.name == name) {
        return None;
    }
    let peers: Vec<String> = state
        .process
        .iter()
        .filter(|(other, other_id)| other.as_str() != name && *other_id == id)
        .map(|(other, _)| other.clone())
        .collect();
    if !peers.is_empty() {
        return Some(ProcessStatus {
            kind: ProcessKind::Shared,
            id: ProcessId(id.clone()),
            peers,
            reason: None,
            restart: None,
        });
    }
    let reason = never_shares(state, &out.desired).unwrap_or_else(|| {
        let same_wallpaper = state.assignments.iter().any(|(other, o)| {
            other != name
                && o.desired.project == out.desired.project
                && o.desired.preset == out.desired.preset
                && recipe(&o.desired) != recipe(&out.desired)
        });
        if same_wallpaper {
            SeparateReason::RecipeDiffers
        } else {
            SeparateReason::Alone
        }
    });
    Some(ProcessStatus {
        kind: ProcessKind::Separate,
        id: ProcessId(id.clone()),
        peers: Vec::new(),
        reason: Some(reason),
        restart: None,
    })
}

/// HDMI-A-1 pretends to be covered by windows, to show a reduced output.
fn applied_hz(state: &State, name: &str, out: &OutputState) -> Option<f64> {
    if out.stage != Stage::Active {
        return None;
    }
    let mhz = state.outputs.iter().find(|o| o.name == name)?.refresh_mhz?;
    let n = match out.desired.fps_mode {
        wlr_control::protocol::FpsMode::RefreshDivisor => {
            u32::from(out.desired.divisor.unwrap_or(1))
        }
        wlr_control::protocol::FpsMode::Cap => {
            // The exact average of a cap (decision `power/cap-exact-average`).
            return Some(wlr_control::fps::cap_rate(
                mhz,
                out.desired.fps.unwrap_or(Assignment::DEFAULT_FPS),
            ));
        }
    };
    Some(f64::from(mhz) / 1000.0 / f64::from(n))
}

/// What a worker would measure on a connected output (decision
/// `protocol/status-frame-stats`): a hair under the applied rate, shown
/// frames by `wp_presentation`, none replaced; nothing while paused.
fn frames(applied_hz: f64, paused: bool) -> FrameStats {
    let fps = if paused {
        0.0
    } else {
        ((applied_hz - 0.1).max(0.0) * 10.0).round() / 10.0
    };
    FrameStats {
        fps,
        discarded_fps: Some(0.0),
        source: FrameSource::Presentation,
    }
}

fn power_state(name: &str, out: &OutputState) -> PowerState {
    if out.paused || out.stage != Stage::Active {
        return PowerState {
            effect: if out.paused {
                PowerEffect::Pause
            } else {
                PowerEffect::Run
            },
            cap: None,
            reasons: if out.paused {
                vec!["manual".into()]
            } else {
                Vec::new()
            },
            summary: if out.paused {
                "paused: manual".into()
            } else {
                "running".into()
            },
        };
    }
    if name == "HDMI-A-1" {
        return PowerState {
            effect: PowerEffect::Cap,
            cap: Some(15),
            reasons: vec!["occluded".into()],
            summary: "reduced: occluded".into(),
        };
    }
    PowerState {
        effect: PowerEffect::Run,
        cap: None,
        reasons: Vec::new(),
        summary: "running".into(),
    }
}

fn broadcast(state: &mut State, event: &dyn Fn(u64) -> Event) {
    state.seq += 1;
    let event = event(state.seq);
    state
        .subscribers
        .retain(|tx| tx.send(event.clone()).is_ok());
}

fn broadcast_status(state: &mut State) {
    let snapshot = status(state);
    broadcast(state, &|seq| Event::StatusChanged {
        seq,
        status: snapshot.clone(),
    });
}

fn subscribe(state: &mut State) -> (Event, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    state.subscribers.push(tx);
    state.seq += 1;
    let snapshot = Event::Snapshot {
        seq: state.seq,
        status: status(state),
    };
    (snapshot, rx)
}

fn error(code: ErrorCode, message: &str) -> ErrorBody {
    ErrorBody::new(code, message)
}

fn serve(stream: UnixStream, shared: &Shared, reply_delay: Duration) -> anyhow::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = FrameReader::new(stream);
    let Some(ClientFrame::Hello(hello)) = reader.read::<ClientFrame>()? else {
        bail!("expected hello");
    };
    // Like the manager: only its own protocol; another version is refused with the
    // supported range and nothing runs.
    let version = wlr_control::protocol::PROTOCOL_VERSION;
    if hello.contract != wlr_control::protocol::Contract::PROTOCOL {
        let mut body = error(
            ErrorCode::UnsupportedProtocol,
            &format!("{} is not supported", hello.contract),
        );
        body.supported = Some(wlr_control::protocol::ProtocolRange {
            min: version,
            max: version,
        });
        write_frame(
            &mut writer,
            &ServerFrame::Error {
                id: None,
                error: body,
            },
        )?;
        return Ok(());
    }
    write_frame(
        &mut writer,
        &ServerFrame::Hello(ServerHello {
            contract: wlr_control::protocol::Contract::PROTOCOL,
            server: "fake-manager/0.3 (wlr-gui example)".into(),
            capabilities: wlr_gui::link::REQUIRED_CAPABILITIES.to_vec(),
        }),
    )?;
    let Some(frame) = reader.read::<ClientFrame>()? else {
        return Ok(()); // handshake-only connection
    };
    let ClientFrame::Request { id, request } = frame else {
        bail!("expected a request");
    };
    let reply = |writer: &mut UnixStream, result: Result<Reply, ErrorBody>| -> io::Result<()> {
        let frame = match result {
            Ok(reply) => ServerFrame::Result { id, reply },
            Err(error) => ServerFrame::Error {
                id: Some(id),
                error,
            },
        };
        write_frame(writer, &frame).map_err(io::Error::other)
    };

    match request {
        Request::Status {} => {
            let snapshot = status(&shared.lock().expect("state lock"));
            reply(&mut writer, Ok(Reply::Status(snapshot)))?;
        }
        Request::ListOutputs {} => {
            let outputs = shared.lock().expect("state lock").outputs.clone();
            reply(&mut writer, Ok(Reply::Outputs { outputs }))?;
        }
        Request::Inspect {
            project, output, ..
        } => {
            thread::sleep(Duration::from_millis(120));
            let assignment = output.and_then(|output| {
                let state = shared.lock().expect("state lock");
                state
                    .assignments
                    .get(&output)
                    .map(|out| out.desired.clone())
            });
            let result = match (project, assignment) {
                (Some(project), _) => inspect(&project),
                (None, Some(assignment)) => inspect(&assignment.project).map(|mut inspect| {
                    for schema in &mut inspect.properties {
                        if let Some(value) = assignment.properties.get(&schema.name) {
                            schema.value = Some(value.clone());
                            schema.source = Some(wlr_control::protocol::ValueSource::User);
                        }
                    }
                    inspect.preset = assignment.preset;
                    inspect
                }),
                (None, None) => Err(error(ErrorCode::UnknownOutput, "no such output")),
            };
            reply(
                &mut writer,
                result.map(with_audio_reactive).map(Reply::Inspect),
            )?;
        }
        Request::Subscribe { .. } => {
            let (snapshot, rx) = subscribe(&mut shared.lock().expect("state lock"));
            write_frame(&mut writer, &ServerFrame::Event(snapshot))?;
            for event in rx {
                if write_frame(&mut writer, &ServerFrame::Event(event)).is_err() {
                    break;
                }
            }
        }
        Request::SetSettings { manager } => {
            if !offer_accepted(&mut reader, &mut writer, id)? {
                return Ok(());
            }
            let (revision, moved, response) = {
                let mut state = shared.lock().expect("state lock");
                let moved = set_manager(&mut state, manager);
                state.revision += 1;
                let (moved, response) = finish_change(&mut state, moved, |_, snapshot| {
                    reply(&mut writer, Ok(Reply::Status(snapshot)))
                });
                (state.revision, moved, response)
            };
            if !moved.is_empty() {
                let shared = Arc::clone(shared);
                thread::spawn(move || advance(&shared, &moved, revision));
            }
            response?;
        }
        request @ (Request::Pause { .. }
        | Request::Resume { .. }
        | Request::DesktopPolicy { .. }) => {
            let snapshot = {
                let mut state = shared.lock().expect("state lock");
                match &request {
                    Request::Pause { outputs } | Request::Resume { outputs } => {
                        let pause = matches!(request, Request::Pause { .. });
                        for (name, out) in &mut state.assignments {
                            if outputs.as_ref().is_none_or(|set| set.contains(name)) {
                                out.paused = pause;
                            }
                        }
                    }
                    Request::DesktopPolicy { mode } => state.desktop = *mode,
                    _ => {}
                }
                broadcast_status(&mut state);
                status(&state)
            };
            reply(&mut writer, Ok(Reply::Status(snapshot)))?;
        }
        Request::SetProperty {
            outputs,
            values,
            mode,
        } => {
            if mode == wlr_control::protocol::ApplyMode::Commit
                && !offer_accepted(&mut reader, &mut writer, id)?
            {
                return Ok(());
            }
            let mut state = shared.lock().expect("state lock");
            state.revision += 1;
            let revision = state.revision;
            let preview = mode == wlr_control::protocol::ApplyMode::Preview;
            for output in outputs.as_slice() {
                if !preview && let Some(out) = state.assignments.get_mut(output) {
                    out.desired.properties.extend(values.clone());
                }
                for (name, value) in &values {
                    let target = Target::Output(output.clone());
                    let (name, value) = (name.clone(), value.clone());
                    broadcast(&mut state, &|_| Event::PropertyApplied {
                        target: target.clone(),
                        revision,
                        name: name.clone(),
                        value: Some(value.clone()),
                        preview,
                        outcome: LiveOutcome::Applied { note: None },
                    });
                }
            }
            if !preview {
                broadcast_status(&mut state);
            }
            let revisions = values.keys().map(|name| (name.clone(), revision)).collect();
            drop(state);
            reply(
                &mut writer,
                Ok(Reply::Property {
                    outcome: PropertyOutcome::Applied,
                    revisions,
                }),
            )?;
        }
        // Drops the user values (all, or `names`) like the manager; an empty
        // `names` is refused `invalid-request`.
        Request::ResetProperties { outputs, names } => {
            if names.as_ref().is_some_and(Vec::is_empty) {
                reply(
                    &mut writer,
                    Err(error(ErrorCode::InvalidRequest, "names must not be empty")),
                )?;
                return Ok(());
            }
            if !offer_accepted(&mut reader, &mut writer, id)? {
                return Ok(());
            }
            let mut state = shared.lock().expect("state lock");
            let mut changed = false;
            for output in outputs.as_slice() {
                if let Some(out) = state.assignments.get_mut(output) {
                    let before = out.desired.properties.len();
                    match &names {
                        None => out.desired.properties.clear(),
                        Some(names) => out.desired.properties.retain(|k, _| !names.contains(k)),
                    }
                    changed |= out.desired.properties.len() != before;
                }
            }
            if changed {
                state.revision += 1;
                broadcast_status(&mut state);
            }
            drop(state);
            reply(
                &mut writer,
                Ok(Reply::Property {
                    outcome: PropertyOutcome::Applied,
                    revisions: BTreeMap::new(),
                }),
            )?;
        }
        Request::SelectPreset {
            mode,
            outputs,
            preset,
        } => {
            if mode == wlr_control::protocol::ApplyMode::Commit
                && !offer_accepted(&mut reader, &mut writer, id)?
            {
                return Ok(());
            }
            {
                let mut state = shared.lock().expect("state lock");
                for output in outputs.as_slice() {
                    if let Some(out) = state.assignments.get_mut(output) {
                        out.desired.preset.clone_from(&preset);
                        out.desired.properties.clear();
                    }
                }
                broadcast_status(&mut state);
            }
            reply(
                &mut writer,
                Ok(Reply::Property {
                    outcome: PropertyOutcome::Reprepared,
                    revisions: BTreeMap::new(),
                }),
            )?;
        }
        Request::SetWallpaperAudio {
            wallpaper,
            audio,
            expected_audio,
        } => {
            let key = key_of(&wallpaper);
            let refusal = {
                let state = shared.lock().expect("state lock");
                let current = audio_of(&state, &key).canonical();
                if !wallpaper_keys(&state).contains(&key) {
                    Some(error(
                        ErrorCode::InvalidRequest,
                        &format!(
                            "wallpaper {} has no assignment and no remembered record",
                            wallpaper.display()
                        ),
                    ))
                } else if expected_audio.is_some_and(|expected| expected.canonical() != current) {
                    let mut body = error(
                        ErrorCode::Conflict,
                        "the wallpaper's sound changed since the client read it",
                    );
                    body.audio = Some(Box::new(current));
                    Some(body)
                } else {
                    None
                }
            };
            if let Some(refusal) = refusal {
                reply(&mut writer, Err(refusal))?;
                return Ok(());
            }
            if !offer_accepted(&mut reader, &mut writer, id)? {
                return Ok(());
            }
            let mut state = shared.lock().expect("state lock");
            let before = audio_of(&state, &key);
            let audio = audio.canonical();
            save_audio(&mut state, key.clone(), audio.clone());
            state.revision += 1;
            let revision = state.revision;
            let outputs = sounding(&state, &key);
            broadcast_status(&mut state);
            let applied = if outputs.is_empty() {
                WallpaperAudioApplied::Stored
            } else {
                WallpaperAudioApplied::Transaction
            };
            reply(
                &mut writer,
                Ok(Reply::WallpaperAudio {
                    revision,
                    applied,
                    outputs: outputs.clone(),
                    status: status(&state),
                }),
            )?;
            commit_sound(&mut state, &before, &audio, revision, &outputs);
        }
        Request::Change(change) => {
            // Refused before the offer; made again after it, as another client
            // may have been faster.
            let planned = {
                let state = shared.lock().expect("state lock");
                match &state.refuse {
                    Some((code, message)) => Err(error(*code, message)),
                    None => plan_change(&state, &change).map(drop),
                }
            };
            if let Err(refusal) = planned {
                reply(&mut writer, Err(refusal))?;
                return Ok(());
            }
            if !offer_accepted(&mut reader, &mut writer, id)? {
                return Ok(());
            }
            let (revision, started, response) = {
                let mut state = shared.lock().expect("state lock");
                let plan = match plan_change(&state, &change) {
                    Ok(plan) => plan,
                    Err(refusal) => {
                        reply(&mut writer, Err(refusal))?;
                        return Ok(());
                    }
                };
                let (started, response) = accept_change(&mut state, &change, plan, |result| {
                    reply(&mut writer, Ok(result))
                });
                (state.revision, started, response)
            };
            if !started.is_empty() {
                let shared = Arc::clone(shared);
                thread::spawn(move || advance(&shared, &started, revision));
            }
            response?;
        }
        Request::PreviewProperties { outputs, values } => {
            let mut state = shared.lock().expect("state lock");
            let revision = state.revision;
            for output in outputs.as_slice() {
                for (name, value) in &values {
                    broadcast(&mut state, &|_| Event::PropertyApplied {
                        target: Target::Output(output.clone()),
                        revision,
                        name: name.clone(),
                        value: Some(value.clone()),
                        preview: true,
                        outcome: LiveOutcome::Applied { note: None },
                    });
                }
            }
            drop(state);
            reply(
                &mut writer,
                Ok(Reply::Property {
                    outcome: PropertyOutcome::Applied,
                    revisions: BTreeMap::new(),
                }),
            )?;
        }
        Request::RevertPreview { .. } => {
            reply(
                &mut writer,
                Ok(Reply::Property {
                    outcome: PropertyOutcome::Applied,
                    revisions: BTreeMap::new(),
                }),
            )?;
        }
        request => {
            // Offer/accept commands.
            let prechecked = precheck(&shared.lock().expect("state lock"), &request);
            if prechecked.is_ok() && !offer_accepted(&mut reader, &mut writer, id)? {
                return Ok(());
            }
            if !reply_delay.is_zero()
                && matches!(
                    &request,
                    Request::ForgetOutput { .. }
                        | Request::RemoveAssignment { .. }
                        | Request::Stop { .. }
                        | Request::Start { .. }
                )
            {
                thread::sleep(reply_delay);
            }
            if let Err(refusal) = prechecked {
                reply(&mut writer, Err(refusal))?;
                return Ok(());
            }
            let (revision, started, response) = {
                let mut state = shared.lock().expect("state lock");
                let (started, response) = accept_assignment_change(&mut state, request, |result| {
                    reply(&mut writer, Ok(result))
                });
                (state.revision, started, response)
            };
            if !started.is_empty() {
                let shared = Arc::clone(shared);
                thread::spawn(move || advance(&shared, &started, revision));
            }
            response?;
        }
    }
    Ok(())
}

/// Takes the service's own settings and returns the outputs that move to
/// another process: each owes a terminal `transaction`, sent once its new
/// process shows.
fn set_manager(state: &mut State, manager: ManagerSettings) -> Vec<String> {
    let topology_changed = state.manager.shared_processes_or_default()
        != manager.shared_processes_or_default()
        || state.manager.pointer_or_default() != manager.pointer_or_default();
    state.manager = manager;
    if !topology_changed {
        return Vec::new();
    }
    let before = state.process.clone();
    let everyone: Vec<String> = state.assignments.keys().cloned().collect();
    plan_processes(state, &everyone);
    everyone
        .into_iter()
        .filter(|name| before.get(name) != state.process.get(name))
        .filter(|name| state.process.contains_key(name))
        .collect()
}

/// Enabled connected monitors that show the wallpaper `key`.
fn sounding(state: &State, key: &Path) -> Vec<String> {
    let shows = |(name, out): &(&String, &OutputState)| {
        out.enabled
            && key_of(&out.desired.project) == key
            && state.outputs.iter().any(|o| &o.name == *name)
    };
    let outputs = state.assignments.iter().filter(shows);
    outputs.map(|(name, _)| name.clone()).collect()
}

/// The end of a change of sound on `outputs`. Like the manager: a volume
/// between two nonzero values and mute change live, anything else rebuilds
/// the sound.
fn commit_sound(
    state: &mut State,
    before: &WallpaperAudio,
    audio: &WallpaperAudio,
    revision: u64,
    outputs: &[String],
) {
    let volume = |a: &WallpaperAudio| a.volume.unwrap_or(0);
    let same_route = before.sink == audio.sink
        && before.analysis_or_default() == audio.analysis_or_default()
        && before.source == audio.source;
    let live = same_route && ((volume(before) > 0) == (volume(audio) > 0));
    for output in outputs {
        broadcast(state, &|_| Event::Transaction {
            output: output.clone(),
            phase: TransactionPhase::Committed,
            revision,
            message: None,
            code: None,
            applied: Some(if live {
                wlr_control::protocol::Applied::Live
            } else {
                wlr_control::protocol::Applied::FirstFrame
            }),
        });
    }
}

/// What the settings decide now.
fn held(state: &State) -> Held {
    let assignments = state.assignments.iter();
    Held {
        assignments: assignments
            .map(|(name, out)| (name.clone(), out.desired.clone()))
            .collect(),
        sound: state.wallpapers.clone(),
        manager: state.manager.clone(),
        desktop: state.desktop,
    }
}

fn absent(why: &Absent) -> AbsentWallpaper {
    let of = |code, base: Option<String>, reason: Option<&String>| AbsentWallpaper {
        code,
        base,
        reason: reason.cloned(),
    };
    match why {
        Absent::NotFound => of(AbsentCode::NotFound, None, None),
        Absent::BaseNotFound(base) => of(AbsentCode::BaseNotFound, Some(base.to_string()), None),
        Absent::Unsupported(reason) => of(AbsentCode::Unsupported, None, Some(reason)),
        Absent::Broken(reason) => of(AbsentCode::Broken, None, Some(reason)),
    }
}

fn plan_change(state: &State, change: &SettingsChange) -> Result<Plan, ErrorBody> {
    change::plan(
        change,
        &state.saved,
        &held(state),
        &state.folders,
        &state.seen,
        &state.outputs,
    )
}

/// Whether both assignments show the same: a path may lead there in two ways,
/// and a page has options or not.
fn shows_the_same(a: &Assignment, b: &Assignment) -> bool {
    let plain = |assignment: &Assignment| {
        let mut plain = assignment.clone().canonical();
        plain.project = key_of(&plain.project);
        plain.preset = plain.preset.as_deref().map(key_of);
        plain.web.get_or_insert_default();
        plain.dependencies.clear();
        plain.assets = None;
        plain
    };
    plain(a) == plain(b)
}

/// Does what `plan` says. Returns the outputs owed a first frame.
fn accept_change(
    state: &mut State,
    change: &SettingsChange,
    plan: Plan,
    respond: impl FnOnce(Reply) -> io::Result<()>,
) -> (Vec<String>, io::Result<()>) {
    let chosen: Vec<&str> = change.wallpaper_chosen_for().collect();
    let mut started = Vec::new();
    for (name, planned) in plan.resolved.monitors {
        state.absent.remove(&name);
        let assignment = match planned {
            Planned::Show { assignment, .. } => *assignment,
            Planned::Nothing => {
                state.assignments.remove(&name);
                state.process.remove(&name);
                continue;
            }
            // What was there stays.
            Planned::Absent { wallpaper, why } => {
                state
                    .absent
                    .insert(name, (wallpaper.to_string(), absent(&why)));
                continue;
            }
        };
        let chosen = chosen.contains(&name.as_str());
        match state.assignments.get_mut(&name) {
            Some(out) if !chosen && shows_the_same(&out.desired, &assignment) => {}
            // Settings alone do not start a stopped monitor.
            Some(out) if !chosen && !out.enabled => out.desired = assignment,
            _ => {
                show(state, assignment);
                started.push(name);
            }
        }
    }
    let mut sound = Vec::new();
    for (key, sounds) in plan.resolved.sound {
        let audio = sounds.audio.canonical();
        let before = audio_of(state, &key).canonical();
        if before != audio {
            save_audio(state, key.clone(), audio.clone());
            let mut outputs = sounding(state, &key);
            outputs.retain(|name| !started.contains(name));
            sound.push((before, audio, outputs));
        }
    }
    state.desktop = plan.resolved.automatic;
    settle(state, &started);
    for name in set_manager(state, plan.resolved.manager) {
        if !started.contains(&name) {
            started.push(name);
        }
    }
    state.saved = Saved::new(plan.text, held(state));
    state.revision += 1;
    let revision = state.revision;
    let mut outputs = started.clone();
    outputs.extend(sound.iter().flat_map(|(_, _, names)| names.clone()));
    outputs.sort();
    outputs.dedup();
    let without_effect = plan.without_effect;
    let done = finish_change(state, started, |revision, status| {
        respond(Reply::Changed {
            revision,
            outputs,
            without_effect,
            status,
        })
    });
    for (before, audio, names) in sound {
        commit_sound(state, &before, &audio, revision, &names);
    }
    done
}

fn offer_accepted(
    reader: &mut FrameReader<UnixStream>,
    writer: &mut UnixStream,
    id: u64,
) -> anyhow::Result<bool> {
    let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
    write_frame(
        writer,
        &ServerFrame::Offer {
            id,
            offer: Offer {
                token,
                meaning: "accept pending intent; not a readiness or active acknowledgement".into(),
            },
        },
    )?;
    match reader.read::<ClientFrame>() {
        Ok(Some(ClientFrame::Accept {
            id: accepted,
            token: t,
        })) if accepted == id && t == token => Ok(true),
        _ => {
            let _ = write_frame(
                writer,
                &ServerFrame::Error {
                    id: Some(id),
                    error: error(ErrorCode::NotAccepted, "offer was not accepted"),
                },
            );
            Ok(false)
        }
    }
}

fn precheck(state: &State, request: &Request) -> Result<(), ErrorBody> {
    if let Some((code, message)) = &state.refuse
        && matches!(
            request,
            Request::Apply { .. } | Request::SetAssignment { .. }
        )
    {
        return Err(error(*code, message));
    }
    precondition(state, request)?;
    let known = |output: &str| state.assignments.contains_key(output);
    let unknown = |set: &wlr_control::protocol::OutputSet| {
        set.as_slice().iter().find(|o| !known(o)).map(|o| {
            error(
                ErrorCode::UnknownOutput,
                &format!("no assignment for output {o}"),
            )
        })
    };
    match request {
        Request::SetAssignment {
            assignments,
            wallpapers,
            ..
        } => {
            assignments.iter().try_for_each(check_fit)?;
            assignments.iter().try_for_each(check_assignment)?;
            check_wallpaper_keys(state, assignments.iter(), wallpapers.keys())
        }
        Request::Apply { config, .. } => {
            config.assignments.iter().try_for_each(check_fit)?;
            config.assignments.iter().try_for_each(check_assignment)?;
            check_wallpaper_keys(state, config.assignments.iter(), config.wallpapers().keys())
        }
        Request::RemoveAssignment { outputs } => unknown(outputs).map_or(Ok(()), Err),
        Request::Start { outputs } | Request::Stop { outputs } | Request::Recover { outputs } => {
            outputs.as_ref().and_then(unknown).map_or(Ok(()), Err)
        }
        // Only disconnected monitors; one connected refuses the whole set.
        Request::ForgetOutput { outputs } => {
            match outputs
                .as_slice()
                .iter()
                .find(|o| state.outputs.iter().any(|c| &c.name == *o))
            {
                Some(o) => Err(error(
                    ErrorCode::OutputConnected,
                    &format!("output {o} is connected; only disconnected outputs can be forgotten"),
                )),
                None => Ok(()),
            }
        }
        Request::Quiesce {} => Ok(()),
        // Every other command, like a manager that does not know it.
        other => Err(error(
            ErrorCode::NotSupported,
            &format!("{} is not supported", other.kind()),
        )),
    }
}

/// Like the manager: every `wallpapers` key needs an assignment once the
/// command's assignments are in place, else `invalid-request`.
fn check_wallpaper_keys<'a>(
    state: &State,
    assignments: impl Iterator<Item = &'a Assignment>,
    keys: impl Iterator<Item = &'a PathBuf>,
) -> Result<(), ErrorBody> {
    let mut projects: BTreeMap<String, PathBuf> = state
        .assignments
        .iter()
        .map(|(name, out)| (name.clone(), out.desired.project.clone()))
        .collect();
    for assignment in assignments {
        projects.insert(assignment.output.clone(), assignment.project.clone());
    }
    let assigned: Vec<PathBuf> = projects.values().map(|p| key_of(p)).collect();
    match keys
        .into_iter()
        .find(|key| !assigned.contains(&key_of(key)))
    {
        Some(key) => Err(error(
            ErrorCode::InvalidRequest,
            &format!("wallpaper {} has no assignment", key.display()),
        )),
        None => Ok(()),
    }
}

/// `expected_assignment` against the output's assignment, both normalized
/// as the GUI writes them: another one is refused `conflict` with the
/// current one.
fn precondition(state: &State, request: &Request) -> Result<(), ErrorBody> {
    let Some(expected) = request.expected_assignment() else {
        return Ok(());
    };
    let normal = |a: Option<&Assignment>| {
        a.cloned().map(|mut a| {
            wlr_gui::assign::normalize(&mut a);
            serde_json::to_value(a).unwrap_or_default()
        })
    };
    for (output, expected) in expected {
        let current = state.assignments.get(output).map(|o| o.desired.clone());
        if normal(expected.as_ref()) == normal(current.as_ref()) {
            continue;
        }
        let mut body = error(
            ErrorCode::Conflict,
            "the assignment changed since the client read it",
        );
        body.assignment = current.map(Box::new);
        return Err(body);
    }
    Ok(())
}

/// The project check, then the manager's playback-rate rule: a rate other
/// than 1 for a wallpaper without speed control, or outside its range, is
/// refused `invalid-request` without clamping (docs/behavior/control.md).
fn check_assignment(assignment: &Assignment) -> Result<(), ErrorBody> {
    check_project(&assignment.project)?;
    let Some(rate) = assignment.playback_rate.filter(|r| !r.is_normal()) else {
        return Ok(());
    };
    match inspect(&assignment.project)?.capabilities.playback_rate {
        PlaybackRateSupport::Supported { min, max, .. } if (min..=max).contains(&rate.as_f64()) => {
            Ok(())
        }
        PlaybackRateSupport::Unsupported { code, reason } => Err(error(
            ErrorCode::InvalidRequest,
            &format!("playback_rate {rate}: {reason} ({code})"),
        )),
        _ => Err(error(
            ErrorCode::InvalidRequest,
            &format!("playback_rate {rate} is outside the wallpaper's range"),
        )),
    }
}

fn check_project(project: &Path) -> Result<(), ErrorBody> {
    match read_project(project) {
        Ok(meta) if meta.kind == ProjectType::Application => Err(error(
            ErrorCode::PreflightFailed,
            "application wallpapers are never executed",
        )),
        Ok(_) => Ok(()),
        Err(cause) => Err(error(
            ErrorCode::PreflightFailed,
            &format!("project {} cannot be read: {cause}", project.display()),
        )),
    }
}

fn accept_assignment_change(
    state: &mut State,
    request: Request,
    respond: impl FnOnce(Reply) -> io::Result<()>,
) -> (Vec<String>, io::Result<()>) {
    let touched = mutate(state, request);
    state.revision += 1;
    finish_change(state, touched, |revision, status| {
        respond(Reply::Accepted { revision, status })
    })
}

/// Applies a committed request and returns outputs owed a first frame.
fn mutate(state: &mut State, request: Request) -> Vec<String> {
    let mut started = Vec::new();
    let set = |state: &mut State, assignment: Assignment, started: &mut Vec<String>| {
        started.push(assignment.output.clone());
        show(state, assignment);
    };
    match request {
        Request::SetAssignment {
            assignments,
            wallpapers,
            ..
        } => {
            for assignment in assignments.iter() {
                set(state, assignment.clone(), &mut started);
            }
            for (key, settings) in wallpapers {
                save_audio(state, key_of(&key), settings.audio);
            }
        }
        Request::Apply { config, outputs } => {
            for assignment in config.assignments() {
                if outputs
                    .as_ref()
                    .is_none_or(|set| set.contains(&assignment.output))
                {
                    set(state, assignment.clone(), &mut started);
                }
            }
            for (key, settings) in config.wallpapers() {
                save_audio(state, key_of(key), settings.audio.clone());
            }
        }
        Request::RemoveAssignment { outputs } => {
            for output in outputs.as_slice() {
                state.assignments.remove(output);
                state.process.remove(output);
            }
        }
        Request::ForgetOutput { outputs } => {
            for output in outputs.as_slice() {
                state.assignments.remove(output);
                state.process.remove(output);
                state.rejected_outputs.remove(output);
                state.seen.retain(|o| &o.name != output);
            }
        }
        Request::Start { outputs } | Request::Recover { outputs } => {
            let names: Vec<String> = state
                .assignments
                .keys()
                .filter(|name| outputs.as_ref().is_none_or(|set| set.contains(name)))
                .cloned()
                .collect();
            for name in names {
                if let Some(out) = state.assignments.get_mut(&name) {
                    out.enabled = true;
                    out.stage = Stage::PreparingContent;
                    out.failure = None;
                    out.recovery = None;
                    out.restart = None;
                    started.push(name);
                }
            }
        }
        Request::Stop { outputs } => {
            for (name, out) in &mut state.assignments {
                if outputs.as_ref().is_none_or(|set| set.contains(name)) {
                    out.enabled = false;
                    out.stage = Stage::Stopped;
                    out.generation = None;
                    out.paused = false;
                }
            }
        }
        _ => {}
    }
    settle(state, &started);
    started
}

/// Wants `assignment` on its output from now on.
fn show(state: &mut State, assignment: Assignment) {
    let name = assignment.output.clone();
    let previous = state.assignments.remove(&name);
    state.assignments.insert(
        name,
        OutputState {
            confirmed: previous.as_ref().and_then(|p| p.confirmed.clone()),
            desired: assignment,
            stage: Stage::PreparingContent,
            enabled: true,
            paused: false,
            generation: previous.and_then(|p| p.generation),
            failure: None,
            recovery: None,
            restart: None,
        },
    );
}

/// Finds a process for each of the `started` outputs. Nothing runs on a
/// disconnected monitor: it waits for it.
fn settle(state: &mut State, started: &[String]) {
    for name in started {
        if !state.outputs.iter().any(|o| &o.name == name)
            && let Some(out) = state.assignments.get_mut(name)
        {
            out.stage = Stage::WaitingForOutput;
        }
    }
    plan_processes(state, started);
}

/// Replaces old debts before any worker advances. Only connected outputs
/// need a worker, but every output that should display owes a terminal event.
fn finish_change(
    state: &mut State,
    mut outputs: Vec<String>,
    respond: impl FnOnce(u64, Status) -> io::Result<()>,
) -> (Vec<String>, io::Result<()>) {
    let revision = state.revision;
    let assignments = &state.assignments;
    let superseded: Vec<_> = state
        .owed
        .extract_if(.., |name, old| {
            *old < revision
                && (outputs.contains(name) || !assignments.get(name).is_some_and(|out| out.enabled))
        })
        .collect();
    state
        .owed
        .extend(outputs.iter().cloned().map(|name| (name, revision)));

    broadcast_status(state);
    // Write the reply before publishing terminal events. The saved change
    // still owns those events if the peer lost the reply.
    let response = respond(revision, status(state));
    for (output, old) in superseded {
        broadcast(state, &|_| Event::Transaction {
            output: output.clone(),
            phase: TransactionPhase::Failed,
            revision: old,
            message: Some(format!(
                "superseded by a newer change (revision {revision})"
            )),
            code: Some(RejectedCode::Superseded),
            applied: None,
        });
    }
    outputs.retain(|name| state.outputs.iter().any(|o| &o.name == name));
    (outputs, response)
}

/// Walks the started outputs through the preparation stages.
fn advance(shared: &Shared, outputs: &[String], revision: u64) {
    let mut pending = outputs.to_vec();
    for stage in [Stage::Preparing, Stage::Activating, Stage::Active] {
        if pending.is_empty() {
            break;
        }
        thread::sleep(Duration::from_millis(450));
        advance_stage(
            &mut shared.lock().expect("state lock"),
            &mut pending,
            revision,
            stage,
        );
    }
}

fn advance_stage(state: &mut State, pending: &mut Vec<String>, revision: u64, stage: Stage) {
    if pending.is_empty() {
        return;
    }
    let mut terminal = Vec::new();
    let mut rollback_revision = None;
    for name in std::mem::take(pending) {
        if state.owed.get(&name) != Some(&revision) || !state.outputs.iter().any(|o| o.name == name)
        {
            continue;
        }
        let mut terminal_revision = revision;
        let message = match state.assignments.get_mut(&name).filter(|out| out.enabled) {
            None => Some("the assignment was stopped or removed before its first frame".into()),
            Some(out)
                if stage == Stage::Activating
                    && out.desired.project.to_string_lossy().contains("reject") =>
            {
                let rollback = *rollback_revision.get_or_insert_with(|| {
                    state.revision += 1;
                    state.revision
                });
                terminal_revision = rollback;
                let mut record = rejection(
                    &name,
                    &out.desired.project,
                    RejectedCode::ActivationFailed,
                    rollback,
                );
                record.preset.clone_from(&out.desired.preset);
                if let Some(previous) = &out.confirmed {
                    out.desired.clone_from(previous);
                    out.stage = Stage::Active;
                } else {
                    out.enabled = false;
                    out.stage = Stage::Stopped;
                }
                let message = record.message.clone();
                state.rejected_outputs.insert(name.clone(), record);
                Some(message)
            }
            Some(out)
                if stage == Stage::Activating
                    && out.desired.project.to_string_lossy().contains("fail") =>
            {
                out.stage = Stage::Failed;
                let message = format!(
                    "preparing {} failed: shader 'effects/godrays' did not compile (fake failure)",
                    out.desired.project.display()
                );
                out.failure = Some(Problem::new(ProblemCode::ActivationFailed, message.clone()));
                Some(message)
            }
            Some(out) if stage == Stage::Active => {
                out.stage = stage;
                out.confirmed = Some(out.desired.clone());
                out.generation = Some(state.next_generation);
                state.next_generation += 1;
                state.rejected_outputs.remove(&name);
                None
            }
            Some(out) => {
                out.stage = stage;
                pending.push(name);
                continue;
            }
        };
        state.owed.remove(&name);
        terminal.push((name, terminal_revision, message));
    }
    if terminal.is_empty() && pending.is_empty() {
        return;
    }
    broadcast_status(state);
    for (output, revision, message) in terminal {
        let failed = message.is_some();
        broadcast(state, &|_| Event::Transaction {
            output: output.clone(),
            phase: if failed {
                TransactionPhase::Failed
            } else {
                TransactionPhase::Committed
            },
            revision,
            message: message.clone(),
            code: failed.then_some(RejectedCode::ActivationFailed),
            applied: (!failed).then_some(wlr_control::protocol::Applied::FirstFrame),
        });
    }
}

/// The manager's placement checks: `position` only with `cover`; a mode other
/// than `cover` only where `capabilities.fit` lists it.
fn check_fit(assignment: &Assignment) -> Result<(), ErrorBody> {
    if !assignment.fit.accepts_position(assignment.position) {
        return Err(error(
            ErrorCode::InvalidRequest,
            "position is valid only with fit cover",
        ));
    }
    if assignment.fit.is_cover() {
        return Ok(());
    }
    match inspect(&assignment.project)?.capabilities.fit {
        FitSupport::Supported { modes } if modes.contains(&assignment.fit) => Ok(()),
        FitSupport::Unsupported { reason, .. } => Err(error(ErrorCode::InvalidRequest, &reason)),
        _ => Err(error(
            ErrorCode::InvalidRequest,
            "the wallpaper does not take this placement mode",
        )),
    }
}

fn inspect(project: &Path) -> Result<Inspect, ErrorBody> {
    let meta = read_project(project).map_err(|cause| {
        error(
            ErrorCode::PreflightFailed,
            &format!("project {} cannot be read: {cause}", project.display()),
        )
    })?;
    let raw: Value = std::fs::read(project.join("project.json"))
        .ok()
        .and_then(|bytes| {
            let bytes = bytes
                .strip_prefix(b"\xEF\xBB\xBF")
                .unwrap_or(&bytes)
                .to_vec();
            serde_json::from_slice(&bytes).ok()
        })
        .unwrap_or(Value::Null);
    // Authored properties as typed schemas, as the engine reports them.
    let properties: Vec<PropertySchema> = raw
        .get("general")
        .and_then(|g| g.get("properties"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(name, body)| schema(name, body))
                .collect()
        })
        .unwrap_or_default();
    let hash = project
        .to_string_lossy()
        .bytes()
        .fold(0_u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
    let (kind, verdict) = match meta.kind {
        ProjectType::Scene if hash % 5 == 0 => (
            ProjectKind::Scene,
            Verdict::Partial {
                reasons: vec![
                    "effect 'godrays' is not supported".into(),
                    "SceneScript property 'audioBounce' uses an unsupported API".into(),
                ],
            },
        ),
        ProjectType::Scene | ProjectType::Preset => (ProjectKind::Scene, Verdict::Supported {}),
        ProjectType::Video => (ProjectKind::Video, Verdict::Supported {}),
        ProjectType::Web if hash % 2 == 0 => (
            ProjectKind::Web,
            Verdict::Partial {
                reasons: vec!["audio visualizer input is not available to web wallpapers".into()],
            },
        ),
        ProjectType::Web => (ProjectKind::Web, Verdict::Supported {}),
        ProjectType::Application => (
            ProjectKind::Application,
            Verdict::Unsupported {
                code: "application".into(),
                reason: "application wallpapers are executables and are never run".into(),
            },
        ),
        ProjectType::Unknown => (
            ProjectKind::Unsupported,
            Verdict::Unsupported {
                code: "unknown-type".into(),
                reason: "project.json declares no supported type".into(),
            },
        ),
    };
    Ok(Inspect {
        kind,
        title: Some(meta.title),
        verdict,
        properties,
        preset: None,
        capabilities: WallpaperCapabilities {
            playback_rate: match kind {
                ProjectKind::Scene => PlaybackRateSupport::Supported {
                    min: 0.25,
                    max: 4.0,
                    step: 0.01,
                },
                ProjectKind::Video => PlaybackRateSupport::Supported {
                    min: 0.25,
                    max: 2.0,
                    step: 0.01,
                },
                ProjectKind::Web => PlaybackRateSupport::Unsupported {
                    code: "web-unsupported".into(),
                    reason: "web wallpapers control their own timing".into(),
                },
                _ => PlaybackRateSupport::Unsupported {
                    code: "kind-unsupported".into(),
                    reason: "only Scene and Video wallpapers change playback speed".into(),
                },
            },
            audio: Support::Supported {},
            audio_reactive: match kind {
                ProjectKind::Video => Support::Unsupported {
                    reason: "a video does not read the sound spectrum".into(),
                },
                _ => Support::Supported {},
            },
            pointer: match kind {
                ProjectKind::Scene | ProjectKind::Web => Support::Supported {},
                _ => Support::Unsupported {
                    reason: "this wallpaper does not read pointer input".into(),
                },
            },
            // Mirrors the manager's static Shared check (`content_shareable`).
            shared: match kind {
                ProjectKind::Scene | ProjectKind::Video => SharedSupport::Supported {},
                ProjectKind::Web => SharedSupport::Unsupported {
                    code: "unsupported-kind".into(),
                    reason: "A shared process does not show Web wallpapers: one page cannot render at several output sizes yet; run it on each output separately".into(),
                },
                _ => SharedSupport::Unsupported {
                    code: "unsupported-kind".into(),
                    reason: "A shared process shows only Scene and Video wallpapers".into(),
                },
            },
            // Mirrors the manager (`placement::support`).
            fit: match kind {
                ProjectKind::Scene | ProjectKind::Video => wlr_control::protocol::FitSupport::Supported {
                    modes: wlr_control::protocol::Fit::ALL.to_vec(),
                },
                _ => wlr_control::protocol::FitSupport::Unsupported {
                    code: "web-unsupported".into(),
                    reason: "a Web page lays itself out at the output size".into(),
                },
            },
        },
    })
}

/// The typed schema of one authored property (unparsable ones are skipped).
fn schema(name: &str, body: &Value) -> Option<PropertySchema> {
    let body = body.as_object()?;
    let field = |key: &str| body.get(key).cloned().unwrap_or(Value::Null);
    let options: Vec<Value> = body
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|o| {
                    Some(serde_json::json!({"label": o.get("label").cloned().unwrap_or(Value::Null), "value": o.get("value")?.clone()}))
                })
                .collect()
        })
        .unwrap_or_default();
    serde_json::from_value(serde_json::json!({
        "name": name,
        "kind": body.get("type").and_then(Value::as_str).unwrap_or("untyped").to_ascii_lowercase(),
        "text": field("text"),
        "default": null,
        "raw_default": field("value"),
        "min": body.get("min").and_then(Value::as_f64),
        "max": body.get("max").and_then(Value::as_f64),
        "step": body.get("step").and_then(Value::as_f64),
        "precision": body.get("precision").and_then(Value::as_u64),
        "fraction": body.get("fraction").and_then(Value::as_bool),
        "editable": body.get("editable").and_then(Value::as_bool),
        "file_type": body.get("fileType").and_then(Value::as_str),
        "mode": body.get("mode").and_then(Value::as_str),
        "options": options,
        "condition": field("condition"),
        "order": body.get("order").and_then(Value::as_i64),
    }))
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wlr_control::protocol::{Applied, OutputAssignments, OutputSet, PropertyValue};
    use wlr_gui::apply_truth::{Feedback, Kind, Notice, Sent, Transaction};

    const OUTPUT: &str = "DP-1";
    const PREVIOUS: &str = "/w/previous";

    fn desk(connected: bool) -> State {
        let info = output(
            OUTPUT,
            "Test monitor",
            (0, 0, 800, 600),
            (800, 600),
            1.0,
            60_000,
        );
        let previous = Assignment::new(OUTPUT, PREVIOUS);
        State {
            revision: 10,
            seq: 0,
            desktop: DesktopMode::Off,
            outputs: connected.then(|| info.clone()).into_iter().collect(),
            assignments: BTreeMap::from([(
                OUTPUT.into(),
                OutputState {
                    desired: previous.clone(),
                    confirmed: Some(previous),
                    stage: if connected {
                        Stage::Active
                    } else {
                        Stage::WaitingForOutput
                    },
                    enabled: true,
                    paused: false,
                    generation: connected.then_some(1),
                    failure: None,
                    recovery: None,
                    restart: None,
                },
            )]),
            subscribers: Vec::new(),
            next_generation: 2,
            manager: ManagerSettings::default(),
            refuse: None,
            desktop_profiles: BTreeMap::new(),
            pages: BTreeMap::new(),
            rejected_outputs: BTreeMap::new(),
            seen: vec![info],
            process: BTreeMap::new(),
            next_process: 1,
            owed: BTreeMap::new(),
            wallpapers: BTreeMap::new(),
            sound: None,
            folders: Folders::default(),
            saved: Saved::default(),
            absent: BTreeMap::new(),
        }
    }

    fn assign(project: &str) -> Request {
        Request::SetAssignment {
            assignments: OutputAssignments::new(vec![Assignment::new(OUTPUT, project)]).unwrap(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        }
    }

    fn accept(state: &mut State, request: Request) -> (u64, Status, Vec<String>) {
        let mut reply = None;
        let (started, result) = accept_assignment_change(state, request, |response| {
            reply = Some(response);
            Ok(())
        });
        result.unwrap();
        let Some(Reply::Accepted { revision, status }) = reply else {
            panic!("expected accepted, got {reply:?}");
        };
        (revision, status, started)
    }

    fn complete(state: &mut State, workers: &mut Vec<String>, revision: u64) {
        for stage in [Stage::Preparing, Stage::Activating, Stage::Active] {
            advance_stage(state, workers, revision, stage);
        }
        assert!(workers.is_empty());
    }

    #[test]
    fn replacing_stopping_removing_or_forgetting_an_output_supersedes_its_pending_revision() {
        let outputs = OutputSet::new(vec![OUTPUT.into()]).unwrap();
        for (command, desired) in [
            (assign("/w/newer"), Some("/w/newer")),
            (
                Request::Stop {
                    outputs: Some(outputs.clone()),
                },
                Some("/w/reject"),
            ),
            (
                Request::RemoveAssignment {
                    outputs: outputs.clone(),
                },
                None,
            ),
            (Request::ForgetOutput { outputs }, None),
        ] {
            let replacement = matches!(command, Request::SetAssignment { .. });
            let forget = matches!(command, Request::ForgetOutput { .. });
            let mut state = desk(!forget);
            let (_, events) = subscribe(&mut state);
            let request = assign("/w/reject");
            let sent = Sent::of(&request).unwrap();
            let (first, status, mut old_workers) = accept(&mut state, request);
            let mut feedback = Feedback::default();
            let batch = feedback.begin(OUTPUT.into(), Kind::Wallpaper, old_workers.iter().cloned());
            let notices = feedback.accepted_in(batch, &sent, first);
            if forget {
                assert_eq!(status.outputs[0].stage, Stage::WaitingForOutput);
                assert!(old_workers.is_empty());
                assert!(matches!(notices.as_slice(), [Notice::Deferred { .. }]));
            } else {
                assert!(notices.is_empty());
                advance_stage(&mut state, &mut old_workers, first, Stage::Preparing);
            }
            assert!(
                events
                    .try_iter()
                    .all(|event| matches!(event, Event::StatusChanged { .. }))
            );

            let (second, status, mut workers) = accept(&mut state, command);
            assert_eq!(second, first + 1);
            let out = status.outputs.iter().find(|out| out.name == OUTPUT);
            assert_eq!(
                out.and_then(|out| out.desired.as_ref())
                    .map(|a| a.project.as_path()),
                desired.map(Path::new)
            );
            assert!(out.and_then(|out| out.last_rejected.as_ref()).is_none());
            if forget {
                assert!(out.is_none());
            }
            let mut transactions = events
                .try_iter()
                .filter(|event| matches!(event, Event::Transaction { .. }));
            let Some(Event::Transaction {
                output,
                phase,
                revision,
                message,
                code,
                applied,
            }) = transactions.next()
            else {
                panic!("expected a superseded event at acceptance");
            };
            assert!(transactions.next().is_none());
            assert_eq!(output, OUTPUT);
            assert_eq!(phase, TransactionPhase::Failed);
            assert_eq!(revision, first);
            assert_eq!(code, Some(RejectedCode::Superseded));
            assert_eq!(applied, None);
            assert!(message.as_ref().unwrap().contains(&second.to_string()));
            let notices = feedback.transaction(
                Some(&status),
                Transaction {
                    output: &output,
                    phase,
                    revision,
                    message: message.as_deref(),
                    code,
                },
            );
            assert!(notices.is_empty());
            assert!(!feedback.is_waiting(batch));

            complete(&mut state, &mut old_workers, first);
            assert!(
                events.try_iter().next().is_none(),
                "stale worker must be silent"
            );
            complete(&mut state, &mut workers, second);
            let later: Vec<_> = events
                .try_iter()
                .filter_map(|event| match event {
                    Event::Transaction {
                        output,
                        phase,
                        revision,
                        code,
                        applied,
                        ..
                    } => Some((output, phase, revision, code, applied)),
                    _ => None,
                })
                .collect();
            if replacement {
                assert_eq!(
                    later,
                    [(
                        OUTPUT.to_owned(),
                        TransactionPhase::Committed,
                        second,
                        None,
                        Some(Applied::FirstFrame)
                    )]
                );
            } else {
                assert!(later.is_empty());
            }
            assert!(state.owed.is_empty());
            assert!(state.rejected_outputs.is_empty());
        }
    }

    #[test]
    fn failure_uses_the_rollback_revision_only_when_intent_is_restored() {
        for (project, rolls_back) in [("/w/reject", true), ("/w/fail", false)] {
            let mut state = desk(true);
            let (_, events) = subscribe(&mut state);
            let request = assign(project);
            let sent = Sent::of(&request).unwrap();
            let (accepted, mut latest, mut workers) = accept(&mut state, request);
            let mut feedback = Feedback::default();
            let batch = feedback.begin(OUTPUT.into(), Kind::Wallpaper, [OUTPUT.into()]);
            assert!(feedback.accepted_in(batch, &sent, accepted).is_empty());

            // Another command can advance the manager revision while this output waits.
            state.revision += 1;
            let before_failure = state.revision;
            complete(&mut state, &mut workers, accepted);

            let mut terminal_count = 0;
            for event in events.try_iter() {
                match event {
                    Event::StatusChanged { status, .. } => latest = status,
                    Event::Transaction {
                        output,
                        phase,
                        revision,
                        message,
                        code,
                        applied,
                    } => {
                        terminal_count += 1;
                        assert_eq!(output, OUTPUT);
                        assert_eq!(phase, TransactionPhase::Failed);
                        assert_eq!(code, Some(RejectedCode::ActivationFailed));
                        assert_eq!(applied, None);
                        let output_status = &latest.outputs[0];
                        let desired = output_status.desired.as_ref().unwrap();
                        let notices = feedback.transaction(
                            Some(&latest),
                            Transaction {
                                output: &output,
                                phase,
                                revision,
                                message: message.as_deref(),
                                code,
                            },
                        );
                        if rolls_back {
                            let rejection = output_status.last_rejected.as_ref().unwrap();
                            assert_eq!(revision, before_failure + 1);
                            assert_eq!(latest.revision, revision);
                            assert_eq!(rejection.revision, revision);
                            assert_eq!(Some(rejection.code), code);
                            assert_eq!(rejection.project, project);
                            assert_eq!(output_status.stage, Stage::Active);
                            assert_eq!(desired.project, Path::new(PREVIOUS));
                            assert!(matches!(notices.as_slice(), [Notice::NotApplied { .. }]));
                        } else {
                            assert_eq!(revision, accepted);
                            assert_eq!(latest.revision, before_failure);
                            assert!(output_status.last_rejected.is_none());
                            assert!(output_status.last_failure.is_some());
                            assert_eq!(output_status.stage, Stage::Failed);
                            assert_eq!(desired.project, Path::new(project));
                            assert!(matches!(notices.as_slice(), [Notice::NotStarted { .. }]));
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(terminal_count, 1, "{project}");
            assert!(!feedback.is_waiting(batch));
            assert!(state.owed.is_empty());
        }
    }

    /// Two monitors and the wallpapers `aurora` (a scene), `clip` (a video) and
    /// `page` in a library folder; nothing is shown yet.
    fn library(tag: &str) -> (PathBuf, State) {
        let root = std::env::temp_dir().join(format!("wlr-fake-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (name, kind, file) in [
            ("aurora", "scene", "scene.json"),
            ("clip", "video", "clip.mp4"),
            ("page", "web", "index.html"),
        ] {
            let project = root.join(name);
            std::fs::create_dir_all(&project).unwrap();
            let body = serde_json::json!({"title":name,"type":kind,"file":file,"general":
                {"properties":{"rays":{"type":"slider","min":0,"max":10,"value":5}}}});
            std::fs::write(project.join("project.json"), body.to_string()).unwrap();
        }
        let mut state = desk(true);
        state.assignments.clear();
        let second = OutputInfo {
            name: "DP-2".into(),
            ..state.outputs[0].clone()
        };
        state.outputs.push(second.clone());
        state.seen.push(second);
        state.folders.own = vec![root.clone()];
        (root, state)
    }

    /// `change` as `serve` does it, up to the reply.
    fn change(state: &mut State, change: Value) -> Result<(Vec<String>, Reply), ErrorBody> {
        let change: SettingsChange = serde_json::from_value(change).unwrap();
        let plan = plan_change(state, &change)?;
        let mut reply = None;
        let (started, sent) = accept_change(state, &change, plan, |sent| {
            reply = Some(sent);
            Ok(())
        });
        sent.unwrap();
        Ok((started, reply.unwrap()))
    }

    fn touched(reply: &Reply) -> &[String] {
        let Reply::Changed { outputs, .. } = reply else {
            panic!("expected changed, got {reply:?}");
        };
        outputs
    }

    fn put(wallpaper: &str, outputs: &[&str]) -> Value {
        serde_json::json!({"monitors":[{"outputs":outputs,"set":{"wallpaper":wallpaper}}]})
    }

    #[test]
    fn a_change_shows_a_wallpaper_and_a_wallpaper_keeps_its_settings() {
        let (root, mut state) = library("keeps");
        let (started, reply) = change(&mut state, put("aurora", &["DP-1", "DP-2"])).unwrap();
        assert_eq!(started, ["DP-1", "DP-2"]);
        assert_eq!(touched(&reply), started);
        let own = serde_json::json!({"wallpapers":[
            {"wallpaper":"aurora","set":{"speed":2.0}},
            {"wallpaper":"aurora","outputs":["DP-2"],"properties":{"rays":7}}]});
        change(&mut state, own).unwrap();
        change(&mut state, put("clip", &["DP-2"])).unwrap();
        assert_eq!(state.assignments["DP-2"].desired.playback_rate, None);
        let (started, reply) = change(&mut state, put("aurora", &["DP-2"])).unwrap();
        assert_eq!(started, ["DP-2"], "the other monitor is not touched");
        let shown = &state.assignments["DP-2"].desired;
        assert_eq!(shown.project, key_of(&root.join("aurora")));
        assert_eq!(shown.playback_rate.map(|rate| rate.as_f64()), Some(2.0));
        assert_eq!(shown.properties["rays"], PropertyValue::Number(7.0));
        let Reply::Changed { status, .. } = reply else {
            unreachable!()
        };
        let second = status.outputs.iter().find(|o| o.name == "DP-2").unwrap();
        assert_eq!(second.wallpaper.as_deref(), Some("aurora"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_change_after_an_older_command_starts_from_what_is_shown() {
        let (root, mut state) = library("older");
        let mut old = Assignment::new("DP-1", root.join("aurora"));
        old.fps = Some(75);
        let request = Request::SetAssignment {
            assignments: OutputAssignments::new(vec![old]).unwrap(),
            expected_assignment: None,
            wallpapers: BTreeMap::new(),
        };
        accept(&mut state, request);
        let key = key_of(&root.join("aurora"));
        let quiet = WallpaperAudio {
            volume: Some(40),
            ..WallpaperAudio::default()
        };
        save_audio(&mut state, key.clone(), quiet);
        let (started, _) = change(&mut state, put("clip", &["DP-2"])).unwrap();
        assert_eq!(started, ["DP-2"]);
        assert_eq!(state.assignments["DP-1"].desired.fps, Some(75));
        assert_eq!(state.wallpapers[&key].volume, Some(40));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_refused_change_names_every_key_and_changes_nothing() {
        let (root, mut state) = library("refused");
        let wrong = serde_json::json!({
            "monitors":[{"outputs":["DP-7"],"set":{"fps":30}}],
            "power":{"when_idel":"pause"}});
        let refusal = change(&mut state, wrong).unwrap_err();
        assert_eq!(refusal.code, ErrorCode::ChangeRefused);
        let codes: Vec<_> = refusal.refused.iter().map(|key| &*key.code).collect();
        assert_eq!(codes, ["unknown-monitor", "unknown-key"]);
        assert_eq!(state.revision, 10);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_wallpaper_that_is_not_there_leaves_its_name() {
        let (root, mut state) = library("absent");
        change(&mut state, put("aurora", &["DP-1"])).unwrap();
        let (started, reply) = change(&mut state, put("nowhere", &["DP-1"])).unwrap();
        assert!(started.is_empty());
        let Reply::Changed { status, .. } = reply else {
            unreachable!()
        };
        let first = status.outputs.iter().find(|o| o.name == "DP-1").unwrap();
        let kept = first.desired.as_ref().map(|desired| &desired.project);
        assert_eq!(kept, Some(&key_of(&root.join("aurora"))));
        assert_eq!(first.wallpaper.as_deref(), Some("nowhere"));
        let code = first.absent.as_ref().map(|absent| absent.code);
        assert_eq!(code, Some(AbsentCode::NotFound));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sound_alone_ends_at_once_and_a_stopped_monitor_stays_stopped() {
        let (root, mut state) = library("sound");
        change(&mut state, put("aurora", &["DP-1", "DP-2"])).unwrap();
        for out in state.assignments.values_mut() {
            out.stage = Stage::Active;
        }
        let stopped = state.assignments.get_mut("DP-2").unwrap();
        (stopped.enabled, stopped.stage) = (false, Stage::Stopped);
        let (_, events) = subscribe(&mut state);
        let louder = serde_json::json!({
            "monitors":[{"outputs":["DP-2"],"set":{"fps":75}}],
            "wallpapers":[{"wallpaper":"aurora","set":{"volume":30}}]});
        let (started, reply) = change(&mut state, louder).unwrap();
        assert!(started.is_empty());
        assert_eq!(touched(&reply), ["DP-1"]);
        assert!(!state.assignments["DP-2"].enabled);
        assert_eq!(state.assignments["DP-2"].desired.fps, Some(75));
        let ended: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                Event::Transaction { output, phase, .. } => Some((output, phase)),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [("DP-1".into(), TransactionPhase::Committed)]);
        std::fs::remove_dir_all(root).unwrap();
    }
}
