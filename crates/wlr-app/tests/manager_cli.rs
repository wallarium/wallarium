//! CPU-only controller checks. No wallpaper worker, GPU or compositor is launched.

use rustix::process::{self, Pid, Signal};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use wlr_control::protocol::RestartState;
use wlr_process::exit_watch::ExitWatch;

#[path = "support/memory_dir.rs"]
mod memory_dir;

static NEXT: AtomicU64 = AtomicU64::new(0);
/// Hang guard for controller startup/exit; waits end on the event itself.
const CHILD_DEADLINE: Duration = Duration::from_secs(60);

/// Waits for the listening socket to become readable before accepting a client.
fn wait_readable(fd: &impl rustix::fd::AsFd, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let timeout = rustix::event::Timespec::try_from(left).unwrap();
        let mut fds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(0) => return false,
            Ok(_) => return true,
            Err(rustix::io::Errno::INTR) => continue,
            Err(error) => panic!("poll: {error}"),
        }
    }
}

#[test]
fn pointer_cli_accepts_on_and_off_and_checks_other_values() {
    let fixture = Fixture::new();
    let path = fixture.root.join("project.json");
    fs::write(&path, br#"{"type":"video","file":"clip.mp4"}"#).unwrap();
    let video = fixture
        .isolate(&mut Command::new(env!("CARGO_BIN_EXE_wallarium")))
        .arg("inspect")
        .arg(&fixture.root)
        .arg("--json")
        .output()
        .unwrap();
    assert!(video.status.success(), "{video:?}");

    fs::write(&path, br#"{"type":"web","file":"index.html"}"#).unwrap();
    fs::write(fixture.root.join("index.html"), b"<!doctype html>").unwrap();
    let web_guard = if cfg!(target_os = "linux") {
        "web presentation requires explicit --web-helper PATH and --web-runtime DIR"
    } else {
        "there is no isolated browser runtime"
    };
    for (pointer, expected) in [
        ("on", web_guard),
        ("off", web_guard),
        ("invalid", "--pointer expects on or off"),
    ] {
        let output = fixture
            .isolate(&mut Command::new(env!("CARGO_BIN_EXE_wallarium")))
            .arg("preview")
            .arg(&fixture.root)
            .args(["--pointer", pointer])
            .output()
            .unwrap();
        assert!(!output.status.success(), "{pointer}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{pointer}: {output:?}"
        );
    }
}

struct Fixture {
    root: PathBuf,
    child: Option<Child>,
    /// Name of the Store directory. A new directory models losing runtime state.
    boot: &'static str,
    /// Extra `serve` arguments (`--settings`, `--intent-dir`).
    serve_args: Vec<std::ffi::OsString>,
    /// The environment of `serve` on top of the isolated one.
    serve_env: Vec<(&'static str, PathBuf)>,
}
impl Fixture {
    fn new() -> Self {
        let root = memory_dir::root().join(format!(
            "wlr-manager-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let settings = root.join("config.toml");
        Self {
            root,
            child: None,
            boot: "state",
            serve_args: vec!["--settings".into(), settings.into()],
            serve_env: Vec::new(),
        }
    }
    fn state(&self) -> PathBuf {
        self.root.join(self.boot)
    }
    /// `XDG_DATA_HOME` with an `install.json` naming a fixture bundle: user-owned
    /// 0700 executables (the manager admits paths, a worker checks the ELF).
    fn data_home(&self) -> PathBuf {
        let data = self.root.join("data");
        if data.exists() {
            return data;
        }
        let bin = self.root.join("bundle/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(self.root.join("bundle/cef"))
            .unwrap();
        for name in ["wlr-shader-worker", "wlr-script-worker", "wlr-cef-helper"] {
            let path = bin.join(name);
            fs::write(&path, b"\x7fELF fixture").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let install = data.join("wallarium");
        fs::create_dir_all(&install).unwrap();
        fs::write(
            install.join("install.json"),
            serde_json::to_vec(&serde_json::json!({"version":wlr_host_env::INSTALL_SCHEMA,
                "service_unit":null,
                "workers":{"shader":bin.join("wlr-shader-worker"),
                    "script":bin.join("wlr-script-worker"),
                    "cef_helper":bin.join("wlr-cef-helper")},
                "cef_runtime":self.root.join("bundle/cef")}))
            .unwrap(),
        )
        .unwrap();
        data
    }
    /// Private runtime directory: a test manager never publishes or reads the
    /// discovery link in the user's real runtime directory
    /// ([`wlr_control::discovery::RUNTIME_DIR_ENV`]: `$XDG_RUNTIME_DIR`, `$TMPDIR`
    /// on macOS; decision `manager/sigterm-sender-check`).
    fn runtime(&self) -> PathBuf {
        let runtime = self.root.join("runtime");
        if !runtime.exists() {
            fs::DirBuilder::new().mode(0o700).create(&runtime).unwrap();
        }
        runtime
    }
    /// Keeps the child off every live session resource: a private runtime
    /// directory (discovery link; `XDG_RUNTIME_DIR` and, on macOS, `TMPDIR`
    /// through [`wlr_control::discovery::RUNTIME_DIR_ENV`]), no niri IPC, no
    /// Wayland, no inherited control socket, and a system bus address that
    /// does not exist (no logind `LockedHint` watcher on the bus).
    fn isolate<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env("XDG_RUNTIME_DIR", self.runtime())
            .env(wlr_control::discovery::RUNTIME_DIR_ENV, self.runtime())
            // Never the user's install.json: a private one with this
            // fixture's bundle (decision `packaging/worker-paths-install-property`).
            .env("XDG_DATA_HOME", self.data_home())
            // Never the user's settings or wallpapers.
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("HOME", &self.root)
            .env(
                "DBUS_SYSTEM_BUS_ADDRESS",
                format!("unix:path={}", self.root.join("no-system-bus").display()),
            )
            // The media players of the user are not asked either.
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("NIRI_SOCKET")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("WLR_CONTROL_SOCKET")
            .env_remove("NOTIFY_SOCKET")
            .env_remove("MAINPID")
    }
    /// The controller's stderr goes to `serve.log` in the fixture root, shown
    /// when the controller ends during startup.
    fn serve(&mut self) {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("serve.log"))
            .unwrap();
        self.serve_with(None, Stdio::from(log));
    }
    /// Clears inherited `$MANAGERPID` and sets it when `manager_pid` is provided.
    /// On macOS `supervisor_pid` always uses the parent PID and ignores the
    /// override, so the override test runs only on Linux.
    fn serve_with(&mut self, manager_pid: Option<u32>, stderr: Stdio) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
        self.isolate(&mut command)
            .args(["manager", "serve", "--state-dir"])
            .arg(self.state())
            .args(&self.serve_args)
            .envs(self.serve_env.iter().map(|(name, value)| (name, value)))
            .env_remove("MANAGERPID")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr);
        if let Some(pid) = manager_pid {
            command.env("MANAGERPID", pid.to_string());
        }
        self.child = Some(command.spawn().unwrap());
        // Readiness is a completed read-only `status` request, i.e. the dispatch
        // loop runs; a bare connect only proves the socket exists. (With the
        // old single queue slot such a probe also made the next command fail
        // with EPIPE; the bounded ControlQueue removed that.) Startup ends on
        // readiness or controller exit; the bound is a hang guard, not a speed
        // expectation.
        let deadline = Instant::now() + CHILD_DEADLINE;
        loop {
            if self.state().join("manager.sock").exists()
                && self.command("status", &[]).status.success()
            {
                break;
            }
            assert!(
                self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                "controller ended during startup: {}",
                fs::read_to_string(self.root.join("serve.log")).unwrap_or_default()
            );
            assert!(Instant::now() < deadline, "controller startup deadline");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn command(&self, action: &str, extra: &[&Path]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
        self.isolate(&mut command)
            .args(["manager", action, "--state-dir"])
            .arg(self.state());
        if let Some(config) = extra.first() {
            command.arg("--config").arg(config);
        }
        command.output().unwrap()
    }
    /// `manager change` with `request` in a file.
    fn change(&self, request: &serde_json::Value) -> Output {
        self.command("change", &[&write_json(self, "change.json", request)])
    }
    /// [`Self::change`] that is accepted: the reply.
    #[track_caller]
    fn changed(&self, request: &serde_json::Value) -> serde_json::Value {
        let changed = self.change(request);
        assert!(changed.status.success(), "{changed:?}");
        let reply: serde_json::Value = serde_json::from_slice(&changed.stdout).unwrap();
        assert_eq!(reply["type"], "changed", "{reply}");
        reply
    }
    /// The service has seen `CPU-1` and `CPU-2`; what it remembers of them is in
    /// `intent/outputs.json`.
    fn know_monitors(&mut self) {
        let intent = self.root.join("intent");
        fs::DirBuilder::new().mode(0o700).create(&intent).unwrap();
        let seen = serde_json::json!({"version":2,"outputs":{"CPU-1":{},"CPU-2":{}}});
        let seen = write_json(self, "intent/outputs.json", &seen);
        fs::set_permissions(seen, fs::Permissions::from_mode(0o600)).unwrap();
        self.serve_args
            .extend(["--intent-dir".into(), intent.into()]);
    }
    fn status(&self) -> serde_json::Value {
        let output = self.command("status", &[]);
        assert!(output.status.success(), "{:?}", output);
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn stop_controller(&mut self) {
        let status = self.signal_controller().expect("controller running");
        assert!(
            status.success(),
            "controller cleanup status {status}: {}",
            fs::read_to_string(self.root.join("serve.log")).unwrap_or_default()
        );
    }
    /// SIGTERM from this test process; returns the controller's exit status.
    fn signal_controller(&mut self) -> Option<std::process::ExitStatus> {
        let child = self.child.as_ref()?;
        let watch = ExitWatch::new(child).unwrap();
        // We own this unreaped child, so its PID cannot be reused before the signal.
        process::kill_process(Pid::from_child(child), Signal::TERM).unwrap();
        Some(self.wait_for_controller_exit(watch))
    }
    fn wait_for_controller_exit(&mut self, mut watch: ExitWatch) -> std::process::ExitStatus {
        // `wait` reports EINTR as "not yet": wait again until the deadline.
        let deadline = Instant::now() + CHILD_DEADLINE;
        let mut exited = false;
        while !exited && Instant::now() < deadline {
            exited = watch
                .wait(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
        }
        if !exited {
            let mut child = self.child.take().unwrap();
            let _ = child.kill();
            let _ = child.wait();
            panic!("controller shutdown deadline");
        }
        self.child.take().unwrap().wait().unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// An application wallpaper is never run: the monitor says why it shows none.
#[test]
fn an_application_is_named_and_starts_no_worker() {
    let mut fixture = Fixture::new();
    fixture.know_monitors();
    fixture.serve();
    let project =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let project = project.canonicalize().unwrap();
    let failed = fixture.change(&serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":project}}]}));
    assert!(!failed.status.success(), "{failed:?}");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("application wallpapers execute external programs"),
        "{stderr}"
    );
    let status = fixture.status();
    let output = named(&status, "CPU-1");
    assert_eq!(output["absent"]["code"], "unsupported", "{status}");
    assert!(output["desired"].is_null(), "{status}");
    assert!(fs::read_dir(fixture.state()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("w-")
    }));
    fixture.stop_controller();
}

#[test]
fn a_second_serve_cannot_unlink_or_take_ownership_of_the_live_endpoint() {
    let mut fixture = Fixture::new();
    fixture.serve();
    let refused = fixture.command("serve", &[]);
    assert!(!refused.status.success());
    assert_eq!(fixture.status()["revision"], 0);
    fixture.stop_controller();
}

// The old parser accepted this option and reached the Store package marker.
#[test]
fn serve_refuses_removed_owned_recovery_option() {
    let fixture = Fixture::new();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.state())
        .unwrap();
    fs::write(fixture.state().join("package-transaction.json"), b"{}").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
    let refused = fixture
        .isolate(&mut command)
        .args(["manager", "serve", "--state-dir"])
        .arg(fixture.state())
        .args(["--owned-recovery", "delegated-v1"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("unknown manager option"), "{stderr}");
    assert!(!fixture.state().join("manager.sock").exists());
}

#[test]
fn controller_shutdown_does_not_depend_on_the_socket_path_remaining_present() {
    let mut fixture = Fixture::new();
    fixture.serve();
    // Complete dispatch after the startup probe, proving the signal guard is
    // installed. Make no further connections that could wake accept after stop.
    assert_eq!(fixture.status()["revision"], 0);
    fs::remove_file(fixture.state().join("manager.sock")).unwrap();
    fixture.stop_controller();
}

/// A Store of a manager that was killed while its wallpapers ran.
fn unclean_store(fixture: &Fixture) {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(fixture.state())
        .unwrap();
    let project =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let config = serde_json::json!({"version":11,"assignments":[
        {"output":"eDP-1","project":project}]});
    let state = serde_json::json!({"version":6,"revision":7,"confirmed":config,"desired":config,
        "previous_confirmed":{"version":11,"assignments":[]},
        "enabled":["eDP-1"],"runtime_active":true,"failures":{}});
    write_private(
        &fixture.state().join("manager.json"),
        &serde_json::to_vec(&state).unwrap(),
    );
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// The processes of a killed manager are gone: the next one starts, with no
/// word from the service manager and nothing asked of the user.
#[test]
fn a_start_after_a_killed_manager_needs_no_help() {
    let mut fixture = Fixture::new();
    unclean_store(&fixture);
    fixture.serve();
    let status = fixture.status();
    assert_eq!(status["previous_owner_unconfirmed"], false);
    assert_eq!(status["outputs"][0]["enabled"], true);
    // Killed again and again, it starts again and again.
    for _ in 0..2 {
        let mut child = fixture.child.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        fixture.serve();
        assert_eq!(fixture.status()["previous_owner_unconfirmed"], false);
    }
    fixture.stop_controller();
}

/// A display process of the killed manager still holds the screen. The
/// service runs, says what it waits for and answers a command with it. The
/// process leaves by itself, or it hangs and is killed; the wait ends with it.
#[cfg(target_os = "linux")]
#[test]
fn a_start_beside_a_living_display_process_lasts_until_its_end() {
    use std::os::unix::process::ExitStatusExt as _;
    for hangs in [false, true] {
        let mut fixture = Fixture::new();
        unclean_store(&fixture);
        let (input, lifeline) = std::io::pipe().unwrap();
        let mut display = Command::new("sh")
            .args(["-c", "read -r line", "manager", "worker", "--connect"])
            .arg(fixture.state().join("w-0011.sock"))
            .stdin(Stdio::from(input))
            .spawn()
            .unwrap();
        // Older than the service by the clock of the kernel, 10 ms a tick.
        std::thread::sleep(Duration::from_millis(50));
        fixture.serve();
        let status = fixture.status();
        assert_eq!(status["previous_owner_unconfirmed"], true);
        let recovery = &status["outputs"][0]["recovery"];
        assert_eq!(recovery["code"], "previous-manager-unconfirmed");
        let reason = recovery["message"].as_str().unwrap();
        assert!(reason.contains(&display.id().to_string()), "{reason}");
        let refused = fixture.command("start", &[]);
        assert!(!refused.status.success());
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(reason),
            "{refused:?}"
        );
        let mut lifeline = Some(lifeline);
        if !hangs {
            lifeline = None;
        }
        let end = display.wait().unwrap();
        drop(lifeline);
        assert_eq!(end.signal(), hangs.then_some(9), "{end}");
        let deadline = Instant::now() + CHILD_DEADLINE;
        while fixture.status()["previous_owner_unconfirmed"] != false {
            assert!(Instant::now() < deadline, "the wait did not end");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            fixture.status()["outputs"][0]["recovery"]["code"] != "previous-manager-unconfirmed"
        );
        fixture.stop_controller();
    }
}

/// No file of the state directory keeps the service from starting, whatever
/// is in it.
#[test]
fn a_damaged_state_file_is_set_aside_and_the_service_starts() {
    for (name, version) in [
        ("manager.json", r#"{"version":6}"#),
        ("outputs.json", r#"{"version":2,"outputs":3}"#),
        ("topology-refusals.json", r#"{"version":1,"refused":3}"#),
    ] {
        for bytes in ["", "{", "\0\0\0\0", version] {
            let mut fixture = Fixture::new();
            unclean_store(&fixture);
            let path = fixture.state().join(name);
            write_private(&path, bytes.as_bytes());
            fixture.serve();
            assert_eq!(
                fixture.status()["previous_owner_unconfirmed"],
                false,
                "{name}: {bytes:?}"
            );
            fixture.stop_controller();
        }
        // Lost altogether.
        let mut fixture = Fixture::new();
        unclean_store(&fixture);
        let _ = fs::remove_file(fixture.state().join(name));
        fixture.serve();
        fixture.stop_controller();
    }
}

#[test]
fn package_quiesce_waits_for_controller_exit_and_keeps_empty_store_absent() {
    let mut fixture = Fixture::new();
    fixture.serve();
    let output = fixture.command("quiesce", &[]);
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        response,
        serde_json::json!({"ok":true,"quiescent":true,"state_present":false,"from_revision":0,"revision":0})
    );
    let mut child = fixture.child.take().unwrap();
    assert!(
        child.try_wait().unwrap().unwrap().success(),
        "CLI success requires pinned controller exit"
    );
    assert!(!fixture.state().join("manager.json").exists());
    assert!(!fixture.state().join("manager.sock").exists());
}

/// Decision `manager/sigterm-sender-check`: a SIGTERM from a sibling process
/// still retires everything and exits with a failure that names the sender.
#[test]
fn foreign_sigterm_retires_and_exits_with_failure_naming_the_sender() {
    let mut fixture = Fixture::new();
    let log = fixture.root.join("serve.stderr");
    fixture.serve_with(None, Stdio::from(fs::File::create(&log).unwrap()));
    let controller = fixture.child.as_ref().unwrap();
    let watch = ExitWatch::new(controller).unwrap();
    // The fixture holds the unreaped controller while the sibling signals it.
    let mut sender = Command::new("/bin/kill")
        .args(["-TERM", &controller.id().to_string()])
        .spawn()
        .unwrap();
    let sender_pid = sender.id();
    assert!(sender.wait().unwrap().success());
    let status = fixture.wait_for_controller_exit(watch);
    let stderr = fs::read_to_string(&log).unwrap();
    assert!(!status.success(), "foreign stop must fail: {stderr}");
    assert!(stderr.contains(r#""source":"foreign""#), "{stderr}");
    assert!(
        stderr.contains(&format!(r#""sender_pid":{sender_pid}"#)),
        "{stderr}"
    );
    assert!(stderr.contains("not by its supervisor"), "{stderr}");
    assert!(
        !fixture.state().join("manager.sock").exists(),
        "cleanup still removes the endpoint"
    );
    assert!(
        fs::symlink_metadata(fixture.runtime().join("wallarium/manager.sock")).is_err(),
        "the private discovery link is removed"
    );
}

/// The supervisor's own SIGTERM (systemd stop after a refused quiesce) stays
/// an ordinary, successful stop and is logged as requested.
#[test]
fn supervisor_sigterm_is_a_requested_stop() {
    let mut fixture = Fixture::new();
    let log = fixture.root.join("serve.stderr");
    fixture.serve_with(None, Stdio::from(fs::File::create(&log).unwrap()));
    let status = fixture.signal_controller().unwrap();
    let stderr = fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{status}: {stderr}");
    assert!(stderr.contains(r#""source":"requested""#), "{stderr}");
}

/// An explicit `$MANAGERPID` makes a SIGTERM from the parent foreign.
#[cfg(target_os = "linux")]
#[test]
fn managerpid_names_the_supervisor_over_the_parent() {
    let mut fixture = Fixture::new();
    let log = fixture.root.join("serve.stderr");
    fixture.serve_with(Some(1), Stdio::from(fs::File::create(&log).unwrap()));
    let status = fixture.signal_controller().expect("controller running");
    let stderr = fs::read_to_string(&log).unwrap();
    assert!(!status.success(), "foreign stop must fail: {stderr}");
    assert!(stderr.contains(r#""source":"foreign""#), "{stderr}");
    let sender_pid = std::process::id();
    assert!(
        stderr.contains(&format!(r#""sender_pid":{sender_pid},"#)),
        "{stderr}"
    );
    assert!(stderr.contains("not by its supervisor"), "{stderr}");
}

/// A display process stopped before the manager's bootstrap reached it says
/// that it started nothing. In silence the manager could not tell that end
/// from a lost cleanup, and a stop of the service in that moment failed.
#[test]
fn a_worker_stopped_before_its_bootstrap_says_so() {
    use std::io::{BufRead, BufReader};

    let fixture = Fixture::new();
    let socket = fixture.root.join("worker.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut worker = fixture
        .isolate(&mut Command::new(env!("CARGO_BIN_EXE_wallarium")))
        .args(["manager", "worker", "--connect"])
        .arg(&socket)
        .args(["--token", "test", "--start", "launch"])
        .spawn()
        .unwrap();
    assert!(wait_readable(&listener, CHILD_DEADLINE), "no connection");
    let mut events = BufReader::new(listener.accept().unwrap().0);
    let mut hello = String::new();
    events.read_line(&mut hello).unwrap();
    assert!(hello.contains(r#""token":"test""#), "{hello}");

    let pid = Pid::from_raw(i32::try_from(worker.id()).unwrap()).unwrap();
    process::kill_process(pid, Signal::TERM).unwrap();
    let said: Vec<String> = events.lines().map(Result::unwrap).collect();
    assert!(worker.wait().unwrap().success());
    assert_eq!(said, [r#"{"event":"never-started"}"#]);
}

/// A test manager publishes its discovery link only inside its private
/// runtime directory, never in the user's real one.
#[test]
fn test_manager_publishes_discovery_only_in_its_private_runtime() {
    let mut fixture = Fixture::new();
    fixture.serve();
    let link = fixture.runtime().join("wallarium/manager.sock");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        fixture.state().join("manager.sock")
    );
    fixture.stop_controller();
}

/// Assigns two outputs, stops `CPU-1` through the control protocol and
/// restarts the controller orderly on the same state directory. Workers fail
/// on the fixture content (no compositor in the environment); only intent is
/// under test.
///
/// The assignments come from the settings file, so they survive the fixture
/// workers' failures.
fn stopped_output_across_orderly_restart(fixture: &mut Fixture) {
    serve_with_settings(fixture);
    // Stop only after both failed workers are retired: a stop meeting a dying
    // worker reports its broken socket (`internal`) although intent is saved.
    retired(fixture);
    // A failed, stopped wallpaper reports no power effect, not `running`.
    let status = fixture.status();
    assert!(
        status["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|output| output["power"].is_null()),
        "{status}"
    );
    protocol_stop(fixture, "CPU-1");
    fixture.stop_controller();
    fixture.serve();
    // The manager restores the saved intent itself (decision `manager/serve-starts-saved-intent`); its
    // workers fail on the fixture content like the first ones.
    retired(fixture);
}

#[test]
fn protocol_stop_survives_an_orderly_restart_in_the_store() {
    let mut fixture = Fixture::new();
    stopped_output_across_orderly_restart(&mut fixture);
    assert_enabled(&fixture, "CPU-1", false);
    assert_enabled(&fixture, "CPU-2", true);
    fixture.stop_controller();
}

/// The GUI's reproduction (decision `gui/stopped-state-not-persisted` of gui/service): a protocol stop
/// survives a manager restart. Since decision `manager/serve-starts-saved-intent` the manager restores
/// what it showed itself.
#[test]
fn restart_keeps_a_protocol_stop_until_a_choice() {
    let mut fixture = Fixture::new();
    stopped_output_across_orderly_restart(&mut fixture);
    assert_enabled(&fixture, "CPU-1", false);
    assert_enabled(&fixture, "CPU-2", true);
    // A choice of the same wallpaper enables everything it names.
    let reply = fixture.changed(&serde_json::json!({"monitors":[
        {"outputs":["CPU-1","CPU-2"],"set":{"wallpaper":project(&fixture)}}]}));
    for name in ["CPU-1", "CPU-2"] {
        assert_eq!(named(&reply["status"], name)["enabled"], true, "{reply}");
    }
    retired(&fixture);
    fixture.stop_controller();
}

/// A choice on a stopped output with a new setting enables that output.
/// Checked on the answer, the status snapshot taken when the change was
/// accepted: the fixture worker of CPU-1 then fails before its first frame.
/// The rollback is checked after the workers retire (decisions
/// `manager/rollback-before-first-frame` and `shared/output-owners`).
#[test]
fn a_failed_choice_on_a_stopped_output_leaves_it_stopped_and_the_other_alone() {
    let mut fixture = Fixture::new();
    stopped_output_across_orderly_restart(&mut fixture);
    let answer = fixture.changed(&serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":project(&fixture),"fps":24}}]}));
    let revision = answer["revision"].as_u64().expect("accepted revision");
    assert_eq!(answer["outputs"], serde_json::json!(["CPU-1"]), "{answer}");
    // The answer precedes the launch (docs/behavior/control.md, admission):
    // the output reports the launch it is owed, not a generation yet.
    let accepted = named(&answer["status"], "CPU-1");
    assert_eq!(accepted["enabled"], true, "{answer}");
    assert_eq!(
        accepted["transition"], "reconfiguring",
        "owed a launch: {answer}"
    );
    assert_eq!(accepted["desired"]["fps"], 24, "{answer}");
    assert_eq!(
        accepted.get("confirmed"),
        Some(&serde_json::Value::Null),
        "{answer}"
    );
    // CPU-1 was stopped. The rollback restores its assignment and its
    // disabled state under a later revision.
    retired(&fixture);
    let status = fixture.status();
    let rolled_back = named(&status, "CPU-1");
    assert_eq!(rolled_back["enabled"], false, "{status}");
    assert_eq!(rolled_back["desired"]["fps"], 30, "{status}");
    let rejected = &rolled_back["last_rejected"];
    assert_eq!(rejected["code"], "activation-failed", "{status}");
    assert_eq!(rejected["target"]["output"], "CPU-1", "{status}");
    assert!(
        rejected["revision"].as_u64().unwrap() > revision,
        "{status}"
    );
    let other = named(&status, "CPU-2");
    assert_eq!(other["enabled"], true, "{status}");
    assert_eq!(other["desired"]["fps"], 30, "{status}");
    assert!(other["last_rejected"].is_null(), "{status}");
    fixture.stop_controller();
}

/// The entry of the output `name` in a wire `status`.
#[track_caller]
fn named<'a>(status: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    let outputs = status["outputs"].as_array().unwrap();
    let output = outputs.iter().find(|output| output["name"] == name);
    output.unwrap_or_else(|| panic!("{name} missing in {status}"))
}

#[test]
fn restart_keeps_a_full_stop() {
    let mut fixture = Fixture::new();
    stopped_output_across_orderly_restart(&mut fixture);
    protocol_stop(&fixture, "CPU-2");
    fixture.stop_controller();
    fixture.serve();
    assert_enabled(&fixture, "CPU-1", false);
    assert_enabled(&fixture, "CPU-2", false);
    fixture.stop_controller();
}

/// Serves a settings file that shows the fixture's project on both outputs.
fn serve_with_settings(fixture: &mut Fixture) {
    fixture.know_monitors();
    let wallpaper = serde_json::json!(project(fixture));
    let text = format!(
        "[monitor.CPU-1]\nwallpaper = {wallpaper}\n\n[monitor.CPU-2]\nwallpaper = {wallpaper}\n"
    );
    fs::write(fixture.root.join("config.toml"), text).unwrap();
    fixture.serve();
}

#[test]
fn stop_survives_a_restart_and_a_reboot_and_start_survives_a_reboot() {
    let mut fixture = Fixture::new();
    serve_with_settings(&mut fixture);
    retired(&fixture);
    protocol_stop(&fixture, "CPU-1");
    // Same boot, manager restarted: it restores the stop by itself.
    fixture.stop_controller();
    fixture.serve();
    assert_enabled(&fixture, "CPU-1", false);
    assert_enabled(&fixture, "CPU-2", true);
    retired(&fixture);
    fixture.stop_controller();
    // A new boot: empty boot Store, the stop is remembered beside the seen outputs.
    fixture.boot = "state-boot-2";
    fixture.serve();
    assert_enabled(&fixture, "CPU-1", false);
    assert_enabled(&fixture, "CPU-2", true);
    retired(&fixture);
    let mut start = Command::new(env!("CARGO_BIN_EXE_wallarium"));
    let started = fixture
        .isolate(&mut start)
        .args(["manager", "start", "--output", "CPU-1", "--state-dir"])
        .arg(fixture.state())
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    retired(&fixture);
    fixture.stop_controller();
    fixture.boot = "state-boot-3";
    fixture.serve();
    assert_enabled(&fixture, "CPU-1", true);
    assert_enabled(&fixture, "CPU-2", true);
    retired(&fixture);
    fixture.stop_controller();
}

/// `manager stop --output NAME` on a controller whose workers are retired
/// (`retired`): nothing can race it.
fn protocol_stop(fixture: &Fixture, output: &str) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
    let stopped = fixture
        .isolate(&mut command)
        .args(["manager", "stop", "--output", output, "--state-dir"])
        .arg(fixture.state())
        .output()
        .unwrap();
    assert!(
        stopped.status.success(),
        "{stopped:?}: {:#?}",
        controller_state(fixture)
    );
}

/// The published snapshot includes all commands that have replied.
fn controller_state(fixture: &Fixture) -> wlr_control::protocol::Status {
    use wlr_control::{
        client::{Client, ClientOptions},
        protocol::{Reply, Request},
    };
    let client = Client::new(
        fixture.state().join("manager.sock"),
        ClientOptions::new("manager-cli-test"),
    );
    match client.request(Request::Status {}).unwrap() {
        Reply::Status(status) => status,
        other => panic!("expected status: {other:?}"),
    }
}

/// `output`'s saved intent, read after every earlier command took effect.
fn assert_enabled(fixture: &Fixture, output: &str, expected: bool) {
    let state = controller_state(fixture);
    let entry = state
        .outputs
        .iter()
        .find(|entry| entry.name == output)
        .unwrap_or_else(|| panic!("{output} missing in {state:?}"));
    assert_eq!(entry.enabled, expected, "{output}: {state:?}");
}

/// Waits for fixture workers to fail and retire, including deferred launches.
#[track_caller]
fn retired(fixture: &Fixture) {
    let deadline = Instant::now() + CHILD_DEADLINE;
    loop {
        let state = controller_state(fixture);
        let diagnostics = state
            .diagnostics
            .as_ref()
            .unwrap_or_else(|| panic!("fixture ownership diagnostics missing in {state:#?}"));
        let recovery = &diagnostics["owned_recovery"];
        let no_owners = diagnostics["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|output| {
                output["worker"].is_null()
                    && output["retiring_old"].is_null()
                    && output["controller_audio"].is_null()
            })
            && diagnostics["groups"].as_array().is_some_and(Vec::is_empty)
            && diagnostics["quarantine"]
                .as_array()
                .is_some_and(Vec::is_empty)
            && recovery["held_generations"] == 0;
        // An owed launch is visible as a transition even before it has a
        // worker or generation. A retry can also be waiting in backoff.
        let no_pending_launches = state
            .outputs
            .iter()
            .all(|output| output.transition.is_none())
            && !state.outputs.iter().any(|output| {
                let restart = output.process.as_ref().and_then(|p| p.restart.as_ref());
                restart.is_some_and(|restart| {
                    matches!(
                        restart.state,
                        RestartState::Retiring | RestartState::Waiting
                    )
                })
            });
        if no_owners && no_pending_launches {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "workers not retired or launches still pending; last status snapshot: {state:#?}"
        );
        // Only paces the polling; the answer comes from the state above.
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// `manager quiesce` (the unit's ExecStop through the launcher) over the control protocol
// with the manager pinned (decision `protocol/v1-quiesce-pinned-pidfd`).

/// A stand-in manager in its own process (so the CLI's pinned exit wait ends
/// when it exits), started by [`quiesce_peer`].
#[test]
fn quiesce_peer_process() {
    use wlr_control::{
        framing::{FrameReader, write_frame},
        protocol::{ClientFrame, Offer, Reply, Request, ServerFrame, ServerHello},
    };
    let Some(directory) = std::env::var_os("WLR_QUIESCE_PEER_DIRECTORY") else {
        return;
    };
    let socket = PathBuf::from(directory).join("manager.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    {
        let (stream, _) = listener.accept().unwrap();
        let mut peer = FrameReader::new(stream);
        assert!(matches!(peer.read().unwrap(), Some(ClientFrame::Hello(_))));
        write_frame(
            peer.get_mut(),
            &ServerFrame::Hello(ServerHello {
                contract: wlr_control::protocol::Contract::PROTOCOL,
                server: "quiesce-peer/1".into(),
                capabilities: Vec::new(),
            }),
        )
        .unwrap();
        let Some(ClientFrame::Request {
            id,
            request: Request::Quiesce {},
        }) = peer.read().unwrap()
        else {
            panic!("expected a v2 quiesce request");
        };
        let offer = Offer {
            token: 4,
            meaning: "quiesce-request".into(),
        };
        write_frame(peer.get_mut(), &ServerFrame::Offer { id, offer }).unwrap();
        assert!(matches!(
            peer.read().unwrap(),
            Some(ClientFrame::Accept { token: 4, .. })
        ));
        let reply = Reply::Quiesced {
            state_present: true,
            from_revision: 3,
            revision: 4,
        };
        write_frame(peer.get_mut(), &ServerFrame::Result { id, reply }).unwrap();
    }
    // Exits only after the result: the CLI must wait for this exit.
    std::thread::sleep(Duration::from_millis(100));
}

/// Runs `manager quiesce` against a [`quiesce_peer_process`].
/// returns the CLI output and whether the peer had exited when the CLI ended.
fn quiesce_peer() -> (Output, Option<std::process::ExitStatus>) {
    let fixture = Fixture::new();
    let state = fixture.state();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    let mut peer = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "quiesce_peer_process", "--nocapture"])
        .env("WLR_QUIESCE_PEER_DIRECTORY", &state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + CHILD_DEADLINE;
    while !state.join("manager.sock").exists() {
        assert!(peer.try_wait().unwrap().is_none(), "peer exited early");
        assert!(Instant::now() < deadline, "peer readiness deadline");
        std::thread::sleep(Duration::from_millis(5));
    }
    let output = fixture.command("quiesce", &[]);
    let exited = peer.try_wait().unwrap();
    if exited.is_none() {
        let _ = peer.kill();
        let _ = peer.wait();
    }
    (output, exited)
}

/// The launcher's `stop` runs `manager quiesce`: it sends a quiesce request to the manager, and succeeds only after that manager's process ended.
#[test]
fn cli_quiesce_succeeds_only_after_the_manager_exited() {
    let (output, exited) = quiesce_peer();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"ok":true,"quiescent":true,"state_present":true,
            "from_revision":3,"revision":4})
    );
    assert!(
        exited.is_some_and(|status| status.success()),
        "success requires the pinned peer's exit, and the peer saw only v2"
    );
}

#[test]
fn cli_quiesce_reports_an_incompatible_protocol_without_retry() {
    use std::{
        io::{ErrorKind, Write as _},
        os::unix::net::UnixListener,
        thread,
    };
    use wlr_control::{framing::FrameReader, protocol::ClientFrame};

    let fixture = Fixture::new();
    let state = fixture.state();
    fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
    let socket = state.join("manager.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let output = thread::scope(|scope| {
        let manager = scope.spawn(|| {
            assert!(
                wait_readable(&listener, CHILD_DEADLINE),
                "client never connected"
            );
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(CHILD_DEADLINE)).unwrap();
            let mut peer = FrameReader::new(stream);
            assert!(matches!(peer.read().unwrap(), Some(ClientFrame::Hello(_))));
            peer.get_mut()
                .write_all(b"{\"ok\":false,\"error\":\"unsupported manager command\"}\n")
                .unwrap();
            assert!(
                peer.read::<ClientFrame>().unwrap().is_none(),
                "client sent another frame after the incompatible hello"
            );
        });
        let output = fixture.command("quiesce", &[]);
        manager.join().unwrap();
        listener.set_nonblocking(true).unwrap();
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock),
            "client connected again after the incompatible hello"
        );
        output
    });
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("different control protocol version"),
        "{stderr}"
    );
    assert!(stderr.contains("Restart the service"), "{stderr}");
}

/// A real manager exits after the versioned CLI saves a clean Store and
/// issues a quiescence certificate for the next revision.
#[test]
fn quiesce_preserves_what_is_wanted_and_what_is_stopped() {
    let mut fixture = Fixture::new();
    serve_with_settings(&mut fixture);
    retired(&fixture);
    protocol_stop(&fixture, "CPU-1");
    protocol_stop(&fixture, "CPU-2");

    // Retirement races can change the number of earlier Store writes.
    let before = controller_state(&fixture).revision;
    let path = fixture.state().join("manager.json");
    let previous: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let saved =
        || ["config.toml", "intent/outputs.json"].map(|name| fs::read(fixture.root.join(name)));
    let kept = saved().map(Result::unwrap);
    let output = fixture.command("quiesce", &[]);
    assert!(output.status.success(), "{output:?}");
    let certificate: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();

    let mut child = fixture.child.take().unwrap();
    let deadline = Instant::now() + CHILD_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "manager exit deadline");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.success(), "manager exits 0 after quiesce");
    let store: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(certificate["quiescent"], true, "{certificate}");
    assert_eq!(certificate["state_present"], true);
    assert_eq!(certificate["from_revision"], before, "{certificate}");
    assert_eq!(certificate["revision"], before + 1, "{certificate}");
    assert_eq!(store["revision"], before + 1, "{store}");
    assert_eq!(store["runtime_active"], false, "{store}");
    assert_eq!(store["confirmed"], previous["confirmed"], "{store}");
    assert_eq!(saved().map(Result::unwrap), kept);

    // The next start wants the same and starts nothing.
    fixture.serve();
    let status = fixture.status();
    for name in ["CPU-1", "CPU-2"] {
        let output = named(&status, name);
        assert_eq!(output["enabled"], false, "{status}");
        let wanted = &output["desired"]["project"];
        assert_eq!(*wanted, serde_json::json!(project(&fixture)), "{status}");
    }
    fixture.stop_controller();
}

/// `manager ACTION --state-dir DIR ARGS…` against the fixture's manager.
fn cli(fixture: &Fixture, action: &str, args: &[&std::ffi::OsStr]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
    fixture
        .isolate(&mut command)
        .args(["manager", action, "--state-dir"])
        .arg(fixture.state())
        .args(args)
        .output()
        .unwrap()
}

/// A scene project the fixture's workers fail on (no GPU here).
fn project(fixture: &Fixture) -> PathBuf {
    let project = fixture.root.join("project");
    if !project.exists() {
        fs::create_dir(&project).unwrap();
        fs::write(
            project.join("project.json"),
            br#"{"type":"scene","file":"scene.json"}"#,
        )
        .unwrap();
    }
    project
}

fn write_json(fixture: &Fixture, name: &str, value: &serde_json::Value) -> PathBuf {
    let path = fixture.root.join(name);
    fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    path
}

/// Decision `protocol/v2-without-groups`: one `change` gives several outputs
/// their own values in one revision; a value that does not fit on one of them
/// refuses the whole command and changes nothing.
#[test]
fn cli_change_takes_several_monitors_or_none() {
    let mut fixture = Fixture::new();
    fixture.know_monitors();
    fixture.serve();
    let project = project(&fixture);
    let monitors = |first: serde_json::Value, second: serde_json::Value| {
        serde_json::json!({"monitors":[
            {"outputs":["CPU-1"],"set":{"wallpaper":project,"fps":first}},
            {"outputs":["CPU-2"],"set":{"wallpaper":project,"fps":second}}]})
    };
    // The answer: one revision with both outputs as asked.
    let answer = fixture.changed(&monitors(24.into(), "refresh/2".into()));
    let status = &answer["status"];
    assert_eq!(named(status, "CPU-1")["desired"]["fps"], 24, "{answer}");
    assert_eq!(named(status, "CPU-2")["desired"]["divisor"], 2, "{answer}");
    retired(&fixture);
    let before = fixture.status()["revision"].clone();
    let refused = fixture.change(&monitors(12.into(), 0.into()));
    assert!(!refused.status.success(), "{refused:?}");
    let error: serde_json::Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(error["code"], "change-refused", "{error}");
    assert_eq!(error["refused"][0]["key"], "monitor.CPU-2.fps", "{error}");
    assert_eq!(fixture.status()["revision"], before, "nothing was saved");
    fixture.stop_controller();
}

/// A chosen wallpaper that is not here fails the command by its name, also where
/// the previous one stays (docs/behavior/control.md, `change`).
#[test]
fn cli_change_names_a_wallpaper_that_is_not_here() {
    let mut fixture = Fixture::new();
    serve_with_settings(&mut fixture);
    let missing = fixture.change(&serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":"nowhere"}}]}));
    let reply: serde_json::Value = serde_json::from_slice(&missing.stdout).unwrap();
    let output = named(&reply["status"], "CPU-1");
    assert_eq!(output["absent"]["code"], "not-found", "{reply}");
    assert_eq!(missing.status.code(), Some(1), "{missing:?}");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(
        stderr.contains("CPU-1") && stderr.contains("nowhere"),
        "{stderr}"
    );
    retired(&fixture);
    fixture.stop_controller();
}

/// A preset finds its wallpaper by the Workshop number only. With a folder name in
/// its place it is refused by name, even if that folder is in the library, and the
/// monitor keeps what it had.
#[test]
fn cli_change_refuses_a_preset_that_names_its_wallpaper_by_folder() {
    let mut fixture = Fixture::new();
    fixture.know_monitors();
    let library = fixture.root.join("library");
    for (name, project) in [
        (
            "base",
            serde_json::json!({"type":"scene","file":"scene.json"}),
        ),
        ("look", serde_json::json!({"dependency":"base","preset":{}})),
    ] {
        fs::create_dir_all(library.join(name)).unwrap();
        write_json(&fixture, &format!("library/{name}/project.json"), &project);
    }
    let text = format!(
        "[library]\nfolders = [{}]\n\n[monitor.CPU-1]\nwallpaper = \"base\"\n",
        serde_json::json!(library)
    );
    fs::write(fixture.root.join("config.toml"), text).unwrap();
    fixture.serve();
    let refused = fixture.change(&serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":"look"}}]}));
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("look is a preset, and the wallpaper base it is made for"),
        "{stderr}"
    );
    let status = fixture.status();
    let output = named(&status, "CPU-1");
    assert_eq!(output["wallpaper"], "look", "{status}");
    assert_eq!(
        output["absent"],
        serde_json::json!({"code":"base-not-found","base":"base"}),
        "{status}"
    );
    let shown = &output["desired"];
    assert_eq!(
        shown["project"],
        serde_json::json!(library.join("base").canonicalize().unwrap()),
        "{status}"
    );
    assert!(shown["preset"].is_null(), "{status}");
    retired(&fixture);
    fixture.stop_controller();
}

/// `change` changes the settings it names and keeps the others; `null` is the
/// default again. A number out of range is refused and changes nothing.
#[test]
fn cli_change_changes_single_settings_and_keeps_the_rest() {
    let mut fixture = Fixture::new();
    fixture.serve();
    fixture.changed(&serde_json::json!({"power":{"on_battery":"pause"}}));
    let settings = fixture.status()["settings"].clone();
    assert_eq!(settings["power"]["battery"]["mode"], "pause", "{settings}");
    assert!(
        settings["shared_processes"].is_null(),
        "default on: {settings}"
    );
    fixture.changed(&serde_json::json!({
        "performance":{"share_identical":false,"keep_recent_for":"1 h"}}));
    for (count, accepted) in [(12, true), (33, false)] {
        let set = fixture.change(&serde_json::json!({"performance":{"keep_recent":count}}));
        assert_eq!(set.status.success(), accepted, "{set:?}");
    }
    let settings = fixture.status()["settings"].clone();
    assert_eq!(settings["shared_processes"], false, "{settings}");
    assert_eq!(
        settings["recent"],
        serde_json::json!({"keep":12,"for_s":3600}),
        "{settings}"
    );
    assert_eq!(
        settings["power"]["battery"]["mode"], "pause",
        "the other settings stay: {settings}"
    );
    fixture.changed(&serde_json::json!({"performance":{"share_identical":null}}));
    let settings = fixture.status()["settings"].clone();
    assert!(settings["shared_processes"].is_null(), "{settings}");
    assert_eq!(settings["recent"]["keep"], 12, "{settings}");
    fixture.stop_controller();
}

/// Forms the protocol does not have, or that would be ambiguous, are refused
/// by the CLI before anything is sent; nothing is saved. (That repeated
/// `--output` reaches the manager as one set is checked against a fake
/// manager in `manager_client`.)
#[test]
fn cli_refuses_malformed_forms_before_sending() {
    let mut fixture = Fixture::new();
    fixture.serve();
    let settings = write_json(&fixture, "settings.json", &serde_json::json!({}));
    let output: &std::ffi::OsStr = "--output".as_ref();
    let cases: [(&str, Vec<&std::ffi::OsStr>, &str); 4] = [
        (
            "stop",
            vec![output, "A".as_ref(), output, "A".as_ref()],
            "must not repeat",
        ),
        ("forget-output", vec![], "forget-output requires --output"),
        (
            "change",
            vec![output, "A".as_ref()],
            "--output is only valid with",
        ),
        (
            "stop",
            vec!["--config".as_ref(), settings.as_ref()],
            "--config is only valid with",
        ),
    ];
    for (action, args, message) in cases {
        let refused = cli(&fixture, action, &args);
        assert!(!refused.status.success(), "{action} {args:?}: {refused:?}");
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains(message),
            "{action} {args:?}: {refused:?}"
        );
    }
    assert_eq!(fixture.status()["revision"], 0, "nothing was sent");
    fixture.stop_controller();
}

/// The change comes from a file or from standard input and is looked at before
/// the service is asked.
#[test]
fn cli_change_reads_a_file_or_standard_input() {
    use std::io::Write as _;

    let mut fixture = Fixture::new();
    fixture.serve();
    let change = |from_file: bool, text: &str| {
        let mut command = typed(&fixture, &["change"]);
        if from_file {
            let path = fixture.root.join("change.json");
            fs::write(&path, text).unwrap();
            command.arg("--config").arg(path);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        if !from_file {
            input.write_all(text.as_bytes()).unwrap();
        }
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success(), "{text}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    for from_file in [false, true] {
        for (text, message) in [
            ("", "not JSON"),
            ("{}", "names no settings"),
            (r#"{"window":{"theme":"dark"}}"#, "unknown field `window`"),
            (
                r#"{"monitors":[{"set":{"fps":30}}]}"#,
                "missing field `outputs`",
            ),
        ] {
            let error = change(from_file, text);
            assert!(error.contains(message), "{text}: {error}");
        }
    }
    assert_eq!(fixture.status()["revision"], 0, "nothing was sent");
    fixture.stop_controller();
}

/// `wallarium manager ARGS…` as a user types it: no state directory, the
/// session's runtime directory in the environment.
fn typed(fixture: &Fixture, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
    fixture.isolate(&mut command).arg("manager").args(args);
    command
}

/// The failure of a command that reached no service: exit code 1, nothing on
/// stdout; returns stderr.
fn reaches_no_service(command: &mut Command) -> String {
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

/// `settings.recent.keep` from the manager a `status` command reaches.
fn reached_keep_recent(command: &mut Command) -> serde_json::Value {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    status["settings"]["recent"]["keep"].clone()
}

/// Every client command reaches the running service without being told where
/// it keeps its state: the manager's own answer, a result or a refusal, is on
/// stdout.
#[test]
fn every_client_command_finds_the_running_service() {
    let mut fixture = Fixture::new();
    fixture.serve();
    let change = serde_json::json!({"performance":{"keep_recent":4}});
    let change = write_json(&fixture, "change.json", &change)
        .into_os_string()
        .into_string()
        .unwrap();
    let commands: [&[&str]; 8] = [
        &["status"],
        &["start"],
        &["stop"],
        &["pause"],
        &["resume"],
        &["recover"],
        &["change", "--config", &change],
        &["forget-output", "--output", "CPU-9"],
    ];
    for args in commands {
        let output = typed(&fixture, args).output().unwrap();
        let answer: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{args:?}: {error}: {output:?}"));
        assert!(
            output.status.success() || answer["code"].is_string(),
            "{args:?}: {output:?}"
        );
    }
    fixture.stop_controller();
}

/// Nothing is installed as a service: the error says so with the guide, and
/// never advises a manager by hand, which would have no scenes, no web pages
/// and no memory. A broken installation file is named with its reason.
#[test]
fn without_a_known_service_the_error_says_why() {
    let fixture = Fixture::new();
    let install = fixture.data_home().join("wallarium/install.json");
    let not_installed = reaches_no_service(&mut typed(&fixture, &["status"]));
    assert!(
        !fixture.runtime().join("wallarium").exists(),
        "the command created nothing"
    );
    fs::write(&install, b"{\"version\":").unwrap();
    let broken = reaches_no_service(&mut typed(&fixture, &["status"]));
    for (stderr, said) in [
        (&not_installed, "docs/user/install.md"),
        (&broken, &*install.to_string_lossy()),
        (&broken, "not JSON"),
    ] {
        assert!(
            stderr.contains("the wallpaper service is not running") && stderr.contains(said),
            "{said}: {stderr}"
        );
        assert!(!stderr.contains("manager serve"), "{stderr}");
    }
}

/// After a crash that left the link, the advice is the installed service.
#[test]
fn an_installed_service_is_started_by_its_own_command() {
    let fixture = Fixture::new();
    let directory = fixture.runtime().join("wallarium");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    std::os::unix::fs::symlink(
        fixture.state().join("manager.sock"),
        directory.join("manager.sock"),
    )
    .unwrap();
    // The launcher's path is not one word to a shell unless quoted.
    let launcher = fixture.root.join("it's a launcher");
    fs::write(&launcher, "#!/bin/sh\nprintf '%s' \"$*\" > \"$0.ran\"\n").unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        fixture.data_home().join("wallarium/install.json"),
        serde_json::to_vec(&serde_json::json!({"version":wlr_host_env::INSTALL_SCHEMA,
            "service_unit":"wallpaper.service","launcher":launcher}))
        .unwrap(),
    )
    .unwrap();
    let stderr = reaches_no_service(&mut typed(&fixture, &["pause"]));
    let (_, start) = stderr
        .split_once("the wallpaper service is not running. Start it with: ")
        .unwrap_or_else(|| panic!("{stderr}"));
    let start = start.lines().next().unwrap();
    if cfg!(target_os = "macos") {
        // Never run here: it would address the user's own launchd.
        assert!(start.starts_with("launchctl bootstrap gui/"), "{start}");
        return;
    }
    let shell = Command::new("sh").args(["-c", start]).status().unwrap();
    assert!(shell.success(), "{start}");
    let ran = fs::read_to_string(fixture.root.join("it's a launcher.ran")).unwrap();
    assert_eq!(ran, "start", "{start}");
}

/// `--state-dir`, then `$WLR_CONTROL_SOCKET`, then the link. The first one set
/// decides: when nobody answers there, the error names it and no other
/// manager gets the command.
#[test]
fn the_first_configured_source_decides_and_is_named() {
    let mut first = Fixture::new();
    first.serve();
    // Another manager of the same session, with a state directory of its own.
    let mut second = Fixture::new();
    std::os::unix::fs::symlink(first.runtime(), second.root.join("runtime")).unwrap();
    second.serve();
    for (fixture, keep) in [(&first, 1), (&second, 2)] {
        fixture.changed(&serde_json::json!({"performance":{"keep_recent":keep}}));
    }
    let socket = second.state().join("manager.sock");
    let status = || typed(&second, &["status"]);

    // The link belongs to the first manager, also for the second's own user.
    assert_eq!(reached_keep_recent(&mut status()), 1);
    assert_eq!(
        reached_keep_recent(status().env("WLR_CONTROL_SOCKET", &socket)),
        2
    );
    assert_eq!(
        reached_keep_recent(
            status()
                .env("WLR_CONTROL_SOCKET", &socket)
                .arg("--state-dir")
                .arg(first.state())
        ),
        1
    );

    let nowhere = first.root.join("nowhere");
    let stderr = reaches_no_service(status().arg("--state-dir").arg(&nowhere));
    assert!(
        stderr.contains(&format!("--state-dir {}", nowhere.display())),
        "{stderr}"
    );
    let stderr = reaches_no_service(status().env("WLR_CONTROL_SOCKET", &nowhere));
    assert!(
        stderr.contains(&format!("$WLR_CONTROL_SOCKET ({})", nowhere.display())),
        "{stderr}"
    );

    // The first one leaves with its link. The second does not take the link
    // over, so the error must not deny that it runs.
    first.stop_controller();
    let stderr = reaches_no_service(&mut status());
    assert!(
        stderr.contains("If a service still runs with a state directory of its own")
            && stderr.contains("--state-dir"),
        "{stderr}"
    );
    assert_eq!(
        reached_keep_recent(status().arg("--state-dir").arg(second.state())),
        2
    );
    second.stop_controller();
}

/// The service's own commands never look for a manager: `quiesce` from a
/// shell must not stop whichever one the link names.
#[test]
fn serve_and_quiesce_require_their_state_directory() {
    let mut fixture = Fixture::new();
    fixture.serve();
    for action in ["serve", "quiesce"] {
        let stderr = reaches_no_service(&mut typed(&fixture, &[action]));
        assert!(
            stderr.contains(&format!("manager {action} requires --state-dir")),
            "{stderr}"
        );
    }
    assert_eq!(fixture.status()["revision"], 0);
    fixture.stop_controller();
}

/// `manager watch` says that no service runs and waits; it ends with its
/// reader although there is nothing to print.
#[test]
fn watch_reports_an_absent_service_and_ends_with_its_reader() {
    use std::io::BufRead as _;
    let runtime = tempfile::tempdir().unwrap();
    let mut watch = std::process::Command::new(env!("CARGO_BIN_EXE_wallarium"))
        .args(["manager", "watch", "--pictures"])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env_remove("WLR_CONTROL_SOCKET")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(watch.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let line: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        line,
        serde_json::json!({"type":"service","state":"stopped"})
    );
    drop(output);
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        if let Some(status) = watch.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= limit {
            watch.kill().unwrap();
            panic!("the command outlived its reader");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(status.success(), "{status}");
}

/// The desktop session of a service: a display that accepts clients and
/// answers nothing, and the socket on which systemd hears the service.
#[cfg(target_os = "linux")]
mod session {
    use super::*;
    use std::{
        os::unix::net::{UnixDatagram, UnixListener, UnixStream},
        sync::{Arc, Mutex, atomic::AtomicBool},
        thread::JoinHandle,
    };

    struct Session {
        clients: Arc<Mutex<Vec<UnixStream>>>,
        over: Arc<AtomicBool>,
        display: Option<JoinHandle<()>>,
        systemd: UnixDatagram,
    }

    impl Session {
        /// Begins one for the service of `fixture`.
        fn begin(fixture: &mut Fixture) -> Self {
            let socket = fixture.root.join("wayland-0");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let notify = fixture.root.join("notify");
            let systemd = UnixDatagram::bind(&notify).unwrap();
            fixture.serve_env = vec![("WAYLAND_DISPLAY", socket), ("NOTIFY_SOCKET", notify)];
            let clients = Arc::new(Mutex::new(Vec::new()));
            let over = Arc::new(AtomicBool::new(false));
            let (accepted, ended) = (Arc::clone(&clients), Arc::clone(&over));
            let display = std::thread::spawn(move || {
                while !ended.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((client, _)) => accepted.lock().unwrap().push(client),
                        Err(_) => std::thread::sleep(Duration::from_millis(2)),
                    }
                }
            });
            Self {
                clients,
                over,
                display: Some(display),
                systemd,
            }
        }

        /// The compositor crashes; its socket stays with the wrapper.
        fn crash(&self) {
            self.clients.lock().unwrap().clear();
        }

        fn end(&mut self) {
            self.over.store(true, Ordering::SeqCst);
            self.display.take().unwrap().join().unwrap();
            self.crash();
        }

        /// What the service has told systemd within `wait`.
        fn told(&self, wait: Duration) -> Option<String> {
            self.systemd.set_read_timeout(Some(wait)).unwrap();
            let mut message = [0; 64];
            let length = self.systemd.recv(&mut message).ok()?;
            Some(String::from_utf8_lossy(&message[..length]).into_owned())
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if self.display.is_some() {
                self.end();
            }
        }
    }

    impl Fixture {
        /// The service ends without being asked to.
        fn wait_until_it_leaves(&mut self) -> std::process::ExitStatus {
            let watch = ExitWatch::new(self.child.as_ref().unwrap()).unwrap();
            self.wait_for_controller_exit(watch)
        }

        fn saved(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.state().join("manager.json")).unwrap()).unwrap()
        }
    }

    #[test]
    fn the_service_leaves_with_its_session_and_says_so() {
        let mut fixture = Fixture::new();
        let mut session = Session::begin(&mut fixture);
        fixture.serve();
        assert_eq!(session.told(CHILD_DEADLINE).as_deref(), Some("READY=1"));
        session.crash();
        assert_eq!(session.told(Duration::from_millis(1500)), None);
        assert!(fixture.command("status", &[]).status.success(), "it stays");

        session.end();
        assert_eq!(session.told(CHILD_DEADLINE).as_deref(), Some("STOPPING=1"));
        let status = fixture.wait_until_it_leaves();
        assert!(status.success(), "{status}");
        assert!(!fixture.state().join("manager.sock").exists());

        // ExecStop comes too late: the Store answers.
        let stopped = fixture.command("quiesce", &[]);
        assert!(stopped.status.success(), "{stopped:?}");
        let certificate: serde_json::Value = serde_json::from_slice(&stopped.stdout).unwrap();
        assert_eq!(certificate["quiescent"], true);
    }

    /// Started again by systemd after a crash, when the session is over.
    #[test]
    fn a_service_started_after_its_session_leaves_at_once() {
        let mut fixture = Fixture::new();
        let mut session = Session::begin(&mut fixture);
        session.end();
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallarium"));
        let child = fixture
            .isolate(&mut command)
            .args(["manager", "serve", "--state-dir"])
            .arg(fixture.state())
            .envs(fixture.serve_env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        fixture.child = Some(child);
        // To systemd a service that ends before it was ready has failed.
        assert_eq!(session.told(CHILD_DEADLINE).as_deref(), Some("READY=1"));
        assert_eq!(session.told(CHILD_DEADLINE).as_deref(), Some("STOPPING=1"));
        let status = fixture.wait_until_it_leaves();
        assert!(status.success(), "{status}");
    }

    #[test]
    fn quiesce_without_a_manager_only_reads_its_store() {
        let mut fixture = Fixture::new();
        let absent = fixture.command("quiesce", &[]);
        assert!(absent.status.success(), "{absent:?}");
        assert!(!fixture.state().exists(), "nothing is created");

        fixture.serve();
        fixture.changed(&serde_json::json!({"input":{"mouse":false}}));
        fixture.stop_controller();
        let mut saved = fixture.saved();
        assert_eq!(saved["runtime_active"], false);
        assert!(fixture.command("quiesce", &[]).status.success());

        // The last manager did not prove its end.
        saved["runtime_active"] = true.into();
        let store = fixture.state().join("manager.json");
        let unclean = serde_json::to_vec(&saved).unwrap();
        fs::write(&store, &unclean).unwrap();
        let refused = fixture.command("quiesce", &[]);
        assert!(!refused.status.success(), "{refused:?}");

        // Another release: nothing can be said, and nothing is set aside.
        saved["version"] = 1.into();
        let foreign = serde_json::to_vec(&saved).unwrap();
        fs::write(&store, &foreign).unwrap();
        assert!(!fixture.command("quiesce", &[]).status.success());
        assert_eq!(fs::read(&store).unwrap(), foreign);
    }
}

/// A library with three videos and a settings file that shows the first one.
fn settings_file(fixture: &mut Fixture) -> PathBuf {
    let library = fixture.root.join("library");
    for name in ["aurora", "meadow", "canyon"] {
        let project = library.join(name);
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("project.json"),
            br#"{"type":"video","file":"clip.mp4"}"#,
        )
        .unwrap();
        fs::write(project.join("clip.mp4"), b"no video").unwrap();
    }
    let intent = fixture.root.join("intent");
    fs::DirBuilder::new().mode(0o700).create(&intent).unwrap();
    let seen = serde_json::json!({"version":2,"outputs":{"CPU-1":{},"CPU-2":{}}});
    let seen_path = write_json(fixture, "intent/outputs.json", &seen);
    fs::set_permissions(seen_path, fs::Permissions::from_mode(0o600)).unwrap();
    let path = fixture.root.join("config.toml");
    let text = format!(
        "# mine\n[library]\nfolders = [\"{}\"]\n\n[monitor.CPU-1]\nwallpaper = \"aurora\" # calm\n\n[monitor.CPU-2]\nwallpaper = \"meadow\"\n",
        library.display()
    );
    fs::write(&path, text).unwrap();
    fixture.serve_args = ["--intent-dir", "--settings"]
        .into_iter()
        .zip([&intent, &path])
        .flat_map(|(option, path)| [option.into(), path.into()])
        .collect();
    path
}

/// Waits until the service has wanted `wallpaper` on `CPU-1` and has nothing left
/// to write. There is no display here, so a wallpaper fails soon after its start
/// and the service goes back: then it is the rejected one.
fn wait_for_wallpaper(fixture: &Fixture, wallpaper: &str) {
    let deadline = Instant::now() + CHILD_DEADLINE;
    loop {
        let status = controller_state(fixture);
        let output = status.outputs.iter().find(|one| one.name == "CPU-1");
        let wanted = output.is_some_and(|output| {
            let desired = output.desired.as_ref().map(|one| one.project.as_path());
            let rejected = output.last_rejected.as_ref();
            let rejected = rejected.map(|one| Path::new(&one.project));
            desired
                .into_iter()
                .chain(rejected)
                .any(|project| project.ends_with(wallpaper))
        });
        let config = status.config.as_ref().unwrap();
        if wanted && config.state == (wlr_control::protocol::ConfigState::Saved {}) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "CPU-1 was never to show {wallpaper}: {status:?}\n{}",
            fs::read_to_string(fixture.root.join("serve.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_service_follows_the_settings_file_and_undoes_a_change_that_fails() {
    let mut fixture = Fixture::new();
    let path = settings_file(&mut fixture);
    let before = fs::read_to_string(&path).unwrap();
    fixture.serve();
    wait_for_wallpaper(&fixture, "aurora");

    // Everything a change names is accepted in one revision.
    let request = serde_json::json!({
        "monitors":[
            {"outputs":["CPU-1"],"set":{"wallpaper":"meadow","fps":25}},
            {"outputs":["CPU-2"],"set":{"wallpaper":"none"}}],
        "wallpapers":[{"wallpaper":"meadow","set":{"volume":30}}],
        "input":{"mouse":false}});
    let request = write_json(&fixture, "change.json", &request);
    let changed = fixture.command("change", &[&request]);
    assert!(changed.status.success(), "{changed:?}");
    let reply: serde_json::Value = serde_json::from_slice(&changed.stdout).unwrap();
    assert_eq!(reply["outputs"], serde_json::json!(["CPU-1"]), "{reply}");
    let status = &reply["status"];
    assert_eq!(status["revision"], reply["revision"], "{reply}");
    let outputs = &status["outputs"];
    let project = Path::new(outputs[0]["desired"]["project"].as_str().unwrap());
    assert!(project.ends_with("meadow"), "{reply}");
    assert_eq!(outputs[0]["desired"]["fps"], 25, "{reply}");
    assert!(outputs[1]["desired"].is_null(), "{reply}");
    assert_eq!(status["settings"]["pointer"], false, "{reply}");
    assert_eq!(status["wallpapers"][0]["audio"]["volume"], 30, "{reply}");
    assert_eq!(status["wallpapers"][0]["name"], "meadow", "{reply}");
    assert_eq!(outputs[0]["wallpaper"], "meadow", "{reply}");
    assert_eq!(status["config"]["state"]["state"], "waiting", "{reply}");

    // There is no display to show it on: all of it is undone, and the file was
    // never touched.
    wait_for_wallpaper(&fixture, "meadow");
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text, before);
    let deadline = Instant::now() + CHILD_DEADLINE;
    while controller_state(&fixture).settings.pointer == Some(false) {
        assert!(
            Instant::now() < deadline,
            "the change is not undone: {:?}\n{}",
            controller_state(&fixture),
            fs::read_to_string(fixture.root.join("serve.log")).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // What the person saves acts as well.
    fs::write(&path, text.replace("aurora", "canyon")).unwrap();
    wait_for_wallpaper(&fixture, "canyon");

    // A wallpaper that is not here is named, and the status says so.
    fs::write(&path, text.replace("\"aurora\"", "777")).unwrap();
    let deadline = Instant::now() + CHILD_DEADLINE;
    loop {
        let status = controller_state(&fixture);
        let output = &status.outputs[0];
        assert_eq!(output.name, "CPU-1");
        if let Some(absent) = &output.absent {
            let code = wlr_control::protocol::AbsentCode::NotFound;
            assert_eq!(absent.code, code, "{output:?}");
            assert_eq!(output.wallpaper.as_deref(), Some("777"), "{output:?}");
            assert_eq!(status.outputs[1].wallpaper.as_deref(), Some("meadow"));
            assert!(status.outputs[1].absent.is_none(), "{status:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{status:?}");
        std::thread::sleep(Duration::from_millis(10));
    }

    // A refusal names the key and changes nothing.
    let before = fs::read_to_string(&path).unwrap();
    let request = serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":"aurora","fps":0}}]});
    let request = write_json(&fixture, "change.json", &request);
    let refused = fixture.command("change", &[&request]);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains("fps"),
        "{refused:?}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    fixture.stop_controller();
}

/// A stop is no setting: the file stays as it is, a reboot and an edit of the file
/// leave the monitor stopped, and a choice of a wallpaper starts it.
#[test]
fn a_stopped_monitor_stays_stopped_until_a_wallpaper_is_chosen_for_it() {
    let mut fixture = Fixture::new();
    let path = settings_file(&mut fixture);
    let before = fs::read_to_string(&path).unwrap();
    // At once, as a script at the login does: the first answer already knows the file.
    fixture.serve();
    let stopped = fixture.command("stop", &[]);
    assert!(stopped.status.success(), "{stopped:?}");
    // The wallpapers were still coming up: their end is not what this is about.
    retired(&fixture);
    fixture.stop_controller();
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    // A new boot: nothing is left in the runtime directory.
    fixture.boot = "state-2";
    fixture.serve();
    let wanted = |fixture: &Fixture, fps: u32| {
        let deadline = Instant::now() + CHILD_DEADLINE;
        loop {
            let output = controller_state(fixture).outputs.remove(0);
            if output
                .desired
                .as_ref()
                .is_some_and(|one| one.fps == Some(fps))
            {
                return output;
            }
            assert!(Instant::now() < deadline, "{output:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let output = wanted(&fixture, 30);
    assert!(!output.enabled, "{output:?}");
    assert!(output.last_rejected.is_none(), "{output:?}");
    fs::write(&path, before.replace("# calm\n", "# calm\nfps = 24\n")).unwrap();
    let output = wanted(&fixture, 24);
    assert!(
        !output.enabled && output.last_rejected.is_none(),
        "{output:?}"
    );

    let request = serde_json::json!({"monitors":[
        {"outputs":["CPU-1"],"set":{"wallpaper":"canyon"}}]});
    let request = write_json(&fixture, "change.json", &request);
    let changed = fixture.command("change", &[&request]);
    assert!(changed.status.success(), "{changed:?}");
    let reply: serde_json::Value = serde_json::from_slice(&changed.stdout).unwrap();
    let output = &reply["status"]["outputs"][0];
    assert_eq!(output["enabled"], true, "{reply}");

    // The start fails without a display: the monitor is stopped again, with the
    // wallpaper of the file.
    let deadline = Instant::now() + CHILD_DEADLINE;
    loop {
        let output = controller_state(&fixture).outputs.remove(0);
        let project = output.desired.as_ref().map(|one| &one.project);
        if !output.enabled && project.is_some_and(|project| project.ends_with("aurora")) {
            let rejected = output.last_rejected.unwrap();
            assert!(rejected.project.ends_with("canyon"), "{rejected:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{output:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!fs::read_to_string(&path).unwrap().contains("canyon"));
    fixture.stop_controller();
}
