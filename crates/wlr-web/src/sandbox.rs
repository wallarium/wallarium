//! Linux browser isolation for rooted CEF sessions through a bubblewrap profile
//! and an owned resource scope.
//!
//! A scope is either a transient user-manager scope (`systemd-run --user
//! --scope`, "scoped") or an exclusive group beneath the current delegated
//! service ("contained", [`crate::cef_contained::Scope`] over
//! `wlr_process::cgroup`). Both run the same trusted bootstrap
//! (`wlr-cef-helper --caps-bootstrap`), which checks the kernel limits before
//! executing bubblewrap. Every host tool is a `TrustedExecutable` resolved once
//! by [`crate::cef_tools`]; nothing here consults `PATH`.
//!
//! A systemd scope exists only once `systemd-run` has started it, which happens
//! after the launch returns: its limits are rewritten only after
//! [`SystemdStart::finished`] (decision
//! `web/systemd-scope-limits-written-after-its-start`).

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::{Errno, FdFlags};

use crate::WebError;
use crate::cef_contained::Scope;
use crate::cef_scope_limits::{ScopeLimits, ViewCount};

/// Resource limits for a single CEF launch, named by where the browser composites:
/// `GpuComposited` for either hardware profile, `SoftwareComposited` for the CPU profile.
/// Its limits per number of views are in [`crate::cef_scope_limits`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScopeProfile {
    SoftwareComposited,
    GpuComposited,
}

impl ScopeProfile {
    const SOFTWARE_ARG: &str = "--wlr-scope-profile=software";
    const GPU_ARG: &str = "--wlr-scope-profile=gpu";

    pub(crate) fn bootstrap_arg(self) -> &'static str {
        match self {
            Self::SoftwareComposited => Self::SOFTWARE_ARG,
            Self::GpuComposited => Self::GPU_ARG,
        }
    }

    pub(crate) fn from_bootstrap_arg(arg: &str) -> Option<Self> {
        match arg {
            Self::SOFTWARE_ARG => Some(Self::SoftwareComposited),
            Self::GPU_ARG => Some(Self::GpuComposited),
            _ => None,
        }
    }
}

/// The isolation every sandbox starts from: all namespaces unshared, a cleared
/// environment, the host `/usr` read-only and private bounded `/tmp`, `/home`.
fn profile(tmp_size: &str) -> [&str; 29] {
    [
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--size",
        tmp_size,
        "--tmpfs",
        "/tmp",
        "--size",
        "16777216",
        "--tmpfs",
        "/home",
        "--dir",
        "/run",
        "--dir",
        "/etc",
    ]
}

/// Root entries that a merged-`/usr` host keeps only as links into `/usr`.
const MERGED_USR_ENTRIES: [&str; 4] = ["bin", "lib", "lib64", "sbin"];

/// One entry of the host root, read without following it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RootEntry {
    Absent,
    Symlink(std::path::PathBuf),
    /// A directory or any other non-link object.
    Other,
}

/// Why `/name` breaks the profile's merged-`/usr` assumption; `None` when it
/// is absent or a link into `/usr`.
pub(crate) fn merged_usr_violation(name: &str, entry: &RootEntry) -> Option<String> {
    use std::path::Component;
    match entry {
        RootEntry::Absent => None,
        RootEntry::Other => Some(format!(
            "/{name} is a directory or file, not a symlink into /usr"
        )),
        RootEntry::Symlink(target) => {
            let mut components = target.components().peekable();
            components.next_if_eq(&Component::RootDir);
            let into_usr = components.next() == Some(Component::Normal("usr".as_ref()))
                && components.peek().is_some()
                && components.all(|part| matches!(part, Component::Normal(_)));
            (!into_usr).then(|| format!("/{name} links to {}, not into /usr", target.display()))
        }
    }
}

/// The host root as an `O_PATH` directory descriptor, the base of
/// [`require_merged_usr`].
pub(crate) fn host_root() -> Result<std::os::fd::OwnedFd, WebError> {
    use rustix::fs::{Mode, OFlags};
    rustix::fs::open(
        "/",
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| {
        WebError::IsolationUnavailable(format!("host root unreadable for /usr check: {error}"))
    })
}

