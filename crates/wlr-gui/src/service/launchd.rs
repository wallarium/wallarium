//! macOS: the manager's LaunchAgent, driven with `launchctl` in the user's
//! `gui/<uid>` domain (decision `platform/macos-launchd-service`).
//!
//! The label is `service_unit` of `install.json` (admitted by the reader as a
//! launchd label); the property list is `~/Library/LaunchAgents/<label>.plist`,
//! where launchd itself loads user agents at login, so the record needs no
//! second field.
//!
//! - Query — `launchctl print gui/<uid>/<label>`, its text parsed by
//!   [`JobInfo::parse`]; "could not find service" means not loaded, which reads
//!   as inactive (as systemd says of an unknown unit).
//! - Start — `bootstrap gui/<uid> <plist>` when the job is not loaded, then
//!   `kickstart gui/<uid>/<label>` (no `-k`: a running manager is left alone).
//! - Stop — `bootout gui/<uid>/<label>`: launchd sends `SIGTERM`, waits the
//!   job's exit timeout, then `SIGKILL`, and unloads the job. A plain
//!   `launchctl kill SIGTERM` would be undone by `KeepAlive` (launchd
//!   restarts a job that exits while it is loaded); after `bootout` nothing
//!   restarts the manager until Start or the next login. A job already not
//!   loaded counts as stopped.
//!
//! Everything here is plain std, so it is built and tested on Linux with a
//! stand-in `launchctl`. **[not verified on a Mac]:** the `print` format, exit
//! code 113 for an unknown service, that `kickstart` without `-k` succeeds on
//! a running job, and that `bootout` returns after the job has exited.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use wlr_host_env::{InstallCandidates, ServiceNaming};

use super::{
    Action, LAUNCHCTL_SETTING, Outcome, ServiceCapability, ServiceError, UnitState,
    common::{self, Finished, Found},
};
use crate::tr;

/// Exit status of `launchctl` for a service the domain does not have
/// (`Could not find service … in domain`). **[not verified on a Mac]**
const EXIT_NO_SUCH_SERVICE: i32 = 113;

/// The capability of this process: its installation files, the trusted
/// `launchctl`, the real user and `HOME`.
pub(super) fn capability() -> Found<Launchd> {
    capability_at(
        &InstallCandidates::from_env(),
        || {
            wlr_host_env::TrustedExecutable::resolve(
                "launchctl",
                LAUNCHCTL_SETTING,
                wlr_host_env::Visibility::Host,
            )
            .map(|exe| exe.path().to_owned())
            .map_err(|error| error.to_string())
        },
        rustix::process::getuid().as_raw(),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )
}

/// [`capability`] for explicit installation files, `launchctl` resolver, user
/// and home directory.
fn capability_at(
    candidates: &InstallCandidates,
    launchctl: impl FnOnce() -> Result<PathBuf, String>,
    uid: u32,
    home: Option<&Path>,
) -> Found<Launchd> {
    let (label, install) = common::installed_unit(candidates)?;
    let launchctl = launchctl().map_err(|reason| {
        ServiceCapability::unavailable(tr!("launchctl unavailable: {}", reason))
    })?;
    let backend =
        Launchd::new(launchctl, label, uid, home).map_err(ServiceCapability::unavailable)?;
    Ok((backend, install))
}

/// The resolved `launchctl`, the job and where its property list is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Launchd {
    launchctl: PathBuf,
    label: String,
    /// `gui/<uid>`.
    domain: String,
    /// `gui/<uid>/<label>`.
    target: String,
    /// `<home>/Library/LaunchAgents/<label>.plist`, UTF-8 for the argument.
    plist: String,
}

impl Launchd {
    /// The job `label` of user `uid`, its property list under `home`.
    ///
    /// # Errors
    /// The reason text: `label` is not a launchd label (checked again here,
    /// since it becomes a file name), or `home` is missing, relative or not UTF-8.
    fn new(
        launchctl: PathBuf,
        label: String,
        uid: u32,
        home: Option<&Path>,
    ) -> Result<Self, String> {
        if !ServiceNaming::LaunchdLabel.admits(&label) {
            return Err(tr!(
                "{} is not a launchd label — the service cannot be driven",
                label
            ));
        }
        let home = home
            .filter(|home| home.is_absolute())
            .and_then(Path::to_str)
            .ok_or_else(|| {
                tr!(
                    "no home directory (HOME is unset, not absolute or not UTF-8) — the LaunchAgent {} cannot be found",
                    label
                )
            })?;
        Ok(Self {
            plist: format!(
                "{}/Library/LaunchAgents/{label}.plist",
                home.trim_end_matches('/')
            ),
            domain: format!("gui/{uid}"),
            target: format!("gui/{uid}/{label}"),
            launchctl,
            label,
        })
    }

