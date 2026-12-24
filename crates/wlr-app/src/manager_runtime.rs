//! Concrete local manager controller and same-executable background workers.

use crate::desktop_id::{DesktopId, Sameness};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{IsTerminal, Read},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use wlr_control::{
    dir_watch::{DirectoryWatch, Drained},
    protocol::{ErrorCode, ProblemCode},
};

use crate::{
    config::{
        Assignment, BootState, Config, Durability, MAX_BYTES, RuntimeConfig, Store,
        parse_boot_state, recovery_state,
    },
    managed_audio::Output as AudioOutput,
    manager::{
        Containment, DescriptorFrame, ForceKillOutcome, Manager, MediaBootstrap, OwnedProcess,
        RenderReceipt, ResourceLimit, Ticket, WORKER_COMMAND_BYTES, WorkerConnection,
        WorkerControl, WorkerFailureCause,
    },
    media, media_source,
};

// The private bootstrap carries the config and room for one media update.
pub(crate) const WORKER_BOOTSTRAP_BYTES: usize = MAX_BYTES + WORKER_COMMAND_BYTES;
// Maximum wait for socket space across a whole media fanout.
const MEDIA_WRITE_LIMIT: Duration = Duration::from_millis(20);
/// Minimum time left at the start of a worker's turn for a failure to disable media.
const MEDIA_WRITE_MIN_TURN: Duration = Duration::from_millis(10);
/// Graceful stop window for an independent worker before SIGKILL.
const WORKER_STOP_GRACE: Duration = Duration::from_secs(10);
const WORKER_KILL_RETRY_DELAY: Duration = Duration::from_secs(1);
const WORKER_HANDSHAKE_LIMIT: Duration = Duration::from_secs(5);

/// The options of `set-settings` that change one setting each and keep the others.
const SETTING_OPTIONS: [&str; 3] = ["--shared-processes", "--keep-recent", "--keep-recent-for"];

/// The part of the `manager` section the [`SETTING_OPTIONS`] in `options` change;
/// `None` without any. The values are checked with the whole section.
fn changed_settings(options: &BTreeMap<String, String>) -> Result<Option<Value>> {
    let mut change = json!({});
    if let Some(value) = options.get("--shared-processes") {
        change["shared_processes"] = json!(match value.as_str() {
            "true" => true,
            "false" => false,
            _ => bail!("--shared-processes takes true or false"),
        });
    }
    for (option, key) in [("--keep-recent", "keep"), ("--keep-recent-for", "for_s")] {
        if let Some(value) = options.get(option) {
            let value: u32 = value
                .parse()
                .with_context(|| format!("{option} takes a whole number"))?;
            change["recent"][key] = json!(value);
        }
    }
    Ok((change != json!({})).then_some(change))
}

const HELP: &str = "manager status|start|stop|change|apply|recover|pause|resume|desktop-policy|set-assignment|set-wallpaper-audio|forget-output|set-settings [--state-dir ABSOLUTE_DIR] [--config FILE] [--output OUTPUT]...\nmanager serve --state-dir ABSOLUTE_DIR [--intent-dir ABSOLUTE_DIR] [--settings ABSOLUTE_FILE]\nmanager quiesce --state-dir ABSOLUTE_DIR\nmanager change [--config FILE] [--state-dir ABSOLUTE_DIR]\nmanager watch [--pictures] [--state-dir ABSOLUTE_DIR]\nCommands find the running service themselves: at --state-dir if given, else at the socket path in $WLR_CONTROL_SOCKET, else through the link the service keeps in the runtime directory ($XDG_RUNTIME_DIR, on macOS $TMPDIR). The first of these that is set is used, the others are not tried. Without a running service a command fails with exit code 1 and says how to start the service, or names the address you set. serve and quiesce are the service's own commands and always name its state directory.\nwatch prints what the service reports, one JSON object a line, until its output is closed: {\"type\":\"service\",\"state\":\"running\"|\"stopped\"|\"incompatible\"} when the service comes or goes, and every event the core of the control protocol has (docs/user/control-socket.md), as it is. It waits for a service that does not run yet and reconnects after a restart. --pictures adds wallpaper-shown events with a picture (JPEG) of each wallpaper on screen.\nserve accepts --intent-dir ABSOLUTE_DIR (boot-independent saved assignments and enabled outputs; serve starts what was enabled) and --settings ABSOLUTE_FILE (config.toml: shown at the start, followed when it is saved, and written by change).\nserve is explicit; no OS autostart is installed. apply accepts pending intent; status distinguishes waiting/prepared/active/recovery.\nThe CLI speaks control protocol 4. --output may be repeated to select outputs for start, stop, recover, pause, resume and apply (one command, one accepted revision). Apply can also rebuild other enabled outputs that share the changed wallpaper sound. Implicit recover skips healthy running outputs in the independent path. Which outputs share one display process is the manager's choice (setting shared_processes), never a command.\npause/resume change an output-local manual reason without changing wallpaper intent.\nchange changes the named settings and keeps the others: --config FILE, or standard input without it, is a JSON object with the keys and values of config.toml: {\"monitors\":[{\"outputs\":[\"DP-1\"],\"set\":{\"wallpaper\":3412342109,\"fps\":null}}],\"wallpapers\":[{\"wallpaper\":\"aurora\",\"set\":{\"volume\":30},\"properties\":{\"speed\":2},\"outputs\":[\"DP-1\"]}],\"power\":{...},\"sound\":{...},\"input\":{...},\"performance\":{...}}. Every part is optional and null is the default of a key. A wallpaper is named as in config.toml: a Workshop number, the name of a folder in the library, or a path from / or ~/; \"none\" takes it off a monitor. outputs of a wallpaper limits its properties to these monitors and does not go with set. All of it is accepted or nothing: a refusal lists every key that does not fit under \"refused\" and says what to correct. The answer has the state after the change, the outputs that change now, and under \"without_effect\" the keys that do nothing for this kind of wallpaper.\napply --config takes a desired.json {\"version\":11,\"assignments\":[...],\"wallpapers\":{...},\"manager\":{...}}; apply merges the selected assignments into the saved state. Sound belongs to the wallpaper, not to an output: \"wallpapers\" maps the canonical base project directory of an assigned wallpaper (status.wallpapers[].key) to {\"audio\":{\"volume\":0..100,\"mute\":bool,\"sink\":NAME,\"analysis\":bool,\"source\":MONITOR}} (absent fields use defaults, including volume 0). Apply resets the sound of applied wallpapers when their record is missing or empty. Without --output, apply also replaces records explicitly listed in the file. With --output, records for wallpapers outside the selected assignments are ignored. An applied key without an assignment is refused. Shader/script worker and browser helper/runtime paths come from install.json. Per assignment (output) the frame rate is \"fps_mode\": \"cap\" (default) with \"fps\": integer 1..240 (default 30), the upper bound of the average frame rate with about 1% tolerance for panel clock error (up to about 1.01% above the cap). For example, 100 on a 144 Hz output averages 100 frames per second across one- and two-refresh holds. The other mode is \"refresh-divisor\" with \"divisor\": integer 1..8 and no fps, every divisor-th refresh (144 Hz and 3 give an even 48; 1 is every refresh). Only refresh-divisor gives even frame spacing. Invalid values are refused before the request is sent, naming the assignment.\nset-assignment --config FILE replaces the named assignments in one revision: {\"assignments\":{\"OUTPUT\":ASSIGNMENT,...},\"expected_assignment\":{\"OUTPUT\":ASSIGNMENT|null,...},\"wallpapers\":{...}}; ASSIGNMENT is one desired.json version 11 assignment whose \"output\" is its key. expected_assignment is optional; when given, any mismatch with an output's current assignment (null: none) refuses the whole command as conflict and changes nothing. The optional wallpaper records are saved in the same revision and rebuild all enabled outputs whose wallpaper sound changes.\nset-wallpaper-audio --config FILE replaces the sound of one wallpaper on every output that shows it: {\"wallpaper\":KEY,\"audio\":{...},\"expected_audio\":{...}}; KEY is status.wallpapers[].key, audio is the complete record ({} = defaults), expected_audio is optional and a mismatch refuses the command as conflict.\nforget-output --output OUTPUT... forgets disconnected monitors: their assignment and their entry among the seen outputs, in one revision; a connected one refuses the whole command.\nset-settings replaces the machine-wide manager settings: --config FILE takes the complete section {\"power\":{...},\"shared_processes\":true|false,\"pointer\":true|false,\"audio\":{\"automute\":true|false},\"recent\":{...}} (absent keys = defaults); --shared-processes true|false, --keep-recent COUNT and --keep-recent-for SECONDS change only those settings, keeping the others as status reports them just before (a concurrent settings change in between is overwritten). \"recent\":{\"keep\":0..32 (default 8),\"for_s\":60..86400 (default 600)} is how many recently shown wallpapers stay ready for an instant return, on all outputs together, and how long after the last change; 0 keeps none. The memory limits hold whatever is set: a quarter of RAM and 3 GiB of GPU memory. shared_processes (default true) lets outputs that show the same wallpaper with the same recipe share one process; false gives every output its own process.\nPower policies: a policy is {\"mode\":\"off\"|\"reduce\"|\"pause\",\"fps\":1..240}; fps only with reduce (default 15); reduce caps presented frames (clocks and sound keep going), pause is the ordinary pause. Per assignment \"power\":{\"occluded\":P (default reduce 15),\"fullscreen\":P (default pause)}. Top level \"manager\":{\"power\":{\"idle\":P plus \"after_s\" 30..86400 (default pause after 600),\"locked\":P (default pause),\"battery\":P (default off)},\"shared_processes\":true|false}; apply without \"manager\" keeps the current settings, a present section is complete (absent keys = defaults). The manager and each assignment accept \"pointer\":true|false (default true). Both must be true for independent Web and pointer-reading Scene input. Only non-default keys are written.\ndesktop-policy --config FILE accepts version 2, mode off or auto, e.g. {\"version\":2,\"mode\":\"off\"}; default auto (automatic reasons on; layout without niri, sway, Hyprland or KWin IPC and idle without Wayland are unknown = open, full rate). off removes every automatic power reason (occluded, fullscreen, idle, locked, battery); manual pause stays.\nStatus reports the verified generation fence (owned_recovery) and attested recovery of a bound extinct prior epoch (service_recovery). Independent Scene/Video can be covered without delegation. Covered Web/Shared require the delegated unit policy, and Shared also requires a held generation scope.";

#[path = "manager_controller_audio.rs"]
mod controller_audio;

#[path = "manager_group_runtime.rs"]
pub(crate) mod group_runtime;

#[path = "manager_group_fit.rs"]
pub(crate) mod group_fit;

#[path = "manager_group_edit.rs"]
mod group_edit;

#[path = "manager_topology.rs"]
pub(crate) mod topology;

#[path = "manager_topology_apply.rs"]
mod topology_apply;
#[path = "manager_topology_refusals.rs"]
pub(crate) mod topology_refusals;

#[path = "manager_owned_scope.rs"]
mod owned_scope;

#[path = "manager_doubt.rs"]
mod doubt;

#[path = "manager_attempt.rs"]
mod attempt;

#[path = "manager_cgroup.rs"]
mod cgroup;

#[path = "desktop_runtime.rs"]
mod desktop_runtime;
#[path = "desktop_signals.rs"]
pub(crate) mod desktop_signals;
#[path = "manager_properties.rs"]
mod properties;

#[path = "desktop_policy.rs"]
pub(crate) mod desktop_policy;

#[path = "power_supply.rs"]
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "sysfs polling and uevent filter are Linux-only")
)]
mod power_supply;

#[path = "session_lock.rs"]
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "the logind D-Bus client is Linux-only")
)]
mod session_lock;

#[path = "manager_service_recovery.rs"]
mod service_recovery;

#[path = "manager_intent.rs"]
mod intent;
#[path = "manager_settings.rs"]
mod settings;

#[path = "manager_wallpapers.rs"]
mod wallpapers;

#[path = "manager_pictures.rs"]
mod pictures;

#[path = "manager_rejection.rs"]
mod rejection;

#[path = "manager_output_registry.rs"]
pub(crate) mod output_registry;

#[path = "manager_install.rs"]
pub(crate) mod install;

#[path = "manager_control.rs"]
mod control;

#[path = "manager_client.rs"]
mod client;

#[path = "manager_loop.rs"]
mod event_loop;

#[path = "manager_latency.rs"]
mod latency;

/// Commands that address outputs with `--output` (repeatable).
const OUTPUT_ACTIONS: [&str; 7] = [
    "start",
    "stop",
    "recover",
    "pause",
    "resume",
    "apply",
    "forget-output",
];

/// Reads the change of `manager change`: from `file`, else from standard input.
fn read_change(file: Option<&Path>) -> Result<Value> {
    if let Some(file) = file {
        return read_config_file(file);
    }
    let input = std::io::stdin();
    ensure!(
        !input.is_terminal(),
        "change takes a JSON object with the settings to change: name its file with --config FILE or pass it on standard input. \"wallarium manager --help\" shows the form"
    );
    read_json(input.lock())
}

/// Reads a bounded JSON document from a regular file for a `--config` option.
fn read_config_file(path: &Path) -> Result<Value> {
    let file = File::from(
        rustix::fs::open(
            path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .with_context(|| format!("cannot open the file {}", path.display()))?,
    );
    ensure!(
        file.metadata()?.is_file(),
        "manager config must be a regular file"
    );
    read_json(file)
}

fn read_json(from: impl Read) -> Result<Value> {
    let mut bytes = Vec::new();
    from.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "config exceeds 1 MiB");
    serde_json::from_slice(&bytes).context("manager config is not JSON")
}

pub(crate) fn cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let action = args.next().context(HELP)?;
    if action == "--help" || action == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    if action == "watch" {
        return client::watch(args);
    }
    let mut options = BTreeMap::new();
    // The control protocol addresses a set of outputs, so `--output` may repeat.
    let mut outputs = Vec::new();
    while let Some(key) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("missing value for {key}"))?;
        if key == "--output" {
            outputs.push(value);
            continue;
        }
        ensure!(
            options.insert(key, value).is_none(),
            "duplicate manager option"
        );
    }
    ensure!(
        outputs.is_empty() || OUTPUT_ACTIONS.contains(&action.as_str()),
        "--output is only valid with {}",
        OUTPUT_ACTIONS.join(", ")
    );
    crate::process_supervisor::require_manager()?;
    if action == "worker" {
        return worker(options);
    }
    ensure!(
        [
            "serve",
            "status",
            "start",
            "stop",
            "change",
            "apply",
            "recover",
            "quiesce",
            "pause",
            "resume",
            "desktop-policy",
            "set-assignment",
            "set-wallpaper-audio",
            "forget-output",
            "set-settings"
        ]
        .contains(&action.as_str()),
        "{HELP}"
    );
    ensure!(
        options.keys().all(
            |key| ["--state-dir", "--config", "--intent-dir", "--settings"].contains(&key.as_str())
                || SETTING_OPTIONS.contains(&key.as_str())
        ),
        "unknown manager option"
    );
    let state_dir = options.get("--state-dir").map(PathBuf::from);
    if action == "serve" {
        let directory = state_dir.context("manager serve requires --state-dir")?;
        ensure!(
            directory.is_absolute(),
            "manager state directory must be absolute"
        );
        let intent = options.get("--intent-dir").map(PathBuf::from);
        ensure!(
            intent.as_ref().is_none_or(|path| path.is_absolute()),
            "--intent-dir must be absolute"
        );
        ensure!(
            intent.as_ref() != Some(&directory),
            "--intent-dir must differ from the boot --state-dir"
        );
        let settings = options.get("--settings").map(PathBuf::from);
        ensure!(
            settings.as_ref().is_none_or(|path| path.is_absolute()),
            "--settings must be absolute"
        );
        ensure!(
            options.len() == 1 + usize::from(intent.is_some()) + usize::from(settings.is_some()),
            "serve only accepts --state-dir, --intent-dir and --settings"
        );
        return serve(&directory, intent.as_deref(), settings.as_deref());
    }
    for option in ["--intent-dir", "--settings"] {
        ensure!(!options.contains_key(option), "{option} is serve-only");
    }
    if action == "quiesce" {
        let directory = state_dir.context("manager quiesce requires --state-dir")?;
        ensure!(options.len() == 1, "quiesce only accepts --state-dir");
        return client::quiesce(&directory);
    }
    ensure!(
        action != "forget-output" || !outputs.is_empty(),
        "forget-output requires --output"
    );
    if action != "set-settings"
        && let Some(option) = SETTING_OPTIONS
            .iter()
            .find(|option| options.contains_key(**option))
    {
        bail!("{option} is only valid with set-settings");
    }
    // Internal CLI request form, translated to a control command by manager_client.rs.
    let mut request = json!({"command":action,"outputs":(!outputs.is_empty()).then_some(&outputs)});
    if action == "set-settings" {
        match (options.get("--config"), changed_settings(&options)?) {
            (Some(path), None) => request["config"] = read_config_file(Path::new(path))?,
            (None, Some(change)) => request["change"] = change,
            _ => bail!(
                "set-settings takes either --config FILE or some of --shared-processes true|false, --keep-recent COUNT, --keep-recent-for SECONDS"
            ),
        }
    } else if action == "change" {
        request["config"] = read_change(options.get("--config").map(Path::new))?;
    } else if action == "set-assignment" {
        let path = options
            .get("--config")
            .context("set-assignment requires --config")?;
        let body = read_config_file(Path::new(path))?;
        if body.get("version").is_some() {
            crate::config::require_config_version(&body)?;
        }
        // Check each assignment before sending and name its output on failure.
        let assignments = body["assignments"]
            .as_object()
            .context("set-assignment config needs an assignments object")?;
        let expected = body["expected_assignment"].as_object();
        for (name, assignment) in assignments
            .iter()
            .chain(expected.into_iter().flatten())
            .filter(|(_, assignment)| !assignment.is_null())
        {
            Assignment::parse(assignment)
                .with_context(|| format!("set-assignment config: assignment of {name}"))?;
        }
        crate::config::Wallpapers::edits_from_document(&body)
            .context("set-assignment config: wallpapers")?;
        request["config"] = body;
    } else if action == "set-wallpaper-audio" {
        let path = options
            .get("--config")
            .context("set-wallpaper-audio requires --config")?;
        let body = read_config_file(Path::new(path))?;
        // The sound passes the same checks as a saved wallpaper record.
        for key in ["audio", "expected_audio"] {
            if let Some(audio) = body.get(key) {
                crate::config::WallpaperAudio::parse(audio)
                    .with_context(|| format!("set-wallpaper-audio config: {key}"))?;
            }
        }
        request["config"] = body;
    } else if matches!(action.as_str(), "apply" | "desktop-policy") {
        let path = options
            .get("--config")
            .with_context(|| format!("{action} requires --config"))?;
        request["config"] = if action == "desktop-policy" {
            let file = File::from(rustix::fs::open(
                path,
                rustix::fs::OFlags::RDONLY
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC,
                rustix::fs::Mode::empty(),
            )?);
            ensure!(
                file.metadata()?.is_file(),
                "manager config must be a regular file"
            );
            let mut bytes = Vec::new();
            file.take(4097).read_to_end(&mut bytes)?;
            ensure!(bytes.len() <= 4096, "desktop policy exceeds byte limit");
            let value: Value = serde_json::from_slice(&bytes)?;
            desktop_policy::Policy::parse_mode(&value)?;
            value
        } else {
            intent::read_desired_file(Path::new(path))?
        };
    } else {
        ensure!(
            !options.contains_key("--config"),
            "--config is only valid with change, apply, desktop-policy, set-assignment, set-wallpaper-audio or set-settings"
        );
    }
    client::run(state_dir.as_deref(), &request)
}

/// Total time the CLI keeps retrying a request the controller has not taken yet.
const CLIENT_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// Whole `quiesce` (unit ExecStop) budget: handshake, bounded manager
/// steps, the subscription drain, the durable quiescent save and actual process exit. The save is
/// fsyncs that a loaded disk stalls for seconds (live 2026-11-23 13:34: a
/// clean Shared stop answered after a 12 s budget had run out and the unit
/// failed), so the budget is the release unit's stop window less the
/// ExecStop's own start: [`QUIESCE_BUDGET_SPARE`] seconds below
/// [`RELEASE_UNIT_TIMEOUT_STOP`] (decision `manager/quiesce-budget-unit-stop-window`).
const QUIESCE_CLIENT_BUDGET: Duration =
    Duration::from_secs(RELEASE_UNIT_TIMEOUT_STOP.as_secs() - QUIESCE_BUDGET_SPARE.as_secs());
/// `TimeoutStopSec=` of the release systemd unit; a test
/// keeps the two equal.
const RELEASE_UNIT_TIMEOUT_STOP: Duration = Duration::from_secs(30);
/// Part of the unit's stop window left to start the ExecStop client itself
/// (shell launcher plus engine exec on a loaded machine).
const QUIESCE_BUDGET_SPARE: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
use crate::service_supervisor::UNIT_QUERY_REAP_WAIT;
#[cfg(not(target_os = "linux"))]
const UNIT_QUERY_REAP_WAIT: Duration = Duration::ZERO;

/// Bounded manager steps during quiesce. Each Shared ExecStop attestation
/// shares a deadline between two unit queries and may reap one failed query.
/// The first attestation precedes the commit and readiness window and the
/// offer/accept exchange. The second precedes grace (including the final
/// readiness check and Shared root stop delivery), the minimum subscriber
/// drain after grace,
/// escalation reap, the shared audio and observer waits, and the final reply.
/// Durable Store I/O uses the remaining client budget.
const QUIESCE_MANAGER_BOUNDED: Duration = Duration::from_millis(
    (2 * (crate::service_supervisor::UNIT_QUERY_WAIT.as_millis()
        + UNIT_QUERY_REAP_WAIT.as_millis())
        + QUIESCE_COMMIT_WAIT.as_millis()
        + control::QUIESCE_ACCEPT_WAIT.as_millis()
        + SHUTDOWN_GRACE.as_millis()
        + control::SHUTDOWN_SUBSCRIPTION_DRAIN.as_millis()
        + ESCALATION_REAP.as_millis()
        + AudioOutput::DROP_JOIN_BOUND.as_millis()
        + crate::thread_stop::OBSERVER_CLOSE_BOUND.as_millis()
        + control::QUIESCE_REPLY_WAIT.as_millis()) as u64,
);
/// How long a Shared quiesce waits for a group candidate past `RetiringOld`
/// to commit, or for a root that ends on its own to retire.
const QUIESCE_COMMIT_WAIT: Duration = Duration::from_secs(2);
const _: () = assert!(
    QUIESCE_CLIENT_BUDGET.as_millis() > QUIESCE_MANAGER_BOUNDED.as_millis(),
    "every bounded manager step must fit the ExecStop budget"
);
const _: () = assert!(
    QUIESCE_CLIENT_BUDGET.as_millis() - QUIESCE_MANAGER_BOUNDED.as_millis() >= 1_000,
    "the ExecStop budget must leave at least one second for the durable save"
);

/// A command shared by the control dispatcher and the manager's internal callers.
#[derive(Debug)]
enum ManagerCommand {
    Apply {
        config: Value,
        outputs: Option<BTreeSet<String>>,
        origin: ApplyOrigin,
        /// Outputs whose assignment goes in the same revision.
        removed: BTreeSet<String>,
        /// Outputs the user chose a wallpaper for, with any origin.
        chosen: BTreeSet<String>,
    },
    RemoveAssignment {
        outputs: BTreeSet<String>,
    },
    Start {
        outputs: Option<BTreeSet<String>>,
    },
    Stop {
        outputs: Option<BTreeSet<String>>,
    },
    Recover {
        outputs: Option<BTreeSet<String>>,
    },
    Pause {
        outputs: Option<BTreeSet<String>>,
    },
    Resume {
        outputs: Option<BTreeSet<String>>,
    },
    DesktopPolicy {
        mode: desktop_policy::Mode,
    },
    Quiesce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyOrigin {
    Requested,
    /// The user chose these wallpapers for these outputs (`set-assignment`).
    Chosen,
    /// Apply replaces the sound records in the selected document's scope.
    Configuration {
        restricted: bool,
    },
    WallpaperAudio,
    /// The settings file asks for it. The document is complete for the outputs
    /// that differ; those that are not selected stay stopped.
    Settings,
    /// Restore the saved intent during manager start-up.
    Restore,
}

impl ManagerCommand {
    /// The explicitly selected outputs, or every output when absent.
    fn outputs(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Apply { outputs, .. }
            | Self::Start { outputs }
            | Self::Stop { outputs }
            | Self::Recover { outputs }
            | Self::Pause { outputs }
            | Self::Resume { outputs } => outputs.as_ref(),
            Self::RemoveAssignment { outputs } => Some(outputs),
            Self::DesktopPolicy { .. } | Self::Quiesce => None,
        }
    }

    /// The user chose these wallpapers for these outputs.
    fn chooses(&self) -> bool {
        matches!(
            self,
            Self::Apply {
                origin: ApplyOrigin::Chosen,
                ..
            }
        )
    }

    /// The desired document carried by an Apply.
    fn config(&self) -> Option<&Value> {
        match self {
            Self::Apply { config, .. } => Some(config),
            _ => None,
        }
    }

    /// The outputs whose assignment an Apply takes away.
    fn removed(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Apply { removed, .. } => Some(removed).filter(|names| !names.is_empty()),
            _ => None,
        }
    }

    /// The outputs the user chose a wallpaper for, among others.
    fn chosen(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::Apply { chosen, .. } => Some(chosen),
            _ => None,
        }
    }

    /// The document says something about the service itself.
    fn sets_manager(&self) -> bool {
        self.config()
            .is_some_and(|config| config.get("manager").is_some())
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Apply { .. } => "apply",
            Self::RemoveAssignment { .. } => "remove-assignment",
            Self::Start { .. } => "start",
            Self::Stop { .. } => "stop",
            Self::Recover { .. } => "recover",
            Self::Pause { .. } => "pause",
            Self::Resume { .. } => "resume",
            Self::DesktopPolicy { .. } => "desktop-policy",
            Self::Quiesce => "quiesce",
        }
    }
}

/// The intent under which an assignment would be activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Activation {
    Apply,
    Start,
    Recover,
}

fn send(stream: &mut UnixStream, value: &Value) -> Result<()> {
    send_until(stream, value, Instant::now() + Duration::from_secs(5))
}

fn send_until(stream: &mut UnixStream, value: &Value, deadline: Instant) -> Result<()> {
    let bytes = encode_frame(value, MAX_BYTES)?;
    crate::manager::write_bounded(stream, &bytes, manager_io_deadline(deadline))
}

thread_local! {
    static MANAGER_IO_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn manager_io_deadline(deadline: Instant) -> Instant {
    MANAGER_IO_DEADLINE
        .get()
        .map_or(deadline, |limit| limit.min(deadline))
}

/// Caps the worker socket waits of a synchronous manager phase. Shared group
/// polling can deliver commands and finish handoffs inside those phases.
struct ManagerIoDeadline(Option<Instant>);

impl ManagerIoDeadline {
    fn within(deadline: Instant) -> Self {
        Self(MANAGER_IO_DEADLINE.replace(Some(manager_io_deadline(deadline))))
    }
}

impl Drop for ManagerIoDeadline {
    fn drop(&mut self) {
        MANAGER_IO_DEADLINE.set(self.0);
    }
}

fn encode_frame(value: &Value, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() < limit, "manager message exceeds byte limit");
    bytes.push(b'\n');
    Ok(bytes)
}

/// One frame within the default 5 s: the tests' side of the worker socket.
#[cfg(test)]
fn receive(stream: &mut UnixStream, limit: usize) -> Result<Value> {
    receive_until(stream, limit, Instant::now() + Duration::from_secs(5), None)
}

fn receive_until(
    stream: &mut UnixStream,
    limit: usize,
    deadline: Instant,
    stop: Option<&wlr_platform::StopToken>,
) -> Result<Value> {
    let bytes = receive_bytes_until(stream, limit, deadline, stop)?;
    serde_json::from_slice(&bytes).context("manager protocol JSON")
}

/// Reads one frame without its newline, consuming nothing past it.
fn receive_bytes_until(
    stream: &mut UnixStream,
    limit: usize,
    deadline: Instant,
    stop: Option<&wlr_platform::StopToken>,
) -> Result<Vec<u8>> {
    stream.set_nonblocking(false)?;
    receive_rest_until(stream, Vec::new(), limit, deadline, stop)
}

/// One `frame` and the descriptors sent with it. The manager attaches them to
/// the frame's first byte, so that byte is read alone with a non-peek
/// `recvmsg` that has room for one descriptor more than any frame carries: a
/// peek, or the plain reads of the rest, would let the kernel drop them unseen.
fn receive_descriptor_frame_until(
    stream: &mut UnixStream,
    frame: DescriptorFrame,
    deadline: Instant,
    stop: Option<&wlr_platform::StopToken>,
) -> Result<(Value, Vec<OwnedFd>)> {
    stream.set_nonblocking(false)?;
    let start = loop {
        ensure!(
            !stop.is_some_and(wlr_platform::StopToken::is_stopped),
            "manager request cancelled"
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "manager frame deadline elapsed");
        stream.set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
        match crate::manager::receive_frame_start(stream, rustix::net::RecvFlags::empty()) {
            Ok(start) => break start.context("manager peer disconnected")?,
            Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    };
    let first = start.byte;
    let descriptors = start.descriptors(frame)?;
    let bytes = if first == b'\n' {
        Vec::new()
    } else {
        receive_rest_until(stream, vec![first], frame.limit(), deadline, stop)?
    };
    let value = serde_json::from_slice(&bytes).context("manager protocol JSON")?;
    Ok((value, descriptors))
}

/// [`receive_bytes_until`] of a frame whose first `bytes` were already read.
fn receive_rest_until(
    stream: &mut UnixStream,
    mut bytes: Vec<u8>,
    limit: usize,
    deadline: Instant,
    stop: Option<&wlr_platform::StopToken>,
) -> Result<Vec<u8>> {
    loop {
        ensure!(
            !stop.is_some_and(wlr_platform::StopToken::is_stopped),
            "manager request cancelled"
        );
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "manager frame deadline elapsed");
        stream.set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
        match crate::manager::read_frame_rest(
            stream,
            &mut bytes,
            limit,
            rustix::net::RecvFlags::empty(),
        ) {
            Ok(crate::manager::FrameRest::Complete) => {
                ensure!(
                    Instant::now() < deadline
                        && !stop.is_some_and(wlr_platform::StopToken::is_stopped),
                    "manager frame completed after cancellation/deadline"
                );
                return Ok(bytes);
            }
            Ok(crate::manager::FrameRest::Partial) => {}
            Ok(crate::manager::FrameRest::Closed) => bail!("manager peer disconnected"),
            Err(error) if crate::manager::transient_io(&error) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn check_peer(stream: &UnixStream, pid: Option<u32>) -> Result<()> {
    // The UID check is the control transport's own (SO_PEERCRED / getpeereid).
    ensure!(
        wlr_control::peer_uid(stream)? == rustix::process::geteuid().as_raw(),
        "manager socket peer has another UID"
    );
    if let Some(pid) = pid {
        let peer = crate::control_transport::peer_credentials(stream)?;
        ensure!(
            peer.pid.as_raw_pid() as u32 == pid,
            "manager worker peer PID mismatch"
        );
    }
    Ok(())
}

#[derive(Debug)]
struct WorkerHandshakeFailure {
    timed_out: bool,
    source: anyhow::Error,
}

impl std::fmt::Display for WorkerHandshakeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "worker handshake failed: {:#}", self.source)
    }
}

impl std::error::Error for WorkerHandshakeFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl WorkerHandshakeFailure {
    fn new(source: anyhow::Error, deadline: Instant) -> Self {
        Self {
            timed_out: Instant::now() >= deadline,
            source,
        }
    }
}

fn receive_worker_hello(
    stream: &mut UnixStream,
    pid: u32,
    token: &str,
    deadline: Instant,
) -> Result<()> {
    let hello = receive_until(stream, 4096, deadline, None)?;
    check_peer(stream, Some(pid))?;
    ensure!(
        hello["token"] == token && hello["pid"] == pid,
        "worker identity handshake mismatch"
    );
    Ok(())
}

/// The manager's end of one display process's identity handshake: the
/// private socket it connects to and the token it must present. The first
/// step of a generation's `Launching`; the socket path lives as long as this
/// value.
struct WorkerHandshake {
    listener: UnixListener,
    path: PathBuf,
    token: String,
}

impl WorkerHandshake {
    /// Binds the private socket for the process that will present `token`.
    fn open(directory: &Path, token: &str) -> Result<Self> {
        let path = directory.join(format!("w-{}.sock", &token[..16]));
        let listener = listener(&path)?;
        let handshake = Self {
            listener,
            path,
            token: token.to_owned(),
        };
        handshake.listener.set_nonblocking(true)?;
        Ok(handshake)
    }

    /// The socket path the process is told to connect to.
    fn path(&self) -> &Path {
        &self.path
    }