/// Refuses a host the profile cannot project: it binds only `/usr` and
/// recreates `/lib`, `/lib64` as links into it. Each entry is read by one
/// `readlinkat` beneath `root` (the host root, [`host_root`]), never followed,
/// so no check and use of the same name can disagree.
pub(crate) fn require_merged_usr(root: std::os::fd::BorrowedFd<'_>) -> Result<(), WebError> {
    use rustix::io::Errno;
    let mut violations = Vec::new();
    for name in MERGED_USR_ENTRIES {
        let entry = match rustix::fs::readlinkat(root, name, Vec::new()) {
            Ok(target) => RootEntry::Symlink(std::path::PathBuf::from(
                std::ffi::OsString::from_vec(target.into_bytes()),
            )),
            Err(Errno::NOENT) => RootEntry::Absent,
            Err(Errno::INVAL) => RootEntry::Other,
            Err(error) => {
                return Err(WebError::IsolationUnavailable(format!(
                    "host /{name} unreadable for /usr check: {error}"
                )));
            }
        };
        violations.extend(merged_usr_violation(name, &entry));
    }
    if violations.is_empty() {
        return Ok(());
    }
    Err(WebError::IsolationUnavailable(format!(
        "browser sandbox requires a merged /usr host (it projects only /usr): {}",
        violations.join("; ")
    )))
}

/// The sandbox `HOME`, a private tmpfs.
pub(crate) const HOME: (&str, &str) = ("HOME", "/home");
/// The sandbox `PATH`; only the projected host `/usr` exists.
pub(crate) const PATH: (&str, &str) = ("PATH", "/usr/bin");

/// A bubblewrap command with the base profile; the caller adds its mounts,
/// then [`seal`]s it.
pub(crate) fn bwrap(program: &Path, tmp_bytes: u64) -> Command {
    let mut command = Command::new(program);
    command.args(profile(&tmp_bytes.to_string()));
    command
}

/// Ends the mounts: remounts the root read-only, sets exactly `environment`
/// in order and starts in `/tmp`. The next argument is the sandboxed program.
pub(crate) fn seal(command: &mut Command, environment: &[(&str, &str)]) {
    command.args(["--remount-ro", "/"]);
    for (name, value) in environment {
        command.args(["--setenv", name, value]);
    }
    command.args(["--chdir", "/tmp"]);
}

/// Runs the sandboxed program under the in-sandbox coreutils `timeout`, which
/// kills it after `seconds` even while the host is idle.
pub(crate) fn deadline(command: &mut Command, timeout: &Path, seconds: f64) {
    command
        .arg(timeout)
        .arg("--signal=KILL")
        .arg(format!("{seconds}s"));
}

/// Capturing the owned File keeps this exact descriptor valid until Command::spawn.
/// Only the forked child's copy loses CLOEXEC; parent descriptor flags never change.
#[allow(
    unsafe_code,
    reason = "the sole child-after-fork OS boundary passes an owned root fd without reopening a mutable pathname"
)]
pub(crate) fn inherit_file(command: &mut Command, root: File) -> Result<(), WebError> {
    let flags = rustix::io::fcntl_getfd(&root).map_err(std::io::Error::from)?;
    // SAFETY: the closure owns root. std runs it in the forked child immediately
    // before exec; it performs only async-signal-safe fcntl(F_SETFD), with no allocation,
    // locks, formatting or user callbacks. No parent-global descriptor flags change.
    unsafe {
        command.pre_exec(move || {
            rustix::io::fcntl_setfd(&root, flags & !FdFlags::CLOEXEC).map_err(std::io::Error::from)
        });
    }
    Ok(())
}

/// A fresh owned scope name, also the contained group's directory name.
pub(crate) fn new_unit() -> Result<String, WebError> {
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("wlr-web-{suffix}.scope"))
}