    /// The job label.
    pub(super) fn unit(&self) -> &str {
        &self.label
    }

    /// The `launchctl` calls of `action`, all within `timeout`.
    pub(super) fn run(&self, action: Action, timeout: Duration) -> Result<Outcome, ServiceError> {
        let call = Call {
            deadline: Instant::now() + timeout,
            timeout,
        };
        match action {
            Action::Query => Ok(Outcome::State(match self.print(call)? {
                Some(job) => job.state(),
                None => UnitState::Inactive,
            })),
            Action::Start => {
                if self.print(call)?.is_none() {
                    let loaded = self.tool(call, "bootstrap", &[&self.domain, &self.plist])?;
                    // A failed bootstrap may only mean someone loaded it meanwhile.
                    if !loaded.status.success() && self.print(call)?.is_none() {
                        return Err(loaded.failure("bootstrap", &self.label));
                    }
                }
                let kicked = self.tool(call, "kickstart", &[&self.target])?;
                if kicked.status.success() {
                    Ok(Outcome::Done)
                } else {
                    Err(kicked.failure("kickstart", &self.label))
                }
            }
            Action::Stop => {
                let removed = self.tool(call, "bootout", &[&self.target])?;
                // Not loaded at all is stopped too, whatever bootout said about it.
                if removed.status.success() || self.print(call)?.is_none() {
                    Ok(Outcome::Done)
                } else {
                    Err(removed.failure("bootout", &self.label))
                }
            }
        }
    }

    /// `launchctl print` of the job: `None` when the domain has no such job.
    fn print(&self, call: Call) -> Result<Option<JobInfo>, ServiceError> {
        let printed = self.tool(call, "print", &[&self.target])?;
        if printed.status.success() {
            Ok(Some(JobInfo::parse(&printed.stdout)))
        } else if no_such_service(&printed) {
            Ok(None)
        } else {
            Err(printed.failure("print", &self.label))
        }
    }

    fn tool(
        &self,
        call: Call,
        verb: &'static str,
        args: &[&str],
    ) -> Result<Finished, ServiceError> {
        let mut argv = vec![verb];
        argv.extend_from_slice(args);
        common::run_tool(&self.launchctl, &argv, verb, call.deadline, call.timeout)
    }
}

/// The deadline shared by every call of one action, and the action's timeout
/// for the error.
#[derive(Clone, Copy)]
struct Call {
    deadline: Instant,
    timeout: Duration,
}

/// Whether a failed `launchctl` call says the domain has no such service.
fn no_such_service(finished: &Finished) -> bool {
    finished.status.code() == Some(EXIT_NO_SUCH_SERVICE)
        || [&finished.stderr, &finished.stdout]
            .iter()
            .any(|text| text.contains("Could not find service"))
}

/// The fields of `launchctl print gui/<uid>/<label>` the state is read from.
///
/// The text is a brace-nested listing; only the job's own `key = value`
/// lines (depth 1) count, never those inside nested blocks such as
/// `arguments`, `environment` or `endpoints`. **[format to be checked on a Mac]**
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct JobInfo {
    /// `state`: `running`, `not running`, `spawn scheduled`, …; `None` when absent.
    state: Option<String>,
    /// `pid` while running.
    pid: Option<u32>,
    /// `last exit code`: `None` for `(never exited)` or when absent.
    last_exit_code: Option<i64>,
    /// `last terminating signal` was printed: the job last ended by a signal.
    signaled: bool,
}

impl JobInfo {
    fn parse(text: &str) -> Self {
        let mut job = Self::default();
        let mut depth = 0_usize;
        for line in text.lines().map(str::trim) {
            if line.starts_with('}') {
                depth = depth.saturating_sub(1);
                continue;
            }
            let opens = line.ends_with('{');
            if depth == 1
                && !opens
                && let Some((key, value)) = line.split_once(" = ")
            {
                let value = value.trim();
                match key.trim() {
                    "state" => job.state = Some(value.to_owned()),
                    "pid" => job.pid = value.parse().ok(),
                    "last exit code" => job.last_exit_code = leading_integer(value),
                    "last terminating signal" => job.signaled = true,
                    _ => {}
                }
            }
            if opens {
                depth += 1;
            }
        }
        job
    }