    /// Takes the process's connection if it is waiting, without blocking for
    /// one: `None` while `owned` runs and has not connected. An accepted
    /// connection must carry `owned`'s hello (its PID and the token) by
    /// `deadline`.
    ///
    /// # Errors
    /// `owned` exited before connecting, the hello is late or names another
    /// process or token, or the socket failed.
    fn poll_accept(&self, owned: &OwnedProcess, deadline: Instant) -> Result<Option<UnixStream>> {
        match self.listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_write_timeout(Some(Duration::from_secs(5)))?;
                receive_worker_hello(&mut stream, owned.id(), &self.token, deadline)?;
                Ok(Some(stream))
            }
            Err(error) if crate::manager::transient_io(&error) => {
                ensure!(
                    !readable([owned.exit_fd()], Duration::ZERO)?,
                    "worker exited during handshake"
                );
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Waits until `owned` connects and says hello, sleeping on the socket
    /// and the process's exit until `deadline`.
    ///
    /// # Errors
    /// As [`Self::poll_accept`], or the deadline passed first.
    fn accept_until(&self, owned: &OwnedProcess, deadline: Instant) -> Result<UnixStream> {
        use std::os::fd::AsFd;
        loop {
            if let Some(stream) = self.poll_accept(owned, deadline)? {
                return Ok(stream);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "worker handshake timed out");
            readable([self.listener.as_fd(), owned.exit_fd()], remaining)?;
        }
    }
}

impl Drop for WorkerHandshake {
    fn drop(&mut self) {
        // The socket only admits this handshake. A leftover file in the
        // private directory admits nothing: the listener is closed.
        let _ = fs::remove_file(&self.path);
    }
}

/// Waits up to `timeout` until one of `fds` is readable; an interrupted wait
/// reads as "none yet".
fn readable<const N: usize>(
    fds: [std::os::fd::BorrowedFd<'_>; N],
    timeout: Duration,
) -> Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let timeout = Timespec::try_from(timeout).context("poll timeout out of range")?;
    let mut polled = fds.map(|fd| PollFd::from_borrowed_fd(fd, PollFlags::IN));
    match poll(&mut polled, Some(&timeout)) {
        Ok(ready) => Ok(ready > 0),
        Err(rustix::io::Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A fresh token a display process presents in its hello.
fn worker_token() -> Result<String> {
    let mut entropy = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut entropy)?;
    Ok(entropy.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn listener(path: &Path) -> Result<UnixListener> {
    ensure!(
        path.as_os_str().len() < 104,
        "manager socket path exceeds Unix socket limit"
    );
    let socket = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(socket)
}

/// How a display process starts: launched for one assignment, or as the
/// manager's spare that waits for one (decision
/// `manager/output-change-parked-processes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStart {
    /// The bootstrap follows the hello at once.
    Launch,
    /// The bootstrap comes when a change adopts the process, if ever.
    Spare,
}

impl WorkerStart {
    /// The value of `--start`.
    fn arg(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Spare => "spare",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "launch" => Ok(Self::Launch),
            "spare" => Ok(Self::Spare),
            _ => bail!("unknown worker start {value:?}"),
        }
    }
}

/// How a spare's wait for its bootstrap ended.
#[derive(Debug, PartialEq, Eq)]
enum SpareWait {
    /// The manager wrote to the connection: a bootstrap or its end.
    Assigned,
    /// SIGINT/SIGTERM (also the manager's exit) stopped the process.
    Stopped,
}

/// Sleeps until the manager writes to `stream` or a termination signal
/// writes to `wake` (registered with [`crate::termination::wake_on_termination`]
/// after `stop`'s installation). Nothing else wakes it: a waiting spare has no
/// periodic wake-up.
fn await_spare_assignment(
    stream: &UnixStream,
    wake: &UnixStream,
    stop: &wlr_platform::StopToken,
) -> Result<SpareWait> {
    use rustix::event::{PollFd, PollFlags, poll};
    loop {
        // A signal before the wake was registered only set the flag.
        if stop.is_stopped() {
            return Ok(SpareWait::Stopped);
        }
        let mut fds = [
            PollFd::new(stream, PollFlags::IN),
            PollFd::new(wake, PollFlags::IN),
        ];
        match poll(&mut fds, None) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => return Err(error).context("waiting for the spare's bootstrap"),
        }
        if !fds[0].revents().is_empty() {
            return Ok(SpareWait::Assigned);
        }
        // Only a termination signal writes the wake.
        if !fds[1].revents().is_empty() {
            return Ok(SpareWait::Stopped);
        }
    }
}

/// The only word of a display process that was stopped before it read its
/// bootstrap: it started nothing. It never learned its ticket, so the manager
/// knows it by its stream (decision `manager/stopped-before-bootstrap`).
const NEVER_STARTED: &str = "never-started";

/// The GPU step a display process takes before its bootstrap: only a spare
/// takes one, the process GPU policy (the instance and the chosen adapter).
/// The device opens after the bootstrap, beside the content load
/// (`EarlyGpu::start` in the display path): an open device keeps driver
/// threads waking the waiting process.
trait GpuBeforeBootstrap {
    fn policy(&self);
}

/// The process's own GPU policy ([`crate::gpu_policy::process`]).
struct ProcessGpuPolicy;

impl GpuBeforeBootstrap for ProcessGpuPolicy {
    /// A refused policy is the launch's to report, as it would be without a
    /// spare.
    fn policy(&self) {
        if let Err(error) = crate::gpu_policy::process() {
            eprintln!("spare worker: GPU policy refused: {error:#}");
        }
    }
}

/// A display process from its hello to its bootstrap: a launch reads it at
/// once; a spare takes `gpu`'s policy step and sleeps until the manager
/// assigns it. `None` when the process was stopped first.
fn await_bootstrap(
    start: WorkerStart,
    stream: &mut UnixStream,
    stop: &wlr_platform::StopToken,
    gpu: &impl GpuBeforeBootstrap,
) -> Result<Option<(Value, Vec<OwnedFd>)>> {
    if start == WorkerStart::Spare {
        gpu.policy();
        let (wake, woken) = UnixStream::pair().context("creating the spare's stop wake")?;
        wake.set_nonblocking(true)?;
        let _wake = crate::termination::wake_on_termination(&wake)?;
        if await_spare_assignment(stream, &woken, stop)? == SpareWait::Stopped {
            return Ok(None);
        }
        wlr_content::load_trace::mark("spare-assigned");
    }
    let bootstrap = receive_descriptor_frame_until(
        stream,
        DescriptorFrame::Bootstrap,
        Instant::now() + Duration::from_secs(5),
        Some(stop),
    );
    // Stopped before it was given anything to show: nothing to clean up.
    if stop.is_stopped() {
        return Ok(None);
    }
    bootstrap.map(Some)
}

fn worker(options: BTreeMap<String, String>) -> Result<()> {
    ensure!(options.len() == 3, "invalid worker launch options");
    let start = WorkerStart::parse(options.get("--start").context("worker start missing")?)?;
    let socket = options
        .get("--connect")
        .context("worker control socket missing")?;
    let directory = Path::new(socket)
        .parent()
        .context("worker control socket directory missing")?;
    let token = options
        .get("--token")
        .context("worker control token missing")?;
    let parent = rustix::process::getppid().context("worker parent is no longer available")?;
    // Before the hello: from its first word on, this process stops on request
    // and with the manager, also while it waits for its bootstrap.
    let mut stop = wlr_platform::StopToken::default();
    let _signals = crate::termination::install(&mut stop)?; // Before clones/thread creation.
    // The manager's death stops this worker even if its socket end is missed
    // (decision `platform/macos-manager`).
    crate::process_supervisor::stop_with_parent(parent)?;
    let mut stream = UnixStream::connect(socket)?;
    check_peer(&stream, Some(parent.as_raw_pid() as u32))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    send(
        &mut stream,
        &json!({"token":token,"pid":std::process::id()}),
    )?;
    let Some((mut input, descriptors)) =
        await_bootstrap(start, &mut stream, &stop, &ProcessGpuPolicy)?
    else {
        // Said aloud: to the manager a silent exit is a cleanup in doubt. A
        // manager that is gone has nobody left to doubt it.
        if let Err(error) = send(&mut stream, &json!({"event":NEVER_STARTED})) {
            eprintln!("worker stopped before its bootstrap: {error:#}");
        }
        return Ok(());
    };
    let ticket = Ticket {
        request: input["request"]
            .as_u64()
            .context("worker request missing")?,
        connection: input["connection"]
            .as_u64()
            .context("worker connection missing")?,
    };
    let muted = input["desktop_muted"]
        .as_bool()
        .context("worker desktop mute missing")?;
    let media = worker_media_bootstrap(directory, &mut input)?;
    let run = |control: &WorkerControl,
               WorkerLaunch {
                   assignment,
                   sound,
                   shared,
               }| {
        let paths = install::WorkerPaths::from_bootstrap(&input["installation"])?;
        let global_pointer = input
            .get("pointer")
            .map(|value| {
                value
                    .as_bool()
                    .context("worker pointer switch must be a boolean")
            })
            .transpose()?
            .unwrap_or(wlr_control::protocol::ManagerSettings::DEFAULT_POINTER);
        let mut args = arguments(&assignment, &sound, &paths, global_pointer)?;
        // Sound analysis only for a wallpaper that reads the spectrum
        // (decision `audio/analysis-enabled-by-default`); the display process checks again after loading.
        let reactivity = audio_reactivity(&assignment, &sound);
        match analysis_source(&sound, &reactivity) {
            Some(source) => args.extend(["--audio-source".into(), source.to_owned()]),
            None if sound.analysis => {
                crate::audio::AnalysisReporter::new(Some(control))
                    .report(crate::audio::AnalysisReport::NotNeeded);
            }
            None => {}
        }
        control.set_show_terms(crate::manager::parking::ShowTerms::new(
            token,
            global_pointer,
            &sound,
        ))?;
        // Checked here so a refusal reaches the manager as this launch's failure.
        if let Some(socket) =
            crate::manager::audio_endpoint(DescriptorFrame::Bootstrap, &input, token, descriptors)?
        {
            let identity = crate::managed_audio::ipc::Identity::new(ticket.request, token)?;
            control.attach_hosted_sound(socket, identity)?;
        }
        if let Some((shared, resolved)) = shared {
            crate::run_wallpaper_group(
                args.into_iter(),
                Some(control.clone()),
                Some(shared),
                Some(resolved),
            )
        } else {
            crate::run_wallpaper(args.into_iter(), Some(control.clone()))
        }
    };
    run_worker_launch(stream, ticket, stop, muted, media, &input, run)
}

fn run_worker_launch(
    stream: UnixStream,
    ticket: Ticket,
    stop: wlr_platform::StopToken,
    muted: bool,
    media: MediaBootstrap,
    input: &Value,
    run: impl FnOnce(&WorkerControl, WorkerLaunch) -> Result<()>,
) -> Result<()> {
    run_worker_with_media(
        stream,
        ticket,
        stop,
        input["controller_audio"] == true,
        muted,
        Some(media),
        |control| {
            let launch = prepare_worker_launch(control, input, ticket)?;
            Ok(move |control: &WorkerControl| run(control, launch))
        },
    )
}

/// The launch's [`Containment`] from what its generation scope holds and how
/// the service epoch admitted it; every reachable pair has one value. A
/// browser scope holds its Web launch whatever the epoch's coverage (decision
/// `web/browser-scope-at-registration`).
fn containment_of(
    hold: owned_scope::Hold,
    admission: Option<service_recovery::Admission>,
) -> Result<Containment> {
    use crate::manager::containment::{NativeKind, WebContainment};
    use owned_scope::Hold;
    use service_recovery::Admission;
    let contained = |kind| {
        NativeKind::of(kind)
            .with_context(|| format!("service epoch admitted an uncontained kind {kind:?}"))
    };
    match (hold, admission) {
        (Hold::Browser(scope), None | Some(Admission::Web | Admission::Unsupported)) => {
            Ok(Containment::Web(WebContainment::Beneath(scope)))
        }
        (Hold::Browser(_), Some(Admission::Contained(kind))) => {
            bail!("a browser scope holds a Web launch, not a contained {kind:?} launch")
        }
        (Hold::Root, Some(Admission::Web)) => {
            bail!("a Web launch cannot hold its worker root in the generation scope")
        }
        (Hold::None, Some(Admission::Web)) => Ok(Containment::Web(WebContainment::Service)),
        (Hold::None, None | Some(Admission::Unsupported)) => Ok(Containment::Open),
        (Hold::None, Some(Admission::Contained(kind))) => {
            Containment::native(false, Some(contained(kind)?))
        }
        (Hold::Root, None | Some(Admission::Unsupported)) => Containment::native(true, None),
        (Hold::Root, Some(Admission::Contained(kind))) => {
            Containment::native(true, Some(contained(kind)?))
        }
    }
}

struct WorkerLaunch {
    assignment: Assignment,
    /// The sound of the wallpaper (decision `audio/sound-belongs-to-wallpaper`),
    /// from the bootstrap: muted for a group launched without sound.
    sound: crate::config::WallpaperAudio,
    shared: Option<(
        std::sync::Arc<group_runtime::Control>,
        wlr_content::ResolvedProject,
    )>,
}

fn prepare_worker_launch(
    control: &WorkerControl,
    input: &Value,
    ticket: Ticket,
) -> Result<WorkerLaunch> {
    // A group candidate opens its analysis capture only after the handoff.
    control.hold_analysis(input["analysis_held"] == true);
    control.set_containment(crate::manager::Containment::parse(input)?)?;
    let config = RuntimeConfig::parse_plan(&serde_json::to_vec(&input["config"])?)?;
    let sound = crate::config::WallpaperAudio::parse(&input["audio"])
        .context("worker bootstrap wallpaper sound")?;
    let (assignment, shared) = match config {
        RuntimeConfig::Independent(config) => {
            ensure!(
                config.assignments.len() == 1,
                "worker needs exactly one assignment"
            );
            (
                config
                    .assignments
                    .into_iter()
                    .next()
                    .context("worker assignment missing")?,
                None,
            )
        }
        RuntimeConfig::Shared(config) => {
            let containment = control.containment();
            ensure!(
                containment.held_by_generation(),
                "group worker requires its generation's own scope"
            );
            let mut plan = config.plan()?;
            ensure!(
                plan.groups.len() == 1 && plan.independent.is_empty(),
                "group bootstrap requires one explicit group"
            );
            let recipe = plan.groups.remove(0);
            containment
                .permits(recipe.source.project().kind())
                .context("group source kind outside its generation's scope")?;
            ensure!(
                input["shared_group"] == recipe.id.as_str(),
                "group bootstrap stable ID mismatch"
            );
            let members = project_group_bootstrap(
                &recipe,
                &input["members"],
                ticket,
                &input["recovered_subset"],
            )?;
            let assignment = group_root_assignment(recipe.id.as_str(), &members)?;
            let shared = control.install_group(members)?;
            (assignment, Some((shared, recipe.source)))
        }
    };
    Ok(WorkerLaunch {
        assignment,
        sound,
        shared,
    })
}

fn worker_media_bootstrap(directory: &Path, input: &mut Value) -> Result<MediaBootstrap> {
    let pending_until = input
        .get("media_pending_ms")
        .map(|value| {
            let ms = value
                .as_u64()
                .context("invalid worker media discovery wait")?;
            Instant::now()
                .checked_add(Duration::from_millis(ms))
                .context("worker media discovery deadline overflow")
        })
        .transpose()?;
    let update = input
        .as_object_mut()
        .and_then(|input| input.remove("media"));
    ensure!(
        update.is_none() || pending_until.is_none(),
        "worker bootstrap contains both a media snapshot and a discovery wait"
    );
    Ok(MediaBootstrap {
        directory: directory.to_owned(),
        update,
        pending_until,
    })
}

#[cfg(test)]
fn run_worker(
    stream: UnixStream,
    ticket: Ticket,
    stop: wlr_platform::StopToken,
    hosted: bool,
    muted: bool,
    run: impl FnOnce(&WorkerControl) -> Result<()>,
) -> Result<()> {
    run_worker_with_media(stream, ticket, stop, hosted, muted, None, |_| Ok(run))
}

fn run_worker_with_media<R>(
    stream: UnixStream,
    ticket: Ticket,
    stop: wlr_platform::StopToken,
    hosted: bool,
    muted: bool,
    media: Option<MediaBootstrap>,
    prepare: impl FnOnce(&WorkerControl) -> Result<R>,
) -> Result<()>
where
    R: FnOnce(&WorkerControl) -> Result<()>,
{
    // Preparation failures still retire over the wire. The run closure drops
    // partial resources before finish emits retirement.
    let discovery_pending = media
        .as_ref()
        .is_some_and(|media| media.pending_until.is_some());
    let WorkerConnection {
        control,
        wire,
        bootstrap,
    } = WorkerControl::connect_with_bootstrap(stream, ticket, stop, hosted, muted, media, prepare)?;
    let result = bootstrap.and_then(|run| {
        if discovery_pending && !control.wait_for_media() {
            return Ok(());
        }
        run(&control)
    });
    control.stills().finish();
    // The hosted sound ends with the run, whichever step attached it.
    let result = crate::web::finish(result, control.release_hosted_sound().map(drop));
    let result = control.as_requested(result);
    let notification = control.finish(&result);
    let joined = wire
        .join()
        .map_err(|_| anyhow::anyhow!("worker control thread panicked"))?;
    crate::web::finish(crate::web::finish(result, notification), joined)
}

fn project_group_bootstrap(
    recipe: &crate::config::shared::GroupRecipe<'_>,
    entries: &Value,
    root: Ticket,
    subset_marker: &Value,
) -> Result<Vec<(Assignment, Ticket)>> {
    let recovered_subset = match subset_marker {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        _ => bail!("invalid private recovered subset marker"),
    };
    let entries = entries
        .as_array()
        .context("group bootstrap member tickets missing")?;
    ensure!(
        !entries.is_empty()
            && if recovered_subset {
                entries.len() < recipe.members.len()
            } else {
                entries.len() == recipe.members.len()
            },
        "invalid group bootstrap member count"
    );
    let mut names = BTreeSet::new();
    let mut requests = BTreeSet::new();
    for entry in entries {
        let fields = entry.as_object().context("invalid member ticket")?;
        ensure!(
            fields.len() == 3
                && fields.contains_key("output")
                && fields.contains_key("request")
                && fields.contains_key("connection"),
            "unknown member ticket fields"
        );
        let name = entry["output"].as_str().context("invalid member name")?;
        ensure!(
            recipe.members.iter().any(|member| member.output == name) && names.insert(name),
            "unknown/duplicate member name"
        );
    }
    recipe
        .members
        .iter()
        .filter(|member| names.contains(member.output.as_str()))
        .zip(entries)
        .map(|(assignment, entry)| {
            ensure!(
                entry["output"] == assignment.output,
                "member ticket order mismatch"
            );
            let ticket = Ticket {
                request: entry["request"]
                    .as_u64()
                    .context("member request missing")?,
                connection: entry["connection"]
                    .as_u64()
                    .context("member connection missing")?,
            };
            ensure!(
                ticket.request != 0
                    && ticket.request != root.request
                    && requests.insert(ticket.request),
                "duplicate/shared root member ticket"
            );
            Ok(((*assignment).clone(), ticket))
        })
        .collect()
}

/// The assignment the root of Shared group `group` runs: the first member's,
/// since the members share one recipe (`compatible_recipe`: project, `fit`,
/// `position`, ...), under the group's output name and at the fastest
/// member's cadence. Its [`arguments`] are the root's command line.
fn group_root_assignment(group: &str, members: &[(Assignment, Ticket)]) -> Result<Assignment> {
    let (first, _) = members.first().context("group has no members")?;
    let mut assignment = first.clone();
    assignment.output = format!("@shared:{group}");
    assignment.fps = members
        .iter()
        .map(|(member, _)| member.fps)
        .max()
        .context("group has no cadence")?;
    // The group process caps its source at the fastest member;
    // each member's own mode and divisor travel in its view.
    assignment.fps_mode = wlr_platform::FpsMode::Cap;
    Ok(assignment)
}

/// The inputs to `resolve_assignment` and the content's pointer analysis.
struct PointerContent {
    project: PathBuf,
    preset: Option<PathBuf>,
    dependencies: BTreeMap<String, PathBuf>,
    properties: BTreeMap<String, wlr_content::PropertyValue>,
    assets: Option<PathBuf>,
}

impl PointerContent {
    fn matches(&self, assignment: &Assignment) -> bool {
        self.project == assignment.project
            && self.preset == assignment.preset
            && self.dependencies == assignment.dependencies
            && self.properties == assignment.properties
            && self.assets == assignment.assets
    }

    fn new(assignment: &Assignment) -> Self {
        Self {
            project: assignment.project.clone(),
            preset: assignment.preset.clone(),
            dependencies: assignment.dependencies.clone(),
            properties: assignment.properties.clone(),
            assets: assignment.assets.clone(),
        }
    }
}

fn analyze_assignment_pointer(assignment: &Assignment) -> Result<crate::pointer_input::PointerUse> {
    let source = crate::project_selection::resolve_assignment(assignment)?;
    crate::pointer_input::content_pointer_use(&source, assignment.assets.as_deref())
}

/// Whether the wallpaper of `assignment` reads the sound spectrum, by the
/// static analysis of its files (`wlr_content::audio_reactivity`); only asked
/// when `sound` has analysis on. Runs in the worker process before the
/// wallpaper loads, never in the manager loop.
pub(crate) fn audio_reactivity(
    assignment: &Assignment,
    sound: &crate::config::WallpaperAudio,
) -> Result<wlr_content::AudioReactivity> {
    if !sound.analysis {
        return Ok(wlr_content::AudioReactivity::NotReactive(
            "sound analysis is off",
        ));
    }
    let resolved = crate::project_selection::resolve_assignment(assignment)?;
    Ok(wlr_content::audio_reactivity(
        &resolved,
        assignment.assets.as_deref(),
    )?)
}

/// The `--audio-source` of the worker (decision `audio/analysis-enabled-by-default`): the configured monitor
/// (`default-monitor` when none) if analysis is on and the wallpaper is
/// audio-reactive, else none. An analysis error passes the source: the
/// display process decides from the prepared wallpaper and opens no capture
/// when nothing reads it, so the error never costs a reactive wallpaper its
/// analysis.
pub(crate) fn analysis_source<'a>(
    sound: &'a crate::config::WallpaperAudio,
    reactivity: &Result<wlr_content::AudioReactivity>,
) -> Option<&'a str> {
    let source = sound.analysis_source()?;
    match reactivity {
        Ok(reactivity) => reactivity.is_reactive().then_some(source),
        Err(error) => {
            eprintln!("sound analysis: audio reactivity unknown, keeping the monitor: {error:#}");
            Some(source)
        }
    }
}

/// The `background` command line of a manager worker: the assignment, its
/// wallpaper's sound, and the installation's helper paths the manager handed
/// over (decision `packaging/worker-paths-install-property`). A managed
/// worker has no `--audio-group`: its playback lease is its wallpaper's
/// (decision `audio/sound-belongs-to-wallpaper`).
fn arguments(
    assignment: &Assignment,
    sound: &crate::config::WallpaperAudio,
    paths: &install::WorkerPaths,
    global_pointer: bool,
) -> Result<Vec<String>> {
    fn path(path: &Path) -> Result<String> {
        Ok(path
            .to_str()
            .context("manager worker path is not UTF-8")?
            .to_owned())
    }
    let mut args = vec![
        "background".into(),
        path(&assignment.project)?,
        "--monitor".into(),
        assignment.output.clone(),
        "--forever".into(),
        "--presentation-mode".into(),
        assignment.presentation_mode.name().into(),
        "--audio-volume".into(),
        sound.volume.to_string(),
    ];
    match assignment.fps_mode.divisor() {
        // The divisor alone sets the rate; the worker refuses `--fps` beside it.
        Some(divisor) => args.extend([
            "--fps-mode".into(),
            assignment.fps_mode.name().into(),
            "--divisor".into(),
            divisor.get().to_string(),
        ]),
        None => {
            args.extend(["--fps".into(), assignment.fps.to_string()]);
            if assignment.fps_mode != wlr_platform::FpsMode::Cap {
                args.extend(["--fps-mode".into(), assignment.fps_mode.name().into()]);
            }
        }
    }
    args.extend(crate::project_selection::content_arguments(
        &assignment.dependencies,
        assignment.assets.as_deref(),
        paths.shader_worker.as_deref(),
    )?);
    args.extend(crate::project_selection::worker_arguments(assignment)?);
    if sound.mute {
        args.push("--mute".into());
    }
    // `--audio-source` is added by the caller from `analysis_source`.
    if let Some(sink) = &sound.sink {
        args.extend(["--audio-sink".to_owned(), sink.clone()]);
    }
    if let Some(identity) = &paths.shader_worker_identity {
        args.extend(["--shader-worker-identity".into(), identity.to_string()]);
    }
    if let Some(worker) = &paths.script_worker {
        args.extend(["--script-worker".into(), path(worker)?]);
    }
    if let Some(helper) = &paths.video_hwdec {
        args.extend(["--video-hwdec".into(), path(helper)?]);
    }
    // This runs in the worker after spawn. Only known or possible pointer
    // consumers need an explicit opt-out.
    if !crate::pointer_input::pointer_enabled(global_pointer, assignment.pointer)
        && crate::pointer_input::pointer_use_or_assume(analyze_assignment_pointer(assignment), drop)
            .takes()
    {
        args.extend(["--pointer".into(), "off".into()]);
    }
    // Absent config keeps the worker default (GPU conversion for eligible Video).
    if assignment.video_color != crate::video::VideoColor::default() {
        args.extend(["--video-color".into(), assignment.video_color.name().into()]);
    }
    if let (Some(helper), Some(runtime)) = (&paths.web_helper, &paths.web_runtime) {
        args.extend([
            "--web-helper".into(),
            path(helper)?,
            "--web-runtime".into(),
            path(runtime)?,
        ]);
    }
    if let Some(web) = &assignment.web {
        args.extend(["--web-renderer".into(), web.renderer_policy.name().into()]);
        if let Some(zone) = &web.timezone {
            args.extend(["--web-timezone".into(), zone.clone()]);
        }
    }
    // Only when not the default; a group root gets the group's placement
    // (one value for all members, `compatible_recipe`).
    args.extend(crate::placement::worker_arguments(
        &assignment.fit,
        assignment.position,
    ));
    // Only when not normal speed; a group root gets the group's one rate.
    // With hosted sound the worker's clock follows the actor, which gets the
    // same rate in `Start`.
    let rate = assignment.rate();
    if !rate.is_normal() {
        args.extend(["--playback-rate".into(), rate.to_string()]);
    }
    Ok(args)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Started; the process has not reported yet.
    Launched,
    /// The process reported that it waits for its output: nothing is shown,
    /// prepared or in exchange.
    Waiting,
    Content,
    Preparing,
    Prepared,
    Submitted,
    RetiringOld,
    Confirming,
    Active,
    Retiring,
    Failed,
    CleanupUnconfirmed,
    AudioHandoff,
}

impl Stage {
    /// Neither content nor source is started.
    fn before_preparation(self) -> bool {
        matches!(self, Self::Launched | Self::Waiting)
    }

    fn irreversible_handoff(self) -> bool {
        matches!(
            self,
            Self::RetiringOld | Self::Confirming | Self::AudioHandoff
        )
    }
}

/// Kernel-observed termination is diagnostic evidence, never a cleanup receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerExit {
    Code(i32),
    Signal { number: i32, core_dumped: bool },
    Unknown,
}

impl WorkerExit {
    fn observed(status: std::process::ExitStatus) -> Self {
        if let Some(code) = status.code() {
            Self::Code(code)
        } else if let Some(number) = status.signal() {
            Self::Signal {
                number,
                core_dumped: status.core_dumped(),
            }
        } else {
            Self::Unknown
        }
    }

    fn value(self) -> Value {
        match self {
            Self::Code(code) => json!({"kind":"exit-code","code":code}),
            Self::Signal {
                number,
                core_dumped,
            } => {
                json!({"kind":"signal","signal":number,"core_dumped":core_dumped})
            }
            Self::Unknown => json!({"kind":"unknown"}),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkerStop {
    NotRequested,
    Requested {
        kill_at: Instant,
    },
    Escalated,
    /// The process leaves its output parked instead of stopping (decision
    /// `manager/output-change-parked-processes`): `park` `nonce` was sent and
    /// its receipt is awaited until `deadline`; a refusal, the deadline, its
    /// end or any stop turns it into the stop it replaced.
    Parking {
        nonce: u64,
        deadline: Instant,
    },
    /// The process confirmed its park: no surface, paused, its report.
    Parked(owned_scope::ParkedReport),
}

/// How a process leaving its output was released: it ended, or it parked
/// and lives on without its surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Released {
    Exited,
    Parked,
}

/// What enforcing a root's stop deadline did. It reads nothing from the
/// root's stream: whoever reads that stream observes the exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootKill {
    /// No stop deadline is armed or it has not passed, the root already
    /// exited, or its stop is bounded by its scope or the shutdown.
    NotDue,
    /// SIGKILL was sent through the root's pidfd.
    Signalled,
    /// The root had exited before the kill; the status, if already reaped.
    Exited(Option<std::process::ExitStatus>),
    /// The kill failed and is retried after [`WORKER_KILL_RETRY_DELAY`].
    Failed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CandidateRetirement {
    None,
    /// The candidate's own outcome was handled. A successor can still need its scope.
    Quarantined,
    /// A successor's deadline stays in force across stop escalation and quarantine.
    Superseded,
}

/// Where a worker observation error was read; names its journal entry.
#[derive(Clone, Copy)]
enum ObservationContext {
    /// The poll that supervises a requested stop.
    Stop,
    /// Owned recovery or quarantine reading a retiring worker between polls.
    Retirement,
}

impl ObservationContext {
    fn journal_outcome(self) -> &'static str {
        match self {
            Self::Stop => "observing worker stop",
            Self::Retirement => "observing worker retirement",
        }
    }
}

#[derive(Default)]
struct WorkerStopFailures {
    retirement_observation: Option<String>,
    kill: Option<String>,
    /// The observation and signal errors already included in the output failure.
    recorded: std::cell::Cell<(bool, bool)>,
}

impl WorkerStopFailures {
    fn any(&self) -> bool {
        self.retirement_observation.is_some() || self.kill.is_some()
    }

    fn unrecorded(&self) -> bool {
        self.present() != self.recorded.get()
    }

    fn mark_recorded(&self) {
        self.recorded.set(self.present());
    }

    fn present(&self) -> (bool, bool) {
        (self.retirement_observation.is_some(), self.kill.is_some())
    }
}

/// What a display process fixed at its launch and keeps for its life: the
/// route of its wallpaper's sound (decision `audio/sound-belongs-to-wallpaper`)
/// and its pointer policy (decision `shared/web-groups`). Whether a running
/// process serves a wanted assignment, and whether a parked one can show it
/// again, are both read from it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Launched {
    /// The wallpaper record captured at launch; volume and mute follow it
    /// live, the route stays.
    sound: crate::config::WallpaperAudio,
    /// The process runs without the sound it records (a Shared group
    /// launched silent after sound failures): any sound change rebuilds it.
    silent: bool,
    /// The content takes the pointer in this process.
    takes_pointer: bool,
    /// Pointer input was enabled for it at launch.
    pointer_enabled: bool,
    /// The files of the wallpaper that it read.
    files: Option<topology_refusals::FilesVersion>,
}

impl Launched {
    /// Whether the process plays `wanted`: the same route, so volume and
    /// mute change live. One that runs without sound (`detached`: its
    /// hosted sound was detached in place since) plays only the very record
    /// it was launched with.
    fn plays(&self, wanted: &crate::config::WallpaperAudio, detached: bool) -> bool {
        if self.silent || detached {
            self.sound == *wanted
        } else {
            self.sound.same_route(wanted)
        }
    }

    /// Whether its pointer input matches the policy that `enabled` it now.
    fn pointer_serves(&self, enabled: bool) -> bool {
        self.pointer_enabled == (self.takes_pointer && enabled)
    }
}

/// Where the stops of wallpapers were made. They say nothing about another
/// session, another engine or other files.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StoppedIn {
    desktop: DesktopId,
    engine: String,
    /// What stopped, by output: the wallpaper with the version of its files.
    #[serde(default)]
    wallpapers: BTreeMap<String, String>,
}

impl StoppedIn {
    /// What is not known for certain is decided for the person: one more try.
    fn holds_in(&self, now: &Self) -> bool {
        self.engine == now.engine && self.desktop.compare(&now.desktop) == Sameness::Same
    }
}

/// How the graphics device ended a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuEnd {
    Lost,
    OutOfMemory,
}

struct Worker {
    output: String,
    owned: OwnedProcess,
    stream: UnixStream,
    /// The token the process presented at launch: the nonce of its audio
    /// endpoint, kept while it parks and shows again.
    token: String,
    ticket: Ticket,
    /// The accepted output revision this independent candidate was launched for.
    transaction_revision: Option<u64>,
    /// The worker was stopped by a removal command.
    removal_requested: bool,
    /// Preserve the first refusal even if a clean receipt follows in the same drain.
    removal_refusal: Option<String>,
    sequence: u64,
    /// The last sent media revision. Zero is an eligible scene with no update yet.
    media_sent: Option<u64>,
    /// The (ticket request, configure sequence) the last plain `activate` was sent for.
    activated: Option<(u64, u64)>,
    input: Vec<u8>,
    stage: Stage,
    /// Deadline for the current phase, including a graceful stop.
    deadline: Option<Instant>,
    prepare_limit: Duration,
    clean: Option<bool>,
    exit: Option<std::process::ExitStatus>,
    error: Option<String>,
    exhausted: Option<ResourceLimit>,
    /// The candidate's exhaustion is already in the output failure record.
    exhaustion_recorded: std::cell::Cell<bool>,
    // Failure of the previous worker that this handoff was waiting on.
    handoff_exhaustion: Option<String>,
    compositor_lost: bool,
    /// What ended the process was the graphics device.
    gpu_end: Option<GpuEnd>,
    closed: bool,
    stop: WorkerStop,
    /// A candidate can retain a cleanup barrier after its process stop was handled.
    candidate_retirement: CandidateRetirement,
    /// Its failure before the first frame has been judged: the wallpaper went
    /// back or stopped. The end of the process then says nothing more.
    refused: bool,
    stop_error: Option<String>,
    stop_failures: WorkerStopFailures,
    /// The (stage, outcome) of the last failure reported by the poll loop.
    /// Retirement observation and stop signal errors are deduplicated in `stop_failures`.
    failure_reported: std::cell::Cell<Option<(Stage, &'static str)>>,
    preflight: String,
    degraded: Option<String>,
    script_generation: u64,
    script_restarting: bool,
    /// What the process fixed at its launch: its wallpaper's sound and its
    /// pointer policy.
    launched: Launched,
    /// A live volume or mute change could not reach this generation: its
    /// sound is rebuilt, and it never counts as playing the wallpaper sound.
    sound_rebuild: bool,
    /// The user chose this wallpaper again after its files had changed.
    files_changed: bool,
    audio_hosted: bool,
    /// In-process Video or Web playback opened at launch (volume above 0,
    /// muted or not) and still possible.
    audio_audible: bool,
    /// The worker's hosted sound failed and was detached in place: it runs
    /// without sound (decision `audio/independent-sound-failure-keeps-picture`).
    audio_detached: Option<controller_audio::Detached>,
    /// The layers of its hosted sound as the ended actor left them: parked
    /// with the process, for the actor of its next show.
    sound_layers: Option<crate::managed_audio::CarriedLayers>,
    visual: VisualRecord,
    /// Presented-frame spacing the worker reported last (`frame-interval`).
    applied_interval: Option<Duration>,
    /// Measured frame rate the worker reported last (`frame-stats`).
    frame_stats: Option<wlr_platform::FrameStats>,
    /// Sound analysis state the worker reported last (`audio-analysis`).
    analysis: Option<wlr_control::protocol::AnalysisState>,
    /// What the worker reported last of its web page (`page-status`).
    page: wlr_control::protocol::PageStatus,
    /// Why requested surface-local pointer input is unavailable
    /// (`pointer-input`), for diagnostics only.
    pointer_unavailable: Option<String>,
    /// The X11 desktop profile the worker reported last (`desktop-stacking`),
    /// for diagnostics only.
    desktop_stacking: Option<wlr_control::protocol::DesktopStacking>,
    /// Playback rate the worker's own media clock runs at (`playback-rate`);
    /// a worker whose clock follows the hosted sound reports none.
    applied_rate: Option<wlr_control::protocol::PlaybackRate>,
    /// This candidate replaces a member of a running Shared process on its
    /// output, not an independent worker: past its first frame it waits in
    /// `RetiringOld` for that member to detach (transition 2 of decision
    /// `shared/auto-topology`), the other members keep running.
    replaces_member: bool,
}

#[derive(Debug, Clone, Copy)]
struct PendingVisualWithdrawal {
    ticket: Ticket,
    sequence: u64,
    request: wlr_platform::VisualWithdrawalRequest,
}

/// What the manager knows of a worker's native visual (decision `manager/worker-visual-state-per-configure`).
#[derive(Debug, Default)]
struct VisualRecord {
    /// Exact binding and withdrawal-fence support of the current configure
    /// sequence; a withdrawal names it, so it is cleared on every new sequence
    /// until the worker restates it.
    bound: Option<(wlr_platform::VisualBinding, bool)>,
    /// Logical size of the last binding; survives a new configure sequence and
    /// is dropped only with the surface (`waiting-for-output`), so a configure
    /// never leaves the desktop policy without the output size.
    logical: Option<[u32; 2]>,
    /// The request remains matchable until acknowledged, even after the audio slot is gone.
    withdrawal: Option<PendingVisualWithdrawal>,
    /// The old presenter acknowledged native withdrawal during an audio cut.
    withdrawn: bool,
}

impl VisualRecord {
    /// A worker that already reported `binding` for its current sequence.
    #[cfg(test)]
    fn reported(binding: wlr_platform::VisualBinding, supported: bool) -> Self {
        Self {
            bound: Some((binding, supported)),
            logical: Some(binding.size.css_size),
            withdrawal: None,
            withdrawn: false,
        }
    }