/// A sandbox command wrapped in its owned resource scope.
pub(crate) struct Confined {
    pub(crate) command: Command,
    /// The scope name the bootstrap verifies its own membership against.
    pub(crate) unit: String,
    pub(crate) owner: OwnedScope,
}

/// The resource scope a launch owns and rewrites the limits of.
#[derive(Debug)]
pub(crate) enum OwnedScope {
    /// An exclusive group beneath the delegated service, created before the spawn.
    Contained(Scope),
    /// A transient user-manager scope that `systemd-run` starts after the spawn.
    Systemd(SystemdStart),
}

/// The bootstrap argument that names a systemd launch and carries the
/// descriptor of its start notice.
pub(crate) const SYSTEMD_SCOPE_ARG: &str = "--systemd-scope=";

/// How long a limits rewrite waits for `systemd-run` to finish starting the
/// scope; the same bound as the rewrite itself.
const SCOPE_START_LIMIT: Duration = Duration::from_millis(2500);

/// The launcher's end of a systemd scope's start notice: a pipe nothing writes
/// to, whose other end `systemd-run` and then the bootstrap inherit.
/// `systemd-run --scope` executes the bootstrap only once the scope's start
/// job completed, and the bootstrap closes the notice first; `systemd-run`
/// that fails to start the scope exits. End of file therefore means
/// `systemd-run` is done starting the scope: it exists, or the launch failed.
#[derive(Debug)]
pub(crate) struct SystemdStart {
    /// `None` once end of file was observed.
    notice: Option<File>,
    limit: Duration,
}
impl SystemdStart {
    /// Watches `notice`; [`Self::finished`] waits for it at most `limit`.
    pub(crate) fn new(notice: File, limit: Duration) -> Self {
        Self {
            notice: Some(notice),
            limit,
        }
    }
    /// Returns once `systemd-run` is done starting the scope, at once after
    /// the first time.
    ///
    /// # Errors
    /// `IsolationUnavailable` when it is not done within the limit; the notice
    /// is kept, so a later call waits again.
    pub(crate) fn finished(&mut self) -> Result<(), WebError> {
        let Some(notice) = &self.notice else {
            return Ok(());
        };
        let deadline = Instant::now() + self.limit;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = Timespec {
                tv_sec: i64::try_from(remaining.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: remaining.subsec_nanos().into(),
            };
            let mut watched = [PollFd::new(notice, PollFlags::IN)];
            match rustix::event::poll(&mut watched, Some(&timeout)) {
                // Nothing writes to the notice: any readiness is end of file.
                Ok(0) => {
                    return Err(WebError::IsolationUnavailable(
                        "browser scope start timed out".into(),
                    ));
                }
                Ok(_) => break,
                Err(Errno::INTR) => {}
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        }
        self.notice = None;
        Ok(())
    }
}

pub(crate) enum ScopeLocation<'a> {
    Systemd,
    Contained(Option<&'a str>),
}

/// Wraps a sealed bubblewrap command in an exclusive group beneath the
/// delegated service (optionally under a generation group) or a transient
/// user-manager scope whose runtime ends two seconds after `timeout`.
/// Descriptor handoffs must be registered on the returned command.
pub(crate) fn confine(
    tools: &crate::cef_tools::CefTools,
    helper: &Path,
    bwrap: Command,
    root: File,
    timeout: Option<Duration>,
    location: ScopeLocation<'_>,
    scope_profile: ScopeProfile,
) -> Result<Confined, WebError> {
    let unit = new_unit()?;
    let limits = scope_profile.limits(ViewCount::ONE);
    if let ScopeLocation::Contained(parent) = location {
        let scope = Scope::create(&unit, scope_profile, parent)?;
        let mut command = contained_command(helper, &bwrap, &unit, scope_profile, root)?;
        // Admission is the last child-side step registered by confine: after the
        // root handoff, before the session's later descriptor handoffs.
        scope.command(&mut command)?;
        return Ok(Confined {
            command,
            unit,
            owner: OwnedScope::Contained(scope),
        });
    }
    let (notice, notifier) = std::io::pipe()?;
    let notifier = File::from(OwnedFd::from(notifier));
    let mut command = Command::new(tools.systemd_run.path()?);
    command
        .args(["--user", "--scope", "--quiet", "--collect", "--unit"])
        .arg(&unit)
        .arg("-p")
        .arg(format!("MemoryMax={}", limits.memory_max))
        .args(["-p", "MemorySwapMax=0", "-p"])
        .arg(format!("TasksMax={}", limits.pids_max))
        .args([
            "-p",
            "OOMPolicy=stop",
            "-p",
            "TimeoutStopSec=2s",
            "-p",
            "KillMode=control-group",
        ])
        .arg("-p")
        .arg(timeout.map_or_else(
            || "RuntimeMaxSec=infinity".to_owned(),
            |duration| format!("RuntimeMaxSec={}s", duration.as_secs_f64() + 2.0),
        ));
    let bootstrap = bootstrap(
        helper,
        &bwrap,
        &unit,
        scope_profile,
        Some(notifier.as_raw_fd()),
    );
    command
        .arg(bootstrap.get_program())
        .args(bootstrap.get_args());
    user_bus(&mut command)?;
    inherit_file(&mut command, root)?;
    // The launcher's copy closes with the command, after the spawn.
    inherit_file(&mut command, notifier)?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(Confined {
        command,
        unit,
        owner: OwnedScope::Systemd(SystemdStart::new(
            File::from(OwnedFd::from(notice)),
            SCOPE_START_LIMIT,
        )),
    })
}

/// A contained launch before its group admission: the bootstrap with an empty
/// environment and the project root handed to the child only.
fn contained_command(
    helper: &Path,
    bwrap: &Command,
    unit: &str,
    scope_profile: ScopeProfile,
    root: File,
) -> Result<Command, WebError> {
    let mut command = bootstrap(helper, bwrap, unit, scope_profile, None);
    command.env_clear();
    inherit_file(&mut command, root)?;
    Ok(command)
}

/// The trusted bootstrap that verifies the scope, then executes `bwrap`; a
/// systemd launch passes the descriptor of its start notice.
fn bootstrap(
    helper: &Path,
    bwrap: &Command,
    unit: &str,
    scope_profile: ScopeProfile,
    systemd_notice: Option<std::os::fd::RawFd>,
) -> Command {
    let mut command = Command::new(helper);
    command
        .arg("--caps-bootstrap")
        .arg(unit)
        .arg(scope_profile.bootstrap_arg());
    if let Some(fd) = systemd_notice {
        command.arg(format!("{SYSTEMD_SCOPE_ARG}{fd}"));
    }
    command.arg(bwrap.get_program()).args(bwrap.get_args());
    command
}

/// The minimal environment of a user-manager client.
fn user_bus(command: &mut Command) -> Result<(), WebError> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| {
        WebError::IsolationUnavailable(
            "user manager XDG_RUNTIME_DIR unavailable for browser resource scope".into(),
        )
    })?;
    command
        .env_clear()
        .env("PATH", "/usr/bin")
        .env("LC_ALL", "C")
        .env("XDG_RUNTIME_DIR", runtime);
    if let Some(bus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        command.env("DBUS_SESSION_BUS_ADDRESS", bus);
    }
    Ok(())
}