    /// The state in the words of [`UnitState`].
    fn state(&self) -> UnitState {
        let failed = self.signaled || self.last_exit_code.is_some_and(|code| code != 0);
        match self.state.as_deref() {
            Some("running") => UnitState::Active,
            // Respawn pending (KeepAlive after an exit, throttled) or starting.
            Some("spawn scheduled" | "spawning") => UnitState::Activating,
            Some("not running" | "exited" | "waiting") if failed => UnitState::Failed,
            Some("not running" | "exited" | "waiting") => UnitState::Inactive,
            Some(other) => UnitState::Other(other.to_owned()),
            None => UnitState::Other("no state in launchctl print".to_owned()),
        }
    }
}

/// `78` of `78: EX_CONFIG`, `-9` of `-9`; `None` for `(never exited)`.
fn leading_integer(value: &str) -> Option<i64> {
    let end = value
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && c == '-')))
        .map_or(value.len(), |(i, _)| i);
    value[..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    /// Shape of `launchctl print` for a running agent (macOS 13–15, from the
    /// documentation and known output; **to be checked on a Mac**).
    const RUNNING: &str = "\
gui/501/local.wallarium.manager = {
\tactive count = 1
\tpath = /Users/u/Library/LaunchAgents/local.wallarium.manager.plist
\ttype = LaunchAgent
\tstate = running

\tprogram = /Applications/Wallarium.app/Contents/MacOS/wallarium
\targuments = {
\t\t/Applications/Wallarium.app/Contents/MacOS/wallarium
\t\tmanager
\t\tserve
\t}

\tinherited environment = {
\t\tSSH_AUTH_SOCK => /private/tmp/com.apple.launchd.x/Listeners
\t}

\tdomain = gui/501 [100005]
\tminimum runtime = 10
\texit timeout = 5
\truns = 1
\tpid = 4242
\timmediate reason = speculative
\tforks = 0
\texecs = 1
\tlast exit code = (never exited)

\tspawn type = interactive (4)
\tendpoints = {
\t\t\"local.wallarium.manager\" = {
\t\t\tstate = active
\t\t\tpid = 1
\t\t}
\t}
\tproperties = keepalive | runatload | inferred program
}
";

    fn job(state: &str, tail: &str) -> String {
        format!("gui/501/x = {{\n\ttype = LaunchAgent\n\tstate = {state}\n{tail}}}\n")
    }

    #[test]
    fn a_running_job_is_active_with_its_pid_and_nested_blocks_are_ignored() {
        let info = JobInfo::parse(RUNNING);
        assert_eq!(
            info.state.as_deref(),
            Some("running"),
            "not the endpoint's state"
        );
        assert_eq!(info.pid, Some(4242), "not the endpoint's pid");
        assert_eq!(info.last_exit_code, None, "(never exited)");
        assert!(!info.signaled);
        assert_eq!(info.state(), UnitState::Active);
    }

    #[test]
    fn a_stopped_job_is_inactive_or_failed_by_how_it_last_ended() {
        for (text, want) in [
            (
                job("not running", "\tlast exit code = 0\n"),
                UnitState::Inactive,
            ),
            (
                job("not running", "\tlast exit code = (never exited)\n"),
                UnitState::Inactive,
            ),
            (job("not running", ""), UnitState::Inactive),
            (
                job("not running", "\tlast exit code = 78: EX_CONFIG\n"),
                UnitState::Failed,
            ),
            (
                job("not running", "\tlast exit code = 1\n"),
                UnitState::Failed,
            ),
            (
                job(
                    "not running",
                    "\tlast exit code = 0\n\tlast terminating signal = Killed: 9\n",
                ),
                UnitState::Failed,
            ),
            (
                job("spawn scheduled", "\tlast exit code = 1\n"),
                UnitState::Activating,
            ),
            (job("exited", "\tlast exit code = 0\n"), UnitState::Inactive),
            (job("napping", ""), UnitState::Other("napping".into())),
        ] {
            assert_eq!(JobInfo::parse(&text).state(), want, "{text}");
        }
        assert_eq!(
            JobInfo::parse("garbage").state(),
            UnitState::Other("no state in launchctl print".into())
        );
        assert_eq!(leading_integer("78: EX_CONFIG"), Some(78));
        assert_eq!(leading_integer("-9"), Some(-9));
        assert_eq!(leading_integer("(never exited)"), None);
    }

    /// A stand-in `launchctl` with a loaded/unloaded job kept as a marker file:
    /// `print` answers [`RUNNING`] or "could not find service" (113),
    /// `bootstrap` loads, `bootout` unloads; `extra` runs first.
    fn mock(dir: &TempDir, extra: &str) -> (Launchd, PathBuf) {
        let marker = dir.path().join("loaded");
        let printed = dir.path().join("print.txt");
        std::fs::write(&printed, RUNNING).expect("write print text");
        let body = format!(
            "{extra}\ncase \"$1\" in\n\
             print) if [ -e '{m}' ]; then cat '{p}'; else echo 'Bad request.' >&2; \
             echo 'Could not find service \"local.wallarium.manager\" in domain for user gui: 501' >&2; \
             exit 113; fi ;;\n\
             bootstrap) : > '{m}' ;;\n\
             bootout) if [ -e '{m}' ]; then rm '{m}'; else echo 'Boot-out failed: 3: No such process' >&2; exit 3; fi ;;\n\
             kickstart) [ -e '{m}' ] || exit 113 ;;\n\
             *) exit 64 ;;\n\
             esac",
            m = marker.display(),
            p = printed.display(),
        );
        let (script, log) = common::mock_tool(dir.path(), "launchctl", &body);
        let launchd = Launchd::new(
            script,
            "local.wallarium.manager".into(),
            501,
            Some(Path::new("/Users/u")),
        )
        .expect("valid job");
        (launchd, log)
    }

    fn calls(log: &Path) -> String {
        std::fs::read_to_string(log).unwrap_or_default()
    }

    const PLIST: &str = "/Users/u/Library/LaunchAgents/local.wallarium.manager.plist";

    #[test]
    fn start_loads_an_unloaded_agent_then_kicks_it() {
        let dir = TempDir::new();
        let (launchd, log) = mock(&dir, "");
        assert_eq!(
            launchd
                .run(Action::Query, Action::Query.timeout())
                .expect("query"),
            Outcome::State(UnitState::Inactive),
            "not loaded reads as inactive"
        );
        assert_eq!(
            launchd
                .run(Action::Start, Action::Start.timeout())
                .expect("start"),
            Outcome::Done
        );
        assert_eq!(
            calls(&log),
            format!(
                "print gui/501/local.wallarium.manager\n\
                 print gui/501/local.wallarium.manager\n\
                 bootstrap gui/501 {PLIST}\n\
                 kickstart gui/501/local.wallarium.manager\n"
            )
        );
        assert_eq!(
            launchd
                .run(Action::Query, Action::Query.timeout())
                .expect("query"),
            Outcome::State(UnitState::Active)
        );
    }

    #[test]
    fn start_of_a_loaded_agent_only_kicks_it_without_restarting() {
        let dir = TempDir::new();
        let (launchd, log) = mock(&dir, "");
        std::fs::write(dir.path().join("loaded"), "").expect("mark loaded");
        launchd
            .run(Action::Start, Action::Start.timeout())
            .expect("start");
        assert_eq!(
            calls(&log),
            "print gui/501/local.wallarium.manager\n\
             kickstart gui/501/local.wallarium.manager\n",
            "no bootstrap, no -k"
        );
    }

    #[test]
    fn stop_boots_the_agent_out_and_an_unloaded_one_is_already_stopped() {
        let dir = TempDir::new();
        let (launchd, log) = mock(&dir, "");
        std::fs::write(dir.path().join("loaded"), "").expect("mark loaded");
        assert_eq!(
            launchd
                .run(Action::Stop, Action::Stop.timeout())
                .expect("stop"),
            Outcome::Done
        );
        assert_eq!(calls(&log), "bootout gui/501/local.wallarium.manager\n");
        // Again: bootout fails (no such process), print confirms it is not loaded.
        assert_eq!(
            launchd
                .run(Action::Stop, Action::Stop.timeout())
                .expect("stop again"),
            Outcome::Done
        );
        assert!(calls(&log).ends_with(
            "bootout gui/501/local.wallarium.manager\nprint gui/501/local.wallarium.manager\n"
        ));
    }

    #[test]
    fn failures_carry_launchctl_text_and_unknown_print_errors_are_errors() {
        let dir = TempDir::new();
        // A disabled job: bootstrap refuses, print still finds nothing.
        let (launchd, _) = mock(
            &dir,
            "if [ \"$1\" = bootstrap ]; then echo 'Bootstrap failed: 5: Input/output error' >&2; exit 5; fi",
        );
        let error = launchd
            .run(Action::Start, Action::Start.timeout())
            .expect_err("bootstrap fails")
            .to_string();
        assert!(
            error.contains("bootstrap local.wallarium.manager"),
            "{error}"
        );
        assert!(error.contains("Input/output error"), "{error}");
        assert!(error.contains("code 5"), "{error}");

        let dir = TempDir::new();
        let (launchd, _) = mock(&dir, "echo 'Unrecognized target specifier.' >&2; exit 1");
        let error = launchd
            .run(Action::Query, Action::Query.timeout())
            .expect_err("print fails")
            .to_string();
        assert!(error.contains("print local.wallarium.manager"), "{error}");
        assert!(error.contains("Unrecognized target"), "{error}");
    }

    #[test]
    fn the_deadline_covers_the_whole_action() {
        let dir = TempDir::new();
        let (launchd, _) = mock(&dir, "exec sleep 30");
        let begun = Instant::now();
        let error = launchd
            .run(Action::Start, Duration::from_millis(300))
            .expect_err("times out");
        assert!(
            matches!(error, ServiceError::Timeout { verb: "print", .. }),
            "{error}"
        );
        assert!(begun.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_job_is_refused_without_a_label_or_an_absolute_home() {
        let launchctl = PathBuf::from("/bin/launchctl");
        let home = Some(Path::new("/Users/u"));
        for label in ["../x", "a/b", "-h", ""] {
            assert!(
                Launchd::new(launchctl.clone(), label.into(), 501, home).is_err(),
                "{label}"
            );
        }
        for home in [None, Some(Path::new("Users/u"))] {
            let reason =
                Launchd::new(launchctl.clone(), "a.b".into(), 501, home).expect_err("no home");
            assert!(reason.contains("HOME"), "{reason}");
        }
        let job = Launchd::new(launchctl, "a.b".into(), 501, home).expect("valid");
        assert_eq!(job.plist, "/Users/u/Library/LaunchAgents/a.b.plist");
        let slash = Launchd::new(
            "/bin/launchctl".into(),
            "a.b".into(),
            501,
            Some(Path::new("/Users/u/")),
        )
        .expect("valid");
        assert_eq!(slash.plist, job.plist, "a trailing slash of HOME");
        assert_eq!(job.target, "gui/501/a.b");
        assert_eq!(job.unit(), "a.b");
    }

    /// The installation file names the label; `launchctl` and `HOME` decide the rest.
    /// (On Linux the reader admits systemd names only; `wallarium.service` is
    /// both a unit and a label.)
    #[test]
    fn the_capability_takes_the_label_from_the_installation_file() {
        let dir = TempDir::new();
        let user = dir.path().join("install.json");
        std::fs::write(&user, r#"{"version":1,"service_unit":"wallarium.service"}"#)
            .expect("write install file");
        let candidates = InstallCandidates::new(Some(user.clone()), &dir.path().join("root"));
        let launchctl = || Ok(PathBuf::from("/bin/launchctl"));
        let (job, install) =
            capability_at(&candidates, launchctl, 501, Some(Path::new("/Users/u"))).expect("found");
        assert_eq!(job.unit(), "wallarium.service");
        assert_eq!(
            job.plist,
            "/Users/u/Library/LaunchAgents/wallarium.service.plist"
        );
        assert_eq!(install.path, user);

        let reason = |found: Found<Launchd>| match found {
            Err(ServiceCapability::Unavailable { reason, .. }) => reason,
            other => panic!("{other:?}"),
        };
        let untrusted = reason(capability_at(
            &candidates,
            || Err("not root-owned".into()),
            501,
            Some(Path::new("/Users/u")),
        ));
        assert!(
            untrusted.contains("launchctl unavailable: not root-owned"),
            "{untrusted}"
        );
        assert!(reason(capability_at(&candidates, launchctl, 501, None)).contains("HOME"));
    }
}