    /// Apply one worker event; `sequence` is the worker's current configure
    /// sequence (already advanced by a `configuring` event).
    fn observe(&mut self, request: u64, sequence: u64, event: &Value) -> Result<()> {
        ensure!(
            event["request"] == request,
            "visual worker request mismatch"
        );
        match event["event"].as_str() {
            Some("visual-state") => {
                ensure!(
                    event["sequence"] == sequence,
                    "visual binding geometry sequence mismatch"
                );
                let binding = crate::manager_visual::binding(&event["binding"])?;
                let supported = event["supported"]
                    .as_bool()
                    .context("visual capability missing")?;
                self.bound = Some((binding, supported));
                self.logical = Some(binding.size.css_size);
            }
            Some("configuring") => self.bound = None,
            Some("waiting-for-output") => {
                self.bound = None;
                self.logical = None;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Worker {
    const MAX_EVENT_BACKLOG: usize = 65_536;

    fn superseded(&self) -> bool {
        self.candidate_retirement == CandidateRetirement::Superseded
    }

    /// Bounds the successor's wait using the stop window already in progress.
    fn mark_superseded(&mut self) {
        if self.superseded() {
            return;
        }
        self.candidate_retirement = CandidateRetirement::Superseded;
        self.deadline = match self.stop {
            WorkerStop::Escalated => None,
            WorkerStop::Requested { kill_at } => Some(
                self.deadline
                    .map_or(kill_at, |deadline| deadline.min(kill_at)),
            ),
            // A candidate never parks.
            WorkerStop::NotRequested | WorkerStop::Parking { .. } | WorkerStop::Parked(_) => {
                let stop_by = Instant::now() + WORKER_STOP_GRACE;
                let retiring = matches!(
                    self.stage,
                    Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
                );
                Some(if retiring {
                    self.deadline
                        .map_or(stop_by, |deadline| deadline.min(stop_by))
                } else {
                    stop_by
                })
            }
        };
    }

    /// Whether the process leaving its output was released: it ended, or it
    /// confirmed its park. `None` while it still leaves.
    fn released(&self) -> Option<Released> {
        if self.exit.is_some() {
            Some(Released::Exited)
        } else if matches!(self.stop, WorkerStop::Parked(_)) {
            Some(Released::Parked)
        } else {
            None
        }
    }

    /// The process leaves its output parked: asked to, or confirmed. Such a
    /// process takes no command but `stop` and `status` (anything else is a
    /// wire error there): every sender skips it.
    fn leaves_parked(&self) -> bool {
        matches!(
            self.stop,
            WorkerStop::Parking { .. } | WorkerStop::Parked(_)
        )
    }

    /// Refuses `command` to a process that leaves its output parked
    /// ([`Self::leaves_parked`]), before anything reaches its wire.
    fn ensure_takes(&self, command: &str) -> Result<()> {
        ensure!(
            !self.leaves_parked() || matches!(command, "stop" | "status"),
            "a parking process takes no {command}"
        );
        Ok(())
    }

    /// Turns a park that cannot complete into the stop it replaced: refused
    /// or overdue at `now`, or the process ended or closed its control
    /// before it was taken into the parked set.
    fn settle_parking(&mut self, now: Instant) {
        let ended = self.exit.is_some() || self.closed;
        match self.stop {
            WorkerStop::Parking { deadline, .. } if ended || now >= deadline => {
                self.abandon_parking(if ended {
                    "it ended before its park receipt"
                } else {
                    "no park receipt in time"
                });
            }
            WorkerStop::Parked(_) if ended => {
                self.abandon_parking("it ended while it waited to be parked");
            }
            _ => {}
        }
    }

    /// The process stops instead of parking, as it would have without
    /// parking; the request's error is reconciled with its terminal receipt.
    fn abandon_parking(&mut self, reason: &str) {
        journal(&format!(
            "manager output {}: worker pid={} not parked: {reason}",
            self.output,
            self.owned.id()
        ));
        self.stop = WorkerStop::NotRequested;
        let _ = request_worker_stop(self, Ok(()));
    }

    /// Arms the stop deadline of a live root: at `stop_by` it is killed,
    /// unless its generation's scope bounds its stop.
    fn arm_stop_bound(&mut self, stop_by: Instant) {
        if self.stop == WorkerStop::NotRequested && self.exit.is_none() {
            self.stop = WorkerStop::Requested { kill_at: stop_by };
        }
    }

    /// Sends SIGKILL through the root's pidfd once its armed stop deadline
    /// has passed. The stream is left to its reader.
    fn kill_overdue_root(&mut self, now: Instant) -> RootKill {
        let WorkerStop::Requested { kill_at } = self.stop else {
            return RootKill::NotDue;
        };
        if self.exit.is_some() || now < kill_at {
            return RootKill::NotDue;
        }
        match self.owned.force_kill_with_outcome() {
            Ok(ForceKillOutcome::Signalled) => {
                self.stop = WorkerStop::Escalated;
                if !self.superseded() {
                    self.deadline = None;
                }
                RootKill::Signalled
            }
            Ok(ForceKillOutcome::Exited(exit)) => RootKill::Exited(exit),
            Err(error) => {
                self.stop = WorkerStop::Requested {
                    kill_at: Instant::now() + WORKER_KILL_RETRY_DELAY,
                };
                if self.stop_failures.kill.is_none() {
                    let reason = bounded(&error.context("worker stop escalation failed"));
                    self.journal_failure(&reason, "retrying SIGKILL");
                    self.stop_failures.kill = Some(reason);
                    if self.removal_requested && self.removal_refusal.is_none() {
                        self.removal_refusal =
                            Some(self.retirement_diagnostic("owned worker stop escalation failed"));
                    }
                }
                RootKill::Failed
            }
        }
    }

    /// An independent worker reads its own stream after the kill: a root
    /// that exited first may have sent its final receipt since the poll's
    /// first read, so it is drained before the exit decides cleanup.
    /// Returns whether SIGKILL was sent.
    fn settle_root_kill(&mut self, kill: RootKill) -> bool {
        match kill {
            RootKill::Signalled => true,
            RootKill::Exited(exit) => {
                self.observe_worker_stop();
                if let Some(exit) = exit {
                    self.exit = Some(exit);
                }
                false
            }
            RootKill::NotDue | RootKill::Failed => false,
        }
    }

    fn observe_worker_stop(&mut self) {
        let observed = apply_worker_events(self, record_retirement);
        self.finish_retirement_observation(observed, ObservationContext::Stop);
    }

    /// Keeps the first observation failure across retirement polls.
    fn record_observation_error(&mut self, error: &anyhow::Error, context: ObservationContext) {
        if self.stop_failures.retirement_observation.is_none() {
            let reason = bounded(error);
            self.journal_failure(&reason, context.journal_outcome());
            self.error.get_or_insert_with(|| reason.clone());
            self.stop_failures.retirement_observation = Some(reason);
        }
    }

    fn finish_retirement_observation(&mut self, observed: Result<()>, context: ObservationContext) {
        if let Err(error) = observed {
            self.record_observation_error(&error, context);
            // A broken transport or an overfull backlog can interrupt the
            // read before it gets to reap the child.
            if self.exit.is_none()
                && let Ok(exit) = self.owned.try_wait()
            {
                self.exit = exit;
            }
        }
    }

    /// A muted wallpaper keeps its playback open to unmute live, silent.
    fn holds_audible_playback(&self) -> bool {
        self.audio_audible
            && !self.launched.sound.mute
            && self.exit.is_none()
            && self.clean != Some(true)
    }

    fn record_video_audio(&mut self, event: &Value) {
        if event["request"] == self.ticket.request && video_without_audio(event) {
            self.audio_audible = false;
        }
    }

    fn retirement_diagnostic(&self, reason: &str) -> String {
        let exit = self.exit.map(WorkerExit::observed).map(WorkerExit::value);
        let mut diagnostic = format!(
            "{reason}; exit={}; clean_retirement={:?}",
            exit.map_or_else(|| "unobserved".into(), |exit| exit.to_string()),
            self.clean,
        );
        for (label, error) in [
            (
                "; stop_observation_error=",
                &self.stop_failures.retirement_observation,
            ),
            ("; stop_signal_error=", &self.stop_failures.kill),
        ] {
            if let Some(error) = error {
                diagnostic.push_str(label);
                diagnostic.extend(error.chars().take(256));
            }
        }
        diagnostic.push_str("; first_error=");
        diagnostic.push_str(self.error.as_deref().unwrap_or("none"));
        crate::manager::bounded_text(
            &diagnostic,
            wlr_control::protocol::MAX_PROBLEM_MESSAGE_BYTES,
        )
    }

    fn failure<'a>(&'a self, code: ProblemCode, reason: &'a str) -> (ProblemCode, Cow<'a, str>) {
        match (self.exhausted, self.handoff_exhaustion.as_deref()) {
            (Some(limit), _) => (
                ProblemCode::ResourceExhausted,
                Cow::Owned(format!("{} limit reached; {reason}", limit.name())),
            ),
            (None, Some(diagnostic)) => (ProblemCode::ResourceExhausted, Cow::Borrowed(diagnostic)),
            (None, None) if self.gpu_end == Some(GpuEnd::OutOfMemory) => {
                (ProblemCode::GpuOutOfMemory, Cow::Borrowed(reason))
            }
            (None, None) => (code, Cow::Borrowed(reason)),
        }
    }

    fn record_candidate_failure(
        &self,
        state: &mut Manager,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        let exhausted = code == ProblemCode::ResourceExhausted;
        state.failed(&self.output, code, reason)?;
        if exhausted {
            self.exhaustion_recorded.set(true);
        }
        Ok(())
    }

    fn record_quarantined_exhaustion(
        &self,
        state: &mut Manager,
        recovery: &mut owned_scope::Recovery,
    ) -> bool {
        let Some(output) = state.outputs.get_mut(&self.output) else {
            return false;
        };
        let diagnostic = self.retirement_diagnostic("owned worker failed during cleanup");
        let (code, diagnostic) = self.failure(ProblemCode::CleanupUnconfirmed, &diagnostic);
        let problem = crate::manager::problem(code, &diagnostic);
        recovery.explain_doubt(self.ticket.request, &problem);
        output.last_failure = Some(problem);
        self.stop_failures.mark_recorded();
        true
    }

    fn record_clean_quarantine_failure(&self, state: &mut Manager) -> Result<bool> {
        if self.clean != Some(true) || self.exit.is_none() || !self.stop_failures.unrecorded() {
            return Ok(false);
        }
        let diagnostic = self.retirement_diagnostic("quarantined worker failed during retirement");
        let (code, diagnostic) = self.failure(ProblemCode::ProcessExited, &diagnostic);
        state.failed(&self.output, code, &diagnostic)?;
        self.stop_failures.mark_recorded();
        Ok(true)
    }

    fn retirement_confirmed(&self) -> bool {
        // A reported limit can explain a nonzero exit after acknowledged cleanup.
        self.clean == Some(true)
            && self
                .exit
                .is_some_and(|status| status.success() || self.exhausted.is_some())
    }

    fn removal_outcome(&mut self, recovery: &owned_scope::Recovery) -> Option<Result<(), String>> {
        if !self.removal_requested {
            return None;
        }
        if let Some(reason) = self.removal_refusal.take() {
            return Some(Err(reason));
        }
        let confirmed = self.retirement_confirmed();
        let refusal = if self.clean == Some(false) || (self.exit.is_some() && !confirmed) {
            "owned worker cleanup was not confirmed"
        } else if self.stop == WorkerStop::Escalated && self.exit.is_none() {
            "owned worker retirement deadline elapsed"
        } else {
            // A held scope can still fail after the worker is reaped.
            return (confirmed && !recovery.has_generation(self.ticket.request)).then_some(Ok(()));
        };
        Some(Err(self.retirement_diagnostic(refusal)))
    }

    fn reported_clean_exhaustion(&self) -> bool {
        self.clean == Some(true) && self.exhausted.is_some()
    }

    fn confirmed_resource_exhaustion(&self) -> bool {
        self.reported_clean_exhaustion() && self.exit.is_some()
    }

    fn shutdown_failure(&self) -> Option<&str> {
        self.error
            .as_deref()
            .or(self.stop_failures.retirement_observation.as_deref())
            .or(self.stop_failures.kill.as_deref())
            .or_else(|| {
                if self.exhausted.is_some() {
                    Some("worker reported resource exhaustion")
                } else if self.exit.is_some_and(|exit| !exit.success()) {
                    Some("worker exited unsuccessfully")
                } else if self.clean == Some(false) || (self.exit.is_some() && self.clean.is_none())
                {
                    Some("worker exited without a clean retirement receipt")
                } else {
                    None
                }
            })
    }

    fn failed_or_finished(&self) -> bool {
        matches!(self.stage, Stage::Failed | Stage::CleanupUnconfirmed)
            || self.closed
            || self.exit.is_some()
            || self.clean.is_some()
            || self.error.is_some()
            || self.stop_error.is_some()
    }

    fn keeps_running(&self) -> bool {
        self.stage != Stage::Retiring && !self.failed_or_finished()
    }

    fn record_shutdown_failure(&self, state: &mut Manager) -> Result<()> {
        // Decision `manager/sigterm-exit-reflects-cleanup`.
        let Some(reason) = self.shutdown_failure() else {
            return Ok(());
        };
        let previous = state
            .outputs
            .get(&self.output)
            .and_then(|output| output.last_failure.as_ref());
        let code = previous.map_or(
            wlr_control::protocol::ProblemCode::ProcessExited,
            |failure| failure.code.clone(),
        );
        let reason = if self.error.is_some() || self.stop_failures.any() {
            "owned worker failed"
        } else {
            reason
        };
        let diagnostic = self.retirement_diagnostic(reason);
        let (code, diagnostic) = self.failure(code, &diagnostic);
        state.failed(&self.output, code, &diagnostic)?;
        self.stop_failures.mark_recorded();
        Ok(())
    }

    fn command_value(
        &mut self,
        command: &str,
        key: &str,
        value: Value,
        deadline: Instant,
    ) -> Result<()> {
        self.ensure_takes(command)?;
        let mut message = json!({"command":command,"sequence":self.sequence,"confirmation":1});
        message[key] = value;
        let deadline = deadline.min(Instant::now() + Duration::from_secs(5));
        let result = send_until(&mut self.stream, &message, deadline);
        crate::web::finish(
            result,
            self.stream.set_nonblocking(true).map_err(Into::into),
        )
    }

    fn send_media_frame(
        &self,
        update: &media::Update,
        write: impl FnOnce(&UnixStream, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.ensure_takes("media")?;
        let message =
            json!({"command":"media","sequence":self.sequence,"confirmation":1,"media":update});
        let frame = encode_frame(&message, WORKER_COMMAND_BYTES)?;
        // An optional frame must fit in one socket chunk so a timeout leaves no prefix.
        media_source::check_media_frame(&self.stream, &frame)?;
        let result = write(&self.stream, &frame);
        crate::web::finish(
            result,
            self.stream.set_nonblocking(true).map_err(Into::into),
        )
    }

    /// Sends a standalone update with a full turn for the Shared wire test.
    #[cfg(all(test, target_os = "linux"))]
    fn send_media(
        &mut self,
        snapshot: &media::Received,
        now: &impl Fn() -> Instant,
        write: impl FnOnce(&UnixStream, &[u8]) -> Result<()>,
    ) {
        self.send_media_with_budget(snapshot, now(), MEDIA_WRITE_LIMIT, write);
    }

    /// Returns true if this worker still needs the update after a short turn.
    fn send_media_with_budget(
        &mut self,
        snapshot: &media::Received,
        now: Instant,
        remaining: Duration,
        write: impl FnOnce(&UnixStream, &[u8]) -> Result<()>,
    ) -> bool {
        if self
            .media_sent
            .is_none_or(|sent| sent >= snapshot.update.revision)
            || self.failed_or_finished()
            || self.stage == Stage::Retiring
        {
            return false;
        }
        let update = snapshot.update_at(now);
        match self.send_media_frame(&update, write) {
            Ok(()) => self.media_sent = Some(update.revision),
            Err(_) if remaining < MEDIA_WRITE_MIN_TURN => return true,
            Err(error) => {
                self.media_sent = None;
                journal(&format!(
                    "{}: media disabled for worker pid={}: {error:#}",
                    media_source::DIAGNOSTIC_PREFIX,
                    self.owned.id()
                ));
            }
        }
        false
    }
    /// Sparse controller observations, independent of renderer/frame callbacks.
    fn trace_handoff(&self, event: &str) {
        self.trace_handoff_with_reason(event, None);
    }

    fn trace_handoff_with_reason(&self, event: &str, reason: Option<&str>) {
        let wall_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_nanos().to_string());
        let mut trace = json!({
            "event":event,"wall_unix_ns":wall_ns,"monotonic":format!("{:?}", Instant::now()),
            "pid":self.owned.id(),"request":self.ticket.request,"sequence":self.sequence,
            "stage":format!("{:?}", self.stage),"clean":self.clean,
            "exit_success":self.exit.map(|status| status.success()),
            "exit":self.exit.map(WorkerExit::observed).map(WorkerExit::value)
        });
        if let Some(reason) = reason {
            trace["reason"] = json!(reason);
        }
        eprintln!("manager-handoff {trace}");
    }

    fn report_failure(&self, reason: &str, outcome: &'static str) {
        let key = Some((self.stage, outcome));
        if self.failure_reported.replace(key) == key {
            return;
        }
        self.journal_failure(reason, outcome);
    }

    fn journal_failure(&self, reason: &str, outcome: &str) {
        let reason = bounded_reason(reason);
        journal(&format!(
            "manager output {}: worker pid={} request={} stage={:?} failed ({outcome}): {reason:?}",
            self.output,
            self.owned.id(),
            self.ticket.request,
            self.stage,
        ));
        self.trace_handoff_with_reason("failed", Some(&reason));
    }

    fn command(&mut self, command: &str) -> Result<()> {
        self.command_until(command, Instant::now() + Duration::from_secs(5))
    }
    /// Send `stop` to a worker whose channel was not seen closed before. A
    /// peer that hung up since (EPIPE/ECONNRESET: the stop signal sent just
    /// before, or its own retirement, ended it) has retired, not failed; its
    /// exit and receipts still have to prove that retirement (decisions
    /// `groups/stop-self-removed-root-not-failure`,
    /// `manager/stop-to-gone-worker-not-failure`).
    fn stop_command_until(&mut self, deadline: Instant) -> Result<()> {
        self.command_until("stop", deadline).or_else(|error| {
            if group_runtime::peer_gone(&error) {
                Ok(())
            } else {
                Err(error)
            }
        })
    }
    fn command_until(&mut self, command: &str, deadline: Instant) -> Result<()> {
        self.ensure_takes(command)?;
        let result = send_until(
            &mut self.stream,
            &json!({"command":command,"sequence":self.sequence,"confirmation":1}),
            deadline,
        );
        let restored = self
            .stream
            .set_nonblocking(true)
            .context("restoring worker poll mode");
        crate::web::finish(result, restored)?;
        if matches!(command, "activate" | "confirm-active" | "permit-audio") {
            self.trace_handoff(command);
        }
        Ok(())
    }

    fn activate_once(&mut self) -> Result<()> {
        // A reused worker gets a new ticket and restarts its sequences.
        let key = (self.ticket.request, self.sequence);
        if self.activated != Some(key) {
            self.command("activate")?;
            self.activated = Some(key);
        }
        Ok(())
    }

    #[cfg(test)]
    fn events(&mut self) -> Result<Vec<Value>> {
        self.event_batch().into_iter().collect()
    }

    fn event_batch(&mut self) -> Vec<Result<Value>> {
        let mut events = Vec::new();
        if let Err(error) = self.read_events(&mut events) {
            events.push(Err(error));
        }
        events
    }

    fn read_events(&mut self, events: &mut Vec<Result<Value>>) -> Result<()> {
        let was_exited = self.exit.is_some();
        // Quiesce can leave a complete line here for ordinary poll.
        self.decode_events(events)?;
        let mut chunk = [0; 4096];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    self.closed = true;
                    break;
                }
                // The end of the stream too: the peer left something of ours
                // unread, as a process stopped before its bootstrap does. All
                // it said was read before; its receipts still have to be there.
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {
                    self.closed = true;
                    break;
                }
                Ok(count) => {
                    self.input.extend_from_slice(&chunk[..count]);
                    self.decode_events(events)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.exit = self.owned.try_wait()?;
        if !was_exited && self.exit.is_some() {
            self.trace_handoff("owned-exit-observed");
            // Exit can race EAGAIN. Drain the completed stream before deciding
            // that the worker failed to acknowledge native cleanup.
            self.read_events(events)?;
        }
        Ok(())
    }

    fn decode_events(&mut self, events: &mut Vec<Result<Value>>) -> Result<()> {
        ensure!(
            self.input.len() <= Self::MAX_EVENT_BACKLOG,
            "worker event backlog exceeded"
        );
        while let Some(end) = self.input.iter().position(|byte| *byte == b'\n') {
            let event: Result<Value> =
                serde_json::from_slice(&self.input[..end]).map_err(Into::into);
            self.input.drain(..=end);
            match event {
                Ok(event) if event["event"] == NEVER_STARTED => {
                    events.extend(self.never_started_receipts().map(Ok));
                }
                event => events.push(event),
            }
        }
        Ok(())
    }

    /// [`NEVER_STARTED`] as the receipts it stands for: the source, which only
    /// a Shared root reports on its own, and the process, both clean.
    fn never_started_receipts(&self) -> impl Iterator<Item = Value> + use<> {
        let request = self.ticket.request;
        let shared = self.output.starts_with("@shared:");
        shared
            .then(|| json!({"event":"shared-source-retired","request":request,"clean":true}))
            .into_iter()
            .chain([json!({"event":"retired","request":request,"clean":true,"ok":true})])
    }
}

fn apply_worker_events(
    worker: &mut Worker,
    mut apply: impl FnMut(&mut Worker, &Value) -> Result<()>,
) -> Result<()> {
    let events = worker.event_batch();
    apply_worker_event_batch(
        events,
        is_worker_retirement_observation,
        |event, phase| match phase {
            WorkerEventBatchPhase::Normal => apply(worker, &event),
            WorkerEventBatchPhase::AfterError => {
                let previous_error = worker.error.take();
                let applied = record_retirement(worker, &event);
                worker.error = previous_error;
                applied
            }
        },
    )
}

enum WorkerEventBatchPhase {
    Normal,
    AfterError,
}

fn is_worker_terminal_receipt(event: &Value) -> bool {
    matches!(
        event["event"].as_str(),
        Some("retired" | "cleanup-unconfirmed")
    )
}

fn is_worker_retirement_observation(event: &Value) -> bool {
    is_worker_terminal_receipt(event) || event["event"] == "visual-withdrawn"
}

/// Keeps the first observation error while accepting subsequent observations
/// that can still establish retirement.
fn apply_worker_event_batch(
    events: Vec<Result<Value>>,
    retirement_observation: impl Fn(&Value) -> bool,
    mut apply: impl FnMut(Value, WorkerEventBatchPhase) -> Result<()>,
) -> Result<()> {
    let mut result = Ok(());
    for event in events {
        if result.is_ok() {
            result = event.and_then(|event| apply(event, WorkerEventBatchPhase::Normal));
        } else if let Ok(event) = event
            && retirement_observation(&event)
        {
            let _ = apply(event, WorkerEventBatchPhase::AfterError);
        }
    }
    result
}

type AcceptedWork = Box<dyn FnOnce(&mut Server) + Send>;

struct Server {
    /// The durable command's continuation, consumed before polling workers
    /// or dequeuing another request.
    accepted_work: Option<AcceptedWork>,
    state: Manager,
    desired: BTreeMap<String, Assignment>,
    /// Saved wallpaper records, written with `desired` (decision
    /// `audio/sound-belongs-to-wallpaper`).
    wallpapers: crate::config::Wallpapers,
    /// The wallpaper key of each desired output, resolved while its project
    /// was on disk.
    wallpaper_keys: wallpapers::WallpaperKeys,
    /// Records the command being executed replaces, saved by its intent write.
    pending_wallpapers: Option<BTreeMap<PathBuf, crate::config::WallpaperAudio>>,
    /// Outputs the command being applied takes only because their
    /// wallpaper's sound changes: a running independent worker that can take
    /// the sound live keeps running (decision `audio/sound-belongs-to-wallpaper`).
    sound_only_outputs: BTreeSet<String>,
    /// Outputs of the command being executed whose wallpaper the settings file
    /// names: it stays theirs, also when it fails and nothing was there before.
    named_by_file: BTreeSet<String>,
    shared_desired: Option<crate::config::shared::SharedConfig>,
    groups: BTreeMap<String, group_runtime::GroupWorker>,
    /// Make-before-break candidate generations by group id, prepared next to
    /// the running generation in `groups` (decision `shared/group-make-before-break`).
    group_candidates: BTreeMap<String, group_runtime::GroupWorker>,
    /// Kernel memory readings for the Shared fit estimate (decision `shared/group-candidate-fit`).
    memory_roots: wlr_host_env::memory::Roots,
    group_terminal: std::collections::VecDeque<group_runtime::TerminalRecord>,
    /// Sound health of each Shared group in its restart episode (decision `groups/exhausted-sound-failures-start-silent`).
    /// Launches owed after accepted changes, started once their outputs are
    /// free (decision `groups/running-change-internal-action`).
    /// The outputs the plan in effect goes around or keeps apart.
    planned_around: BTreeSet<String>,
    enabled: BTreeSet<String>,
    active: BTreeMap<String, Worker>,
    candidates: BTreeMap<String, Worker>,
    quarantine: Vec<Worker>,
    store: Store,
    directory: PathBuf,
    engine: File,
    revision: u64,
    pointer_analyses: RefCell<
        Vec<(
            PointerContent,
            Result<crate::pointer_input::PointerUse, String>,
        )>,
    >,
    status_reasons: RefCell<control::StatusReasons>,
    latency: latency::Tracker,
    #[cfg(test)]
    test_delays: latency::TestDelays,
    #[cfg(test)]
    test_counts: latency::TestCounts,
    #[cfg(test)]
    test_shared_planning: bool,
    unclean_owner: bool,
    /// Doubts about processes of the previous service, by output. They have no
    /// generation here: its census of processes or an accepted command answers
    /// them.
    previous_doubts: BTreeMap<String, doubt::Doubt>,
    uncertain: bool,
    /// The Store lags memory and was not written since: a worker left
    /// `active` or `candidates` after its exit (`active_exited`,
    /// `candidate_exited`) or `runtime_active` changed. The poll writes it
    /// at its end.
    store_owed: bool,
    /// `runtime_active` of the last Store this manager read or wrote. A poll
    /// that ends with another value owes a write (`poll_owned_recovery_saved`),
    /// whatever path gave or dropped the ownership.
    saved_runtime_active: bool,
    /// The stops as they were when the service began to leave: what fails
    /// afterwards is not the wallpaper's.
    leaving_stops: Option<BTreeMap<String, wlr_control::protocol::Problem>>,
    stopped_in: StoppedIn,
    /// Event-loop exit in serve, or the start of shutdown for direct callers.
    stopping_since: Option<Instant>,
    /// The last manager-wide error (decision `protocol/status-error-codes`).
    last_error: Option<wlr_control::protocol::Problem>,
    quiesce: Option<Quiesce>,
    /// Once the peer is re-attested, settlement shares the shutdown grace.
    quiesce_grace_deadline: Option<Instant>,
    quiesce_groups: Vec<u64>,
    audio: BTreeMap<String, controller_audio::Slot>,
    recovery: owned_scope::Recovery,
    service_epoch: Option<service_recovery::Epoch>,
    /// Boot-independent user intent (`serve --intent-dir`, decision `manager/intent-stored-outside-boot-store`).
    intent: Option<intent::IntentStore>,
    /// The person's settings file (`serve --settings`).
    settings: Option<std::sync::Arc<settings::Desk>>,
    /// A change that waits for an output to be free of its earlier process.
    held_change: Option<settings::HeldChange>,
    /// The start-up restore step is over: from now on every committed change
    /// is also recorded in `intent`.
    intent_restored: bool,
    /// Trusted helper paths of the installation, located at `serve`
    /// (decision `packaging/worker-paths-install-property`); unconfigured until then.
    installation: install::Installation,
    desktop: desktop_policy::Policy,
    /// Desktop signal sources (layout, idle, lock, battery, other audio); each runs only
    /// while the configuration can act on it and the desktop provides it.
    signals: desktop_signals::Signals,
    media: Option<media_source::Source>,
    media_seen: u64,
    media_retry: bool,
    desktop_delivery: BTreeMap<(u64, u64), Value>,
    /// Activity policy was running and might still owe a final resume.
    desktop_activity_pending: bool,
    desktop_wire_revision: u64,
    live_properties: properties::LiveProperties,
    /// Subscription events (other than status) awaiting publication.
    events: control::Outbox,
    /// The snapshot hub of the control loop, once it serves: a mutating
    /// command publishes its snapshot here before it answers, so a `status`
    /// read after the answer never shows the state before the command.
    hub: Option<std::sync::Arc<control::Hub>>,
    /// Pictures of the wallpapers on screen, for subscribers.
    pictures: pictures::Pictures,
    /// Fallbacks of accepted assignments and their rejections (decision `manager/rollback-before-first-frame`).
    rejections: rejection::Rejections,
    /// Whether each desired output may be given a process, and why not.
    attempts: BTreeMap<String, attempt::Attempts>,
    /// Outputs `forget-output` forgot whose worker is still retiring: their
    /// state record stays until the worker is reaped (the reap records its
    /// outcome there), then goes unless the cleanup was unconfirmed. Hidden
    /// from status meanwhile.
    forgetting: BTreeSet<String>,
    /// Every monitor the compositor ever reported (decision
    /// `manager/output-registry`).
    seen_outputs: output_registry::OutputRegistry,
    /// Where `seen_outputs` learns of monitors.
    output_source: output_registry::OutputSource,
    /// Content a Shared process refused after preparing it (decision
    /// `shared/auto-topology`, transition 7), read before anything is planned.
    refusals: topology_refusals::Refusals,
    /// Wakes the dispatch loop for in-process sources without an fd of their
    /// own (desktop signal sources, audio actors). `serve` replaces it with the control
    /// queue's waker so one fd covers every such source.
    waker: crate::wake::Waker,
}

/// Mutations enter the bounded dispatch queue in intake completion order.
/// A full queue or a wait longer than `max_wait` returns `busy` before execution.
#[derive(Clone, Copy)]
struct ControlQueue {
    capacity: usize,
    max_wait: Duration,
}

/// Time allowed to read each intake frame (hello and request).
const CONTROL_REQUEST_WAIT: Duration = Duration::from_secs(5);

impl ControlQueue {
    /// `max_wait` stays below the client's first-reply wait, so a queued
    /// client gets an answer or an explicit refusal before it gives up.
    const MANAGER: Self = Self {
        capacity: 16,
        max_wait: Duration::from_secs(8),
    };

    /// Starts the accept thread in front of the control intake. Intake threads
    /// serve read-only requests and queue mutations for the dispatch loop.
    /// `waker` is the loop's wake fd: every push and the accept thread's end
    /// raise it, as do the in-process sources that already hold it.
    fn spawn(
        self,
        socket: UnixListener,
        stop: wlr_platform::StopToken,
        front: std::sync::Arc<control::Front>,
        waker: crate::wake::Waker,
    ) -> Result<(thread::JoinHandle<Result<()>>, ControlReceiver)> {
        let (sender, receiver) = mpsc::sync_channel::<Queued>(self.capacity);
        let clock = front.clock.clone();
        let queue = ControlSender {
            sender,
            waker: waker.clone(),
        };
        let ended = crate::wake::WakeOnDrop(waker.clone());
        let accept =
            thread::Builder::new()
                .name("manager-accept".into())
                .spawn(move || -> Result<()> {
                    // The loop notices a dead accept thread without a tick.
                    let _ended = ended;
                    loop {
                        let (stream, _) = match socket.accept() {
                            Ok(accepted) => accepted,
                            Err(_) if stop.is_stopped() => return Ok(()),
                            // A dead accept thread would end the manager.
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue;
                            }
                            Err(error) => return Err(error.into()),
                        };
                        if stop.is_stopped() {
                            return Ok(());
                        }
                        if check_peer(&stream, None).is_err() {
                            continue;
                        }
                        front.admit(stream, &queue);
                    }
                })?;
        Ok((
            accept,
            ControlReceiver {
                receiver,
                max_wait: self.max_wait,
                waker,
                clock,
            },
        ))
    }
}

/// Producer side of the control queue. A successful push wakes the dispatch
/// loop, so intake code needs nothing beyond `try_send`.
#[derive(Clone)]
pub(super) struct ControlSender {
    sender: mpsc::SyncSender<Queued>,
    waker: crate::wake::Waker,
}

impl ControlSender {
    #[expect(
        clippy::result_large_err,
        reason = "the SyncSender::try_send contract: a refused request returns to its owner"
    )]
    pub(super) fn try_send(&self, queued: Queued) -> Result<(), mpsc::TrySendError<Queued>> {
        self.sender.try_send(queued)?;
        self.waker.wake();
        Ok(())
    }
}

pub(super) struct Queued {
    stream: UnixStream,
    /// Queue intake on the latency clock (real time for previews).
    since: Instant,
    incoming: control::Incoming,
}

struct ControlReceiver {
    receiver: mpsc::Receiver<Queued>,
    max_wait: Duration,
    /// Woken by every push and by the accept thread's end.
    waker: crate::wake::Waker,
    clock: latency::Clock,
}

impl ControlReceiver {
    /// Next connection with what the intake already read from it.
    fn next_control(
        &self,
        wait: Duration,
    ) -> Result<Option<control::Dispatch>, mpsc::RecvTimeoutError> {
        let queued = self.receiver.recv_timeout(wait)?;
        Ok(self.admit(queued))
    }