/// Runs `systemctl --user <arguments>` and waits for it until `limit`; past
/// that it is killed and reaped. Returns its exit success, or `None` when it
/// was killed, and its stderr (at most 8 KiB) when `diagnose` asks for it.
fn systemctl_within(
    systemctl: &crate::cef_tools::ScopeTool,
    arguments: &[&str],
    limit: Duration,
    diagnose: bool,
) -> Result<Option<(bool, String)>, WebError> {
    let mut command = Command::new(systemctl.path()?);
    command
        .arg("--user")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if diagnose {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    user_bus(&mut command)?;
    let mut child = command.spawn()?;
    let until = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= until {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut diagnostic = String::new();
    if let Some(stderr) = child.stderr.take() {
        stderr.take(8192).read_to_string(&mut diagnostic)?;
    }
    Ok(Some((status.success(), diagnostic)))
}

/// Has the user manager drop a scope whose processes were killed, and resets its failed
/// state; an already absent unit counts as stopped.
pub(crate) fn stop_scope(
    systemctl: &crate::cef_tools::ScopeTool,
    unit: &str,
) -> Result<(), WebError> {
    match systemctl_within(
        systemctl,
        &["stop", unit],
        crate::cef_caps::LEAVING_LIMIT,
        true,
    )? {
        None => {
            return Err(WebError::IsolationUnavailable(
                "owned browser scope stop timed out".into(),
            ));
        }
        Some((false, diagnostic))
            if !diagnostic.contains("not loaded") && !diagnostic.contains("not found") =>
        {
            return Err(WebError::IsolationUnavailable(format!(
                "owned browser scope stop failed: {diagnostic}"
            )));
        }
        Some(_) => {}
    }
    // The unit is stopped; a failed state it keeps only lingers in the user
    // manager's list, so the reset is best effort within its bound.
    systemctl_within(
        systemctl,
        &["reset-failed", unit],
        Duration::from_secs(1),
        false,
    )?;
    Ok(())
}

/// Rewrites `MemoryMax` and `TasksMax` of the running user-manager scope `unit`
/// for this runtime only, within 2.5 seconds.
pub(crate) fn set_scope_limits(
    systemctl: &crate::cef_tools::ScopeTool,
    unit: &str,
    limits: ScopeLimits,
) -> Result<(), WebError> {
    let memory = format!("MemoryMax={}", limits.memory_max);
    let tasks = format!("TasksMax={}", limits.pids_max);
    match systemctl_within(
        systemctl,
        &["set-property", "--runtime", unit, &memory, &tasks],
        Duration::from_millis(2500),
        true,
    )? {
        Some((true, _)) => Ok(()),
        Some((false, diagnostic)) => Err(WebError::IsolationUnavailable(format!(
            "browser scope limits update failed: {diagnostic}"
        ))),
        None => Err(WebError::IsolationUnavailable(
            "browser scope limits update timed out".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child holding the write end of a start notice, its command dropped so
    /// this process keeps no copy: `/usr/bin/sh -c <script>` with `{fd}` in
    /// `script` replaced by the descriptor number, stdin piped and kept open.
    fn notice_holder(script: &str) -> (SystemdStart, std::process::Child) {
        let (notice, notifier) = std::io::pipe().unwrap();
        let notifier = File::from(OwnedFd::from(notifier));
        let mut command = Command::new("/usr/bin/sh");
        command
            .arg("-c")
            .arg(script.replace("{fd}", &notifier.as_raw_fd().to_string()))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        inherit_file(&mut command, notifier).unwrap();
        let child = command.spawn().unwrap();
        drop(command);
        (
            SystemdStart::new(File::from(OwnedFd::from(notice)), Duration::ZERO),
            child,
        )
    }

    /// While a living process holds the notice, the start is not finished and
    /// a wait ends at its limit, again on a second call.
    #[test]
    fn systemd_start_is_unfinished_while_the_notice_is_held() {
        let (mut start, mut child) = notice_holder("exec /usr/bin/cat");
        for _ in 0..2 {
            let error = start.finished().expect_err("the notice is still held");
            assert!(
                matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains("start timed out")),
                "{error:?}"
            );
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// The start finishes once the holder closes the notice, while the holder
    /// itself goes on, as the bootstrap does; later calls return at once.
    #[test]
    fn systemd_start_finishes_when_the_holder_closes_the_notice() {
        let (mut start, mut child) = notice_holder("exec {fd}>&-; exec /usr/bin/cat");
        start.limit = Duration::from_secs(30);
        start.finished().expect("the holder closed the notice");
        assert!(child.try_wait().unwrap().is_none(), "the holder goes on");
        start.limit = Duration::ZERO;
        start.finished().expect("finished stays finished");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// A scoped launch without a trusted `systemd-run` fails before spawning
    /// anything; the contained path never consults it.
    #[test]
    fn scoped_confine_without_systemd_run_is_isolation_unavailable() {
        let mut tools = crate::cef_tools::CefTools::unexecuted();
        tools.systemd_run =
            crate::cef_tools::ScopeTool::Unavailable("trusted systemd-run: absent".into());
        let root = File::open("/").expect("root fd");
        let error = confine(
            &tools,
            Path::new("/test/wlr-cef-helper"),
            bwrap(
                Path::new("/test/bwrap"),
                ScopeProfile::SoftwareComposited.tmp_bytes(),
            ),
            root,
            None,
            ScopeLocation::Systemd,
            ScopeProfile::SoftwareComposited,
        )
        .err()
        .expect("scoped path needs systemd-run");
        assert!(
            matches!(&error, WebError::IsolationUnavailable(reason) if reason.contains("systemd-run: absent")),
            "{error:?}"
        );
    }

    /// This development host is merged-/usr; the live probe must admit it.
    #[test]
    fn merged_usr_host_is_admitted() {
        use std::os::fd::AsFd;
        require_merged_usr(host_root().unwrap().as_fd()).expect("merged /usr host");
    }

    #[test]
    fn merged_usr_classification() {
        use std::path::PathBuf;
        let link = |target: &str| RootEntry::Symlink(PathBuf::from(target));
        // (entry name, host entry, violation expected)
        let table = [
            ("lib", link("usr/lib"), false),
            ("lib64", link("usr/lib"), false),
            ("lib64", link("usr/lib64"), false),
            ("sbin", link("usr/bin"), false),
            ("bin", link("/usr/bin"), false),
            ("lib64", RootEntry::Absent, false),
            ("lib", RootEntry::Other, true),
            ("bin", link("usr"), true),
            ("lib", link("opt/lib"), true),
            ("lib", link("/lib32"), true),
            ("lib", link("usr/../lib"), true),
            ("lib", link("./usr/lib"), true),
            ("lib", link("../usr/lib"), true),
            ("lib", link(""), true),
        ];
        for (name, entry, violates) in table {
            let violation = merged_usr_violation(name, &entry);
            assert_eq!(
                violation.is_some(),
                violates,
                "/{name} {entry:?}: {violation:?}"
            );
            if let Some(text) = violation {
                assert!(
                    text.contains(&format!("/{name}")),
                    "names the entry: {text}"
                );
            }
        }
    }
    #[test]
    fn scope_name_is_owned_unique_and_valid_for_systemd() {
        let first = new_unit().expect("owned scope name");
        let second = new_unit().expect("second owned scope");
        assert_ne!(first, second);
        assert!(first.starts_with("wlr-web-") && first.ends_with(".scope"));
    }
    #[test]
    fn root_inheritance_does_not_modify_parent_descriptor_flags() {
        let root = File::open("/").expect("trusted root fd");
        let fd = root.as_raw_fd();
        let mut command = Command::new("/usr/bin/true");
        inherit_file(&mut command, root).expect("register child-only fcntl");
        command.status().expect("owned child");
        // The command closure retains root in the parent, so /proc gives a safe way
        // to duplicate that still-valid descriptor without borrowing an arbitrary fd.
        let duplicate =
            File::open(format!("/proc/self/fd/{fd}")).expect("parent descriptor retained");
        assert!(
            rustix::io::fcntl_getfd(&duplicate)
                .expect("duplicate flags")
                .contains(FdFlags::CLOEXEC)
        );
        // Inspect the original descriptor via the owned root captured by Command is
        // covered by the kernel fdinfo close-on-exec flag, without creating a raw borrow.
        let info =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}")).expect("original fdinfo");
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .expect("kernel flags");
        let flags = u32::from_str_radix(flags, 8).expect("octal flags");
        assert_ne!(flags & 0o2000000, 0, "parent original fd stays CLOEXEC");
    }

    /// The contained launch before `admit_on_exec`: literal program and argv,
    /// and, executed with a fixture helper, an empty environment and the root
    /// descriptor inherited by the child. No cgroup is touched.
    #[test]
    fn contained_command_is_the_bootstrap_with_empty_environment_and_root_handoff() {
        let directory = std::env::temp_dir().join(format!(
            "wlr-web-contained-command-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir(&directory).expect("fixture directory");
        let root = File::open(&directory).expect("fixture project root");
        let fd = root.as_raw_fd();
        let helper = directory.join("wlr-cef-helper");
        // Reports what the bootstrap would receive: argv, environment and the
        // target of the inherited root descriptor.
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf 'arg=%s\\n' \"$@\"\n/usr/bin/env | /usr/bin/sort | /usr/bin/sed 's/^/env=/'\nprintf 'root=%s\\n' \"$(/usr/bin/readlink /proc/self/fd/{fd})\"\n"
            ),
        )
        .expect("fixture helper");
        std::fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .expect("executable fixture helper");
        let mut bwrap = bwrap(
            Path::new("/test/bwrap"),
            ScopeProfile::GpuComposited.tmp_bytes(),
        );
        bwrap.args(["--ro-bind-fd", &fd.to_string(), "/assets"]);
        seal(&mut bwrap, &[HOME, PATH]);
        bwrap.args(["/usr/test/sh", "-c", "exec /app/wlr-cef-helper", "wlr-cef"]);
        let unit = "wlr-web-0123456789abcdef0123456789abcdef.scope";
        let mut command =
            contained_command(&helper, &bwrap, unit, ScopeProfile::GpuComposited, root)
                .expect("contained command");

        let mut argv = vec![
            command
                .get_program()
                .to_str()
                .expect("UTF-8 program")
                .to_owned(),
        ];
        argv.extend(
            command
                .get_args()
                .map(|a| a.to_str().expect("UTF-8 argument").to_owned()),
        );
        let fd = fd.to_string();
        let mut expected = vec![
            helper.to_str().expect("UTF-8 fixture path"),
            "--caps-bootstrap",
            unit,
            "--wlr-scope-profile=gpu",
            "/test/bwrap",
        ];
        expected.extend(profile("8321499136"));
        expected.extend([
            "--ro-bind-fd",
            &fd,
            "/assets",
            "--remount-ro",
            "/",
            "--setenv",
            "HOME",
            "/home",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--chdir",
            "/tmp",
            "/usr/test/sh",
            "-c",
            "exec /app/wlr-cef-helper",
            "wlr-cef",
        ]);
        assert_eq!(argv, expected);
        assert_eq!(command.get_envs().count(), 0, "no variable is added");

        // The shell itself exports only its own bookkeeping variables; the
        // contained command must add nothing on top of a cleared environment.
        let baseline = Command::new("/bin/sh")
            .args([
                "-c",
                "/usr/bin/env | /usr/bin/sort | /usr/bin/sed 's/^/env=/'",
            ])
            .env_clear()
            .output()
            .expect("baseline shell");
        let output = command.output().expect("fixture helper");
        let _ = std::fs::remove_dir_all(&directory);
        assert!(output.status.success(), "{output:?}");
        let report = String::from_utf8(output.stdout).expect("UTF-8 report");
        let lines: Vec<&str> = report.lines().collect();
        let arguments: Vec<&str> = lines
            .iter()
            .filter_map(|l| l.strip_prefix("arg="))
            .collect();
        assert_eq!(arguments, expected[1..]);
        let environment: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|l| l.starts_with("env="))
            .collect();
        let baseline = String::from_utf8(baseline.stdout).expect("UTF-8 baseline");
        let baseline: Vec<&str> = baseline.lines().collect();
        assert_eq!(environment, baseline, "host environment is not inherited");
        assert!(
            lines.contains(&format!("root={}", directory.display()).as_str()),
            "root descriptor inherited: {report}"
        );
    }
}