    /// Like [`ControlReceiver::next_control`] without waiting: `Ok(None)` is
    /// an empty queue, `Ok(Some(None))` a connection refused as busy.
    fn try_next_control(&self) -> Result<Option<Option<control::Dispatch>>, mpsc::TryRecvError> {
        match self.receiver.try_recv() {
            Ok(queued) => Ok(Some(self.admit(queued))),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn admit(&self, queued: Queued) -> Option<control::Dispatch> {
        let real_since = match &queued.incoming {
            control::Incoming::Request { real_since, .. }
            | control::Incoming::Change { real_since, .. } => *real_since,
            control::Incoming::Preview { .. } => queued.since,
        };
        if real_since.elapsed() > self.max_wait {
            queued.incoming.refuse_busy(
                &queued.stream,
                "manager busy: request waited too long in the control queue",
            );
            return None;
        }
        Some(control::Dispatch {
            stream: queued.stream,
            incoming: queued.incoming,
            since: queued.since,
            dequeued: self.clock.now(),
        })
    }
}

struct Quiesce {
    id: u64,
    stream: UnixStream,
    saved: Option<Value>,
    from_revision: u64,
}

/// The boot-independent intent directory can seed a new boot store.
fn serve(directory: &Path, intent: Option<&Path>, settings: Option<&Path>) -> Result<()> {
    let intent_directory = intent;
    let store = Store::open(directory)?;
    // The lock is held, so a socket here is what a manager left that has ended.
    // At once: to `quiesce` a socket nobody listens on is a service that leaves.
    let path = directory.join("manager.sock");
    match fs::symlink_metadata(&path) {
        Ok(info) => {
            ensure!(
                info.file_type().is_socket() && info.uid() == rustix::process::geteuid().as_raw(),
                "manager endpoint is not an owned socket"
            );
            fs::remove_file(&path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    store.prepare_boot_store()?;
    // A new boot starts with an empty boot Store: seed it from the saved
    // intent before the service epoch binds to it, so it is restored like a
    // Store of this boot (decision `manager/intent-stored-outside-boot-store`).
    let intent = match intent {
        Some(intent_dir) => {
            let intent = intent::IntentStore::open(intent_dir)?;
            intent::seed_boot_store(&store, intent.intent())?;
            Some(intent)
        }
        None => None,
    };
    let recovery = owned_scope::Recovery::probe_fence();
    // Before listener, helper handshakes or any backend admission. The same
    // writer lock remains held through recovery and the entire new manager.
    let service_epoch = service_recovery::bootstrap(&store, directory)?;
    let socket = listener(&path)?;
    let accept_wake = socket.try_clone()?;
    let mut stop = wlr_platform::StopToken::default();
    let _signals = crate::termination::install(&mut stop)?;
    // Records who sent the stop signal (decision `manager/sigterm-sender-check`); see `signal_stop_error`.
    let stop_origin = crate::signal_origin::Recorder::install()?;
    let supervisor = crate::signal_origin::supervisor_pid();
    // The dispatch loop sleeps in poll(2); the signal actions wake it here.
    let (signal_wake, signal_write) = UnixStream::pair()?;
    signal_wake.set_nonblocking(true)?;
    signal_write.set_nonblocking(true)?;
    let _signal_wake = crate::termination::wake_on_termination(&signal_write)?;
    drop(signal_write);
    let mut endpoint = EndpointWatch::new(&path)?;
    let accept_stop = wlr_platform::StopToken::default();
    let mut server = Server::restore(store, directory, DesktopId::current())?;
    match media_source::Source::start(directory, server.waker.task()) {
        Ok(source) => server.media = Some(source),
        Err(error) => journal(&format!(
            "{}: starting observer: {error}",
            media_source::DIAGNOSTIC_PREFIX
        )),
    }
    // Once per serve: the workers' paths are the installation's (decision `packaging/worker-paths-install-property`).
    server.installation = install::Installation::locate();
    let admission = crate::scene_admission::Launcher::new(
        server
            .engine
            .try_clone()
            .context("sharing the engine descriptor with scene admission")?,
        server.installation.shader_worker().map(Path::to_owned),
    );
    eprintln!("{}", server.installation.summary());
    server.enter_service(service_epoch, recovery);
    // Everything `status` reports is set before the Hub's first snapshot:
    // `status` is answered from it outside the queue, so state set later would
    // change the status without any request (decision `power/desktop-policy-before-first-snapshot`).
    // Automatic power reasons are on unless `desktop-policy off` was saved
    // (decision `power/auto-reasons-on-by-default`). A signal source the desktop does not provide (no
    // compositor layout adapter, no Wayland idle, no logind) is unavailable,
    // which counts as open at the full rate.
    let mode = desktop_policy::Policy::load_saved(&server.store)?
        .unwrap_or(desktop_policy::Mode::SERVICE_DEFAULT);
    server.configure_desktop(mode)?;
    server.intent = intent;
    // Seen monitors live next to the intent; the watch reports from now on
    // (decision `manager/output-registry`).
    server.load_output_registry()?;
    server.start_output_watch();
    // The manager starts what the user left enabled itself; no external
    // apply is needed (decision `manager/serve-starts-saved-intent`). A refusal stays visible in status and
    // does not stop the manager.
    if let Err(error) = server.restore_intent(&stop) {
        eprintln!("manager: start-up restore failed: {error:#}");
        server.last_error = Some(crate::manager::problem(
            wlr_control::protocol::ProblemCode::RestoreFailed,
            &bounded(&error),
        ));
    }
    server.intent_restored = true;
    // What the restore has started stays where the file asks for the same.
    if let Some(path) = settings {
        let copy = intent_directory.map(|directory| directory.join(settings::COPY));
        let home = wlr_host_env::user_dirs::home(wlr_host_env::user_dirs::Os::CURRENT, &|name| {
            std::env::var_os(name)
        });
        server.follow_settings(settings::Desk::new(path, copy, home)?)?;
        if let Err(error) = server.begin_with_settings(&stop) {
            eprintln!("manager: the settings do not act yet: {error:#}");
        }
    }
    let hub = std::sync::Arc::new(control::Hub::new(control::initial_snapshot(&server)));
    let front = std::sync::Arc::new(control::Front::new(
        std::sync::Arc::clone(&hub),
        server.registry_lister(),
        admission,
        accept_stop.clone(),
        server.latency.clock.clone(),
        server.settings.clone(),
    ));
    // One wake fd for the queue and every in-process source (desktop
    // signals, audio): the sources started above already hold it
    // (decision `manager/control-queue-shared-wakeup`).
    let (accept, receiver) = ControlQueue::MANAGER.spawn(
        socket,
        accept_stop.clone(),
        std::sync::Arc::clone(&front),
        server.waker.clone(),
    )?;
    server.hub = Some(std::sync::Arc::clone(&hub));
    let mut publisher = control::Publisher::new(std::sync::Arc::clone(&hub));
    let runtime_link = publish_runtime_link(&path);
    // From here on every command is answered. The restore above only launches
    // the wallpapers; nobody waits for them.
    #[cfg(target_os = "linux")]
    crate::service_supervisor::NOTICES.ready();
    let result = {
        publisher.publish(&mut server);
        let mut inputs = event_loop::LoopInputs {
            receiver: &receiver,
            signals: Some(&signal_wake),
            accept: Some(&accept),
            endpoint: Some(&mut endpoint),
        };
        event_loop::run(
            &mut server,
            &mut inputs,
            &mut publisher,
            &stop,
            &std::sync::atomic::AtomicU64::new(0),
        )
    };
    server.stopping_since = Some(Instant::now());
    let cause = if server.quiesce.is_none() && !stop.is_stopped() && server.session_over() {
        "session-over"
    } else {
        stop_cause(server.quiesce.is_some(), stop.is_stopped(), result.is_ok())
    };
    server.journal_stop_phase("loop-exit", format_args!(r#","cause":"{cause}""#));
    // Only a signal sets the stop flag inside the loop; quiesce breaks it with
    // `server.quiesce` and leaves the flag clear.
    let signal_stop = stop.is_stopped() && server.quiesce.is_none();
    let signal_failure = if signal_stop {
        signal_stop_error(&stop_origin, supervisor)
    } else {
        None
    };
    stop.stop();
    front.set_terminating();
    // Installed only now: any SIGINT/SIGTERM recorded from here on repeats a
    // stop already in progress (or arrives during quiesce) and escalates it.
    // Failure to install must not skip cleanup; it only loses the shortcut.
    let (_urgent_signals, urgent) = match crate::termination::install_urgent() {
        Ok((registration, urgent)) => (Some(registration), urgent),
        Err(error) => {
            journal(&format!("manager shutdown: {error:#}"));
            (None, wlr_platform::StopToken::default())
        }
    };
    let deadline = server
        .quiesce_grace_deadline
        .unwrap_or_else(|| Instant::now() + SHUTDOWN_GRACE);
    let cleanup = server.retire_until(Some(&receiver), &urgent, deadline);
    server.latency.refresh(|_, _| false);
    publisher.close(&mut server);
    accept_stop.stop();
    // Wake the exact listening kernel socket, even if its pathname was removed.
    // Never make shutdown depend on reconnecting through a mutable path/backlog.
    let wake = rustix::net::shutdown(&accept_wake, rustix::net::Shutdown::Both)
        .context("waking the owned manager listener");
    // The accept thread only waits in accept on this listener. The shutdown
    // above wakes it, and the stop flag also covers an accept already
    // returning. Peer checks use socket options and intake runs separately.
    let accepted = match wake {
        Ok(()) => match accept.join() {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("manager listener panicked")),
        },
        Err(error) => {
            drop(accept);
            Err(error)
        }
    };
    // Superseded transactions are queued only after the workers retired; give
    // their writers a minimum window even when that used up the grace.
    let drain_deadline = deadline.max(Instant::now() + control::SHUTDOWN_SUBSCRIPTION_DRAIN);
    let drained = hub.wait_for_subscribers(drain_deadline, &urgent);
    let cleanup = server.finish_stop(crate::web::finish(
        crate::web::finish(cleanup, accepted),
        drained,
    ));
    server.finish_settings(drain_deadline);
    server.finish_intent(drain_deadline, &urgent);
    let endpoint_cleanup = if cleanup.is_ok() {
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("removing owned manager endpoint"),
        }
    } else {
        Ok(())
    };
    let reply = if let Some(quiesce) = &server.quiesce {
        use wlr_control::protocol::{ErrorBody, Reply};

        let response = if result.is_ok() && cleanup.is_ok() && endpoint_cleanup.is_ok() {
            Ok(Reply::Quiesced {
                state_present: quiesce.saved.is_some(),
                from_revision: quiesce.from_revision,
                revision: server.revision,
            })
        } else {
            Err(ErrorBody::new(
                ErrorCode::Internal,
                "quiesce failed; no quiescence certificate",
            ))
        };
        control::quiesce_reply(&quiesce.stream, quiesce.id, response)
            .context("sending final quiesce reply")
    } else {
        Ok(())
    };
    if let Some(link) = runtime_link {
        // Removed only if it still points at this manager's socket.
        let _ = link.remove();
    }
    let finished = crate::web::finish(
        crate::web::finish(result, cleanup),
        crate::web::finish(endpoint_cleanup, reply),
    );
    let finished = match signal_failure {
        // Cleanup already ran; the failure only changes the exit status so the
        // supervisor sees an unrequested stop (decision `manager/sigterm-sender-check`).
        Some(error) => crate::web::finish(finished, Err(error)),
        None => finished,
    };
    drop((_urgent_signals, _signal_wake, stop_origin, _signals));
    // Server now holds only state and descriptors. OwnedProcess drops its
    // Child and pidfd without waiting. The observer and audio joins were taken
    // above, and accepting, subscriber drain and endpoint cleanup are over.
    server.journal_stop_phase(
        "exit",
        format_args!(
            r#","ok":{},"dropped_lines":{}"#,
            finished.is_ok(),
            crate::thread_stop::dropped_stderr_lines()
        ),
    );
    finished
}

fn stop_cause(quiesce: bool, signalled: bool, loop_ok: bool) -> &'static str {
    if quiesce {
        "quiesce"
    } else if loop_ok && signalled {
        "signal"
    } else {
        "error"
    }
}

/// Logs every signal stop with its sender and returns an error for a stop that
/// neither the supervisor, the terminal nor the manager itself requested
/// (decision `manager/sigterm-sender-check`). A cleanup by process name once
/// made the service manager exit 0 without a trace.
fn signal_stop_error(
    recorder: &crate::signal_origin::Recorder,
    supervisor: Option<u32>,
) -> Option<anyhow::Error> {
    use crate::signal_origin::{StopSource, classify, process_name, signal_name};
    let origin = recorder.origin(Duration::from_millis(50));
    let own = std::process::id();
    let source = classify(origin, supervisor, own);
    let signal = origin.map_or("signal", |origin| signal_name(origin.signal));
    let sender = origin.and_then(|origin| origin.sender);
    journal_stop(&format!(
        "manager-stop {}",
        json!({
            "event": "signal",
            "signal": signal,
            "sender_pid": sender.map(|sender| sender.pid),
            "sender_uid": sender.map(|sender| sender.uid),
            "sender_name": sender.map(|sender| process_name(sender.pid)),
            "supervisor_pid": supervisor,
            "source": match source {
                StopSource::Requested => "requested",
                StopSource::Foreign(_) => "foreign",
                StopSource::Unknown => "unknown",
            },
        })
    ));
    match source {
        StopSource::Foreign(sender) => Some(anyhow::anyhow!(
            "manager stopped by {signal} from pid {} ({}), not by its supervisor; \
             workers were retired, exiting with failure so the service can restart",
            sender.pid,
            process_name(sender.pid)
        )),
        StopSource::Requested | StopSource::Unknown => None,
    }
}

/// Notices when the manager's socket path is removed or replaced while the
/// manager still listens on the old inode: clients (CLI, GUI, `ExecStop`) can
/// no longer reach it. Reported once per change in the journal (decision `manager/sigterm-sender-check`).
///
/// The socket's directory is watched with inotify, whose fd wakes the event
/// loop: an idle manager does not wake to look (decision `manager/socket-path-inotify`). Without the
/// watch (inotify unavailable, the directory itself removed or moved) the
/// path is checked every [`Self::PERIOD`] instead.
struct EndpointWatch {
    path: PathBuf,
    identity: (u64, u64),
    notify: Option<DirectoryWatch>,
    next: Instant,
    reported: Option<Option<(u64, u64)>>,
}

impl EndpointWatch {
    const PERIOD: Duration = Duration::from_secs(1);

    fn new(path: &Path) -> Result<Self> {
        let identity = Self::identity(path).context("manager endpoint missing after bind")?;
        let notify = match path.parent().map(DirectoryWatch::new) {
            Some(Ok(watch)) => Some(watch),
            Some(Err(error)) => {
                eprintln!(
                    "manager: endpoint watch unavailable ({error}); checking {} every {:?}",
                    path.display(),
                    Self::PERIOD
                );
                None
            }
            None => None,
        };
        Ok(Self {
            path: path.to_owned(),
            identity,
            notify,
            next: Instant::now() + Self::PERIOD,
            reported: None,
        })
    }

    fn identity(path: &Path) -> Option<(u64, u64)> {
        fs::symlink_metadata(path)
            .ok()
            .map(|info| (info.dev(), info.ino()))
    }

    /// The fd the event loop polls while the directory is watched.
    fn fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        self.notify.as_ref().map(std::os::fd::AsFd::as_fd)
    }

    /// When the event loop must check without an fd: only while unwatched.
    fn next_check(&self) -> Option<Instant> {
        self.notify.is_none().then_some(self.next)
    }

    /// Looks at the path after a directory change, or on the period while
    /// unwatched; called once per loop iteration.
    fn check(&mut self) {
        let due = match &self.notify {
            Some(watch) => {
                let Drained { changed, lost } = watch.drain();
                if lost {
                    self.notify = None;
                }
                changed
            }
            None => Instant::now() >= self.next,
        };
        if !due {
            return;
        }
        self.next = Instant::now() + Self::PERIOD;
        if let Some(message) = self.observe(Self::identity(&self.path)) {
            eprintln!("manager: {message}");
        }
    }

    /// Returns a message when the endpoint changed since the last report.
    fn observe(&mut self, current: Option<(u64, u64)>) -> Option<String> {
        if current == Some(self.identity) {
            if self.reported.take().is_some() {
                return Some(format!("endpoint {} restored", self.path.display()));
            }
            return None;
        }
        if self.reported == Some(current) {
            return None;
        }
        self.reported = Some(current);
        Some(match current {
            None => format!(
                "endpoint {} was removed; this manager keeps running but clients cannot reach it",
                self.path.display()
            ),
            Some(_) => format!(
                "endpoint {} was replaced by another file; this manager keeps running but clients reach the other endpoint",
                self.path.display()
            ),
        })
    }
}

/// Publishes `$XDG_RUNTIME_DIR/wallarium/manager.sock` for client
/// discovery (decision `protocol/socket-discovery-order`). A link to another live manager is left alone
/// (decision `protocol/no-hijack-live-manager`), so a test or second manager cannot hijack discovery.
fn publish_runtime_link(socket: &Path) -> Option<wlr_control::discovery::PublishedLink> {
    let runtime = PathBuf::from(std::env::var_os(wlr_control::discovery::RUNTIME_DIR_ENV)?);
    if !runtime.is_absolute() {
        return None;
    }
    let link = wlr_control::discovery::runtime_link(&runtime);
    if control::foreign_live_link(&link, socket) {
        eprintln!(
            "manager: {} points to another live manager; not replaced",
            link.display()
        );
        return None;
    }
    match wlr_control::discovery::publish_runtime_link(&runtime, socket) {
        Ok(published) => Some(published),
        Err(error) => {
            eprintln!("manager: runtime link not published: {error}");
            None
        }
    }
}

fn bounded(error: &anyhow::Error) -> String {
    bounded_reason(&crate::manager::error_text(error))
}

fn bounded_reason(reason: &str) -> String {
    /// Holds a worker's whole reason (`manager::wire_reason`) with its context.
    const REASON_BYTES: usize = 2048;
    crate::manager::bounded_text(reason, REASON_BYTES)
}

#[cfg(test)]
thread_local! {
    static JOURNAL: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn journal(line: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr(), "{line}");
    #[cfg(test)]
    JOURNAL.with(|lines| lines.borrow_mut().push(line.to_owned()));
}

/// [`journal`] for the stop path: never waits for the journal stream
/// (`thread_stop::stderr_line_nonblocking`), so the stop phases cost no
/// uncounted wait (decision `manager/quiesce-budget-unit-stop-window`).
fn journal_stop(line: &str) {
    crate::thread_stop::stderr_line_nonblocking(line);
    #[cfg(test)]
    JOURNAL.with(|lines| lines.borrow_mut().push(line.to_owned()));
}

#[cfg(test)]
fn take_journal() -> Vec<String> {
    JOURNAL.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

fn stop_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Graceful window for owned workers and controller audio to retire. Includes
/// delivery of the IPC stop to Shared roots. The final Store write and audio
/// release have their own phases after this wait.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(6);
/// Bounded wait to reap owned roots and generation scopes after SIGKILL.
/// Any remaining controller audio shares one separate release deadline.
const ESCALATION_REAP: Duration = Duration::from_secs(3);

impl Server {
    /// Closes the intent directory on stop, before the quiesce reply: the
    /// last intent reaches its file within the subscriber drain's deadline
    /// (no budget term of its own), or sooner on an urgent stop. A write still
    /// stuck on the disk is only journaled: the boot Store holds the intent,
    /// so it changes neither the quiescence certificate nor the exit status.
    fn finish_intent(&mut self, deadline: Instant, urgent: &wlr_platform::StopToken) {
        let Some(intent) = self.intent.take() else {
            return;
        };
        let since = Instant::now();
        let flush = intent.close(deadline, urgent);
        self.journal_stop_phase(
            "intent-flush",
            format_args!(
                r#","settled":{},"wait_ms":{}"#,
                flush == intent::Flush::Settled,
                stop_millis(since.elapsed())
            ),
        );
    }

    /// Phase names and field keys are fixed. Any extra JSON fields include
    /// their leading comma and use booleans, integers, or fixed strings.
    fn journal_stop_phase(&self, phase: &str, fields: std::fmt::Arguments<'_>) {
        let elapsed_ms = self
            .stopping_since
            .map_or(0, |since| stop_millis(since.elapsed()));
        journal_stop(&format!(
            r#"manager-stop {{"event":"phase","phase":"{phase}","elapsed_ms":{elapsed_ms}{fields}}}"#
        ));
    }

    #[cfg(test)]
    fn terminate(
        &mut self,
        receiver: Option<&ControlReceiver>,
        urgent: &wlr_platform::StopToken,
    ) -> Result<()> {
        let deadline = self
            .quiesce_grace_deadline
            .unwrap_or_else(|| Instant::now() + SHUTDOWN_GRACE);
        let cleanup = self.retire_until(receiver, urgent, deadline);
        self.finish_stop(cleanup)
    }

    /// Gives workers and controller audio `SHUTDOWN_GRACE` to retire. A
    /// repeated signal (`urgent`) ends that wait early. If needed, SIGKILL
    /// is followed by `ESCALATION_REAP` to reap owned processes. Unconfirmed
    /// cleanup keeps the runtime marker for startup recovery. Leftover audio
    /// actors share one `AudioOutput::DROP_JOIN_BOUND` before the final Store write.
    fn retire_until(
        &mut self,
        receiver: Option<&ControlReceiver>,
        urgent: &wlr_platform::StopToken,
        deadline: Instant,
    ) -> Result<()> {
        let cleanup = self.terminate_owned_until(receiver, urgent, deadline);
        let detached = self.release_controller_audio(AudioOutput::DROP_JOIN_BOUND);
        self.journal_stop_phase("audio-released", format_args!(r#","detached":{detached}"#));
        if detached == 0 {
            cleanup
        } else {
            crate::web::finish(
                cleanup,
                Err(anyhow::anyhow!(
                    "manager shutdown: {detached} audio actors detached"
                )),
            )
        }
    }

    fn close_observers(&mut self) -> Result<()> {
        use crate::thread_stop::{OBSERVER_CLOSE_BOUND, deferred_observer_detached, drop_observer};

        let deadline = Instant::now() + OBSERVER_CLOSE_BOUND;
        // Wayland dispatch and teardown can be inside the backend when stop
        // is requested. Run the dependency's joining destructor off-thread.
        let watch = self
            .output_source
            .close()
            .map(|watch| ("output watch", drop_observer(watch)));
        let signals = self.signals.request_close();
        let media = self.media.take();
        #[cfg(target_os = "linux")]
        let media_detached = media.is_some_and(|source| source.close(deadline));
        #[cfg(not(target_os = "linux"))]
        let media_detached = {
            drop(media); // The unsupported source has no thread.
            false
        };
        let detached = usize::from(media_detached)
            + signals
                .into_iter()
                .chain([watch])
                .flatten()
                .map(|observer| usize::from(deferred_observer_detached(observer, deadline)))
                .sum::<usize>();
        self.journal_stop_phase(
            "observers-closed",
            format_args!(r#","detached":{detached}"#),
        );
        ensure!(
            detached == 0,
            "manager shutdown: observers detached ({detached})"
        );
        Ok(())
    }

    fn terminate_owned_until(
        &mut self,
        receiver: Option<&ControlReceiver>,
        urgent: &wlr_platform::StopToken,
        deadline: Instant,
    ) -> Result<()> {
        let mut cleanup = self.shutdown_until(deadline, Some(urgent));
        self.journal_stop_phase("grace-end", format_args!(r#","clean":{}"#, cleanup.is_ok()));
        if cleanup.is_ok() || !self.needs_recovery_hold() {
            return cleanup;
        }
        let kill = self.escalate_owned_exit();
        self.journal_stop_phase("escalated", format_args!(r#","kill_ok":{}"#, kill.is_ok()));
        if let Err(error) = kill {
            cleanup = crate::web::finish(cleanup, Err(error));
        }
        let deadline = Instant::now() + ESCALATION_REAP;
        let _io = ManagerIoDeadline::within(deadline);
        // Intake still serves read-only requests while owned work is reaped.
        loop {
            self.last_error = cleanup.as_ref().err().map(|error| {
                crate::manager::problem(
                    wlr_control::protocol::ProblemCode::ShutdownIncomplete,
                    &bounded(error),
                )
            });
            if let Err(error) = self.observe_owned_retirement() {
                self.last_error = Some(crate::manager::problem(
                    wlr_control::protocol::ProblemCode::ShutdownIncomplete,
                    &bounded(&error),
                ));
            }
            // Reaping after escalation cannot make the epoch clean (decision
            // `manager/sigterm-exit-reflects-cleanup`).
            if self.owned_processes_reaped().unwrap_or(false) {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = remaining.min(Duration::from_millis(25));
            match receiver.map(|receiver| receiver.next_control(wait)) {
                Some(Ok(Some(control::Dispatch {
                    stream, incoming, ..
                }))) => match incoming {
                    control::Incoming::Request { id, contract, .. }
                    | control::Incoming::Change { id, contract, .. } => {
                        control::refuse_terminating(control::Peer::new(&stream, contract), id);
                    }
                    control::Incoming::Preview { previews, ticket } => {
                        if let Some((stream, id)) = previews.take_waiter(ticket) {
                            control::refuse_terminating(control::Peer::release(&stream), id);
                        }
                    }
                },
                Some(
                    Ok(None)
                    | Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected),
                ) => {}
                None => thread::sleep(wait),
            }
        }
        let reaped = self.owned_processes_reaped().unwrap_or(false);
        self.journal_stop_phase("reap-end", format_args!(r#","reaped":{reaped}"#));
        crate::web::finish(
            cleanup,
            Err(anyhow::anyhow!(
                "forced manager exit: owned cleanup unconfirmed after escalation (all owned processes reaped: {reaped}); runtime marker kept for startup recovery"
            )),
        )
    }

    fn finish_stop(&mut self, cleanup: Result<()>) -> Result<()> {
        let cleanup = crate::web::finish(cleanup, self.close_observers());
        if cleanup.is_err() {
            return self.keep_unclean_store(cleanup);
        }
        self.save_clean_stop()
    }

    fn keep_unclean_store(&mut self, error: Result<()>) -> Result<()> {
        if self.quiesce.is_some() || self.uncertain || self.unclean_owner {
            return error;
        }
        // A failed generation without a scope may have gone away without an
        // intermediate history write. Save its output failure with the marker.
        crate::web::finish(
            error,
            self.durable_stop_save(|server| server.persist(None, true)),
        )
    }

    fn durable_stop_save(&mut self, save: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        self.journal_stop_phase("durable-save-begin", format_args!(""));
        let started = Instant::now();
        let saved = save(self);
        let save_ms = stop_millis(started.elapsed());
        self.journal_stop_phase(
            "durable-save-end",
            format_args!(r#","save_ms":{save_ms},"ok":{}"#, saved.is_ok()),
        );
        saved
    }

    /// SIGKILL every owned worker root through its pidfd and make every held
    /// generation scope due for `cgroup.kill`.
    fn escalate_owned_exit(&mut self) -> Result<()> {
        let mut result = Ok(());
        for worker in self
            .active
            .values_mut()
            .chain(self.candidates.values_mut())
            .chain(self.quarantine.iter_mut())
            .chain(self.groups.values_mut().map(|group| &mut group.worker))
            // A make-before-break candidate root (decision
            // `shared/group-candidate-generation-scope`).
            .chain(
                self.group_candidates
                    .values_mut()
                    .map(|group| &mut group.worker),
            )
        {
            if worker.exit.is_none() {
                result = crate::web::finish(result, worker.owned.force_kill());
            }
        }
        crate::web::finish(result, self.recovery.force_extinction())
    }

    /// Every owned worker exit is observed and no held generation process or
    /// scope member remains.
    fn owned_processes_reaped(&self) -> Result<bool> {
        let workers = self
            .active
            .values()
            .chain(self.candidates.values())
            .chain(self.quarantine.iter())
            .chain(self.groups.values().map(|group| &group.worker))
            .chain(self.group_candidates.values().map(|group| &group.worker))
            .all(|worker| worker.exit.is_some());
        Ok(workers && self.recovery.processes_extinct()?)
    }

    fn observe_owned_retirement(&mut self) -> Result<()> {
        let grouped = self.poll_groups();
        let audio = self.poll_controller_audio();
        let mut workers = Ok(());
        for worker in self
            .active
            .values_mut()
            .chain(self.candidates.values_mut())
            .chain(self.quarantine.iter_mut())
        {
            let was_reaped = worker.exit.is_some();
            workers = crate::web::finish(workers, observe_worker_retirement(worker));
            if !was_reaped
                && worker.exit.is_some()
                && self.recovery.shutdown_started()
                && !self.recovery.has_generation(worker.ticket.request)
            {
                workers =
                    crate::web::finish(workers, worker.record_shutdown_failure(&mut self.state));
            }
        }
        crate::web::finish(
            crate::web::finish(crate::web::finish(grouped, audio), workers),
            self.poll_owned_recovery(),
        )
    }
    fn needs_recovery_hold(&self) -> bool {
        self.has_unconfirmed_work() || (self.quiesce.is_some() && self.uncertain)
    }

    fn has_unconfirmed_work(&self) -> bool {
        !self.groups.is_empty()
            || !self.group_candidates.is_empty()
            || self.recovery.has_owners()
            || !self.audio.is_empty()
            || self
                .active
                .values()
                .chain(self.candidates.values())
                .chain(self.quarantine.iter())
                .any(|worker| worker.exit.is_none() || worker.clean != Some(true))
    }
    fn restore(store: Store, directory: &Path, desktop_id: DesktopId) -> Result<Self> {
        let (saved, boot) = match store.read()? {
            Some(bytes) => parse_boot_state(&bytes)?,
            None => (Value::Null, BootState::default()),
        };
        let BootState {
            confirmed,
            desired,
            wallpapers: saved_wallpapers,
            enabled,
            revision,
            runtime_active: unclean,
            failures,
            manager_power,
        } = boot;
        let mut state = Manager::restore(confirmed);
        let mut stops = Vec::new();
        let mut previous_doubts = BTreeMap::new();
        for assignment in &desired.assignments {
            state.outputs.entry(assignment.output.clone()).or_default();
        }
        for (name, reason) in failures {
            let output = state.outputs.entry(name.clone()).or_default();
            output.last_failure = Some(reason);
            let saved = &saved["failures"][&name];
            if let Some(unconfirmed) = saved.get("cleanup_unconfirmed") {
                let problem = crate::config::saved_failure(unconfirmed)?;
                previous_doubts.insert(name.clone(), doubt::Doubt::saved(problem, &name));
            }
            if let Some(required) = saved.get("recovery_required") {
                stops.push((name, crate::config::saved_failure(required)?));
            }
        }
        if unclean {
            for name in state.outputs.keys() {
                previous_doubts.insert(
                    name.clone(),
                    doubt::Doubt::new(
                        ProblemCode::PreviousManagerUnconfirmed,
                        "previous manager cleanup is unconfirmed; saved PIDs are not signalling authority",
                    )
                    .needed_by(name),
                );
            }
        }
        let mut desktop = desktop_policy::Policy::default();
        desktop.set_manager(manager_power)?;
        let engine = crate::process_supervisor::open_own_executable()?;
        let refusals = topology_refusals::Refusals::load(
            &store,
            topology_refusals::EngineVersion::of_executable(&engine)?,
        )?;
        let desired: BTreeMap<String, Assignment> = desired
            .assignments
            .into_iter()
            .map(|assignment| (assignment.output.clone(), assignment))
            .collect();
        let wallpaper_keys =
            wallpapers::WallpaperKeys::default().refreshed(&desired, std::iter::empty());
        let stopped_in = StoppedIn {
            desktop: desktop_id,
            engine: refusals.engine().to_owned(),
            wallpapers: BTreeMap::new(),
        };
        // Another session or another engine can show what failed here: the
        // wallpaper gets one new try.
        let before = saved
            .get(crate::config::STOPPED_IN_FIELD)
            .and_then(|saved| <StoppedIn as serde::Deserialize>::deserialize(saved).ok())
            .filter(|saved| saved.holds_in(&stopped_in));
        stops.retain(|(name, _)| {
            let stopped = before.as_ref().and_then(|saved| saved.wallpapers.get(name));
            let now = desired.get(name).map(topology_refusals::refusal_key);
            stopped.is_some() && stopped == now.as_ref().map(|key| &key.0)
        });
        let attempts = attempt::Attempts::restored(&desired, stops);
        Ok(Self {
            state,
            desired,
            wallpapers: saved_wallpapers,
            wallpaper_keys,
            accepted_work: None,
            pending_wallpapers: None,
            sound_only_outputs: BTreeSet::new(),
            named_by_file: BTreeSet::new(),
            enabled,
            shared_desired: None,
            groups: BTreeMap::new(),
            group_candidates: BTreeMap::new(),
            memory_roots: wlr_host_env::memory::Roots::system(),
            group_terminal: std::collections::VecDeque::new(),
            planned_around: BTreeSet::new(),
            active: BTreeMap::new(),
            candidates: BTreeMap::new(),
            quarantine: Vec::new(),
            store,
            directory: directory.to_owned(),
            engine,
            revision,
            latency: latency::Tracker::default(),
            pointer_analyses: RefCell::default(),
            status_reasons: RefCell::default(),
            #[cfg(test)]
            test_delays: latency::TestDelays::default(),
            #[cfg(test)]
            test_counts: latency::TestCounts::default(),
            #[cfg(test)]
            test_shared_planning: false,
            unclean_owner: unclean,
            previous_doubts,
            uncertain: false,
            store_owed: false,
            saved_runtime_active: unclean,
            leaving_stops: None,
            stopped_in,
            stopping_since: None,
            last_error: None,
            quiesce: None,
            quiesce_grace_deadline: None,
            quiesce_groups: Vec::new(),
            audio: BTreeMap::new(),
            pictures: pictures::Pictures::default(),
            recovery: owned_scope::Recovery::default(),
            service_epoch: None,
            intent: None,
            settings: None,
            held_change: None,
            intent_restored: false,
            installation: install::Installation::unconfigured(),
            desktop,
            signals: desktop_signals::Signals::new(desktop_signals::Environment::for_manager()),
            media: None,
            media_seen: 0,
            media_retry: false,
            desktop_delivery: BTreeMap::new(),
            desktop_activity_pending: false,
            desktop_wire_revision: 0,
            live_properties: properties::LiveProperties::default(),
            events: control::Outbox::default(),
            hub: None,
            rejections: rejection::Rejections::default(),
            attempts,
            forgetting: BTreeSet::new(),
            // Keep start-up observations here until `serve` selects the registry store.
            seen_outputs: output_registry::OutputRegistry::default(),
            output_source: output_registry::OutputSource::default(),
            refusals,
            waker: crate::wake::Waker::new().context("creating manager loop wake fd")?,
        })
    }

    /// Takes the service over: its epoch and generation fence, then the
    /// answer to what the previous manager left in doubt.
    fn enter_service(&mut self, epoch: service_recovery::Epoch, recovery: owned_scope::Recovery) {
        self.service_epoch = Some(epoch);
        self.recovery = recovery;
        self.settle_previous_cleanup();
    }

    /// The previous manager marked its Store clean, and the start-up census
    /// found nothing in the service older than this manager: only both
    /// together say that no process of an earlier one is left, which answers
    /// every doubt about their end. A stop that waits for the user (a restart
    /// limit, a wallpaper that failed before its first frame) stays (decision
    /// `manager/quiesce-refuses-by-fact`).
    fn settle_previous_cleanup(&mut self) {
        if self.unclean_owner
            || !self
                .service_epoch
                .as_ref()
                .is_some_and(service_recovery::Epoch::previous_processes_gone)
        {
            return;
        }
        for name in std::mem::take(&mut self.previous_doubts).into_keys() {
            eprintln!(
                "manager output {name}: no process of the previous service is left; its cleanup needs no recover"
            );
            self.store_owed = true;
        }
    }

    /// Applies this boot's saved desired state through the ordinary command
    /// path on an internal connection: only the saved-enabled outputs start
    /// (`saved_intent_decision`, or the recovered epoch's exactly-once
    /// decision after a crash). Nothing saved, nothing to do.
    fn restore_intent(&mut self, stop: &wlr_platform::StopToken) -> Result<()> {
        let Some(bytes) = self.store.read()? else {
            return Ok(());
        };
        let saved: Value = serde_json::from_slice(&bytes)?;
        if saved["desired"]["assignments"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            return Ok(());
        }
        let config = crate::config::canonical_desired(&saved["desired"])?;
        self.request_with(
            &mut control::ControlConn::internal(),
            ManagerCommand::Apply {
                config,
                outputs: None,
                origin: ApplyOrigin::Restore,
                removed: BTreeSet::new(),
                chosen: BTreeSet::new(),
            },
            stop,
        )
    }

    fn persist(&mut self, confirmed: Option<&Config>, runtime_active: bool) -> Result<()> {
        // `desired` is the one source of every assignment; the Shared
        // document follows it (independent outputs change next to groups).
        self.sync_shared_desired()?;
        self.desktop
            .retain(&self.desired.keys().cloned().collect())?;
        ensure!(
            !self.uncertain,
            "state replacement durability requires recovery"
        );
        let revision = self
            .revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        let current = self.state.confirmed();
        let failures = self.saved_output_failures(false);
        // Groups are the manager's topology plan, never saved intent
        // (decision `shared/auto-topology`).
        let desired = Config {
            assignments: self.desired.values().cloned().collect(),
        }
        .encode()?;
        let mut desired = serde_json::from_slice::<Value>(&desired)?;
        // Machine-wide power settings live in the desired document; written
        // only when they differ from the defaults.
        self.desktop.manager().store_into(&mut desired);
        let (wallpapers, wallpaper_keys) = self.next_wallpapers();
        let intent_desired = desired.clone();
        let mut doc = json!({"version":crate::config::STORE_VERSION,"revision":revision,
            "confirmed":serde_json::from_slice::<Value>(&confirmed.unwrap_or(&current).encode()?)?,
            "previous_confirmed":serde_json::from_slice::<Value>(&current.encode()?)?,
            "desired":desired,
            "enabled":self.enabled,"runtime_active":runtime_active,"failures":failures});
        wallpapers.save_into(&mut doc)?;
        self.save_stopped_in(&mut doc)?;
        match self.write_store(&mut doc, true)? {
            Durability::Durable => {
                self.wallpaper_keys = wallpaper_keys;
                self.pending_wallpapers = None;
                #[cfg(test)]
                self.latency.clock.advance(self.test_delays.persist);
                self.latency.intent_saved(revision);
                #[cfg(test)]
                if let Some(after_intent_saved) = self.test_delays.after_intent_saved.take() {
                    after_intent_saved();
                }
                self.revision = revision;
                self.saved_runtime_active = runtime_active;
                // The owed write is done only if this one carries the
                // current `runtime_active`, not a caller's earlier value.
                if runtime_active == self.runtime_active() {
                    self.store_owed = false;
                }
                self.note_stopped(false);
                // Once startup has restored the enabled set, a committed
                // Store update can also update the disk-backed intent. Shared
                // retirement can save failure facts during an accepted quiesce;
                // keep those saves in the runtime Store before the reply.
                if self.intent_restored
                    && self.quiesce.is_none()
                    && let Some(intent) = &mut self.intent
                {
                    // Handed to the intent writer, not written here. Not a
                    // failure of this transaction: the boot Store already
                    // holds it and rolling memory back would split the two.
                    if let Err(error) = intent.record(intent::Intent {
                        desired: intent_desired,
                        enabled: self.enabled.clone(),
                        wallpapers: self.wallpapers.clone(),
                    }) {
                        eprintln!("manager: saving boot-independent intent failed: {error:#}");
                    }
                }
                Ok(())
            }
            Durability::VisibleNotSynced(reason) => {
                // Visible: memory follows what a restart would read.
                self.wallpaper_keys = wallpaper_keys;
                self.pending_wallpapers = None;
                self.uncertain = true;
                bail!("new manager state is visible but durability is unknown: {reason}")
            }
        }
    }

    /// The saved stops of `document` hold in this session with this engine.
    fn save_stopped_in(&mut self, document: &mut Value) -> Result<()> {
        let stopped: BTreeMap<String, String> = document["failures"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, failure)| failure.get("recovery_required").is_some())
            .filter_map(|(name, _)| {
                Some((
                    name.clone(),
                    self.attempts.get(name)?.wanted_key().0.clone(),
                ))
            })
            .collect();
        let fields = document
            .as_object_mut()
            .context("saved state is not an object")?;
        if !stopped.is_empty() {
            self.stopped_in.wallpapers = stopped;
            if self.stopped_in.desktop.is_partial() {
                self.stopped_in.desktop = DesktopId::current();
            }
            fields.insert(
                crate::config::STOPPED_IN_FIELD.into(),
                serde_json::to_value(&self.stopped_in)?,
            );
        } else {
            fields.remove(crate::config::STOPPED_IN_FIELD);
        }
        Ok(())
    }

    fn keep_leaving_stops(&mut self) {
        self.leaving_stops = Some(
            self.attempts
                .iter()
                .filter_map(|(name, attempts)| Some((name.clone(), attempts.saved_stop()?.clone())))
                .collect(),
        );
    }

    /// The doubt the next manager inherits about the last process of `name`.
    /// An unclean marker says the same about every output.
    fn persistable_doubt(&self, name: &str) -> Option<&wlr_control::protocol::Problem> {
        if self.unclean_owner || self.restart_pending(name) {
            return None;
        }
        self.previous_doubts
            .get(name)
            .or_else(|| self.recovery.own_doubt(name))
            .filter(|doubt| doubt.stands_for(name))
            .map(|doubt| &doubt.problem)
    }

    fn saved_output_failures(&self, independent_only: bool) -> serde_json::Map<String, Value> {
        self.state
            .outputs
            .iter()
            .filter_map(|(name, output)| {
                let independent =
                    self.desired_group_of(name).is_none() && !self.output_held_by_group(name);
                if independent_only && !independent {
                    return None;
                }
                let required = match &self.leaving_stops {
                    Some(stops) => stops.get(name),
                    None => self
                        .attempts
                        .get(name)
                        .and_then(attempt::Attempts::saved_stop),
                };
                let doubt = independent.then(|| self.persistable_doubt(name)).flatten();
                let mut failure = json!(output.last_failure.as_ref().or(required).or(doubt)?);
                if let Some(doubt) = doubt {
                    failure["cleanup_unconfirmed"] = json!(doubt);
                }
                if let Some(required) = required {
                    // The boot Store's failure object carries the explicit
                    // recovery requirement separately from the last diagnostic.
                    failure["recovery_required"] = json!(required);
                }
                Some((name.clone(), failure))
            })
            .collect()
    }

    /// [`Self::ensure_launch_marker`] for a launch that can wait: the Store that
    /// cannot be written now may be written by the next pass. `false`: not yet.
    fn launch_marker_ready(&mut self) -> Result<bool> {
        match self.ensure_launch_marker() {
            Ok(()) => Ok(true),
            Err(error) if !self.uncertain => {
                eprintln!("manager: a launch waits until the Store can be written: {error:#}");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Record unclean runtime before spawning, reusing the marker saved
    /// with the accepted intent if it is already durable.
    fn ensure_launch_marker(&mut self) -> Result<()> {
        if self.saved_runtime_active && !self.uncertain {
            return Ok(());
        }
        self.persist(None, true)
    }

    /// Save manager settings in the same Store write as the current intent.
    fn persist_with_manager(
        &mut self,
        next: crate::config::power::ManagerPower,
        runtime_active: bool,
    ) -> Result<()> {
        let previous = self.desktop.manager();
        self.desktop.set_manager(next)?;
        if let Err(error) = self.persist(None, runtime_active) {
            if !self.uncertain {
                self.desktop.set_manager(previous)?;
            }
            return Err(error);
        }
        if next != previous
            && let Err(error) = self.sync_desktop_signals()
        {
            eprintln!("manager: syncing desktop signals after accepted settings: {error:#}");
        }
        Ok(())
    }

    /// No group, worker, held generation or audio actor is owned.
    fn owns_nothing(&self) -> bool {
        self.groups.is_empty()
            && self.group_candidates.is_empty()
            && !self.recovery.has_owners()
            && self.audio.is_empty()
            && self.active.is_empty()
            && self.candidates.is_empty()
            && self.quarantine.is_empty()
    }

    fn runtime_active(&self) -> bool {
        // Intermediate retirement writes carry the epoch marker until the
        // shutdown's final Store write can attest to the whole cleanup.
        (self.recovery.shutdown_started() && self.saved_runtime_active)
            || !self.groups.is_empty()
            || !self.group_candidates.is_empty()
            || self.recovery.has_owners()
            || !self.audio.is_empty()
            || !self.active.is_empty()
            || !self.candidates.is_empty()
            || !self.quarantine.is_empty()
            || !self.launches().is_empty()
            // An enabled independent output (a group is active only while
            // its process runs: the restart path owns a failed group).
            || self
                .enabled
                .iter()
                .any(|name| self.desired_group_of(name).is_none())
            || self.unclean_owner
    }

    fn status(&self) -> Result<Value> {
        let now = Instant::now();
        let mut names: BTreeSet<_> = self
            .desired
            .keys()
            .chain(self.state.outputs.keys())
            .cloned()
            .collect();
        names.extend(self.active.keys().chain(self.candidates.keys()).cloned());
        let outputs = names.into_iter().map(|name| -> Result<Value> {
            let state = self.state.outputs.get(&name);
            let worker = self.candidates.get(&name).or_else(|| self.active.get(&name));
            let stage = if self.unclean_owner || self.output_requires_recovery(&name) { "recovery-required" }
                else if let Some(group_stage)=self.group_output_stage(&name) {group_stage}
                else { match worker.map(|worker| worker.stage) {
                    None => "stopped", Some(Stage::Launched | Stage::Waiting) => "waiting-for-output", Some(Stage::Content) => "preparing-content", Some(Stage::Preparing) => "preparing",
                    Some(Stage::Prepared) => "prepared", Some(Stage::Submitted | Stage::RetiringOld | Stage::Confirming | Stage::AudioHandoff) => "activating",
                    Some(Stage::Active) => "active-submitted-not-scanout", Some(Stage::Retiring) => "retiring", Some(Stage::Failed) => "failed", Some(Stage::CleanupUnconfirmed) => "recovery-required",
                }};
            Ok(json!({"output":name,"stage":stage,"enabled":self.enabled.contains(&name),
                "confirmed":state.and_then(|state| state.confirmed.as_ref()).map(Assignment::value).transpose()?,
                "desired":self.desired.get(&name).map(Assignment::value).transpose()?,
                "last_failure":state.and_then(|state|state.last_failure.as_ref().and_then(|problem| problem.message.as_deref())),
                "handoff_phase":worker.map(|worker| match worker.stage {
                    Stage::RetiringOld => "retiring-old", Stage::Confirming => "confirming-post-retirement-submit",
                    Stage::Submitted => "submitted", Stage::Active => "active", _ => "other"}),
                "retiring_old":self.candidates.get(&name).and_then(|_| self.active.get(&name)).map(|old| json!({
                    "pid":old.owned.id(),"request":old.ticket.request,"clean":old.clean,"exit_observed":old.exit.is_some(),
                    "exit":old.exit.map(WorkerExit::observed).map(WorkerExit::value)})),
                "worker":worker.map(|worker| json!({"pid":worker.owned.id(),"request":worker.ticket.request,
                    "sequence":worker.sequence,"clean_retirement":worker.clean,"error":worker.error,"preflight":worker.preflight,"degraded":worker.degraded,
                    "exit":worker.exit.map(WorkerExit::observed).map(WorkerExit::value),
                    "source":match worker.stage {Stage::Launched|Stage::Waiting=>"not-started",Stage::Content=>"cpu-preflight",_=>"see lifecycle stage"},
                    "renderer":if matches!(worker.stage,Stage::Launched|Stage::Waiting|Stage::Content) {"not-started"}else{"see lifecycle stage"}})),
                "recovery":self.recovery_requirement(&name).and_then(|problem| problem.message.as_deref()),
                // Diagnostics outside the wire Status: requested surface-local input
                // the display cannot deliver, e.g. X11 click-through
                // (decision `platform/x11-pointer-click-through`).
                "pointer":worker.and_then(|worker| worker.pointer_unavailable.as_deref())
                    .map(|reason| json!({"state":"unavailable","reason":reason})),
                // Diagnostics outside the wire Status: the X11 background's desktop
                // manager, docking rule and warnings (covered icons).
                "desktop_stacking":worker.and_then(|worker| worker.desktop_stacking.as_ref())
                    .map(serde_json::to_value).transpose()?,
                "controller_audio":self.audio.get(&name).map(controller_audio::Slot::status),
                "audio":self.output_audio_status(&name),
                // As in `output_power`, no power effect without a presenting
                // display process, or a stopped wallpaper reads as running.
                "power":matches!(stage, "prepared" | "activating" | "active-submitted-not-scanout")
                    .then(|| self.desktop.output_status(&name, &self.desired.get(&name).map(|assignment| assignment.power).unwrap_or_default(), now))}))
        }).collect::<Result<Vec<_>>>()?;
        let quarantine: Vec<_> = self.quarantine.iter().map(|worker| json!({
            "output":worker.output,"pid":worker.owned.id(),"request":worker.ticket.request,
            "clean":worker.clean,"exited":worker.exit.is_some(),"error":worker.error,"stop_error":worker.stop_error,
            "exit":worker.exit.map(WorkerExit::observed).map(WorkerExit::value)})).collect();
        let mut desktop_policy = self.desktop.status();
        desktop_policy["other_audio"] = self.signals.other_audio_status();
        let mut status = json!({"ok":true,"revision":self.revision,"durability_unknown":self.uncertain,"last_error":self.last_error.as_ref().and_then(|problem| problem.message.as_deref()),
            "unconfirmed_previous_owner":self.unclean_owner,"outputs":outputs,"groups":self.group_status(),"group_history":self.group_history(),"group_history_omitted":0,"quarantine":quarantine,"owned_recovery":self.recovery.status(),"desktop_policy":desktop_policy,"desktop_source":self.signals.layout_status(),"compositor":self.signals.compositor_status(),"power_supply":self.signals.power_supply_status(),"session_lock":self.signals.lock_status(),"idle":self.signals.idle_status(),"service_recovery":self.service_epoch.as_ref().map(service_recovery::Epoch::status),"installation":serde_json::to_value(self.installation.status())?});
        let mut omitted = 0;
        loop {
            // send requires JSON < MAX_BYTES, then appends one newline. Only
            // old historical records may be omitted; current facts stay intact.
            if serde_json::to_vec(&status)?.len() < MAX_BYTES {
                return Ok(status);
            }
            let history = status["group_history"]
                .as_array_mut()
                .expect("history is an array");
            ensure!(
                history.len() > 1,
                "manager current status plus newest historical record exceed byte limit"
            );
            history.remove(0);
            omitted += 1;
            status["group_history_omitted"] = json!(omitted);
        }
    }

    /// Stages wallpaper edits and expands them to the enabled outputs they affect.
    fn request_with(
        &mut self,
        conn: &mut control::ControlConn<'_>,
        mut command: ManagerCommand,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        // The start-up restore brings the saved records back with the Store
        // itself; its keys are not checked again (a directory may be gone).
        let blocked = match &mut command {
            ManagerCommand::Apply {
                config,
                origin,
                removed,
                ..
            } if *origin != ApplyOrigin::Restore => {
                self.stage_wallpaper_apply(config, *origin, removed)?
            }
            _ => BTreeSet::new(),
        };
        let stops_all = matches!(command, ManagerCommand::Stop { outputs: None });
        let result = self.execute_command(conn, command, stop, &blocked);
        if stops_all {
            self.note_stopped(true);
        }
        // A command that saved no intent drops its records with it.
        self.pending_wallpapers = None;
        self.sound_only_outputs.clear();
        self.named_by_file.clear();
        result
    }

    /// [`Self::request_with`] after its wallpaper records are checked.
    fn execute_command(
        &mut self,
        conn: &mut control::ControlConn<'_>,
        command: ManagerCommand,
        stop: &wlr_platform::StopToken,
        blocked_sound_outputs: &BTreeSet<String>,
    ) -> Result<()> {
        // Only restore_intent constructs this origin (decision
        // `manager/serve-starts-saved-intent`).
        let (restore, startup_subset, held) = if let ManagerCommand::Apply {
            config,
            origin: ApplyOrigin::Restore,
            ..
        } = &command
        {
            let decision = match &mut self.service_epoch {
                Some(epoch) if epoch.recovered_previous() => {
                    epoch.recovered_restore(&self.store, config)?
                }
                _ => {
                    let saved = self
                        .store
                        .read()?
                        .map(|bytes| serde_json::from_slice::<Value>(&bytes))
                        .transpose()?;
                    service_recovery::saved_intent_decision(saved.as_ref(), config)
                }
            };
            match decision {
                service_recovery::StartupApply::Hold => return conn.finish(self),
                service_recovery::StartupApply::Subset(enabled) => {
                    let held = self.held_at_restore(&enabled)?;
                    (true, Some(enabled), held)
                }
                service_recovery::StartupApply::Ordinary => {
                    let all = self.desired.keys().cloned().collect();
                    (true, None, self.held_at_restore(&all)?)
                }
            }
        } else {
            (false, None, BTreeSet::new())
        };
        if matches!(command, ManagerCommand::Quiesce) {
            return self.accept_quiesce(conn, stop);
        }
        ensure!(
            !self.unclean_owner,
            control::Refusal::new(
                ErrorCode::RecoveryRequired,
                "previous manager cleanup is unconfirmed; recovery requires owned-scope verification, never PID adoption"
            )
        );
        // An error of the manager is only shown: what holds a launch back is the
        // record of its output, or a named fault of the service itself.
        let owns_nothing = self.owns_nothing();
        if !matches!(command, ManagerCommand::Stop { .. }) && self.uncertain {
            return Err(control::Refusal::new(
                ErrorCode::DurabilityUncertain,
                "manager durability is uncertain; mutating requests refused",
            )
            .into());
        }
        let selected = command.outputs();
        let selects = |name: &str| selected.is_none_or(|set| set.contains(name));
        if let ManagerCommand::DesktopPolicy { mode } = command {
            let bytes = serde_json::to_vec(&desktop_policy::Policy::saved_value(mode))?;
            if let Durability::VisibleNotSynced(reason) =
                self.store.replace_desktop_policy(&bytes)?
            {
                self.uncertain = true;
                bail!("desktop policy durability uncertain: {reason}");
            }
            self.configure_desktop(mode)?;
            self.poll_desktop_policy()?;
            return conn.finish(self);
        }
        if matches!(
            command,
            ManagerCommand::Pause { .. } | ManagerCommand::Resume { .. }
        ) {
            // The whole set or nothing: an output without an assignment
            // refuses the command before any pause changes. An output of a
            // Shared process pauses alone: its member stops showing, the
            // process lives on, and its source pauses once no member shows
            // (decisions `shared/auto-topology`, transition 4, and
            // `shared/pause-unattached-source`).
            if let Some(name) = selected
                .into_iter()
                .flatten()
                .find(|name| !self.desired.contains_key(*name))
            {
                return Err(control::Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no desktop assignment for output {name}"),
                )
                .into());
            }
            let names: Vec<_> = self
                .desired
                .keys()
                .filter(|name| selects(name))
                .cloned()
                .collect();
            ensure!(
                !names.is_empty(),
                control::Refusal::new(ErrorCode::UnknownOutput, "no selected desktop assignments")
            );
            self.desktop
                .retain(&self.desired.keys().cloned().collect())?;
            self.desktop
                .manual(&names, matches!(command, ManagerCommand::Pause { .. }))?;
            self.poll_desktop_policy()?;
            return conn.finish(self);
        }
        if let ManagerCommand::RemoveAssignment { outputs } = &command {
            return self.remove_assignments(conn, outputs, stop);
        }
        // A desktop that cannot show a background refuses before anything is
        // started. Saved assignments are restored without this check: each output
        // then reports the reason itself instead of one failed restore.
        if !restore
            && matches!(
                command,
                ManagerCommand::Apply { .. }
                    | ManagerCommand::Start { .. }
                    | ManagerCommand::Recover { .. }
            )
        {
            self.signals.check_background().map_err(|error| {
                anyhow::Error::new(control::Refusal::new(
                    ErrorCode::DesktopUnsupported,
                    error.to_string(),
                ))
            })?;
        }
        if self.shared_request_with_subset(
            conn,
            stop,
            &command,
            startup_subset.as_ref(),
            &held,
            blocked_sound_outputs,
        )? {
            return Ok(());
        }
        let (assignments, activation) = match &command {
            ManagerCommand::Apply { config, .. } => {
                let bytes = serde_json::to_vec(config)?;
                let assignments = if restore {
                    Config::parse_saved(&bytes)
                } else {
                    Config::parse(&bytes)
                }
                .map_err(|error| {
                    anyhow::Error::new(control::Refusal::new(
                        ErrorCode::InvalidRequest,
                        format!("{error:#}"),
                    ))
                })?
                .assignments;
                (assignments, Some(Activation::Apply))
            }
            ManagerCommand::Start { outputs } => {
                let mut assignments: Vec<_> = self.desired.values().cloned().collect();
                // The others start; one that needs `recover` says so in the
                // status. Named, or alone, it is refused.
                let blocked =
                    |assignment: &Assignment| self.output_requires_recovery(&assignment.output);
                if outputs.is_none() && !assignments.iter().all(blocked) {
                    assignments.retain(|assignment| !blocked(assignment));
                }
                (assignments, Some(Activation::Start))
            }
            ManagerCommand::Recover { outputs } => {
                // What the user wants, shown before or not. A healthy output is left
                // alone, named or not (decision
                // `manager/recover-all-skips-healthy-outputs`).
                let named = |name: &String| outputs.as_ref().is_none_or(|set| set.contains(name));
                let wanted = || self.desired.keys().filter(|name| named(name));
                if wanted().next().is_some()
                    && wanted().all(|name| self.healthy_running_output(name))
                {
                    return conn.finish(self);
                }
                let assignments = self
                    .desired
                    .values()
                    .filter(|assignment| !self.healthy_running_output(&assignment.output))
                    .cloned()
                    .collect();
                (assignments, Some(Activation::Recover))
            }
            ManagerCommand::Stop { .. } => (Vec::new(), None),
            _ => bail!("command {} already handled", command.name()),
        };
        let assignments: Vec<_> = assignments
            .into_iter()
            .filter(|assignment| selects(&assignment.output))
            .filter(|assignment| {
                startup_subset
                    .as_ref()
                    .is_none_or(|enabled| enabled.contains(&assignment.output))
            })
            .filter(|assignment| !held.contains(&assignment.output))
            .collect();
        if restore && assignments.is_empty() {
            return conn.finish(self);
        }
        // Validate the entire `stop` selection before offering to disable it.
        let stopped: BTreeSet<String> = if matches!(command, ManagerCommand::Stop { .. }) {
            let names: BTreeSet<_> = self
                .desired
                .keys()
                .chain(self.active.keys())
                .chain(self.candidates.keys())
                .chain(self.quarantine.iter().map(|worker| &worker.output))
                .chain(self.audio.keys())
                .filter(|name| selects(name))
                .cloned()
                .collect();
            ensure!(
                !names.is_empty(),
                control::Refusal::new(ErrorCode::UnknownOutput, "no selected owned output")
            );
            if let Some(name) = selected
                .into_iter()
                .flatten()
                .find(|name| !names.contains(*name))
            {
                return Err(control::Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no owned output {name}"),
                )
                .into());
            }
            names
        } else {
            BTreeSet::new()
        };
        // A new assignment is a new intent: it replaces one whose failure
        // required recovery, for every output alike (decision
        // `protocol/v2-without-groups`, review H N21). So does the same one
        // chosen again for an output that needs `recover`.
        let chosen_again = self.chosen_again(&command)?;
        let chosen_by_user = command.chooses();
        let chosen = command.chosen().cloned().unwrap_or_default();
        let renewed: BTreeSet<String> = assignments
            .iter()
            .filter(|assignment| {
                activation == Some(Activation::Apply)
                    && (self.desired.get(&assignment.output) != Some(*assignment)
                        || chosen_again.contains(&assignment.output))
            })
            .map(|assignment| assignment.output.clone())
            .collect();
        if let Some(activation) = activation {
            ensure!(
                !assignments.is_empty()
                    || self.pending_wallpapers.is_some()
                    || command.sets_manager(),
                control::Refusal::new(ErrorCode::UnknownOutput, "no selected output assignments")
            );
            // Every output of the set or none (`apply` carries only the
            // assignments of its set).
            if activation != Activation::Apply
                && let Some(name) = selected.into_iter().flatten().find(|name| {
                    !assignments
                        .iter()
                        .any(|assignment| &assignment.output == *name)
                        && !self.healthy_running_output(name)
                })
            {
                return Err(control::Refusal::new(
                    ErrorCode::UnknownOutput,
                    format!("no {} assignment for output {name}", command.name()),
                )
                .into());
            }
            if activation == Activation::Apply && !self.changes_wallpaper_sound() {
                self.check_apply_starts_something(assignments.iter(), &chosen_again)?;
            }
            for assignment in &assignments {
                let renewed = renewed.contains(&assignment.output);
                self.check_assignment(activation, assignment, renewed)?;
            }
        }
        if activation == Some(Activation::Recover) {
            self.validate_recovery(&assignments)?;
        }
        let offer = self
            .revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        ensure!(
            conn.offer(
                offer,
                "accept pending intent; not a readiness or active acknowledgement",
                stop
            )?,
            control::Refusal::new(ErrorCode::NotAccepted, "manager intent not accepted")
        );
        ensure!(
            !stop.is_stopped(),
            control::Refusal::new(
                ErrorCode::Terminating,
                "manager shutdown cancelled the request"
            )
        );
        if activation.is_none() {
            let result = self.stop_outputs(&stopped);
            // Command delivery is not cleanup proof. Keep every owner and save
            // disabled intent even when a socket or exact stop signal failed.
            let saved = self.persist(None, self.runtime_active());
            if saved.is_ok() && result.is_err() {
                self.settle_transactions();
            }
            let failures = crate::web::finish(result, saved)?;
            self.track_removal(offer, failures);
        } else {
            let manager = command
                .config()
                .map(crate::config::power::ManagerPower::from_document)
                .transpose()?
                .flatten();
            let manager = manager.unwrap_or_else(|| self.desktop.manager());
            let mut deferred = Vec::new();
            for assignment in &assignments {
                // A live owner keeps its recovery intent on start.
                if activation == Some(Activation::Start)
                    && self
                        .active
                        .get(&assignment.output)
                        .is_some_and(Worker::keeps_running)
                {
                    continue;
                }
                if activation == Some(Activation::Apply)
                    && self.recovery.can_defer(&assignment.output)
                {
                    deferred.push(assignment.output.clone());
                }
            }
            let previous_shared = self.shared_desired.clone();
            let previous_desired = self.desired.clone();
            let previous_enabled = self.enabled.clone();
            for assignment in &assignments {
                self.desired
                    .insert(assignment.output.clone(), assignment.clone());
                self.enabled.insert(assignment.output.clone());
            }
            let touched: BTreeSet<_> = assignments
                .iter()
                .map(|assignment| assignment.output.clone())
                .collect();
            let runtime_active = !assignments.is_empty() || self.runtime_active();
            let save = |server: &mut Self| server.persist_with_manager(manager, runtime_active);
            // Persist intent and rollback targets before any child can be spawned.
            let saved = if activation == Some(Activation::Apply) && !restore {
                self.save_with_rejections(
                    |server| {
                        server.arm_rejections(
                            &group_edit::Desired::from_parts(
                                &previous_desired,
                                previous_shared.as_ref(),
                            ),
                            &previous_enabled,
                            &touched,
                        );
                    },
                    save,
                )
            } else {
                save(self)
            };
            if let Err(error) = saved {
                if !self.uncertain {
                    self.shared_desired = previous_shared;
                    self.desired = previous_desired;
                    self.enabled = previous_enabled;
                }
                return Err(error);
            }
            self.fail_blocked_wallpaper_outputs(blocked_sound_outputs);
            // End any superseded change before owing the new revision for
            // each output (decision `protocol/superseded-change-failed`).
            self.owe_transactions(&touched);
            self.follow_command(
                &touched,
                &touched,
                &previous_desired,
                if activation == Some(Activation::Start) {
                    attempt::Asked::Start
                } else if activation == Some(Activation::Recover) {
                    attempt::Asked::Recover
                } else if chosen_by_user {
                    attempt::Asked::Choice
                } else {
                    attempt::Asked::Edit
                },
                &chosen,
            );
            let mut revoked = Vec::new();
            if activation == Some(Activation::Apply) {
                for name in touched {
                    if let Some(ticket) = self.revoke_stale_output_candidate(&name) {
                        revoked.push((name, ticket));
                    }
                }
            }
            let sound_only_outputs = std::mem::take(&mut self.sound_only_outputs);
            let work = move |server: &mut Self| {
                for (name, ticket) in revoked {
                    server.stop_revoked_output_candidate(&name, ticket);
                }
                server.activate_independent(
                    activation,
                    assignments,
                    deferred,
                    renewed,
                    owns_nothing,
                    sound_only_outputs,
                );
                BTreeMap::new()
            };
            if activation == Some(Activation::Apply) {
                return conn.finish_before_worker_io(self, work);
            }
            work(self);
        }
        conn.finish(self)
    }

    fn activate_independent(
        &mut self,
        activation: Option<Activation>,
        assignments: Vec<Assignment>,
        deferred: Vec<String>,
        renewed: BTreeSet<String>,
        owns_nothing: bool,
        sound_only_outputs: BTreeSet<String>,
    ) {
        let owed: Vec<String> = assignments
            .iter()
            .map(|assignment| assignment.output.clone())
            .collect();
        // After the debt: a failure below is not the command's answer
        // (review H N1, main 2026-11-23 U4). Each output that owes its
        // event and got no process ends `failed`; the failure is that
        // output's (its status), not a manager-wide `last_error` that
        // would refuse commands on healthy outputs.
        let started = (|| -> Result<()> {
            // Owner closure/state mutation starts only after intent publication.
            for output in deferred {
                self.recovery.close_all(&output);
                self.state.cancel(&output);
            }
            // A new intent replaces the one whose failure required
            // recovery, as `recover` does (`check_assignment` let it in). A
            // requirement next to a pending transaction is left to `recover`.
            for name in &renewed {
                let pending = self.state.outputs.get(name);
                if pending.is_some_and(|output| output.pending.is_some()) {
                    self.answer_doubts(name);
                } else {
                    self.answer_recovery(name)?;
                }
            }
            if activation == Some(Activation::Recover) || owns_nothing {
                // Accepted recover, or a fresh intent with nothing owned.
                self.last_error = None;
            }
            if activation == Some(Activation::Recover) {
                for assignment in &assignments {
                    self.recover_output(&assignment.output)?;
                    if !self.shows_undisturbed(&assignment.output) {
                        self.state.recovered(&assignment.output)?;
                    }
                }
            }
            for assignment in assignments {
                if self.recovery.can_defer(&assignment.output) {
                    self.hand_over_or_stop_output_sound(&assignment.output);
                    for worker in self
                        .active
                        .get_mut(&assignment.output)
                        .into_iter()
                        .chain(self.candidates.get_mut(&assignment.output))
                        .chain(
                            self.quarantine
                                .iter_mut()
                                .filter(|worker| worker.output == assignment.output),
                        )
                    {
                        let _ = stop_worker(worker); // Exact held scope remains responsible for terminal proof.
                    }
                    // The launch follows that proof, whichever command asked for it.
                    continue;
                }
                if activation == Some(Activation::Start)
                    && self
                        .active
                        .get(&assignment.output)
                        .is_some_and(Worker::keeps_running)
                {
                    continue;
                }
                // A previous owner whose retirement is not confirmed
                // still holds the output (quarantine, a partial launch,
                // a held generation without a live worker): the launch
                // is owed and waits for it like any owed launch
                // (`launch_output`), never a second owner next to it
                // (review K3 B1). Its failure ends the change there.
                let name = &assignment.output;
                if activation == Some(Activation::Apply)
                    && self.takes_sound_live(&assignment, &sound_only_outputs)
                {
                    // Its owed transaction settles `live` once the
                    // worker took the sound (`settle_transactions`).
                    continue;
                }
                self.retire_stale_output_candidate(name);
                if self.output_requires_recovery(name) {
                    self.fail_recovery_blocked_launch(&group_runtime::Launch::Output(name.clone()));
                    continue;
                }
            }
            self.launch_owed(true)
        })();
        if let Err(error) = started {
            eprintln!(
                "manager: starting accepted revision {} failed: {error:#}",
                self.revision
            );
            let stranded: Vec<String> = owed
                .into_iter()
                // By fact (review K3 NB4): a candidate started, a launch
                // owed, or the output already shows its assignment.
                .filter(|name| {
                    !self.candidates.contains_key(name)
                        && !self.launch_owed_for(name)
                        && !(self.active.contains_key(name)
                            && self
                                .state
                                .outputs
                                .get(name)
                                .and_then(|output| output.confirmed.as_ref())
                                == self.desired.get(name))
                })
                .collect();
            self.fail_outputs(
                &stranded,
                wlr_control::protocol::RejectedCode::ActivationFailed,
                &bounded(&error),
            );
        }
        // A start of an output that already shows its assignment ends here.
        self.settle_transactions();
    }

    /// Whether `assignment` can be shown here at all: its project and preset
    /// resolve, the installation has the helpers of its kind, and it takes the
    /// assignment's rate and placement. Independent of what runs now.
    fn check_content(&self, assignment: &Assignment) -> Result<wlr_content::ProjectKind> {
        let resolved = crate::project_selection::resolve_assignment(assignment).context(
            control::Refusal::new(
                ErrorCode::PreflightFailed,
                "cannot open the selected project",
            ),
        )?;
        let metadata = resolved.project();
        // A rate the project cannot play is refused, never dropped or clamped
        // (also when only the project changed and the rate was kept).
        crate::playback_rate::check(assignment.rate(), metadata.kind()).map_err(|error| {
            anyhow::Error::new(control::Refusal::new(
                ErrorCode::InvalidRequest,
                format!("output {}: {error}", assignment.output),
            ))
        })?;
        // Scene and Web need the installation's helpers (decision `packaging/untrusted-path-type-unavailable`).
        self.installation.check(metadata.kind()).map_err(|why| {
            anyhow::Error::new(control::Refusal::new(
                ErrorCode::PreflightFailed,
                install::Installation::refusal(metadata.kind(), &why),
            ))
        })?;
        // A placement the project cannot show is refused, never dropped
        // (also when only the project changed and the placement was kept).
        crate::placement::check(&assignment.fit, assignment.position, metadata.kind()).map_err(
            |error| {
                anyhow::Error::new(control::Refusal::new(
                    ErrorCode::InvalidRequest,
                    format!("output {}: {error}", assignment.output),
                ))
            },
        )?;
        Ok(metadata.kind())
    }

    /// The outputs among `enabled` whose launch the start-up restore holds:
    /// one with a saved recovery requirement, and one whose wallpaper cannot
    /// be shown now (an unsubscribed project, a preset without its base). The
    /// latter gets its own failure. Every assignment and its enabled intent
    /// stay in the Store, and the other outputs start (decision
    /// `manager/restore-per-output`).
    fn held_at_restore(&mut self, enabled: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let mut held = BTreeSet::new();
        for name in enabled {
            if !self.output_requires_recovery(name) {
                let Some(assignment) = self.desired.get(name) else {
                    continue;
                };
                let Err(error) = self.check_content(assignment) else {
                    continue;
                };
                let reason = bounded(&error);
                eprintln!("manager output {name}: not started: {reason}");
                self.stop_launches(
                    name,
                    attempt::StopKind::Launch,
                    ProblemCode::RestoreFailed,
                    &reason,
                )?;
            }
            held.insert(name.clone());
        }
        Ok(held)
    }

    /// The command under way brings sound records of its own.
    fn changes_wallpaper_sound(&self) -> bool {
        self.pending_wallpapers
            .iter()
            .flatten()
            .any(|(key, audio)| self.wallpapers.audio(key) != *audio)
    }

    /// A document that leaves every wallpaper as it is, on outputs that all need
    /// `recover`, would change nothing: it is refused, not accepted to fail.
    fn check_apply_starts_something<'a>(
        &self,
        mut assignments: impl Iterator<Item = &'a Assignment>,
        chosen_again: &BTreeSet<String>,
    ) -> Result<()> {
        let mut only_blocked = false;
        let something = assignments.any(|assignment| {
            let name = &assignment.output;
            only_blocked = self.desired.get(name) == Some(assignment)
                && self.enabled.contains(name)
                && !chosen_again.contains(name)
                && self.output_requires_recovery(name);
            !only_blocked
        });
        ensure!(
            something || !only_blocked,
            control::Refusal::new(
                ErrorCode::RecoveryRequired,
                "every output of the document requires recovery: run recover"
            )
        );
        Ok(())
    }

    /// Checks one independent assignment before an `apply`, `start` or
    /// `recover` offer: no incompatible launch or transaction holds the
    /// output, the project resolves for a background, and recovery is not
    /// required (except for `recover` and a `renewed` intent). A sound change
    /// can apply during a pending launch and either update or replace it.
    fn check_assignment(
        &self,
        activation: Activation,
        assignment: &Assignment,
        renewed: bool,
    ) -> Result<()> {
        // Its launch then waits for the previous process, whatever is left of it.
        let deferred =
            activation != Activation::Recover && self.recovery.can_defer(&assignment.output);
        ensure!(
            deferred || !self.recovery.partial_output(&assignment.output),
            control::Refusal::new(
                ErrorCode::PendingTransaction,
                "partial launch still owns this output"
            )
        );
        ensure!(
            deferred
                || self
                    .candidates
                    .get(&assignment.output)
                    .is_none_or(|worker| {
                        activation == Activation::Apply
                            && ((!renewed
                                && (worker.sound_rebuild
                                    || worker.launched.sound
                                        != self.wallpaper_audio_with_edits(
                                            assignment,
                                            self.pending_wallpapers.as_ref(),
                                        )))
                                || (renewed
                                    && (matches!(
                                        worker.stage,
                                        Stage::Launched
                                            | Stage::Waiting
                                            | Stage::Content
                                            | Stage::Preparing
                                            | Stage::Prepared
                                            | Stage::Retiring
                                    ) || self.completing_audio_visual_handoff(
                                        &assignment.output,
                                        worker.ticket,
                                    ))))
                    }),
            control::Refusal::new(
                ErrorCode::PendingTransaction,
                "output has a pending transaction; stop it before replacing"
            )
        );
        self.check_content(assignment)?;
        // Another wallpaper answers the requirement as `recover` does. A document
        // that leaves this one as it is is about the others: this output keeps its
        // requirement and says so in its own event.
        if activation == Activation::Start {
            ensure!(
                !self.output_requires_recovery(&assignment.output),
                control::Refusal::new(
                    ErrorCode::RecoveryRequired,
                    "output requires explicit recovery"
                )
            );
        }
        Ok(())
    }

    /// Disables and stops the independent owners of `names` (workers,
    /// quarantine, controller audio); the caller persists the reduced intent.
    /// Intent invalidation can fail before retirement. Once retirement starts,
    /// failures belong to the output of the worker that failed to stop.
    fn stop_outputs(&mut self, names: &BTreeSet<String>) -> Result<OutputFailures> {
        // Invalidate the entire selection before requesting any retirement.
        for name in names {
            self.enabled.remove(name);
            self.end_pause(name);
            for worker in self
                .candidates
                .get(name)
                .into_iter()
                .chain(self.active.get(name))
            {
                self.state.cancel_ticket(name, worker.ticket);
            }
        }
        let mut failures = OutputFailures::default();
        for name in names {
            self.hand_over_or_stop_output_sound(name);
            for worker in self
                .candidates
                .get_mut(name)
                .into_iter()
                .chain(self.active.get_mut(name))
                .chain(
                    self.quarantine
                        .iter_mut()
                        .filter(|worker| &worker.output == name),
                )
            {
                stop_output_worker(worker, &mut failures);
                // A `start` right behind this `stop` already waits for it.
                self.recovery.note(worker);
            }
        }
        Ok(failures)
    }

    fn shared_quiesce_state(&self) -> Result<Option<Value>> {
        self.quiesce_can_certify()?;
        // Make-before-break candidates before `RetiringOld` are aborted once
        // the quiesce is accepted (decision `shared/group-candidate-generation-scope`).
        ensure!(
            !self.group_candidate_committing() && self.shared_groups_quiesce_ready(),
            "a Shared process is ending or handing its outputs over"
        );
        let saved =
            crate::config::recovery_state(&self.store.read()?.context("Shared Store missing")?)?;
        // Saved desired holds the members' assignments without the plan's
        // groups (decision `shared/auto-topology`): it must be exactly the
        // assignments the Shared runtime runs, by output.
        let desired = RuntimeConfig::parse_saved(&serde_json::to_vec(&saved["desired"])?)?;
        fn by_output<'a>(
            assignments: impl Iterator<Item = &'a Assignment>,
        ) -> BTreeMap<&'a str, &'a Assignment> {
            assignments
                .map(|assignment| (assignment.output.as_str(), assignment))
                .collect()
        }
        // The plan may hold no group any more while a root still retires
        // (review K7-1): the manager's assignments are the reference.
        ensure!(
            by_output(desired.assignments().iter()) == by_output(self.desired.values())
                && saved["revision"].as_u64() == Some(self.revision)
                && saved["enabled"]
                    .as_array()
                    .context("enabled missing")?
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned).context("invalid enabled"))
                    .collect::<Result<BTreeSet<_>>>()?
                    == self.enabled,
            "Shared saved intent/revision changed"
        );
        self.revision.checked_add(1).context("revision exhausted")?;
        Ok(Some(saved))
    }
    /// The requester is the attested ExecStop of the current service; any
    /// other peer is refused `not-supported` (decision `protocol/quiesce-refusal-codes`).
    /// Whether a quiesce is a Shared one, by the facts of the runtime and
    /// not by the plan alone (review K7-1): the plan has groups, a Shared
    /// root or candidate still runs or retires (a group already gone from
    /// the plan: its last member moved to a separate process, or it was
    /// refused after prepare), or the accepted quiesce waits for the
    /// retirement of Shared generations (`quiesce_groups`).
    fn shared_quiesce(&self) -> bool {
        self.shared_desired.is_some()
            || !self.groups.is_empty()
            || !self.group_candidates.is_empty()
            || !self.quiesce_groups.is_empty()
    }
    fn authorize_shared_quiesce(&self, stream: &UnixStream) -> Result<()> {
        self.service_epoch
            .as_ref()
            .context("Shared quiesce requires attested current service ExecStop")
            .and_then(|epoch| epoch.authorize_shared_execstop(&self.store, stream))
            .map_err(|error| control::refuse_as(ErrorCode::NotSupported, error))
    }
    /// The code of a refused quiesce readiness check (decision `protocol/quiesce-refusal-codes`):
    /// `durability-uncertain` while the Store is uncertain, `recovery-required`
    /// while cleanup of an earlier manager or generation is unproven, otherwise
    /// `pending-transaction` (work in progress; retry after it settles).
    fn quiesce_not_ready(&self, error: anyhow::Error) -> anyhow::Error {
        let code = if self.uncertain {
            ErrorCode::DurabilityUncertain
        } else if self.unclean_owner || self.recovery.shutdown_unclean() {
            ErrorCode::RecoveryRequired
        } else {
            ErrorCode::PendingTransaction
        };
        control::refuse_as(code, error)
    }
    /// What the shutdown behind a quiesce cannot make good: the outcome of an
    /// earlier write, the processes of an earlier manager and a generation
    /// released without proof of its end. Everything this
    /// manager owns is stopped by that shutdown, which certifies only proven
    /// cleanup (decision `manager/quiesce-refuses-by-fact`). So neither
    /// `recovery-required`, a restart backoff, an owed launch or `last_error`
    /// refuses a quiesce, nor does an independent process at any stage.
    fn quiesce_can_certify(&self) -> Result<()> {
        ensure!(
            !self.unclean_owner && !self.uncertain && !self.recovery.shutdown_unclean(),
            "manager requires recovery before quiesce"
        );
        Ok(())
    }
    /// The state a quiesce would save, if the shutdown behind it can prove
    /// the end of everything owned.
    fn quiesce_ready(&self, shared: bool) -> Result<Option<Value>> {
        let ready = if shared {
            self.shared_quiesce_state()
        } else {
            self.quiesce_state()
        };
        ready.map_err(|error| self.quiesce_not_ready(error))
    }
    fn quiesce_state(&self) -> Result<Option<Value>> {
        ensure!(
            self.shared_desired.is_none(),
            "Shared state requires service quiesce"
        );
        self.quiesce_can_certify()?;
        let saved = self
            .store
            .read()?
            .map(|bytes| recovery_state(&bytes))
            .transpose()?;
        ensure!(
            saved
                .as_ref()
                .map_or(0, |state| state["revision"].as_u64().unwrap_or(0))
                == self.revision,
            "saved revision changed"
        );
        ensure!(
            saved.is_some()
                || (self.revision == 0 && self.desired.is_empty() && self.owns_nothing()),
            "empty Store has runtime state"
        );
        if saved.is_some() {
            self.revision
                .checked_add(1)
                .context("manager revision exhausted")?;
        }
        Ok(saved)
    }

    fn accept_quiesce(
        &mut self,
        conn: &mut control::ControlConn<'_>,
        stop: &wlr_platform::StopToken,
    ) -> Result<()> {
        let shared = self.shared_quiesce();
        if shared {
            self.authorize_shared_quiesce(conn.peer()?.0)?;
        }
        let saved = {
            let deadline = Instant::now() + QUIESCE_COMMIT_WAIT;
            let _io = ManagerIoDeadline::within(deadline);
            if shared {
                self.await_shared_settled(deadline);
            }
            // A readiness check that succeeded is not refused afterwards for
            // the time it took: the waiting it bounds is already over, and the
            // client's absolute exchange deadline still governs the offer.
            self.quiesce_ready(shared)?
        };
        let offer = self
            .revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        ensure!(
            conn.offer_quiesce(offer, stop)?,
            control::Refusal::new(ErrorCode::NotAccepted, "quiesce offer not accepted")
        );
        ensure!(
            !stop.is_stopped(),
            control::Refusal::new(
                ErrorCode::Terminating,
                "shutdown cancelled quiesce acceptance"
            )
        );
        if shared {
            self.authorize_shared_quiesce(conn.peer()?.0)?;
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        let _io = ManagerIoDeadline::within(deadline);
        ensure!(
            self.quiesce_ready(shared)? == saved,
            control::Refusal::new(
                ErrorCode::PendingTransaction,
                "saved state changed during quiesce offer"
            )
        );
        let (peer, id) = conn.peer()?;
        let retained = peer.try_clone()?;
        self.enter_quiesce(
            Quiesce {
                id,
                stream: retained,
                saved,
                from_revision: self.revision,
            },
            offer,
            shared,
        );
        Ok(())
    }

    fn enter_quiesce(&mut self, quiesce: Quiesce, offer: u64, shared: bool) {
        let deadline = manager_io_deadline(Instant::now() + SHUTDOWN_GRACE);
        self.quiesce_grace_deadline = Some(deadline);
        let _io = ManagerIoDeadline::within(deadline);
        self.keep_leaving_stops();
        // Acceptance alone is not success. From here the owner must retire even
        // if the requester disconnects; no generic persist may rewrite history.
        // serve breaks before poll/advance; shutdown cancels pending candidates
        // and marks them Retiring before observing any late readiness frames.
        // Preserve original enabled intent in saved, rather than user Stop's
        // deliberate removal from enabled. Only actual cleanup permits its save.
        self.settle_transactions();
        self.interrupt_transactions(&format!("superseded by quiesce (revision {offer})"));
        if shared {
            self.quiesce_groups = self.shared_quiesce_generations();
            self.abort_candidates_for_quiesce();
        }
        self.quiesce = Some(quiesce);
    }

    /// Reads what the Shared roots reported before a quiesce and waits for
    /// what no stop can prove: a candidate past `RetiringOld` commits (the
    /// running generation is already leaving, decision
    /// `shared/group-candidate-generation-scope`), and a root that ends on its
    /// own is retired. The loop goes on as the event loop would, until
    /// `deadline`; the readiness check after it decides.
    fn await_shared_settled(&mut self, deadline: Instant) {
        loop {
            if let Err(error) = self.poll() {
                self.last_error = Some(crate::manager::problem(
                    wlr_control::protocol::ProblemCode::InternalError,
                    &bounded(&error),
                ));
                return;
            }
            let settled = !self.group_candidate_committing() && self.shared_groups_quiesce_ready();
            let remaining = deadline.saturating_duration_since(Instant::now());
            if settled || remaining.is_zero() {
                return;
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }

    fn save_quiescent(&mut self) -> Result<()> {
        ensure!(
            !self.uncertain,
            "quiesce durability remains unknown; Store ownership retained"
        );
        let quiesce = self
            .quiesce
            .as_ref()
            .context("missing quiesce transaction")?;
        ensure!(
            !self.recovery.shutdown_unclean() && self.revision == quiesce.from_revision,
            "quiesce retirement changed durable history; clean certificate refused"
        );
        let Some(saved) = &quiesce.saved else {
            return Ok(());
        };
        let mut saved = saved.clone(); // Preserve the entire validated envelope and assignment order.
        let before = saved.clone();
        let revision = quiesce
            .from_revision
            .checked_add(1)
            .context("manager revision exhausted")?;
        saved["revision"] = json!(revision);
        saved["runtime_active"] = json!(false);
        saved["failures"]
            .as_object_mut()
            .context("saved failures missing")?
            .extend(self.saved_output_failures(true));
        self.save_stopped_in(&mut saved)?;
        // A Shared quiesce certifies only after the genuine Shared
        // retirement; saved desired has no groups any more to tell it
        // (decision `shared/auto-topology`), runtime facts do (review K7-1).
        let shared = self.shared_quiesce();
        if shared {
            ensure!(
                self.store
                    .read()?
                    .map(|bytes| serde_json::from_slice::<Value>(&bytes))
                    .transpose()?
                    .as_ref()
                    == Some(&before),
                "Shared Store changed during accepted quiesce"
            );
            self.validate_shared_quiescent_terminal()?;
            ensure!(self.service_epoch.is_some(), "Shared service epoch missing");
        }
        match self.write_store(&mut saved, shared)? {
            Durability::Durable => {
                self.revision = revision;
                self.saved_runtime_active = false;
                Ok(())
            }
            Durability::VisibleNotSynced(reason) => {
                self.uncertain = true;
                bail!("quiescent state is visible but durability is unknown: {reason}")
            }
        }
    }

    pub(super) fn healthy_running_output(&self, name: &str) -> bool {
        let Some(worker) = self.active.get(name) else {
            return false;
        };
        worker.stage == Stage::Active
            && !worker.failed_or_finished()
            && self.state.outputs.get(name).is_some_and(|output| {
                output.running
                    && !self.output_requires_recovery(name)
                    && output.pending.is_none()
                    && output.candidate.is_none()
            })
            && !self.candidates.contains_key(name)
            && !self.quarantine.iter().any(|worker| worker.output == name)
            && !self.recovery.closed(worker.ticket)
            && !self.recovery.partial_output(name)
            && !self.restart_pending(name)
            && self
                .recovery
                .group_generations(name)
                .all(|request| request == worker.ticket.request)
    }

    /// The process of `name` shows, and no other one is on its way or in doubt.
    fn shows_undisturbed(&self, name: &str) -> bool {
        self.standing_doubt(name).is_none()
            && !self.candidates.contains_key(name)
            && !self.quarantine.iter().any(|worker| worker.output == name)
            && self.active.get(name).is_some_and(|worker| {
                worker.stage == Stage::Active
                    && !worker.failed_or_finished()
                    && !self.recovery.closed(worker.ticket)
            })
    }

    fn validate_recovery(&self, assignments: &[Assignment]) -> Result<()> {
        let recovery_required =
            |message: &'static str| control::Refusal::new(ErrorCode::RecoveryRequired, message);
        for assignment in assignments {
            if self.shows_undisturbed(&assignment.output) {
                // Its process goes on; only the stop of further ones is lifted.
                continue;
            }
            ensure!(
                self.recovery
                    .group_generations(&assignment.output)
                    .all(|request| {
                        // The user answers a doubt: the launch waits for the end.
                        self.recovery.unprovable(request) || self.recovery.doubted_scope(request)
                    }),
                recovery_required(
                    "registered generation still requires owned retirement before recovery"
                )
            );
            ensure!(
                !self.quarantine.iter().any(|worker| {
                    worker.output == assignment.output
                        && !self.recovery.unprovable(worker.ticket.request)
                        && !self.recovery.doubted_scope(worker.ticket.request)
                }),
                recovery_required("selected output cleanup remains unconfirmed")
            );
            ensure!(
                !self.active.contains_key(&assignment.output),
                recovery_required("stop owned active session before recovery")
            );
            let state = self
                .state
                .outputs
                .get(&assignment.output)
                .ok_or_else(|| recovery_required("unknown recovery output"))?;
            ensure!(
                state.pending.is_none(),
                recovery_required("candidate still requires retirement")
            );
        }
        ensure!(
            assignments.iter().all(|assignment| {
                self.shows_undisturbed(&assignment.output)
                    || self.recovery_audio_retired(std::slice::from_ref(assignment))
            }),
            recovery_required(
                "owned audio output still requires actual retirement before recovery"
            )
        );
        Ok(())
    }

    fn spawn(&mut self, assignment: &Assignment, ticket: Ticket) -> Result<Worker> {
        let unshown = self
            .unshown_admits(assignment)
            .then(|| self.launch_wants(assignment));
        let source = self
            .recovery
            .register_launch(assignment, ticket, unshown.as_ref())?;
        self.begin_tries(ticket.request, std::slice::from_ref(&assignment.output));
        let result = self.spawn_registered(assignment, ticket, source);
        if let Err(error) = &result {
            self.recovery.close(ticket, &bounded(error), Instant::now());
            self.recovery.abort_unsubmitted_audio(ticket.request);
            self.cancel_controller_candidate(&assignment.output);
        }
        result
    }

    fn spawn_registered(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        source: owned_scope::LaunchSource,
    ) -> Result<Worker> {
        let token = match &source {
            owned_scope::LaunchSource::Exec => worker_token()?,
            owned_scope::LaunchSource::Spare(spare) => spare.token.clone(),
            owned_scope::LaunchSource::Parked(parked) => parked.token.clone(),
        };
        let files = topology_refusals::FilesVersion::of(assignment);
        let saved_sound = self.wallpaper_audio_for(assignment);
        let silent = self.silent_for([assignment.output.as_str()]);
        let sound = if silent {
            crate::config::WallpaperAudio {
                volume: 0,
                ..saved_sound.clone()
            }
        } else {
            saved_sound.clone()
        };
        let (hosted, audio_receiver) = self
            .hosted_source(assignment, &sound, ticket, &token, None)?
            .unzip();
        let audio_receiver = audio_receiver.flatten();
        let audio_hosted = hosted.is_some();
        let config = Config {
            assignments: vec![assignment.clone()],
        };
        let message = json!({"config":serde_json::from_slice::<Value>(&config.encode()?)?,
            "audio":sound.value(),
            "request":ticket.request,"connection":ticket.connection,"controller_audio":audio_hosted,
            "audio_endpoint":audio_hosted.then_some(&token)});
        let (mut worker, resume) =
            self.launch_worker(assignment, ticket, &token, message, audio_receiver, source)?;
        // Only now it is known whose content the sound belongs to.
        if let Some(hosted) = hosted
            && let Err(error) = self.start_hosted_source(hosted, resume)
        {
            self.quarantine_failed_launch(worker, &error);
            return Err(error);
        }
        worker.launched.sound = saved_sound;
        worker.launched.silent = silent;
        worker.launched.files = Some(files);
        worker.transaction_revision = self.rejections.owed(&assignment.output);
        Ok(worker)
    }

    /// Resolves the project kind and adds its trusted helper paths to the bootstrap.
    fn add_installation(
        &self,
        assignment: &Assignment,
        message: &mut Value,
    ) -> Option<wlr_content::ProjectKind> {
        let kind = crate::project_selection::resolve(&assignment.project, &assignment.dependencies)
            .ok()
            .map(|project| project.project().kind());
        message["installation"] = self.installation.bootstrap(kind);
        kind
    }

    /// The service epoch's admission of one worker launch (decision `shared/epoch-covers-video`);
    /// `None` without an epoch. An admission outside the service scope ends
    /// the epoch's coverage before the launch.
    fn admit_service_launch(
        &mut self,
        assignment: &Assignment,
        message: &Value,
        generation_scoped: bool,
    ) -> Result<Option<service_recovery::Admission>> {
        self.service_epoch
            .as_mut()
            .map(|epoch| epoch.admit(&self.store, assignment, message, generation_scoped))
            .transpose()
    }

    /// What holds this launch (decision `manager/launch-containment-one-value`): the scope its
    /// generation holds since registration and the service epoch's admission.
    fn launch_containment(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        message: &Value,
    ) -> Result<Containment> {
        // The generation's own scope proves its end: the root's scope of a
        // Scene/Video generation, the browser scope of a Web one.
        let generation_scoped = self.recovery.proves_extinction(ticket);
        let admission = self.admit_service_launch(assignment, message, generation_scoped)?;
        containment_of(self.recovery.hold(ticket), admission)
    }

    /// Content can change on disk even when its assignment stays the same.
    fn clear_pointer_analyses(&mut self) {
        self.pointer_analyses.get_mut().clear();
    }

    /// How the selected content uses or may use pointer input.
    fn assignment_pointer_use(&self, assignment: &Assignment) -> crate::pointer_input::PointerUse {
        crate::pointer_input::pointer_use_or_assume(
            self.pointer_analysis(assignment, || analyze_assignment_pointer(assignment)),
            drop,
        )
    }

    /// Reuses the pointer analysis, including the error text shown by Shared admission.
    fn pointer_analysis(
        &self,
        assignment: &Assignment,
        analyze: impl FnOnce() -> Result<crate::pointer_input::PointerUse>,
    ) -> Result<crate::pointer_input::PointerUse> {
        let mut analyses = self.pointer_analyses.borrow_mut();
        if let Some((_, analysis)) = analyses.iter().find(|(key, _)| key.matches(assignment)) {
            return analysis
                .as_ref()
                .copied()
                .map_err(|error| anyhow::anyhow!("{error}"));
        }
        #[cfg(test)]
        {
            self.latency
                .clock
                .advance(self.test_delays.pointer_analysis);
            let count = &self.test_counts.pointer_analyses;
            count.set(count.get() + 1);
        }
        let analysis = analyze();
        let cached = analysis.as_ref().copied().map_err(ToString::to_string);
        analyses.push((PointerContent::new(assignment), cached));
        analysis
    }

    /// Whether an independent worker can serve the desired sound and pointer
    /// policy. A queued replacement still needs to restore disabled sound.
    fn output_worker_matches(&self, worker: &Worker, assignment: &Assignment) -> bool {
        self.generation_serves(worker, assignment)
    }

    /// Whether the running process `worker` (an independent worker or a
    /// group root) serves `assignment` with what it fixed at launch: the
    /// wallpaper's sound route and the pointer policy (decision
    /// `shared/web-groups`).
    fn generation_serves(&self, worker: &Worker, assignment: &Assignment) -> bool {
        !worker.files_changed
            && self.worker_sound_matches(worker, assignment)
            && self.worker_pointer_matches(worker, assignment)
    }

    fn worker_pointer_matches(&self, worker: &Worker, assignment: &Assignment) -> bool {
        worker
            .launched
            .pointer_serves(self.pointer_wanted(assignment))
    }

    /// Whether the manager and `assignment` enable pointer input for it.
    fn pointer_wanted(&self, assignment: &Assignment) -> bool {
        crate::pointer_input::pointer_enabled(self.desktop.manager().pointer, assignment.pointer)
    }

    /// The pointer policy a launch of `assignment` fixes for its worker's
    /// life (`grouped`: a group root): whether the content takes the pointer
    /// in that process, and whether input is enabled for it now. A group root
    /// takes it only for content that sends each output's events to its own
    /// view (Web, decision `shared/web-groups`); Scene and Video groups pass
    /// input through.
    fn launch_pointer(&self, assignment: &Assignment, grouped: bool) -> (bool, bool) {
        let takes = self.assignment_pointer_use(assignment).taken_in(grouped);
        (takes, takes && self.pointer_wanted(assignment))
    }

    /// Starts or adopts the process of launch `ticket` and opens it. Returns
    /// it with where its content stands: only a parked process that took its
    /// show goes on, any other starts from the beginning.
    fn launch_worker(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        token: &str,
        mut message: Value,
        audio_receiver: Option<std::os::unix::net::UnixDatagram>,
        source: owned_scope::LaunchSource,
    ) -> Result<(Worker, crate::managed_audio::Resume)> {
        // The endpoint travels with the bootstrap that announces it.
        ensure!(
            audio_receiver.is_some() == (message["controller_audio"] == true),
            "worker audio endpoint disagrees with its bootstrap"
        );
        let global_pointer = self.desktop.manager().pointer;
        // Remember the launch policy for reuse, candidate supersession and
        // group relaunch. The worker independently validates its content
        // before exposing input.
        let (takes_pointer, pointer_enabled) =
            self.launch_pointer(assignment, message.get("shared_group").is_some());
        message["pointer"] = json!(global_pointer);
        let muted = self.desktop.muted();
        message["desktop_muted"] = json!(muted);
        let kind = self.add_installation(assignment, &mut message);
        self.recovery.set_dispatch_kind(ticket, kind);
        let containment = self.launch_containment(assignment, ticket, &message)?;
        message[crate::manager::containment::KEY] = containment.value();
        let audio_hosted = audio_receiver.is_some();
        // The caller puts the wallpaper's sound (muted for a group launched
        // without sound) into the bootstrap.
        let sound = crate::config::WallpaperAudio::parse(&message["audio"])
            .context("worker bootstrap without its wallpaper sound")?;
        let audio_audible = matches!(
            kind,
            Some(wlr_content::ProjectKind::Video | wlr_content::ProjectKind::Web)
        ) && crate::audio::native_output_available()
            && sound.audible();
        /// What the launch's process is still to be told.
        enum Opening {
            /// A process without content: the whole bootstrap.
            Bootstrap,
            /// A parked process took its `show`; media newer than
            /// `media_sent` follows by the media poll.
            Shown {
                media_sent: Option<u64>,
                resume: crate::managed_audio::Resume,
            },
        }
        let (owned, stream, opening) = match source {
            owned_scope::LaunchSource::Exec => {
                let (owned, stream) = self.exec_worker(assignment, ticket, token)?;
                (owned, stream, Opening::Bootstrap)
            }
            owned_scope::LaunchSource::Spare(spare) => {
                let root = self.adopted_root(assignment, ticket, latency::Origin::Spare)?;
                (root, spare.stream, Opening::Bootstrap)
            }
            owned_scope::LaunchSource::Parked(parked) => {
                let root = self.recovery.take_adopted_root(ticket)?;
                let audio_endpoint = audio_receiver.as_ref().map(std::os::fd::AsFd::as_fd);
                match self.send_worker_show(&parked.stream, &message, audio_endpoint) {
                    Ok(()) => {
                        self.note_adoption(assignment, ticket, root.id(), latency::Origin::Parked);
                        let opening = Opening::Shown {
                            media_sent: parked.media_sent,
                            resume: parked.resume,
                        };
                        (root, parked.stream, opening)
                    }
                    Err(error) => {
                        // It never took its show: it is evicted and this
                        // launch starts its own process, as without it.
                        journal(&format!(
                            "manager output {}: parked pid={} did not take its show: {}; starting a new process",
                            assignment.output,
                            root.id(),
                            bounded(&error)
                        ));
                        drop(parked.stream);
                        self.recovery.replace_adopted_root(ticket, root)?;
                        let (owned, stream) = self.exec_worker(assignment, ticket, token)?;
                        (owned, stream, Opening::Bootstrap)
                    }
                }
            }
        };
        let mut worker = Worker {
            output: assignment.output.clone(),
            owned,
            stream,
            token: token.to_owned(),
            ticket,
            transaction_revision: None,
            removal_requested: false,
            removal_refusal: None,
            sequence: 0,
            media_sent: None,
            activated: None,
            input: Vec::new(),
            stage: Stage::Launched,
            deadline: None,
            prepare_limit: crate::manager::worker_prepare_limit(kind),
            clean: None,
            exit: None,
            error: None,
            exhausted: None,
            exhaustion_recorded: std::cell::Cell::new(false),
            handoff_exhaustion: None,
            compositor_lost: false,
            gpu_end: None,
            closed: false,
            stop: WorkerStop::NotRequested,
            candidate_retirement: CandidateRetirement::None,
            refused: false,
            stop_error: None,
            stop_failures: WorkerStopFailures::default(),
            failure_reported: std::cell::Cell::new(None),
            preflight: "manager metadata validated; worker validation pending".into(),
            degraded: None,
            script_generation: 0,
            script_restarting: false,
            launched: Launched {
                sound: Default::default(),
                silent: false,
                takes_pointer,
                pointer_enabled,
                files: None,
            },
            sound_rebuild: false,
            files_changed: false,
            audio_hosted,
            audio_audible,
            audio_detached: None,
            sound_layers: None,
            visual: VisualRecord::default(),
            applied_interval: None,
            frame_stats: None,
            analysis: None,
            page: wlr_control::protocol::PageStatus::default(),
            pointer_unavailable: None,
            desktop_stacking: None,
            applied_rate: None,
            replaces_member: false,
        };
        self.recovery.launch_finished(ticket);
        let audio_endpoint = audio_receiver.as_ref().map(std::os::fd::AsFd::as_fd);
        let authorized = match opening {
            Opening::Shown { media_sent, resume } => {
                worker.media_sent = media_sent;
                Ok(resume)
            }
            Opening::Bootstrap => self
                .send_worker_bootstrap(&mut worker, kind, message, audio_endpoint)
                .map(|()| Default::default()),
        };
        // Sent with the bootstrap or not at all: the manager keeps no copy.
        drop(audio_receiver);
        let resume = match authorized {
            Ok(resume) => resume,
            Err(error) => {
                self.quarantine_failed_launch(worker, &error);
                return Err(error);
            }
        };
        if muted {
            // A worker can inherit mute and need an unmute before its first policy delivery.
            self.desktop_delivery
                .insert((ticket.request, worker.sequence), json!({"muted":true}));
        }
        Ok((worker, resume))
    }

    /// Never loses the live owned child of a launch whose setup failed.
    fn quarantine_failed_launch(&mut self, mut worker: Worker, error: &anyhow::Error) {
        let _ = stop_worker(&mut worker);
        worker.error = Some(bounded(error));
        self.quarantine.push(worker);
    }

    /// The root of launch `ticket` adopted from a process that showed
    /// nothing ([`owned_scope::Recovery::register_launch`]): already in its
    /// generation's scope and connected, so its launch is the adoption.
    fn adopted_root(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        origin: latency::Origin,
    ) -> Result<OwnedProcess> {
        let root = self.recovery.take_adopted_root(ticket)?;
        self.note_adoption(assignment, ticket, root.id(), origin);
        Ok(root)
    }

    /// Latency of an adoption: its spawn and hello are the adoption itself.
    fn note_adoption(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        pid: u32,
        origin: latency::Origin,
    ) {
        if let Some(entered) = self.latency.spawn_enter() {
            self.latency.spawn_return(
                entered,
                &assignment.output,
                ticket.request,
                Some(pid),
                origin,
            );
        }
        self.latency
            .mark_process(ticket.request, pid, latency::Mark::Hello);
    }

    /// The display process command: `manager worker` that connects to
    /// `handshake` with its token, started as `start`.
    fn worker_command(&self, handshake: &WorkerHandshake, start: WorkerStart) -> Result<Command> {
        let engine = crate::process_supervisor::pinned_exec_path(&self.engine)?;
        let mut command = Command::new(engine);
        command
            .args(["manager", "worker", "--connect"])
            .arg(handshake.path())
            .args(["--token", &handshake.token, "--start", start.arg()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Retain panic/runtime diagnostics in the manager's configured sink
            // (the service journal), including failures before a wire receipt.
            .stderr(Stdio::inherit());
        #[cfg(target_os = "linux")]
        if std::env::var_os(crate::gpu_policy::EGL_VENDOR_ENV).is_none()
            && let Some(vendor) = crate::gpu_policy::nvidia_egl_vendor()
        {
            command.env(crate::gpu_policy::EGL_VENDOR_ENV, vendor);
        }
        Ok(command)
    }

    /// Starts the process of launch `ticket` and waits for its hello.
    fn exec_worker(
        &mut self,
        assignment: &Assignment,
        ticket: Ticket,
        token: &str,
    ) -> Result<(OwnedProcess, UnixStream)> {
        let handshake = WorkerHandshake::open(&self.directory, token)?;
        let mut command = self.worker_command(&handshake, WorkerStart::Launch)?;
        // A scoped root enters its generation group before exec. Membership is confirmed after pinning.
        let owned = self.recovery.spawn_root(ticket, &mut command, |command| {
            let entered = self.latency.spawn_enter();
            let child = command.spawn();
            if let Some(entered) = entered {
                let pid = child.as_ref().ok().map(std::process::Child::id);
                self.latency.spawn_return(
                    entered,
                    &assignment.output,
                    ticket.request,
                    pid,
                    latency::Origin::Launch,
                );
            }
            child
        })?;
        let deadline = manager_io_deadline(Instant::now() + WORKER_HANDSHAKE_LIMIT);
        let accepted = handshake.accept_until(&owned, deadline);
        drop(handshake);
        match accepted {
            Ok(stream) => {
                self.latency
                    .mark_process(ticket.request, owned.id(), latency::Mark::Hello);
                Ok((owned, stream))
            }
            Err(error) => {
                self.recovery.retain_failed_root(ticket, owned);
                Err(WorkerHandshakeFailure::new(error, deadline).into())
            }
        }
    }

    /// Starts the spare display process the switching window wants; its
    /// hello is accepted later, by event ([`owned_scope::Recovery::poll_spares`]).
    /// Any failure closes the switching window: no spare before the next
    /// change.
    fn spawn_spare(&mut self) -> Result<()> {
        let prepared = worker_token()
            .and_then(|token| WorkerHandshake::open(&self.directory, &token))
            .and_then(|handshake| {
                let command = self.worker_command(&handshake, WorkerStart::Spare)?;
                Ok((handshake, command))
            });
        match prepared {
            Ok((handshake, mut command)) => {
                self.recovery
                    .spawn_spare(handshake, &mut command, |command| command.spawn())
            }
            Err(error) => {
                self.recovery
                    .close_spare_window("its process could not be prepared");
                Err(error)
            }
        }
    }

    fn send_worker_bootstrap(
        &self,
        worker: &mut Worker,
        kind: Option<wlr_content::ProjectKind>,
        mut message: Value,
        audio_endpoint: Option<std::os::fd::BorrowedFd<'_>>,
    ) -> Result<()> {
        use wlr_content::ProjectKind;
        let consumes_media = match kind {
            Some(ProjectKind::Scene | ProjectKind::Web) => true,
            None => message.get("shared_group").is_some(),
            _ => false,
        };
        let (media_sent, media_snapshot) = if consumes_media {
            let now = Instant::now();
            // Check pending first so a concurrent publication can still be
            // picked up by the snapshot read below.
            let pending = self
                .media
                .as_ref()
                .and_then(|source| source.discovery_pending(now));
            let snapshot = self.media_snapshot_since(0);
            let revision = if let Some(snapshot) = &snapshot {
                let update = snapshot.update_at(Instant::now());
                let revision = update.revision;
                message["media"] = json!(update);
                revision
            } else {
                if let Some(remaining) = pending {
                    message["media_pending_ms"] = json!(remaining.as_millis());
                }
                0
            };
            (Some(revision), snapshot)
        } else {
            (None, None)
        };
        let frame = encode_frame(&message, WORKER_BOOTSTRAP_BYTES)?;
        // The bootstrap is the first thing the manager writes to the worker:
        // the endpoint rides on its first byte.
        crate::manager::write_bounded_with(
            &worker.stream,
            &frame,
            audio_endpoint,
            manager_io_deadline(Instant::now() + Duration::from_secs(5)),
        )?;
        // Keep the bootstrap covers alive through the write.
        drop(media_snapshot);
        worker.stream.set_nonblocking(true)?;
        worker.media_sent = media_sent;
        Ok(())
    }

    fn media_snapshot_since(&self, seen: u64) -> Option<media::Received> {
        self.media.as_ref()?.snapshot_since(seen)
    }

    fn poll_media(&mut self) {
        self.poll_media_with(Instant::now, crate::manager::write_bounded);
    }

    /// Shares one write deadline across the fanout. Failed turns that start
    /// with less than half the budget are retried with the latest snapshot.
    fn poll_media_with(
        &mut self,
        now: impl Fn() -> Instant,
        mut write: impl FnMut(&UnixStream, &[u8], Instant) -> Result<()>,
    ) {
        let retry = std::mem::take(&mut self.media_retry);
        let seen = if retry { 0 } else { self.media_seen };
        let Some(snapshot) = self.media_snapshot_since(seen) else {
            return;
        };
        self.media_seen = snapshot.update.revision;
        let deadline = now() + MEDIA_WRITE_LIMIT;
        // The first lagging worker starts each retry with a fresh budget.
        // It gets the frame or is disabled, so retries end.
        let mut deferred = false;
        // write_bounded still attempts a nonblocking send after the deadline,
        // so a full socket cannot prevent delivery to later writable workers.
        for worker in self
            .active
            .values_mut()
            .chain(self.candidates.values_mut())
            .chain(
                self.groups
                    .values_mut()
                    .chain(self.group_candidates.values_mut())
                    .map(|group| &mut group.worker),
            )
            .filter(|worker| !worker.leaves_parked())
        {
            let started = now();
            let remaining = deadline.saturating_duration_since(started);
            deferred |=
                worker.send_media_with_budget(&snapshot, started, remaining, |stream, frame| {
                    write(stream, frame, deadline)
                });
        }
        self.media_retry = deferred;
    }

    fn poll(&mut self) -> Result<()> {
        self.run_accepted_work();
        let result = self.poll_workers();
        self.replenish_spare();
        self.keep_parked();
        self.poll_pictures();
        if let Err(error) = self.settle_forgotten() {
            self.report_forget_error(&error.context("settling forgotten outputs"));
        }
        self.refresh_latency();
        result
    }

    fn run_accepted_work(&mut self) {
        if let Some(work) = self.accepted_work.take() {
            work(self);
            self.refresh_latency();
            if let Some(trace) = self.latency.executing.take() {
                self.latency.finish(trace);
            }
        }
    }

    fn refresh_latency(&mut self) {
        let recovery = &self.recovery;
        let active = &self.active;
        let candidates = &self.candidates;
        let groups = &self.groups;
        let group_candidates = &self.group_candidates;
        self.latency.refresh(|request, pid| {
            // Quarantine and partial launches cannot reach first present.
            let roots = groups
                .values()
                .chain(group_candidates.values())
                .filter(|group| !group_runtime::transitions::group_retiring(group))
                .map(|group| &group.worker);
            active
                .values()
                .chain(candidates.values())
                .chain(roots)
                .any(|worker| {
                    worker.ticket.request == request
                        && worker.owned.id() == pid
                        && worker.stage != Stage::Retiring
                        && !worker.failed_or_finished()
                        && !recovery.closed(worker.ticket)
                })
        });
    }

    fn active_worker_event(
        &mut self,
        name: &str,
        worker: &mut Worker,
        event: &Value,
    ) -> Result<()> {
        if event["event"] == "visual-withdrawn" {
            return self.controller_visual_event(name, worker, event);
        }
        if record_parking(worker, event)? {
            return Ok(());
        }
        worker.record_video_audio(event);
        record_visual(worker, event)?;
        record_interval(worker, event)?;
        record_frame_stats(worker, event)?;
        record_analysis(worker, event);
        record_page_status(worker, event);
        record_pointer(worker, event)?;
        record_desktop_stacking(worker, event)?;
        record_rate(worker, event)?;
        record_retirement(worker, event)?;
        if matches!(worker.stage, Stage::CleanupUnconfirmed | Stage::Retiring) {
            return Ok(());
        }
        match event["event"].as_str() {
            Some("waiting-for-output") => {
                worker.stage = Stage::Waiting;
                worker.deadline = None;
                worker.preflight = preflight(event)?;
                self.output_lost(name)?;
            }
            Some("preparing-source") => {
                worker.stage = Stage::Preparing;
                worker.deadline = Some(Instant::now() + worker.prepare_limit);
            }
            Some("configuring") => {
                worker.sequence = event["sequence"]
                    .as_u64()
                    .context("active worker generation missing")?;
                self.state.shown_connection(name, true);
                worker.stage = Stage::Preparing;
                worker
                    .deadline
                    .get_or_insert(Instant::now() + worker.prepare_limit);
            }
            Some("prepared") if event["sequence"] == worker.sequence => {
                self.latency.mark(worker, latency::Mark::Ready);
                worker.stage = Stage::Prepared;
            }
            Some("first-present-submitted") if event["sequence"] == worker.sequence => {
                self.latency.mark(worker, latency::Mark::FirstPresent);
                worker.stage = Stage::Active;
                worker.deadline = None;
                worker.visual.withdrawn = false;
            }
            // A malformed report is a worker defect, not a reason to
            // retire a running wallpaper.
            Some("property") => match properties::WorkerPropertyResult::parse(event) {
                Ok(result) => self.on_worker_property_result(name, result),
                Err(error) => eprintln!("manager property on {name}: {error:#}"),
            },
            Some("still") => self.on_worker_still(event),
            _ => {}
        }
        Ok(())
    }

    fn poll_workers(&mut self) -> Result<()> {
        use group_runtime::output_owners::{IndependentSlot, Owner};

        // A successor launch can be queued after the previous candidate
        // started retiring. Track that wait even if a group or audio poll fails.
        let names: BTreeSet<_> = self
            .candidates
            .keys()
            .chain(self.quarantine.iter().filter_map(|worker| {
                (worker.candidate_retirement == CandidateRetirement::Quarantined)
                    .then_some(&worker.output)
            }))
            .cloned()
            .collect();
        for name in names {
            self.bound_retiring_candidate_wait(&name);
        }
        if let Err(error) = self.poll_groups() {
            // A failed group cannot starve actual audio terminal observations or
            // held-scope extinction. Those barriers remain live despite EOF.
            let audio = self.poll_controller_audio();
            let scopes = self.poll_owned_recovery_saved();
            return crate::web::finish(crate::web::finish(Err(error), audio), scopes);
        }
        if let Err(error) = self.poll_controller_audio() {
            // An independent slot that still awaits join can report its
            // output's failure here. Keep bookkeeping failures and Shared
            // audio failures on the manager error path.
            let fault = crate::manager::problem(
                wlr_control::protocol::ProblemCode::AudioFailed,
                &bounded(&error),
            );
            let output_fault = !self.shared_quiesce()
                && self
                    .audio
                    .keys()
                    .any(|name| self.launch_stop(name) == Some(&fault));
            if !output_fault {
                return crate::web::finish(Err(error), self.poll_owned_recovery_saved());
            }
            self.store_owed = true;
        }
        // An error of the bookkeeping in the two loops below goes up only
        // after them: every worker taken out of `active` or `candidates` is
        // first stopped, noted and put back under supervision (`active`,
        // `candidates` or `quarantine`), as a group's failed generation
        // stays in `groups`. A `?` inside a loop dropped the worker, and its
        // process (no `Drop`) ran on unsupervised until the manager restarted.
        let mut deferred: Result<()> = Ok(());
        let names: Vec<_> = self.active.keys().cloned().collect();
        for name in names {
            let Some(mut worker) = self.active.remove(&name) else {
                continue;
            };
            let fenced = self.recovery.fenced(worker.ticket);
            let stopping = self.recovery.bounds_own_stop(&worker);
            let result = (|| -> Result<()> {
                if worker.stop == WorkerStop::Escalated {
                    worker.observe_worker_stop();
                    return Ok(());
                }
                let observed = apply_worker_events(&mut worker, |worker, event| {
                    self.active_worker_event(&name, worker, event)
                });
                let now = Instant::now();
                worker.settle_parking(now);
                if stopping {
                    worker.finish_retirement_observation(observed, ObservationContext::Stop);
                    let kill = self.recovery.bound_root_stop(&mut worker, now);
                    ensure!(
                        !worker.settle_root_kill(kill)
                            || worker.compositor_lost
                            || worker.reported_clean_exhaustion(),
                        "owned active worker deadline elapsed"
                    );
                    return Ok(());
                }
                observed?;
                ensure!(
                    worker.compositor_lost || worker.stage != Stage::CleanupUnconfirmed,
                    "owned worker cleanup unconfirmed: {:?}",
                    worker.error
                );
                if !worker.compositor_lost
                    && worker.deadline.is_some_and(|deadline| now >= deadline)
                {
                    ensure!(
                        worker.reported_clean_exhaustion(),
                        "owned active worker deadline elapsed"
                    );
                    if worker.exit.is_none() {
                        // Enforce the deadline after acknowledged native cleanup.
                        worker.owned.force_kill()?;
                    }
                }
                ensure!(
                    !(worker.closed && worker.exit.is_none() && worker.clean.is_none()),
                    "active worker control closed without cleanup receipt"
                );
                Ok(())
            })();
            let unconfirmed = worker.stage == Stage::CleanupUnconfirmed && !stopping;
            let observation_failed = result.is_err();
            if let Err(error) = &result {
                worker.error.get_or_insert_with(|| bounded(error));
            }
            if (observation_failed || worker.exit.is_some())
                && !matches!(worker.stage, Stage::Retiring | Stage::Failed)
            {
                if worker.confirmed_resource_exhaustion() {
                    self.end_without_restart(&name, &worker);
                } else {
                    self.recovery.failed_active(&worker);
                    if !self.recovery.proves_extinction(worker.ticket) {
                        // Nothing will prove the end of this process, so
                        // nothing counts its failure either.
                        self.end_without_restart(&name, &worker);
                    }
                }
                self.controller_audio_owner_failed(&name, worker.ticket.request);
            }
            if let Err(error) = result {
                let diagnostic = worker.retirement_diagnostic("active worker observation failed");
                if worker.stop != WorkerStop::Escalated {
                    let _ = stop_worker(&mut worker);
                }
                let (code, diagnostic) =
                    worker.failure(ProblemCode::ObservationFailed, &diagnostic);
                let refused = if worker.stop == WorkerStop::Escalated {
                    // The exit path records the refusal with the final receipt
                    // and exit status.
                    Ok(())
                } else {
                    if self.leaves_doubt(&worker) {
                        self.doubt_end(worker.ticket.request, code.clone(), &diagnostic);
                    }
                    self.state.cancel(&name);
                    self.state
                        .failed(&name, code, &diagnostic)
                        .map(|()| worker.stop_failures.mark_recorded())
                };
                let outcome = if refused.is_ok() {
                    "recovery-required: active worker observation failed"
                } else {
                    "failed to record recovery-required after active worker observation failed"
                };
                if worker.stop != WorkerStop::Escalated || worker.failure_reported.get().is_none() {
                    worker.report_failure(&bounded(&error), outcome);
                }
                deferred = crate::web::finish(deferred, refused);
            }
            if worker.leaves_parked() && !self.successor_takes_over(&name) {
                // Past the irreversible boundary its successor failed: it
                // stops as it would have without parking.
                worker.abandon_parking("its successor no longer takes the output over");
            }
            self.observe_removal_worker(&mut worker);
            self.recovery.note(&worker);
            if unconfirmed && self.leaves_doubt(&worker) {
                // An unfenced worker can leave active before reap. If no
                // successor can finish the change, this is its terminal outcome.
                if !fenced
                    && !worker.removal_requested
                    && !self.candidates.contains_key(&name)
                    && !self.output_held_by_group(&name)
                    && !self.restart_pending(&name)
                {
                    self.fail_recovery_blocked_commit(
                        &name,
                        worker
                            .error
                            .as_deref()
                            .unwrap_or(crate::manager::OutputRecoveryRequired::MESSAGE),
                    );
                }
                self.quarantine.push(worker);
                let saved = self.persist(None, self.runtime_active());
                deferred = crate::web::finish(deferred, saved);
                continue;
            }
            if let Some(exit) = worker.exit
                && (worker.stage != Stage::Retiring || !self.candidates.contains_key(&name))
            {
                // Unknown cleanup when its state could not be recorded: the
                // worker stays quarantined rather than dropped.
                let exited = self.active_exited(&name, &worker);
                if !observation_failed && (!stopping || worker.failure_reported.get().is_none()) {
                    if worker.compositor_lost {
                        worker.report_failure(
                            &worker.retirement_diagnostic("Wayland compositor lost"),
                            "active worker exited after compositor loss",
                        );
                    } else if worker.stage != Stage::Retiring
                        || worker.clean != Some(true)
                        || !exit.success()
                        || worker.exhausted.is_some()
                    {
                        let outcome = match exited {
                            Ok(false)
                                if worker.stage == Stage::Retiring
                                    || worker.confirmed_resource_exhaustion() =>
                            {
                                "active worker stopped with confirmed cleanup"
                            }
                            Ok(_) => "recovery-required: active worker exited",
                            Err(_) => "failed to record active worker exit",
                        };
                        let reason = if worker.stage != Stage::Retiring {
                            "active worker ended unexpectedly"
                        } else if worker.retirement_confirmed() {
                            "active worker failed during retirement"
                        } else {
                            "active worker retirement was not confirmed"
                        };
                        let diagnostic = worker.retirement_diagnostic(reason);
                        let (_, diagnostic) =
                            worker.failure(ProblemCode::ProcessExited, &diagnostic);
                        worker.report_failure(&diagnostic, outcome);
                    }
                }
                if !matches!(exited, Ok(false)) {
                    self.quarantine.push(worker);
                }
                let saved = self.persist(None, self.runtime_active());
                let exited = crate::web::finish(exited.map(drop), saved);
                deferred = crate::web::finish(deferred, exited);
            } else {
                self.active.insert(name, worker);
            }
        }
        let names: Vec<_> = self.candidates.keys().cloned().collect();
        for name in names {
            // Advance may consume a current ticket before a subsequent
            // command fails. Snapshot its authority before advancing.
            let Some(ticket) = self.candidates.get(&name).map(|worker| worker.ticket) else {
                continue;
            };
            let is_candidate = |owner| {
                matches!(
                    owner,
                    Some(Owner::Independent {
                        slot: IndependentSlot::Candidate,
                        ticket: owner_ticket,
                    }) if owner_ticket == ticket
                )
            };
            let owners = self.owners(&name);
            let showing = is_candidate(owners.showing);
            // One whose channel closed owns nothing any more, and still is the
            // process of the wanted wallpaper: its end is judged as such.
            let ended = self.candidates.get(&name).is_some_and(|worker| {
                worker.closed && !worker.refused && self.independent_candidate_wanted(&name, worker)
            });
            let current = showing || ended || is_candidate(owners.preparing);
            let audio_handoff = current && self.completing_audio_visual_handoff(&name, ticket);
            let Some(mut worker) = self.candidates.remove(&name) else {
                continue;
            };
            let carries_sound = self
                .candidate_assignment(&name, ticket)
                .is_none_or(|assignment| self.worker_sound_matches(&worker, assignment));
            let result = if current || self.recovery.closed(worker.ticket) {
                self.advance(&name, &mut worker)
            } else {
                if !matches!(
                    worker.stage,
                    Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
                ) {
                    self.stop_superseded_candidate(&name, &mut worker);
                }
                self.poll_retiring_candidate(&mut worker, false)
            };
            let compositor_failed = current
                && !worker.stop_failures.any()
                && (worker.compositor_lost || result.is_err())
                && self.failed_for_the_display(&worker);
            let result = if compositor_failed && audio_handoff {
                result.and(Err(anyhow::anyhow!(
                    "Wayland compositor lost during audio handoff"
                )))
            } else {
                result
            };
            let failure_reported = compositor_failed || result.is_err();
            let refusal = if compositor_failed && !audio_handoff {
                if let Err(error) = &result {
                    // It did not end by itself, or did not say how.
                    worker.error.get_or_insert_with(|| bounded(error));
                    if !self.recovery.bounds_own_stop(&worker) {
                        let _ = stop_worker(&mut worker);
                    }
                    if worker.stage != Stage::CleanupUnconfirmed {
                        worker.stage = Stage::Failed;
                    }
                }
                let reason = worker.error.as_deref().unwrap_or("Wayland compositor lost");
                worker.report_failure(reason, "candidate cancelled after compositor loss");
                self.cancel_controller_candidate(&name);
                self.state.cancel_ticket(&name, worker.ticket);
                // The assignment is not at fault: the restart shows it.
                self.recovery.failed_active(&worker);
                if carries_sound && !self.restart_pending(&name) {
                    self.fail_transaction(
                        &rejection::Subject::Output(name.clone()),
                        wlr_control::protocol::RejectedCode::ActivationFailed,
                        reason,
                    );
                }
                let (code, diagnostic) = worker.failure(ProblemCode::ActivationFailed, reason);
                worker.record_candidate_failure(&mut self.state, code, &diagnostic)
            } else if let Err(error) = result {
                // A refusal already reported before escalation still owns
                // the journal entry for this candidate.
                let report_refusal =
                    worker.stop != WorkerStop::Escalated || worker.failure_reported.get().is_none();
                let outcome = if current {
                    worker.refused = true;
                    let withdrawal_started =
                        audio_handoff || self.controller_withdrawal_requested(&name);
                    self.cancel_controller_candidate(&name);
                    let diagnostic = bounded(&error);
                    let reason = worker.error.as_deref().unwrap_or(&diagnostic);
                    let irreversible =
                        withdrawal_started || showing || worker.stage.irreversible_handoff();
                    let destructive = irreversible
                        || worker.stage == Stage::CleanupUnconfirmed
                        || worker.clean == Some(false);
                    let subject = rejection::Subject::Output(name.clone());
                    let code = wlr_control::protocol::RejectedCode::ActivationFailed;
                    let (failure_code, failure_diagnostic) =
                        worker.failure(ProblemCode::ActivationFailed, reason);
                    let (outcome, disposition) = if irreversible
                        && !withdrawal_started
                        && worker.stage != Stage::CleanupUnconfirmed
                        && worker.reported_clean_exhaustion()
                        && self.active.get(&name).is_none_or(|old| {
                            worker.stage == Stage::RetiringOld
                                && !worker.replaces_member
                                && old.stage == Stage::Retiring
                                && old.retirement_confirmed()
                        })
                        && !self.output_held_by_group(&name)
                    {
                        // A confirmed old worker can still occupy its handoff slot.
                        if let Some(old) = self.active.remove(&name) {
                            self.recovery.note(&old);
                        }
                        let wanted = self.independent_candidate_wanted(&name, &worker);
                        // The clean receipt can arrive before the child is reaped.
                        self.state.cancel_ticket(&name, worker.ticket);
                        // No rollback is left, and another try needs the same
                        // memory: a command asks for it.
                        let problem =
                            crate::manager::problem(failure_code.clone(), &failure_diagnostic);
                        if wanted && let Some(attempts) = self.attempts_of(&name) {
                            attempts.halt(attempt::StopKind::Launch, problem);
                        }
                        if carries_sound && !self.launch_owed_for(&name) {
                            self.fail_transaction(&subject, code, &failure_diagnostic);
                        }
                        let outcome = self.state.stopped(&name).and_then(|()| {
                            worker.record_candidate_failure(
                                &mut self.state,
                                failure_code,
                                &failure_diagnostic,
                            )
                        });
                        (outcome, "candidate stopped with confirmed cleanup")
                    } else if destructive {
                        // Retirement can be irreversible before the first frame,
                        // as when the old audio producer has been retired.
                        // Nothing is left to roll back to: one automatic retry
                        // of the same assignment once both workers are reaped
                        // with confirmed cleanup (decision
                        // `manager/retry-once-after-destructive-retirement`).
                        // A lost compositor is no fault of the assignment: it
                        // takes the ordinary bounded restart.
                        let retry = if self.failed_for_the_display(&worker) {
                            self.recovery.failed_active(&worker);
                            self.restart_pending(&name)
                        } else {
                            irreversible
                                && !withdrawal_started
                                && worker.stage != Stage::CleanupUnconfirmed
                                && worker.clean != Some(false)
                                && self.recovery.proves_extinction(worker.ticket)
                                && !self.output_held_by_group(&name)
                                && self.desired_group_of(&name).is_none()
                                && self.arm_retry(&name)
                        };
                        if audio_handoff {
                            self.fail_audio_handoff_transaction(
                                &name,
                                worker.transaction_revision,
                                reason,
                            );
                        } else if carries_sound {
                            self.fail_transaction(&subject, code, reason);
                        }
                        self.store_owed |= withdrawal_started;
                        let outcome = if worker.stage == Stage::CleanupUnconfirmed
                            && !audio_handoff
                            && self.leaves_doubt(&worker)
                        {
                            Ok(()) // Recorded with the quarantine below.
                        } else {
                            self.state.cancel_ticket(&name, worker.ticket);
                            if retry {
                                self.state.failed(&name, failure_code, &failure_diagnostic)
                            } else {
                                self.stop_launches(
                                    &name,
                                    attempt::StopKind::Repeats,
                                    failure_code,
                                    &failure_diagnostic,
                                )
                            }
                        };
                        let disposition = if outcome.is_err() {
                            "failed to record recovery-required after destructive handoff failure"
                        } else if retry {
                            "automatic retry after previous wallpaper retirement already started"
                        } else if irreversible {
                            "recovery-required: previous wallpaper retirement already started"
                        } else {
                            "recovery-required: candidate cleanup unconfirmed"
                        };
                        (outcome, disposition)
                    } else {
                        // A separate process next to a Shared member holds the
                        // candidate slot; the member keeps the running one.
                        self.state.cancel_ticket(&name, worker.ticket);
                        let failed = worker.record_candidate_failure(
                            &mut self.state,
                            failure_code.clone(),
                            &failure_diagnostic,
                        );
                        let problem = crate::manager::problem(failure_code, &failure_diagnostic);
                        let rejected = self.refuse_candidate(&name, code, reason, problem);
                        let disposition = match &rejected {
                            Ok(true) => "rolled back to the previous assignment",
                            Ok(false) => "blocked: no rollback available",
                            Err(_) => "blocked: rollback failed",
                        };
                        (crate::web::finish(failed, rejected.map(drop)), disposition)
                    };
                    if report_refusal {
                        worker.report_failure(reason, disposition);
                    }
                    worker.error.get_or_insert(diagnostic);
                    outcome
                } else {
                    if report_refusal {
                        worker.report_failure(&bounded(&error), "retiring superseded process");
                    }
                    Ok(())
                };
                if !self.recovery.bounds_own_stop(&worker) {
                    let _ = stop_worker(&mut worker);
                }
                if worker.stage != Stage::CleanupUnconfirmed {
                    worker.stage = Stage::Failed;
                }
                outcome
            } else {
                Ok(())
            };
            self.observe_removal_worker(&mut worker);
            self.recovery.note(&worker);
            let fenced = self.recovery.fenced(worker.ticket);
            let stopping = self.recovery.bounds_own_stop(&worker);
            let handled = if worker.stage == Stage::CleanupUnconfirmed
                && self.leaves_doubt(&worker)
                && !stopping
            {
                let reason = worker
                    .error
                    .as_deref()
                    .unwrap_or("candidate cleanup was not acknowledged");
                let (code, diagnostic) = worker.failure(ProblemCode::CleanupUnconfirmed, reason);
                let cleanup = self.record_candidate_cleanup(&worker, code, &diagnostic);
                if !failure_reported {
                    worker
                        .report_failure(reason, "recovery-required: candidate cleanup unconfirmed");
                }
                self.quarantine_candidate(worker);
                crate::web::finish(cleanup, self.persist(None, self.runtime_active()))
            } else if worker.stage == Stage::Active {
                if self.wallpaper_shown(&name) {
                    journal(&format!(
                        "manager output {name}: automatic retry after destructive retirement succeeded (request={})",
                        worker.ticket.request
                    ));
                }
                self.active.insert(name, worker);
                Ok(())
            } else if worker.exit.is_some() {
                let cleanup_unconfirmed = worker.clean != Some(true);
                let needs_recovery = self.leaves_doubt(&worker);
                let mut exited = self.candidate_exited(&name, &worker, needs_recovery);
                if !needs_recovery {
                    exited =
                        crate::web::finish(exited, self.refuse_ended_candidate(&name, &worker));
                }
                if needs_recovery
                    && !failure_reported
                    && worker.stage != Stage::Failed
                    && (!stopping || worker.failure_reported.get().is_none())
                {
                    let reason =
                        worker.retirement_diagnostic("candidate cleanup was not acknowledged");
                    worker.report_failure(
                        &reason,
                        "recovery-required: candidate cleanup unconfirmed",
                    );
                }
                if cleanup_unconfirmed || (worker.superseded() && fenced) {
                    self.quarantine_candidate(worker);
                }
                crate::web::finish(exited, self.persist(None, self.runtime_active()))
            } else {
                self.candidates.insert(name, worker);
                Ok(())
            };
            let outcome = crate::web::finish(refusal, handled);
            deferred = crate::web::finish(deferred, outcome);
        }
        let mut retained = Vec::new();
        for mut worker in std::mem::take(&mut self.quarantine) {
            let previous_exhaustion = worker.exhausted;
            let observed = apply_worker_events(&mut worker, record_retirement);
            worker.finish_retirement_observation(observed, ObservationContext::Retirement);
            // Quarantine already owns the failure. A live worker placed
            // here after a failed launch still has to finish its stop.
            let kill = self.recovery.bound_root_stop(&mut worker, Instant::now());
            worker.settle_root_kill(kill);
            let fenced = self.recovery.fenced(worker.ticket);
            if previous_exhaustion.is_none() && worker.exhausted.is_some() {
                self.store_owed |=
                    worker.record_quarantined_exhaustion(&mut self.state, &mut self.recovery);
            }
            self.observe_removal_worker(&mut worker);
            self.recovery.note(&worker);
            if worker.clean != Some(true)
                || worker.exit.is_none()
                || (worker.superseded() && fenced)
            {
                retained.push(worker);
            } else {
                let recorded = worker.record_clean_quarantine_failure(&mut self.state);
                deferred = crate::web::finish(
                    deferred,
                    recorded.map(|recorded| self.store_owed |= recorded),
                );
            }
        }
        self.quarantine = retained;
        crate::web::finish(deferred, self.poll_owned_recovery_saved())
    }

    /// The active worker on `name` left `active` for good after its exit,
    /// seen either by the active poll or by `poll_owned_recovery` retiring
    /// its generation, whichever observes the exit first. The state records
    /// the outcome and the Store is written by the end of the poll, as for
    /// `candidate_exited`. A retiring worker with a candidate on `name` is
    /// not passed here: that candidate's handoff owns its retirement.
    /// Returns whether its cleanup is unconfirmed: the poll quarantines it,
    /// while a retired generation has already proved it gone.
    fn active_exited(&mut self, name: &str, worker: &Worker) -> Result<bool> {
        let retiring = worker.stage == Stage::Retiring || self.recovery.bounds_own_stop(worker);
        let unexpected = "active worker ended unexpectedly; confirmed settings retained";
        let (unconfirmed, failure_reason) = if worker.compositor_lost
            || (!retiring && worker.confirmed_resource_exhaustion())
        {
            self.state
                .outputs
                .get_mut(name)
                .context("unknown output")?
                .running = false;
            let reason = if worker.compositor_lost {
                "Wayland compositor lost"
            } else {
                unexpected
            };
            (worker.clean != Some(true), Some(reason))
        } else if !retiring {
            let diagnostic = worker.retirement_diagnostic(unexpected);
            let (code, diagnostic) = worker.failure(ProblemCode::ProcessExited, &diagnostic);
            self.state.cancel(name);
            if self.shows_an_earlier_try(name, worker) || self.restart_pending(name) {
                self.state.failed(name, code, &diagnostic)?;
            } else {
                self.stop_launches(name, attempt::StopKind::Repeats, code, &diagnostic)?;
            }
            (worker.clean != Some(true), None)
        } else if worker.retirement_confirmed() {
            self.state.stopped(name)?;
            (
                false,
                (worker.exhausted.is_some() || worker.stop_failures.any())
                    .then_some("active worker failed during retirement"),
            )
        } else {
            let diagnostic =
                worker.retirement_diagnostic("owned worker cleanup was not acknowledged");
            let (code, diagnostic) = worker.failure(ProblemCode::CleanupUnconfirmed, &diagnostic);
            if self.leaves_doubt(worker) {
                self.doubt_end(worker.ticket.request, code.clone(), &diagnostic);
            }
            self.state.cancel(name);
            self.state.failed(name, code, &diagnostic)?;
            (true, None)
        };
        let diagnostic = failure_reason.map(|reason| worker.retirement_diagnostic(reason));
        let transaction_failure = if let Some(diagnostic) = diagnostic.as_deref() {
            let (code, diagnostic) = worker.failure(ProblemCode::ProcessExited, diagnostic);
            self.state.failed(name, code, &diagnostic)?;
            diagnostic
        } else {
            Cow::Borrowed("active worker retired before the accepted change was shown")
        };
        if !worker.removal_requested {
            self.fail_transaction_after_active_exit(name, worker, &transaction_failure);
        }
        worker.stop_failures.mark_recorded();
        self.store_owed = true;
        Ok(unconfirmed)
    }

    /// `worker` of `name` ended by itself and no restart follows: only a command
    /// starts its wallpaper again.
    fn end_without_restart(&mut self, name: &str, worker: &Worker) {
        if self.shows_an_earlier_try(name, worker) || self.launch_blocked(name) {
            return;
        }
        let reason = worker.retirement_diagnostic("active worker ended unexpectedly");
        let (code, reason) = worker.failure(ProblemCode::ProcessExited, &reason);
        let problem = crate::manager::problem(code, &reason);
        if let Some(attempts) = self.attempts_of(name) {
            attempts.halt(attempt::StopKind::Launch, problem);
        }
    }

    /// `worker` was started for a wallpaper that `name` no longer wants: its end
    /// says nothing about the wanted one.
    fn shows_an_earlier_try(&self, name: &str, worker: &Worker) -> bool {
        let number = self.try_of(worker.ticket.request, name);
        let wanted = self.attempts.get(name).map(attempt::Attempts::number);
        number.is_some() && wanted.is_some() && number != wanted
    }

    /// The candidate of `name` failed before the old wallpaper retired: the saved
    /// intent goes back to that (decision
    /// `manager/rollback-before-first-frame`), whether its process still shows
    /// or already died; the previous assignment then lives by its own recovery
    /// policy. `false`: there is nothing to go back to, and the refused
    /// wallpaper is stopped with `problem`.
    fn refuse_candidate(
        &mut self,
        name: &str,
        code: wlr_control::protocol::RejectedCode,
        reason: &str,
        problem: wlr_control::protocol::Problem,
    ) -> Result<bool> {
        let subject = rejection::Subject::Output(name.to_owned());
        let rejected = self.reject_assignment(&subject, code, reason);
        if !matches!(rejected, Ok(true)) && !self.keep_what_shows(&[name.to_owned()]).is_empty() {
            self.refuse_try(name, false, attempt::StopKind::of_refusal(code), problem);
        }
        // reject_assignment settles the owed events on error.
        if matches!(rejected, Ok(false)) {
            self.fail_transaction(&subject, code, reason);
        }
        rejected
    }

    /// The candidate `worker` ended before its first frame and nobody has judged
    /// that yet: nothing it did was an error of its own poll.
    fn refuse_ended_candidate(&mut self, name: &str, worker: &Worker) -> Result<()> {
        if worker.exit.is_none()
            || worker.refused
            || worker.superseded()
            || matches!(worker.stage, Stage::Retiring | Stage::Failed)
            || worker.stage.irreversible_handoff()
            || self.failed_for_the_display(worker)
        {
            return Ok(());
        }
        let reason = self.recovery.end_reason(worker.ticket).map_or_else(
            || worker.retirement_diagnostic("the wallpaper process ended before its first frame"),
            str::to_owned,
        );
        let (code, diagnostic) = worker.failure(ProblemCode::ActivationFailed, &reason);
        let problem = crate::manager::problem(code, &diagnostic);
        let refused = self.refuse_candidate(
            name,
            wlr_control::protocol::RejectedCode::ActivationFailed,
            &reason,
            problem,
        );
        refused.map(drop)
    }

    /// The candidate on `name` left `candidates` for good after its exit,
    /// seen either by the candidate poll or by `poll_owned_recovery` retiring
    /// its generation, whichever observes the exit first. Nothing of it stays
    /// pending, and the Store is written by the end of the poll, so both
    /// paths save the same `failures` and `runtime_active`.
    /// The candidate `ticket` of `name` is gone. A separate process next to
    /// a running Shared member holds the output's candidate slot; the
    /// member's slot stays (decision `shared/refusal-cache`).
    fn candidate_exited(
        &mut self,
        name: &str,
        worker: &Worker,
        cleanup_unconfirmed: bool,
    ) -> Result<()> {
        // Only this ticket's slot is released: a running member's slot next
        // to it stays (decision `shared/output-owners`).
        let (code, reason) = if cleanup_unconfirmed {
            (
                ProblemCode::CleanupUnconfirmed,
                "candidate cleanup was not acknowledged",
            )
        } else {
            (
                ProblemCode::ProcessExited,
                "candidate failed during retirement",
            )
        };
        let diagnostic = if worker.exhausted.is_some() || worker.stop_failures.any() {
            Cow::Owned(worker.retirement_diagnostic(reason))
        } else {
            Cow::Borrowed(reason)
        };
        let (code, diagnostic) = worker.failure(code, &diagnostic);
        let outcome = if cleanup_unconfirmed {
            self.record_candidate_cleanup(worker, code, &diagnostic)
        } else if worker.stop_failures.unrecorded()
            || (code == ProblemCode::ResourceExhausted && !worker.exhaustion_recorded.get())
        {
            worker.record_candidate_failure(&mut self.state, code, &diagnostic)
        } else {
            Ok(())
        };
        if outcome.is_ok() {
            worker.stop_failures.mark_recorded();
        }
        self.state.cancel_ticket(name, worker.ticket);
        self.store_owed = true;
        outcome
    }

    /// The end of candidate `worker` is unconfirmed.
    fn record_candidate_cleanup(
        &mut self,
        worker: &Worker,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        if worker.superseded() {
            return self.record_superseded_candidate_cleanup(worker, code, reason);
        }
        let name = &worker.output;
        if !self.recovery.superseded(worker.ticket) {
            self.stop_armed_retry(name);
        }
        self.doubt_end(worker.ticket.request, code.clone(), reason);
        self.state.cancel_ticket(name, worker.ticket);
        self.state.failed(name, code, reason)
    }

    fn quarantine_candidate(&mut self, mut worker: Worker) {
        if !worker.superseded() {
            worker.candidate_retirement = CandidateRetirement::Quarantined;
        }
        self.quarantine.push(worker);
    }

    fn superseded_candidate_holds_output(&self, name: &str) -> bool {
        self.candidates.get(name).is_some_and(Worker::superseded)
            || self
                .quarantine
                .iter()
                .any(|worker| worker.superseded() && worker.output == name)
    }

    /// Bounds the successor's presentation debt. Each expired worker stays
    /// under quarantine supervision until its own cleanup is proven.
    fn expire_superseded_candidates(&mut self, now: Instant) -> Result<()> {
        let expired: Vec<_> = self
            .candidates
            .values()
            .chain(&self.quarantine)
            .filter(|worker| {
                worker.superseded()
                    && !(worker.exit.is_some()
                        && worker.clean == Some(true)
                        && !self.recovery.fenced(worker.ticket))
                    // Nothing can prove its end: the user's answer releases it.
                    && !self.recovery.unprovable(worker.ticket.request)
                    // One already killed has no deadline left. Its doubt, once
                    // raised, bounds the wait of a command that answers it.
                    && worker.deadline.map_or_else(
                        || self.recovery.doubt(worker.ticket.request).is_none(),
                        |deadline| now >= deadline,
                    )
            })
            .map(|worker| (worker.output.clone(), worker.ticket))
            .collect();
        let mut outcome = Ok(());
        for (name, ticket) in expired {
            let quarantined = self
                .quarantine
                .extract_if(.., |worker| worker.ticket == ticket)
                .next();
            let mut worker = quarantined
                .or_else(|| self.candidates.remove(&name))
                .expect("expired candidate remains supervised until its outcome is recorded");
            worker.deadline = None;
            let reason = worker.retirement_diagnostic("owned worker retirement deadline elapsed");
            let (code, diagnostic) = worker.failure(ProblemCode::CleanupUnconfirmed, &reason);
            let recorded = self.record_superseded_candidate_cleanup(&worker, code, &diagnostic);
            if recorded.is_ok() {
                worker.stop_failures.mark_recorded();
            }
            if worker.failure_reported.get().is_none() {
                worker.report_failure(
                    &diagnostic,
                    "recovery-required: superseded candidate still held",
                );
            }
            self.quarantine.push(worker);
            outcome = crate::web::finish(outcome, recorded);
        }
        outcome
    }

    fn record_superseded_candidate_cleanup(
        &mut self,
        worker: &Worker,
        code: ProblemCode,
        reason: &str,
    ) -> Result<()> {
        let name = &worker.output;
        let waiting_for_scope = worker.deadline.is_some() && self.recovery.fenced(worker.ticket);
        let request = worker.ticket.request;
        if waiting_for_scope {
            // Its scope still has until the deadline to prove the end.
            if let Some(slot) = self.recovery.doubt_slot(request) {
                doubt::Doubt::raise(slot, doubt::Doubt::new(code.clone(), reason));
            }
        } else {
            self.doubt_end(request, code.clone(), reason);
        }
        self.state.cancel_ticket(name, worker.ticket);
        self.state.failed(name, code, reason)?;
        if !waiting_for_scope {
            self.stop_armed_retry(name);
            // One a command has answered for bounds that command's wait itself.
            let answered = self.recovery.doubt(request);
            if answered.is_none_or(|doubt| !doubt.answered_for(name)) {
                self.fail_waiting(name, reason);
            }
        }
        Ok(())
    }

    /// The superseded candidate on `name` outlived its deadline, and nobody
    /// has answered that yet.
    fn superseded_candidate_doubted(&self, name: &str) -> bool {
        self.candidates
            .get(name)
            .into_iter()
            .chain(&self.quarantine)
            .filter(|worker| worker.superseded() && worker.output == name)
            .any(|worker| {
                self.recovery
                    .doubt(worker.ticket.request)
                    .is_some_and(|doubt| doubt.stands_for(name))
            })
    }

    /// What waited for a process on `name` to end gives up.
    fn fail_waiting(&mut self, name: &str, reason: &str) {
        let launch = self.desired_group_of(name).map_or_else(
            || group_runtime::Launch::Output(name.to_owned()),
            group_runtime::Launch::Group,
        );
        if self.launch_owed_for(name) {
            // The change is over, the wallpaper is still wanted: it starts once
            // the end is proven.
            self.fail_recovery_blocked_launch(&launch);
        } else if self.rejections.owes(name) {
            self.fail_recovery_blocked_commit(name, reason);
        }
    }

    /// The proof of its end took the doubt about superseded candidate `request`
    /// away. Any other requirement still ends the change that waited for it.
    fn release_quarantined_worker(&mut self, request: u64) {
        let worker = self
            .quarantine
            .extract_if(.., |worker| worker.ticket.request == request)
            .next();
        let Some(worker) = worker.filter(|worker| {
            worker.superseded() && worker.deadline.is_some() && !self.recovery.shutdown_started()
        }) else {
            return;
        };
        self.store_owed = true;
        let name = &worker.output;
        if let Some(problem) = self.recovery_requirement(name) {
            let reason = problem
                .message
                .clone()
                .unwrap_or_else(|| crate::manager::OutputRecoveryRequired::MESSAGE.to_owned());
            self.fail_waiting(name, &reason);
        }
    }

    /// `poll_owned_recovery`, then the Store write owed for a worker it
    /// removed (`active_exited`, `candidate_exited`) or for a
    /// `runtime_active` that differs from the saved one. With durability
    /// unknown nothing is written; the owed write waits for the next
    /// successful one.
    fn poll_owned_recovery_saved(&mut self) -> Result<()> {
        let recovered = self.poll_owned_recovery();
        if self.runtime_active() != self.saved_runtime_active {
            self.store_owed = true;
        }
        let saved = if self.store_owed && !self.uncertain {
            self.persist(None, self.runtime_active())
        } else {
            Ok(())
        };
        crate::web::finish(recovered, saved)
    }

    /// Polls retirement without advancing the handoff. A closed generation
    /// only has a worker deadline to enforce for an unfenced stop.
    fn poll_retiring_candidate(&self, worker: &mut Worker, closed: bool) -> Result<()> {
        if worker.stop == WorkerStop::Escalated {
            worker.observe_worker_stop();
            return Ok(());
        }
        let observed = apply_worker_events(worker, record_retirement);
        let now = Instant::now();
        // Escalated returned above: a stop bounded by its own deadline is
        // still pending here.
        if self.recovery.bounds_own_stop(worker) {
            worker.finish_retirement_observation(observed, ObservationContext::Stop);
            let kill = self.recovery.bound_root_stop(worker, now);
            ensure!(
                !worker.settle_root_kill(kill),
                "owned worker retirement deadline elapsed"
            );
            return Ok(());
        }
        observed?;
        let exhausted_during_stop = worker.stage == Stage::Retiring
            && worker.exhausted.is_some()
            && worker.retirement_confirmed();
        ensure!(
            closed
                || exhausted_during_stop
                || worker.deadline.is_none_or(|deadline| now < deadline),
            "owned worker retirement deadline elapsed"
        );
        Ok(())
    }

    fn advance(&mut self, name: &str, worker: &mut Worker) -> Result<()> {
        if self.recovery.closed(worker.ticket) || self.recovery.bounds_own_stop(worker) {
            // Closed admission cannot consume late Prepared/Present/activation
            // messages. Continue consuming only actual retirement observations.
            return self.poll_retiring_candidate(worker, true);
        }
        let staged = self.state.outputs.get(name).is_some_and(|output| {
            output
                .candidate
                .as_ref()
                .is_some_and(|slot| slot.ticket == worker.ticket)
        });
        let replaces_member = worker.replaces_member
            || (!self.active.contains_key(name) && (staged || self.output_held_by_group(name)));
        if replaces_member
            && !self.independent_candidate_shows(name, worker)
            && self.shared_member_retirement_timed_out(name)
        {
            // The Shared deadline settled the change. Keep supervising the
            // replacement's teardown independently of the member's barrier.
            self.state.cancel_ticket(name, worker.ticket);
            self.cancel_controller_candidate(name);
            if let Err(error) = stop_worker(worker) {
                eprintln!("manager output {name}: stopping blocked replacement: {error:#}");
            }
            return Ok(());
        }
        // A superseded handoff cannot act on the newer assignment, even
        // if its deadline elapsed or its first frame is already queued.
        if replaces_member
            && !worker.stage.irreversible_handoff()
            && !matches!(
                worker.stage,
                Stage::Retiring | Stage::Failed | Stage::CleanupUnconfirmed
            )
            && !self.member_replacement_wanted(name, worker)
        {
            self.stop_superseded_candidate(name, worker);
            return Ok(());
        }
        let now = Instant::now();
        if worker.deadline.is_some_and(|deadline| now >= deadline) {
            let stage = worker.stage;
            // Only retirement observations can affect the outcome after the deadline.
            let _ = apply_worker_events(worker, |worker, event| {
                if is_worker_retirement_observation(event) {
                    record_retirement(worker, event)?;
                }
                Ok(())
            });
            bail!("owned worker {stage:?} deadline elapsed");
        }
        apply_worker_events(worker, |worker, event| {
            if event["event"] == "visual-withdrawn" {
                return record_retirement(worker, event);
            }
            record_visual(worker, event)?;
            record_interval(worker, event)?;
            record_frame_stats(worker, event)?;
            record_analysis(worker, event);
            record_page_status(worker, event);
            record_pointer(worker, event)?;
            record_desktop_stacking(worker, event)?;
            record_rate(worker, event)?;
            ensure!(
                event["request"] == worker.ticket.request,
                "worker response request mismatch"
            );
            worker.record_video_audio(event);
            record_retirement(worker, event)?;
            if worker.stage == Stage::CleanupUnconfirmed || worker.compositor_lost {
                return Ok(()); // Still consume every terminal receipt in this drained batch.
            }
            match event["event"].as_str().context("worker event missing")? {
                "preparing-content" if worker.stage.before_preparation() => {
                    worker.stage = Stage::Content;
                    worker.preflight = preflight(event)?;
                    let preparation = crate::manager::ContentPreparation::from_event(event)?;
                    worker.deadline = Some(now + preparation.limit());
                }
                "preparing-source" if worker.stage.before_preparation() => {
                    worker.stage = Stage::Preparing;
                    worker.deadline = Some(now + worker.prepare_limit);
                }
                "waiting-for-output"
                    if !matches!(worker.stage, Stage::Retiring | Stage::Failed) =>
                {
                    worker.preflight = preflight(event)?;
                    ensure!(
                        !worker.stage.irreversible_handoff(),
                        "output removed after destructive retirement started"
                    );
                    worker.ticket = self.state.observed_connection(
                        name,
                        worker.ticket.request,
                        worker.sequence,
                        None,
                    )?;
                    worker.stage = Stage::Waiting;
                    worker.deadline = None;
                }
                "configuring" if !matches!(worker.stage, Stage::Retiring | Stage::Failed) => {
                    let sequence = event["sequence"]
                        .as_u64()
                        .context("worker geometry sequence missing")?;
                    ensure!(
                        sequence > worker.sequence,
                        "worker configure sequence did not advance"
                    );
                    ensure!(
                        !worker.stage.irreversible_handoff(),
                        "candidate source changed after destructive retirement started"
                    );
                    worker.sequence = sequence;
                    let deadline = if worker.stage == Stage::Preparing {
                        worker.deadline.unwrap_or(now + worker.prepare_limit)
                    } else {
                        now + worker.prepare_limit
                    };
                    worker.ticket = self.state.observed_connection(
                        name,
                        worker.ticket.request,
                        sequence,
                        Some(deadline),
                    )?;
                    worker.stage = Stage::Preparing;
                    worker.deadline = Some(deadline);
                }
                "prepared" if worker.stage == Stage::Preparing => {
                    if event["sequence"] != worker.sequence {
                        return Ok(());
                    }
                    let width = event["width"]
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())
                        .context("invalid renderer width")?;
                    let height = event["height"]
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())
                        .context("invalid renderer height")?;
                    let rgba_bytes = event["rgba_bytes"]
                        .as_u64()
                        .and_then(|value| usize::try_from(value).ok())
                        .context("invalid renderer result")?;
                    ensure!(
                        self.state.ready(
                            name,
                            RenderReceipt {
                                ticket: worker.ticket,
                                width,
                                height,
                                rgba_bytes
                            },
                            now
                        )?,
                        "stale renderer result"
                    );
                    self.latency.mark(worker, latency::Mark::Ready);
                    worker.stage = Stage::Prepared;
                    if !self.controller_candidate_waits(name, worker)? {
                        worker.activate_once()?;
                    }
                }
                "first-present-submitted" if event["sequence"] == worker.sequence => {
                    self.latency.mark(worker, latency::Mark::FirstPresent);
                    worker.trace_handoff("first-present-submitted");
                    if self.controller_candidate_submitted(name, worker)? {
                        return Ok(());
                    } else if worker.stage == Stage::Prepared {
                        self.state.activated(name, worker.ticket, now)?;
                        worker.stage = Stage::Submitted;
                        if self.active.contains_key(name) {
                            // Same-layer submission is not a compositor takeover proof.
                            // This marks the explicit irreversible retirement boundary.
                            worker.stage = Stage::RetiringOld;
                            // The old process parks or stops; a park that
                            // does not complete stops it after `PARK_LIMIT`.
                            let parking = self.leave_output(name);
                            let limit = Duration::from_secs(10)
                                + if parking {
                                    owned_scope::PARK_LIMIT
                                } else {
                                    Duration::ZERO
                                };
                            worker.deadline = Some(now + limit);
                        } else if replaces_member {
                            // Both Shared handoffs detach the member after this
                            // frame. Its siblings keep showing in the same root.
                            worker.replaces_member = true;
                            worker.stage = Stage::RetiringOld;
                            // The member owns the detach deadline. A missed receipt
                            // cannot interrupt the replacement's display.
                            worker.deadline = None;
                            if let Err(error) = self.release_output_member(name) {
                                if !staged {
                                    return Err(error);
                                }
                                // The K6 handoff still waits for withdrawal or scope extinction.
                                eprintln!(
                                    "manager output {name}: detaching the Shared member: {error:#}"
                                );
                            }
                        } else {
                            self.state.retired_old(name, worker.ticket)?;
                            worker.stage = Stage::Confirming;
                            worker.command("confirm-active")?;
                            worker.deadline = Some(now + Duration::from_secs(10));
                        }
                    } else if worker.stage == Stage::Confirming && event["confirmation"] == 1 {
                        self.start_candidate_sound(name, worker)?;
                        self.commit_output_frame(name, worker)?;
                        worker.command("permit-audio")?;
                        worker.stage = Stage::Active;
                        worker.deadline = None;
                        self.settle_candidate_sound(name);
                    }
                }
                "retired" => {
                    ensure!(
                        matches!(worker.stage, Stage::Retiring | Stage::Failed),
                        "candidate ended before activation completed"
                    );
                }
                "status" | "audio-permitted" => {}
                _ => {}
            }
            Ok(())
        })?;
        if worker.compositor_lost {
            return Ok(()); // The caller records the compositor loss as the candidate failure.
        }
        ensure!(
            worker.stage != Stage::CleanupUnconfirmed,
            "owned worker cleanup unconfirmed: {:?}",
            worker.error
        );
        self.advance_controller_candidate(name, worker)?;
        if worker.stage == Stage::RetiringOld && worker.replaces_member {
            if !self.output_held_by_group(name) {
                // TRAIN: K6 starts in the candidate slot; transition 2
                // already owns the pending slot and needs no promotion.
                if staged {
                    self.state.promote_candidate(name, worker.ticket)?;
                }
                self.state.retired_old(name, worker.ticket)?;
                worker.command("confirm-active")?;
                worker.stage = Stage::Confirming;
                worker.deadline = Some(now + Duration::from_secs(10));
            }
        } else if worker.stage == Stage::RetiringOld {
            let released = self
                .active
                .get(name)
                .context("retiring old session identity missing")?
                .released();
            if released == Some(Released::Parked) && self.park_left(name, now) {
                self.state.retired_old(name, worker.ticket)?;
                self.recovery.output_switched(now);
                worker.command("confirm-active")?;
                worker.stage = Stage::Confirming;
                worker.deadline = Some(now + Duration::from_secs(10));
            } else if released == Some(Released::Exited) {
                let old = self
                    .active
                    .get(name)
                    .context("retiring old session identity missing")?;
                let cleanup_confirmed = old.retirement_confirmed();
                if old.exhausted.is_some() || (cleanup_confirmed && old.stop_failures.unrecorded())
                {
                    let reason = if cleanup_confirmed {
                        "old session failed during retirement"
                    } else {
                        "old session cleanup was not acknowledged"
                    };
                    let diagnostic = old.retirement_diagnostic(reason);
                    let (code, diagnostic) = old.failure(ProblemCode::ProcessExited, &diagnostic);
                    if !cleanup_confirmed {
                        let diagnostic = worker.handoff_exhaustion.insert(diagnostic.into_owned());
                        bail!("{diagnostic}");
                    }
                    self.state.failed(name, code, &diagnostic)?;
                    self.store_owed |= old.stop_failures.any();
                }
                ensure!(
                    cleanup_confirmed,
                    "old session cleanup refused: {}",
                    old.error
                        .as_deref()
                        .unwrap_or("missing clean retirement acknowledgement")
                );
                self.recovery.note(old);
                self.active.remove(name);
                self.state.retired_old(name, worker.ticket)?;
                // A change replaced the wallpaper of this output.
                self.recovery.output_switched(now);
                worker.command("confirm-active")?;
                worker.stage = Stage::Confirming;
                worker.deadline = Some(now + Duration::from_secs(10));
            }
        }
        if (worker.closed || worker.exit.is_some())
            && !matches!(worker.stage, Stage::Retiring | Stage::Failed)
        {
            bail!("candidate process or control channel ended without completing activation");
        }
        if worker.deadline.is_some_and(|deadline| now >= deadline) {
            bail!("owned worker {:?} deadline elapsed", worker.stage);
        }
        Ok(())
    }

    /// Graceful-only shutdown for tests; production uses [`Self::retire_until`].
    #[cfg(test)]
    fn shutdown(&mut self) -> Result<()> {
        self.shutdown_until(Instant::now() + SHUTDOWN_GRACE, None)?;
        self.save_clean_stop()
    }

    fn begin_shutdown(&mut self) {
        // Shutdown retires all owners and settles the accepted debts itself.
        if self.accepted_work.take().is_some()
            && let Some(trace) = self.latency.executing.take()
        {
            self.latency.finish(trace);
        }
        self.stopping_since.get_or_insert_with(Instant::now);
        if !self.recovery.shutdown_started() {
            self.journal_stop_phase(
                "shutdown-begin",
                format_args!(r#","quiesce":{}"#, self.quiesce.is_some()),
            );
        }
        if self.leaving_stops.is_none() {
            self.keep_leaving_stops();
        }
        self.interrupt_transactions("superseded by manager shutdown");
        self.recovery.stop_all(if self.quiesce.is_some() {
            owned_scope::Shutdown::Quiesce
        } else {
            owned_scope::Shutdown::Signal
        });
    }

    /// Graceful retirement of every owned worker until `deadline`; a repeated
    /// termination signal (`urgent`) ends the wait early. Returns as soon as
    /// nothing owned can still change, even if the outcome is unclean.
    fn shutdown_until(
        &mut self,
        deadline: Instant,
        urgent: Option<&wlr_platform::StopToken>,
    ) -> Result<()> {
        let _io = ManagerIoDeadline::within(deadline);
        self.begin_shutdown();
        let group_stop = self.signal_group_roots();
        let mut errors = Vec::new();
        if let Err(error) = group_stop {
            errors.push(bounded(&error));
        }
        if self.unclean_owner {
            errors.push(
                "previous owner cleanup remains unconfirmed; refusing to clear its runtime marker"
                    .into(),
            );
        }
        for name in self.candidates.keys() {
            self.state.cancel(name);
        }
        for worker in self
            .candidates
            .values_mut()
            .chain(self.active.values_mut())
            .chain(self.quarantine.iter_mut())
        {
            worker.stage = Stage::Retiring;
            worker.deadline = Some(deadline);
            let signal = worker.owned.request_stop();
            #[cfg(all(test, target_os = "linux"))]
            if signal.is_ok() {
                journal(&format!("shutdown sent SIGTERM to {}", worker.output));
            }
            worker.stop_error = signal.err().map(|error| bounded(&error));
        }
        self.stop_all_controller_audio();
        // All owners have been signalled. IPC also wakes Shared members that
        // are waiting for an absent output, so retry it within the same grace.
        let mut group_stop_frames = BTreeMap::new();
        let interrupted = || urgent.is_some_and(wlr_platform::StopToken::is_stopped);
        loop {
            let last_pass = Instant::now() >= deadline;
            if let Err(error) =
                self.poll_group_stop_commands(&mut group_stop_frames, deadline, urgent)
            {
                errors.push(bounded(&error));
            }
            if interrupted() {
                if self.has_unconfirmed_work() {
                    errors.push(
                        "repeated termination signal: owned worker shutdown escalated".into(),
                    );
                }
                break;
            }
            if let Err(error) = self.poll_groups() {
                errors.push(bounded(&error));
            }
            if let Err(error) = self.poll_controller_audio() {
                errors.push(bounded(&error));
            }
            let mut all_exited = self.groups.is_empty() && self.group_candidates.is_empty();
            for worker in self
                .active
                .values_mut()
                .chain(self.candidates.values_mut())
                .chain(self.quarantine.iter_mut())
            {
                // Observation failures are retained on the worker for the final save.
                let _ = observe_worker_retirement(worker);
                all_exited &= worker.exit.is_some();
            }
            if let Err(error) = self.poll_owned_recovery() {
                errors.push(bounded(&error));
            }
            // With every owned process gone and its stream drained, remaining
            // generations cannot become clean by waiting longer. An interface
            // error only disables this early exit; the deadline still applies.
            if all_exited
                && self.audio.is_empty()
                && (!self.recovery.has_owners()
                    || self.recovery.processes_extinct().unwrap_or(false))
            {
                break;
            }
            if interrupted() {
                continue;
            }
            if last_pass {
                errors.push("owned worker shutdown deadline elapsed".into());
                break;
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(10));
            if !wait.is_zero() {
                thread::sleep(wait);
            }
        }
        let mut cleanup_complete = self.groups.is_empty()
            && self.group_candidates.is_empty()
            && !self.unclean_owner
            && self.audio.is_empty()
            && !self.recovery.has_owners();
        for worker in self
            .active
            .values()
            .chain(self.candidates.values())
            .chain(self.quarantine.iter())
        {
            if let Err(error) = worker.record_shutdown_failure(&mut self.state) {
                errors.push(bounded(&error));
            }
            // Held scopes are already accounted for by the generation ledger.
            if worker.exit.is_none() || worker.clean != Some(true) {
                cleanup_complete = false;
                errors.push(format!(
                    "owned worker {} cleanup is unconfirmed; stop request: {:?}",
                    worker.owned.id(),
                    worker.stop_error
                ));
            }
        }
        if self.recovery.shutdown_unclean() {
            errors.push("owned cleanup was not confirmed during shutdown".into());
        }
        if !errors.is_empty() {
            bail!("manager shutdown: {}", errors.join("; "));
        }
        // The loop ends either on confirmed retirement (`all_exited`, which
        // may be observed on the pass that crosses the deadline) or with an
        // error pushed above. A confirmed retirement is not refused after
        // the fact: waiting is over either way.
        ensure!(
            cleanup_complete,
            "manager shutdown: owned cleanup is unconfirmed"
        );
        Ok(())
    }

    fn save_clean_stop(&mut self) -> Result<()> {
        self.durable_stop_save(|server| {
            if server.quiesce.is_some() {
                server.save_quiescent()
            } else {
                server.persist(None, false)
            }
        })
    }
}

fn observe_worker_retirement(worker: &mut Worker) -> Result<()> {
    let observed = apply_worker_events(worker, record_retirement);
    if let Err(error) = &observed {
        worker.error.get_or_insert_with(|| bounded(error));
        // A broken stream cannot prevent reaping the exact child.
        if worker.exit.is_none() {
            let reaped = worker.owned.try_wait().map(|exit| worker.exit = exit);
            return crate::web::finish(observed, reaped);
        }
    }
    observed
}

fn record_visual(worker: &mut Worker, event: &Value) -> Result<()> {
    worker
        .visual
        .observe(worker.ticket.request, worker.sequence, event)
}

/// Keeps the presented-frame spacing a worker reports for the status; an
/// output that went away has none until the worker reports again.
fn record_interval(worker: &mut Worker, event: &Value) -> Result<()> {
    match event["event"].as_str() {
        Some("frame-interval") => {
            let nanos = event["interval_ns"]
                .as_u64()
                .filter(|nanos| (1..=60_000_000_000).contains(nanos))
                .context("frame interval must be 1 ns..60 s")?;
            worker.applied_interval = Some(Duration::from_nanos(nanos));
        }
        Some("waiting-for-output") => worker.applied_interval = None,
        _ => {}
    }
    Ok(())
}

/// Keeps the frame rate a worker measured for the status `frames`; an
/// output that went away has none until the new surface reports.
fn record_frame_stats(worker: &mut Worker, event: &Value) -> Result<()> {
    match event["event"].as_str() {
        Some("frame-stats") => worker.frame_stats = Some(crate::manager::frame_stats_from(event)?),
        Some("waiting-for-output") => worker.frame_stats = None,
        _ => {}
    }
    Ok(())
}

/// Keeps the playback rate a worker reports its media clock runs at, for the
/// status `applied_playback_rate`. A rate off the schema grid is a worker
/// defect.
fn record_rate(worker: &mut Worker, event: &Value) -> Result<()> {
    if event["event"] != "playback-rate" {
        return Ok(());
    }
    let rate = event["rate"]
        .as_u64()
        .and_then(|rate| u16::try_from(rate).ok())
        .and_then(wlr_control::protocol::PlaybackRate::from_hundredths)
        .context("playback rate must be 25..=400 hundredths")?;
    worker.applied_rate = Some(rate);
    Ok(())
}

/// Keeps the sound analysis state a worker reports for the status. A
/// malformed report is a worker defect, not a reason to retire a wallpaper.
fn record_analysis(worker: &mut Worker, event: &Value) {
    use wlr_control::protocol::AnalysisState;
    if event["event"] != "audio-analysis" {
        return;
    }
    let state = match (event["state"].as_str(), event["reason"].as_str()) {
        (Some("active"), _) => AnalysisState::Active,
        (Some("not-needed"), _) => AnalysisState::NotNeeded,
        (Some("unavailable"), Some(reason)) if reason.len() <= 512 * 4 => {
            let Ok(code) = serde_json::from_value(event["code"].clone()) else {
                eprintln!("manager: malformed audio-analysis event ignored");
                return;
            };
            AnalysisState::Unavailable {
                code,
                reason: reason.to_owned(),
            }
        }
        _ => {
            eprintln!("manager: malformed audio-analysis event ignored");
            return;
        }
    };
    worker.analysis = Some(state);
}

/// Keeps what a worker reports of its web page for the status. A malformed report is a
/// worker defect, not a reason to retire a wallpaper.
fn record_page_status(worker: &mut Worker, event: &Value) {
    if event["event"] != "page-status" {
        return;
    }
    match serde_json::from_value(event["page"].clone()) {
        Ok(page) => worker.page = page,
        Err(error) => eprintln!("manager: malformed page-status event ignored: {error}"),
    }
}

fn video_without_audio(event: &Value) -> bool {
    event["event"] == "status" && event["video_has_audio"] == false
}

/// Keeps a worker's report that requested pointer input is unavailable; it
/// lasts for the worker's life (the display does not change under it).
fn record_pointer(worker: &mut Worker, event: &Value) -> Result<()> {
    worker.pointer_unavailable = pointer_unavailable(event)?.or(worker.pointer_unavailable.take());
    Ok(())
}

/// The reason in a `pointer-input` event; `None` for every other event.
fn pointer_unavailable(event: &Value) -> Result<Option<String>> {
    if event["event"] != "pointer-input" {
        return Ok(None);
    }
    ensure!(
        event["state"] == "unavailable",
        "pointer input state must be unavailable"
    );
    let reason = event["reason"]
        .as_str()
        .filter(|reason| !reason.is_empty() && reason.len() <= 64)
        .context("pointer input reason must be 1..64 bytes")?;
    Ok(Some(reason.to_owned()))
}

/// Keeps the latest X11 desktop profile of a worker; a worker waiting for its
/// output has no background window and so no profile.
fn record_desktop_stacking(worker: &mut Worker, event: &Value) -> Result<()> {
    match event["event"].as_str() {
        Some("desktop-stacking") => worker.desktop_stacking = Some(desktop_stacking(event)?),
        Some("waiting-for-output") => worker.desktop_stacking = None,
        _ => {}
    }
    Ok(())
}

/// The status value (`outputs[].desktop`, diagnostics `desktop_stacking`)
/// of a `desktop-stacking` event. The worker writes it from the same protocol
/// types (`manager::desktop_stacking_status`), so the codes are decoded by
/// the protocol itself. The number of warnings is bounded so status stays small.
fn desktop_stacking(event: &Value) -> Result<wlr_control::protocol::DesktopStacking> {
    /// More warnings than any profile has (three known codes today).
    const MAX_WARNINGS: usize = 8;
    let manager = &event["manager"];
    ensure!(
        manager.is_null() || manager.is_string(),
        "desktop manager must be a code or null"
    );
    ensure!(
        event["rule"].is_string(),
        "desktop stacking rule must be a code"
    );
    ensure!(
        event["held"].is_boolean(),
        "desktop stacking held must be a boolean"
    );
    ensure!(
        event["warnings"].as_array().is_some_and(|warnings| {
            warnings.len() <= MAX_WARNINGS && warnings.iter().all(Value::is_string)
        }),
        "desktop stacking warnings must be at most {MAX_WARNINGS} codes"
    );
    Ok(serde_json::from_value(
        json!({"manager":manager,"rule":event["rule"],
        "held":event["held"],"warnings":event["warnings"]}),
    )?)
}

fn record_visual_withdrawal(worker: &mut Worker, event: &Value) -> bool {
    if let Err(error) = validate_visual_withdrawal(worker, event) {
        journal(&format!(
            "manager output {:?}: ignoring visual-withdrawn: {error:#}",
            worker.output
        ));
        return false;
    }
    worker.visual.withdrawal = None;
    worker.visual.withdrawn = true;
    true
}

fn validate_visual_withdrawal(worker: &Worker, event: &Value) -> Result<()> {
    let pending = worker
        .visual
        .withdrawal
        .context("unexpected native withdrawal receipt")?;
    let receipt = crate::manager_visual::receipt(&event["receipt"])?;
    ensure!(
        worker.ticket == pending.ticket
            && worker.sequence == pending.sequence
            && event["request"] == pending.ticket.request
            && event["sequence"] == pending.sequence
            && receipt.request == pending.request
            && worker.visual.bound == Some((receipt.binding, true)),
        "stale/mismatched native withdrawal receipt"
    );
    Ok(())
}

/// Applies a park receipt (`parked`, `park-refused`, both of the parked
/// request); `false` for any other event. A receipt for a park that was
/// overridden since is ignored; a refusal, or a receipt of a process that
/// still holds its playback, makes the park due, so the poll stops the
/// process instead.
fn record_parking(worker: &mut Worker, event: &Value) -> Result<bool> {
    let refused = match event["event"].as_str() {
        Some("parked") => false,
        Some("park-refused") => true,
        _ => return Ok(false),
    };
    let nonce = event["nonce"]
        .as_u64()
        .context("park receipt without its nonce")?;
    let WorkerStop::Parking {
        nonce: requested, ..
    } = worker.stop
    else {
        return Ok(true);
    };
    if nonce != requested {
        return Ok(true);
    }
    ensure!(
        event["request"] == worker.ticket.request,
        "park receipt request mismatch"
    );
    let refusal = if refused {
        Some(event["reason"].as_str().unwrap_or("no reason given"))
    } else if owned_scope::ParkedReport::holds_sound(&event["report"]) {
        Some("it still holds its playback")
    } else {
        None
    };
    worker.stop = match refusal {
        Some(reason) => {
            journal(&format!(
                "manager output {}: park refused: {}",
                worker.output,
                bounded_reason(reason)
            ));
            // Due now: the poll stops the process instead.
            WorkerStop::Parking {
                nonce,
                deadline: Instant::now(),
            }
        }
        None => WorkerStop::Parked(owned_scope::ParkedReport::parse(&event["report"])?),
    };
    Ok(true)
}

fn record_retirement(worker: &mut Worker, event: &Value) -> Result<()> {
    if record_parking(worker, event)? {
        return Ok(());
    }
    if event["event"] == "visual-withdrawn" {
        record_visual_withdrawal(worker, event);
        return Ok(());
    }
    ensure!(
        event["request"] == worker.ticket.request,
        "worker receipt request mismatch"
    );
    if matches!(
        event["event"].as_str(),
        Some("source-degraded" | "script-lifecycle")
    ) {
        ensure!(
            event["sequence"] == worker.sequence,
            "script health sequence mismatch"
        );
        let generation = event["generation"]
            .as_u64()
            .filter(|n| *n != 0)
            .context("script generation missing")?;
        if event["event"] == "source-degraded" {
            ensure!(
                generation >= worker.script_generation,
                "stale script degradation"
            );
        } else {
            let phase = event["phase"]
                .as_str()
                .context("script lifecycle phase missing")?;
            event["elapsed_ns"]
                .as_u64()
                .context("script lifecycle clock missing")?;
            match phase {
                "ready" => {
                    ensure!(
                        generation > worker.script_generation
                            && worker.degraded.is_none()
                            && !worker.script_restarting,
                        "stale initial script readiness"
                    );
                    worker.script_generation = generation;
                }
                "fault" | "retired" => ensure!(
                    generation == worker.script_generation,
                    "stale script retirement"
                ),
                "restart" => {
                    ensure!(
                        worker.degraded.is_some()
                            && worker.script_generation.checked_add(1) == Some(generation),
                        "stale script restart"
                    );
                    worker.script_generation = generation;
                    worker.script_restarting = true;
                }
                "recovered" => {
                    ensure!(
                        generation == worker.script_generation
                            && worker.degraded.is_some()
                            && worker.script_restarting,
                        "stale script recovery"
                    );
                    worker.degraded = None;
                    worker.script_restarting = false;
                }
                _ => bail!("invalid script lifecycle phase"),
            }
            eprintln!("scene-script-lifecycle {event}");
            return Ok(());
        }
    }
    if event["event"] == "source-degraded" {
        let reason = event["reason"]
            .as_str()
            .context("source degradation diagnostic missing")?;
        ensure!(
            !reason.is_empty() && reason.len() <= 4096,
            "invalid source degradation diagnostic"
        );
        worker.script_generation = event["generation"]
            .as_u64()
            .context("script generation missing")?;
        worker.script_restarting = false;
        worker.degraded = Some(reason.to_owned());
    } else if event["event"] == "cleanup-unconfirmed" {
        let error = event["error"]
            .as_str()
            .context("cleanup uncertainty reason missing")?;
        ensure!(
            !error.is_empty() && error.len() <= 4096,
            "invalid cleanup uncertainty reason"
        );
        if worker.removal_requested {
            worker
                .removal_refusal
                .get_or_insert_with(|| error.to_owned());
        }
        worker.clean = Some(false);
        worker.error.get_or_insert_with(|| error.to_owned());
        worker.stage = Stage::CleanupUnconfirmed;
        if !worker.superseded() {
            worker.deadline = None;
        }
    } else if event["event"] == "retired" {
        // The whole frame is checked before any state changes: a refused
        // receipt leaves the worker as it was.
        let cause = match event.get("cause") {
            Some(cause) => {
                ensure!(
                    event["ok"] == false,
                    "successful retirement has a failure cause"
                );
                Some(<WorkerFailureCause as serde::Deserialize>::deserialize(
                    cause,
                )?)
            }
            None => None,
        };
        let exhausted = match event.get("exhausted") {
            Some(limit) => {
                ensure!(
                    event["ok"] == false,
                    "successful retirement has an exhausted resource"
                );
                Some(<ResourceLimit as serde::Deserialize>::deserialize(limit)?)
            }
            None => None,
        };
        let clean = event["clean"]
            .as_bool()
            .context("cleanup receipt missing")?;
        match cause {
            Some(WorkerFailureCause::CompositorLost) => worker.compositor_lost = true,
            Some(WorkerFailureCause::GpuLost) => worker.gpu_end = Some(GpuEnd::Lost),
            Some(WorkerFailureCause::GpuOutOfMemory) => {
                worker.gpu_end = Some(GpuEnd::OutOfMemory);
            }
            None => {}
        }
        worker.exhausted = worker.exhausted.or(exhausted);
        worker.clean = Some(clean);
        if let Some(error) = event["error"].as_str().filter(|error| !error.is_empty()) {
            worker.error.get_or_insert_with(|| error.to_owned());
        } else if event["ok"] == false {
            worker
                .error
                .get_or_insert_with(|| "worker reported unsuccessful retirement".into());
        }
        if !clean && worker.removal_requested {
            worker.removal_refusal.get_or_insert_with(|| {
                event["error"]
                    .as_str()
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("worker refused cleanup")
                    .to_owned()
            });
        }
        worker.trace_handoff("retired-receipt");
    }
    Ok(())
}

fn preflight(event: &Value) -> Result<String> {
    let value = event["preflight"]
        .as_str()
        .context("waiting preflight stage missing")?;
    ensure!(
        !value.is_empty() && value.len() <= 255,
        "invalid waiting preflight stage"
    );
    Ok(value.to_owned())
}

/// Immediately known failures and independently retiring workers of a removal.
#[derive(Default)]
struct OutputFailures {
    failures: BTreeMap<String, String>,
    workers: BTreeMap<String, BTreeSet<u64>>,
}

impl OutputFailures {
    fn record<'a>(&mut self, outputs: impl IntoIterator<Item = &'a String>, error: &anyhow::Error) {
        for output in outputs {
            self.failures
                .entry(output.clone())
                .or_insert_with(|| bounded(error));
        }
    }

    fn merge(&mut self, other: Self) {
        for (output, reason) in other.failures {
            self.failures.entry(output).or_insert(reason);
        }
        for (output, requests) in other.workers {
            self.workers.entry(output).or_default().extend(requests);
        }
    }
}

/// Topology and reconcile steps also serve commands that consume their
/// aggregate error. Keep that error for those callers and address removal
/// failures to the affected outputs.
enum ExecutionFailures<'a> {
    Command(&'a mut Result<()>),
    Outputs(&'a mut OutputFailures),
}

impl ExecutionFailures<'_> {
    /// Keep the aggregate of a multi-output step intact for command callers.
    fn step(&mut self, execute: impl FnOnce(&mut ExecutionFailures<'_>)) {
        if matches!(self, Self::Outputs(_)) {
            execute(self);
        } else {
            let mut result = Ok(());
            execute(&mut ExecutionFailures::Command(&mut result));
            self.record(std::iter::empty::<&String>(), result);
        }
    }

    fn record<'a>(&mut self, outputs: impl IntoIterator<Item = &'a String>, step: Result<()>) {
        let Err(error) = step else { return };
        match self {
            Self::Command(result) => {
                let previous = std::mem::replace(*result, Ok(()));
                **result = crate::web::finish(previous, Err(error));
            }
            Self::Outputs(failures) => failures.record(outputs, &error),
        }
    }
}

fn stop_output_worker(worker: &mut Worker, failures: &mut OutputFailures) {
    worker.removal_requested = true;
    if let Err(error) = stop_worker(worker) {
        let output = &worker.output;
        let pid = worker.owned.id();
        failures.record(
            [output],
            &error.context(format!("stopping owned worker {pid} on {output}")),
        );
    } else {
        failures
            .workers
            .entry(worker.output.clone())
            .or_default()
            .insert(worker.ticket.request);
    }
}

fn stop_worker(worker: &mut Worker) -> Result<()> {
    let drained = apply_worker_events(worker, record_retirement);
    request_worker_stop(worker, drained)
}

fn request_worker_stop(worker: &mut Worker, drained: Result<()>) -> Result<()> {
    if worker.stop == WorkerStop::Escalated {
        return drained;
    }
    if matches!(
        worker.stop,
        WorkerStop::Parking { .. } | WorkerStop::Parked(_)
    ) {
        // A stop overrides a park: a late receipt is ignored.
        worker.stop = WorkerStop::NotRequested;
    }
    if worker.superseded() && worker.exit.is_some() {
        // The successor still needs a cleanup outcome, even after reap.
        if worker.stage != Stage::CleanupUnconfirmed {
            worker.stage = Stage::Retiring;
        }
        return drained;
    }
    let stop_by = worker
        .deadline
        .filter(|_| worker.superseded())
        .unwrap_or_else(|| Instant::now() + WORKER_STOP_GRACE);
    worker.arm_stop_bound(stop_by);
    if worker.stage == Stage::CleanupUnconfirmed {
        worker.stop_error = worker
            .owned
            .request_stop()
            .err()
            .map(|error| bounded(&error));
        return drained;
    }
    if worker.retirement_confirmed() {
        worker.stage = Stage::Retiring;
        if !worker.superseded() {
            worker.deadline = None;
        }
        return drained;
    }
    worker.stage = Stage::Retiring;
    if !worker.superseded() {
        worker.deadline = Some(stop_by);
    }
    let signal = worker.owned.request_stop();
    // A worker whose channel was already seen closed (by this stop's drain or
    // an earlier read) left on its own while it should have run: the failed
    // write is its output's fault.
    let command = if worker.closed {
        worker.command("stop")
    } else {
        worker.stop_command_until(Instant::now() + Duration::from_secs(5))
    };
    let result = crate::web::finish(crate::web::finish(drained, signal), command);
    worker.stop_error = result.as_ref().err().map(bounded);
    result
}

#[cfg(test)]
#[path = "../tests/manager/runtime.rs"]
mod tests;

#[cfg(test)]
#[test]
fn incomplete_v3_store_is_refused_by_recovery_and_runtime() {
    let fixture = tests::Fixture::new();
    let empty = json!({"version": crate::config::CURRENT_VERSION, "assignments": []});
    let complete = json!({
        "version": crate::config::STORE_VERSION,
        "revision": 0,
        "confirmed": empty,
        "previous_confirmed": empty,
        "desired": empty,
        "enabled": [],
        "runtime_active": false,
        "failures": {},
    });
    recovery_state(&serde_json::to_vec(&complete).unwrap()).unwrap();

    for missing in ["previous_confirmed", "failures"] {
        let mut incomplete = complete.clone();
        incomplete.as_object_mut().unwrap().remove(missing);
        let bytes = serde_json::to_vec(&incomplete).unwrap();
        let recovery_error = recovery_state(&bytes).unwrap_err();

        let directory = fixture.root.join(missing);
        let store = Store::open(&directory).unwrap();
        assert!(matches!(
            store.replace(&bytes).unwrap(),
            Durability::Durable
        ));
        let runtime_error =
            Server::restore(store, &directory, crate::desktop_id::DesktopId::for_test(1))
                .err()
                .unwrap_or_else(|| panic!("runtime accepted Store without {missing}"));
        assert_eq!(runtime_error.to_string(), recovery_error.to_string());
    }
}

#[cfg(test)]
#[path = "../tests/manager/bootstrap.rs"]
mod bootstrap_tests;

#[cfg(test)]
#[path = "../tests/manager/media.rs"]
mod media_tests;

#[cfg(test)]
#[path = "../tests/manager/control_queue.rs"]
mod control_queue_tests;

#[cfg(test)]
#[path = "../tests/manager/control.rs"]
mod control_tests;

#[cfg(test)]
#[path = "../tests/manager/latency.rs"]
mod latency_tests;

#[cfg(test)]
mod pointer_event_tests {
    use super::{desktop_stacking, pointer_unavailable};
    use serde_json::json;

    #[test]
    fn desktop_stacking_event_reaches_diagnostics_bounded() {
        use wlr_platform::{DesktopManager, DesktopStacking, StackingRule};
        let event = crate::manager::desktop_stacking_event(DesktopStacking {
            manager: Some(DesktopManager::Xfdesktop),
            rule: StackingRule::AboveManager,
            held: true,
            budget_spent: false,
        });
        assert_eq!(
            serde_json::to_value(desktop_stacking(&event).expect("valid")).expect("json"),
            json!({"manager":"xfdesktop","rule":"above-manager","held":true,
                "warnings":["desktop-icons-hidden"]})
        );
        let event = crate::manager::desktop_stacking_event(DesktopStacking {
            manager: None,
            rule: StackingRule::Bottom,
            held: true,
            budget_spent: false,
        });
        assert_eq!(
            serde_json::to_value(desktop_stacking(&event).expect("valid")).expect("json"),
            json!({"manager":null,"rule":"bottom","held":true,"warnings":[]})
        );
        for invalid in [
            json!({"event":"desktop-stacking","manager":"future-manager","rule":"bottom","held":true,"warnings":[]}),
            json!({"event":"desktop-stacking","manager":null,"rule":"future-rule","held":true,"warnings":[]}),
            json!({"event":"desktop-stacking","manager":null,"rule":"bottom","held":true,"warnings":["future-warning"]}),
            json!({"event":"desktop-stacking","manager":1,"rule":"bottom","held":true,"warnings":[]}),
            json!({"event":"desktop-stacking","manager":null,"rule":null,"held":true,"warnings":[]}),
            json!({"event":"desktop-stacking","manager":null,"rule":"bottom","warnings":[]}),
            json!({"event":"desktop-stacking","manager":null,"rule":"bottom","held":true,"warnings":[1]}),
            json!({"event":"desktop-stacking","manager":null,"rule":"bottom","held":true}),
            json!({"event":"desktop-stacking","manager":null,"rule":"bottom","held":true,
                "warnings":["a","a","a","a","a","a","a","a","a"]}),
        ] {
            assert!(desktop_stacking(&invalid).is_err(), "{invalid}");
        }
    }

    /// Every platform variant maps to its protocol code, and the event
    /// carries it unchanged into status.
    #[test]
    fn desktop_stacking_maps_every_platform_variant_to_its_code() {
        use wlr_platform::{DesktopManager, DesktopStacking, StackingRule};
        let status = |manager, rule, held, budget_spent| {
            let stacking = DesktopStacking {
                manager,
                rule,
                held,
                budget_spent,
            };
            let mapped = serde_json::to_value(crate::manager::desktop_stacking_status(stacking))
                .expect("json");
            let event = crate::manager::desktop_stacking_event(stacking);
            assert_eq!(
                serde_json::to_value(desktop_stacking(&event).expect("valid")).expect("json"),
                mapped
            );
            mapped
        };
        for (manager, code) in [
            (Some(DesktopManager::NemoDesktop), json!("nemo-desktop")),
            (Some(DesktopManager::Xfdesktop), json!("xfdesktop")),
            (Some(DesktopManager::Caja), json!("caja")),
            (Some(DesktopManager::Plasma), json!("plasma")),
            (Some(DesktopManager::Unknown), json!("unknown")),
            (None, json!(null)),
        ] {
            assert_eq!(
                status(manager, StackingRule::Bottom, true, false)["manager"],
                code
            );
        }
        for (rule, code) in [
            (StackingRule::BelowManager, "below-manager"),
            (StackingRule::AboveManager, "above-manager"),
            (StackingRule::Bottom, "bottom"),
        ] {
            assert_eq!(status(None, rule, true, false)["rule"], code);
        }
        // Each warning variant: hidden icons, an unknown manager, spent budget.
        assert_eq!(
            status(
                Some(DesktopManager::Caja),
                StackingRule::AboveManager,
                false,
                true
            )["warnings"],
            json!(["desktop-icons-hidden", "stacking-not-held"])
        );
        assert_eq!(
            status(
                Some(DesktopManager::Unknown),
                StackingRule::AboveManager,
                true,
                false
            )["warnings"],
            json!(["unknown-desktop-manager"])
        );
    }

    #[test]
    fn pointer_input_event_carries_a_bounded_reason() {
        let event =
            json!({"event":"pointer-input","state":"unavailable","reason":"x11 click-through"});
        assert_eq!(
            pointer_unavailable(&event).expect("valid"),
            Some("x11 click-through".to_owned())
        );
        // Other events say nothing about the pointer.
        assert_eq!(
            pointer_unavailable(&json!({"event":"frame-interval","interval_ns":1})).expect("valid"),
            None
        );
        for invalid in [
            json!({"event":"pointer-input","state":"available","reason":"x"}),
            json!({"event":"pointer-input","state":"unavailable"}),
            json!({"event":"pointer-input","state":"unavailable","reason":""}),
            json!({"event":"pointer-input","state":"unavailable","reason":"x".repeat(65)}),
        ] {
            assert!(pointer_unavailable(&invalid).is_err(), "{invalid}");
        }
    }
}

#[cfg(test)]
mod endpoint_watch_tests {
    use super::*;

    fn watch() -> EndpointWatch {
        EndpointWatch {
            path: PathBuf::from("/state/manager.sock"),
            identity: (1, 10),
            notify: None,
            next: Instant::now(),
            reported: None,
        }
    }

    #[test]
    fn removal_and_replacement_are_reported_once_each() {
        let mut watch = watch();
        assert_eq!(watch.observe(Some((1, 10))), None);
        let removed = watch.observe(None).unwrap();
        assert!(removed.contains("was removed"), "{removed}");
        assert_eq!(watch.observe(None), None, "reported once");
        let replaced = watch.observe(Some((1, 11))).unwrap();
        assert!(replaced.contains("was replaced"), "{replaced}");
        assert_eq!(watch.observe(Some((1, 11))), None);
        let restored = watch.observe(Some((1, 10))).unwrap();
        assert!(restored.contains("restored"), "{restored}");
        assert_eq!(watch.observe(Some((1, 10))), None);
    }
}
