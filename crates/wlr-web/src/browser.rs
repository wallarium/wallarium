use std::io::{Cursor, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rustix::fs::OFlags;
use serde_json::{Value, json};

use crate::{ProbeFrame, Viewport, WebAssets, WebError};

const MAX_MESSAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_MESSAGES: usize = 4096;
const MAX_SESSION_BYTES: usize = 128 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 1024 * 1024;
const PROBE_TMP_BYTES: u64 = 128 * 1024 * 1024;
const CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'none'; media-src 'none'; object-src 'none'; frame-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'; sandbox allow-scripts allow-same-origin";

/// An explicit installed Chromium executable and a total probe wall-clock budget.
#[derive(Clone, Debug)]
pub struct BrowserConfig {
    executable: PathBuf,
    timeout: Duration,
    tools: crate::cef_tools::SandboxTools,
}

impl BrowserConfig {
    /// Validates an explicit executable; never discovers or reuses a user's browser session.
    ///
    /// The executable's parent directory is mounted read-only as the browser runtime.
    /// Choose a dedicated browser runtime directory, not a directory with personal files.
    ///
    /// Resolves the trusted sandbox tools (bubblewrap, `timeout`, `sh`) once.
    ///
    /// # Errors
    /// Returns an error when the executable is missing or not a regular file, or
    /// a sandbox tool is unavailable or untrusted.
    pub fn new(executable: &Path) -> Result<Self, WebError> {
        let executable = executable.canonicalize()?;
        if !executable.is_file() || executable.file_name().is_none() {
            return Err(WebError::IsolationUnavailable(
                "explicit browser executable is not a file".into(),
            ));
        }
        Ok(Self {
            executable,
            timeout: Duration::from_secs(20),
            tools: crate::cef_tools::SandboxTools::resolve()?,
        })
    }

    /// Sets the total wall-clock lifetime, including startup and all probe operations.
    ///
    /// # Errors
    /// Returns an error unless the timeout is in the range 1 ms through 30 seconds.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self, WebError> {
        if timeout < Duration::from_millis(1) || timeout > Duration::from_secs(30) {
            return Err(WebError::Limit("probe timeout must be 1 ms..=30 seconds"));
        }
        self.timeout = timeout;
        Ok(self)
    }
}

/// The complete bubblewrap command of one probe; building it executes nothing.
fn sandbox_command(config: &BrowserConfig, runtime: &Path, executable: &Path) -> Command {
    let tools = &config.tools;
    let mut command = crate::sandbox::bwrap(&tools.bwrap, PROBE_TMP_BYTES);
    command.arg("--ro-bind").arg(runtime).arg("/browser");
    crate::sandbox::seal(&mut command, &[crate::sandbox::HOME, crate::sandbox::PATH]);
    crate::sandbox::deadline(&mut command, &tools.timeout, config.timeout.as_secs_f64());
    // sh only routes the fixed CDP fds. The executable is a positional argument,
    // never interpolated into shell source. No external browser flags are accepted.
    command
        .arg(&tools.sh)
        .args([
            "-c",
            "exec \"$1\" --headless --disable-gpu --no-first-run --no-default-browser-check --disable-background-networking --disable-component-update --disable-sync --disable-extensions --disable-breakpad --disable-crash-reporter --disable-dev-shm-usage --mute-audio --user-data-dir=/tmp/profile --remote-debugging-pipe about:blank 3<&0 4>&1 0</dev/null 1>/dev/null",
            "web-probe",
        ])
        .arg(executable)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A trusted first-party diagnostic using one isolated Chromium process tree with a private temporary profile and bounded CDP pipe.
///
/// Operations are synchronous and sequential. Run this diagnostic outside the render
/// loop. Any operation error stops and reaps the owned sandbox. No callbacks or reader
/// threads outlive it. Killing the PID-namespace supervisor terminates its children;
/// the kernel removes its private tmpfs profile when the sandbox exits. A coreutils
/// timeout supervisor enforces the deadline even while the caller is idle.
/// SIGKILL is followed by wait/reap; kernel scheduling gives no hard reap-time guarantee.
#[derive(Debug)]
pub struct WebProbe {
    child: Option<Child>,
    input: Option<ChildStdin>,
    output: ChildStdout,
    errors: ChildStderr,
    buffer: Vec<u8>,
    diagnostics: Vec<u8>,
    stderr_bytes: usize,
    message_count: usize,
    received_bytes: usize,
    next_id: u64,
    session: Option<String>,
    assets: WebAssets,
    viewport: Viewport,
    deadline: Instant,
    document_loaded: bool,
    started: Instant,
}

impl WebProbe {
    /// Loads a trusted first-party diagnostic fixture in a mandatory bubblewrap sandbox.
    ///
    /// Do not use this API for arbitrary untrusted wallpapers: aggregate process-tree
    /// memory and process-count limits are not implemented. Isolation and byte/time
    /// limits here do not provide a full hostile-browser resource budget.
    ///
    /// Host network, home, session sockets, and project paths are absent. Chromium's
    /// sandbox remains enabled. The synthetic HTTPS origin uses intercepted responses;
    /// no TLS connection is made. Capture time zero begins after document loading.
    ///
    /// # Errors
    /// Fails closed if namespaces/browser sandbox, protocol setup, or entry loading fails.
    pub fn launch(
        config: &BrowserConfig,
        assets: WebAssets,
        viewport: Viewport,
    ) -> Result<Self, WebError> {
        let runtime = config.executable.parent().ok_or_else(|| {
            WebError::IsolationUnavailable("browser has no runtime directory".into())
        })?;
        let executable =
            Path::new("/browser").join(config.executable.file_name().ok_or_else(|| {
                WebError::IsolationUnavailable("browser has no executable name".into())
            })?);
        let mut child = sandbox_command(config, runtime, &executable)
            .spawn()
            .map_err(|e| {
                WebError::IsolationUnavailable(format!("cannot start mandatory bubblewrap: {e}"))
            })?;
        // Piped handles are guaranteed by the Command configuration. On setup failure,
        // explicitly kill and wait before returning, rather than leaking a sandbox.
        let handles = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (Some(input), Some(output), Some(errors)) = handles else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(WebError::IsolationUnavailable(
                "missing owned CDP pipe".into(),
            ));
        };
        let mut probe = Self {
            child: Some(child),
            input: Some(input),
            output,
            errors,
            buffer: Vec::new(),
            diagnostics: Vec::new(),
            stderr_bytes: 0,
            message_count: 0,
            received_bytes: 0,
            next_id: 1,
            session: None,
            assets,
            viewport,
            deadline: Instant::now() + config.timeout,
            document_loaded: false,
            started: Instant::now(),
        };
        let setup = (|| {
            for fd in [
                &probe.output as &dyn std::os::fd::AsFd,
                &probe.errors,
                probe.input.as_ref().ok_or(WebError::Stopped)?,
            ] {
                let flags = rustix::fs::fcntl_getfl(fd).map_err(std::io::Error::from)?;
                rustix::fs::fcntl_setfl(fd, flags | OFlags::NONBLOCK)
                    .map_err(std::io::Error::from)?;
            }
            probe.initialize()
        })();
        if let Err(error) = setup {
            let diagnostic = probe.diagnostic();
            let _ = probe.stop();
            return Err(WebError::IsolationUnavailable(format!(
                "{error}; {diagnostic}"
            )));
        }
        Ok(probe)
    }

    /// Waits a bounded wall-clock delay and returns a real PNG-decoded CPU RGBA frame.
    ///
    /// Browser JavaScript uses normal time. Timestamp is actual elapsed wall time
    /// after document load when capture was requested, not presentation time.
    /// The per-call delay is at most 10 seconds; the total session deadline also applies.
    ///
    /// # Errors
    /// Stops the browser on timeout, protocol/input limits, script exception, or bad frame.
    pub fn capture_after(&mut self, elapsed: Duration) -> Result<ProbeFrame, WebError> {
        let result = self.capture_inner(elapsed);
        if result.is_err() {
            let _ = self.stop();
        }
        result
    }

    /// Changes the bounded viewport before the next screenshot.
    ///
    /// # Errors
    /// Stops the browser if the resize command fails or the session expired.
    pub fn resize(&mut self, viewport: Viewport) -> Result<(), WebError> {
        let result = self.set_viewport(viewport);
        if result.is_err() {
            let _ = self.stop();
        }
        result
    }

    /// Kills and waits for the owned sandbox; calling stop again succeeds.
    ///
    /// # Errors
    /// Returns an OS error if the owned child cannot be killed or reaped.
    pub fn stop(&mut self) -> Result<(), WebError> {
        self.input.take();
        if let Some(mut child) = self.child.take() {
            let kill_result = child.kill();
            let wait_result = child.wait();
            wait_result?;
            if let Err(error) = kill_result
                && error.kind() != ErrorKind::InvalidInput
            {
                return Err(WebError::Io(error));
            }
        }
        Ok(())
    }

    fn initialize(&mut self) -> Result<(), WebError> {
        self.command("Browser.getVersion", json!({}))?;
        self.command("Browser.setDownloadBehavior", json!({"behavior":"deny"}))?;
        let target = self.command("Target.createTarget", json!({"url":"about:blank"}))?;
        let target_id = field(&target, "targetId")?;
        let attached = self.command(
            "Target.attachToTarget",
            json!({"targetId":target_id,"flatten":true}),
        )?;
        self.session = Some(field(&attached, "sessionId")?.to_owned());
        self.command("Page.enable", json!({}))?;
        self.command("Runtime.enable", json!({}))?;
        self.command(
            "Fetch.enable",
            json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
        )?;
        self.set_viewport(self.viewport)?;
        let navigated = self.command("Page.navigate", json!({"url":self.assets.entry_url()}))?;
        if let Some(error) = navigated.get("errorText") {
            return Err(WebError::Browser(format!("entry navigation: {error}")));
        }
        while !self.document_loaded {
            let message = self.next_message()?;
            self.event(message)?;
        }
        self.started = Instant::now();
        Ok(())
    }

    fn capture_inner(&mut self, elapsed: Duration) -> Result<ProbeFrame, WebError> {
        self.check_alive()?;
        if elapsed > Duration::from_secs(10) {
            return Err(WebError::Limit("single capture delay exceeds 10 seconds"));
        }
        let until = Instant::now() + elapsed;
        while Instant::now() < until {
            if let Some(message) = self.poll_message()? {
                self.event(message)?;
            }
            std::thread::sleep(
                Duration::from_millis(2).min(until.saturating_duration_since(Instant::now())),
            );
        }
        let timestamp = self.started.elapsed();
        let result = self.command(
            "Page.captureScreenshot",
            json!({"format":"png", "fromSurface":true,"captureBeyondViewport":false}),
        )?;
        let encoded = field(&result, "data")?;
        if encoded.len() > MAX_MESSAGE_BYTES - 1024 {
            return Err(WebError::Limit("encoded screenshot exceeds byte budget"));
        }
        let png = STANDARD
            .decode(encoded)
            .map_err(|e| WebError::Browser(format!("invalid screenshot base64: {e}")))?;
        let mut reader = image::ImageReader::with_format(Cursor::new(png), image::ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(self.viewport.width());
        limits.max_image_height = Some(self.viewport.height());
        limits.max_alloc = Some(64 * 1024 * 1024);
        reader.limits(limits);
        let image = reader
            .decode()
            .map_err(|e| WebError::Browser(format!("invalid screenshot PNG: {e}")))?
            .into_rgba8();
        if image.width() != self.viewport.width() || image.height() != self.viewport.height() {
            return Err(WebError::Browser(
                "screenshot dimensions differ from current viewport".into(),
            ));
        }
        Ok(ProbeFrame {
            width: image.width(),
            height: image.height(),
            pixels: image.into_raw(),
            timestamp,
        })
    }

    fn set_viewport(&mut self, viewport: Viewport) -> Result<(), WebError> {
        self.command("Emulation.setDeviceMetricsOverride", json!({"width":viewport.width(),"height":viewport.height(),"deviceScaleFactor":1,"mobile":false}))?;
        self.viewport = viewport;
        Ok(())
    }

    fn command(&mut self, method: &str, params: Value) -> Result<Value, WebError> {
        let id = self.send(method, params)?;
        loop {
            let message = self.next_message()?;
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = message.get("error") {
                    return Err(WebError::Browser(format!("{method}: {error}")));
                }
                return message
                    .get("result")
                    .cloned()
                    .ok_or_else(|| WebError::Browser(format!("{method}: missing result")));
            }
            self.event(message)?;
        }
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64, WebError> {
        self.check_alive()?;
        let id = self.next_id;
        self.next_id += 1;
        let mut message = json!({"id":id,"method":method,"params":params});
        if let Some(session) = &self.session
            && !method.starts_with("Browser.")
            && !method.starts_with("Target.")
        {
            message["sessionId"] = Value::String(session.to_owned());
        }
        let mut bytes = serde_json::to_vec(&message)
            .map_err(|e| WebError::Browser(format!("command JSON: {e}")))?;
        if bytes.len() >= MAX_MESSAGE_BYTES {
            return Err(WebError::Limit("command exceeds byte budget"));
        }
        bytes.push(0);
        let mut offset = 0;
        while offset < bytes.len() {
            self.check_alive()?;
            match self
                .input
                .as_mut()
                .ok_or(WebError::Stopped)?
                .write(&bytes[offset..])
            {
                Ok(0) => return Err(WebError::Browser("closed command pipe".into())),
                Ok(count) => offset += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(id)
    }

    fn poll_message(&mut self) -> Result<Option<Value>, WebError> {
        loop {
            self.check_alive()?;
            if let Some(end) = self.buffer.iter().position(|&byte| byte == 0) {
                self.message_count += 1;
                if self.message_count > MAX_MESSAGES {
                    return Err(WebError::Limit("more than 4096 protocol messages"));
                }
                let message = serde_json::from_slice(&self.buffer[..end])
                    .map_err(|e| WebError::Browser(format!("response JSON: {e}")))?;
                self.buffer.drain(..=end);
                return Ok(Some(message));
            }
            let mut chunk = [0; 8192];
            match self.output.read(&mut chunk) {
                Ok(0) => {
                    return Err(WebError::Browser(format!(
                        "browser closed CDP pipe; {}",
                        self.diagnostic()
                    )));
                }
                Ok(count) => {
                    self.received_bytes += count;
                    if self.buffer.len() + count > MAX_MESSAGE_BYTES
                        || self.received_bytes > MAX_SESSION_BYTES
                    {
                        return Err(WebError::Limit("protocol byte budget exceeded"));
                    }
                    self.buffer.extend_from_slice(&chunk[..count]);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn next_message(&mut self) -> Result<Value, WebError> {
        loop {
            if let Some(message) = self.poll_message()? {
                return Ok(message);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn event(&mut self, message: Value) -> Result<(), WebError> {
        if let Some(error) = message.get("error") {
            return Err(WebError::Browser(format!("asynchronous command: {error}")));
        }
        match message.get("method").and_then(Value::as_str) {
            Some("Page.loadEventFired") => self.document_loaded = true,
            Some("Runtime.exceptionThrown") => {
                return Err(WebError::Browser("JavaScript raised an exception".into()));
            }
            Some("Fetch.requestPaused") => {
                let params = &message["params"];
                let request_id = field(params, "requestId")?;
                let url = field(&params["request"], "url")?;
                let method = field(&params["request"], "method")?;
                match self.assets.request(url, method)? {
                    Some((bytes, mime)) => {
                        self.send("Fetch.fulfillRequest", json!({"requestId":request_id,"responseCode":200,"responseHeaders":[{"name":"Content-Type","value":mime},{"name":"Content-Security-Policy","value":CSP},{"name":"X-Content-Type-Options","value":"nosniff"},{"name":"Cache-Control","value":"no-store"}],"body":STANDARD.encode(bytes)}))?;
                    }
                    None => {
                        self.send(
                            "Fetch.failRequest",
                            json!({"requestId":request_id,"errorReason":"BlockedByClient"}),
                        )?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check_alive(&mut self) -> Result<(), WebError> {
        let Some(child) = self.child.as_mut() else {
            return Err(WebError::Stopped);
        };
        let status = child.try_wait()?;
        let mut chunk = [0; 4096];
        // Bound each drain so a noisy subprocess cannot starve the deadline check.
        for _ in 0..16 {
            match self.errors.read(&mut chunk) {
                Ok(0) => break,
                Ok(count) => {
                    self.stderr_bytes += count;
                    if self.stderr_bytes > MAX_STDERR_BYTES {
                        return Err(WebError::Limit("browser diagnostic byte budget exceeded"));
                    }
                    self.diagnostics.extend_from_slice(&chunk[..count]);
                    if self.diagnostics.len() > 8192 {
                        self.diagnostics.drain(..self.diagnostics.len() - 8192);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(status) = status {
            return Err(WebError::Browser(format!(
                "sandbox exited with {status}; {}",
                self.diagnostic()
            )));
        }
        if Instant::now() >= self.deadline {
            return Err(WebError::Limit("total wall-clock deadline exceeded"));
        }
        Ok(())
    }

    fn diagnostic(&self) -> String {
        String::from_utf8_lossy(&self.diagnostics).into_owned()
    }
}

impl Drop for WebProbe {
    fn drop(&mut self) {
        // Explicit stop is the reporting path. Drop must still reap on early returns.
        let _ = self.stop();
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str, WebError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| WebError::Browser(format!("missing string field {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe argv before the sandbox profile moved into `sandbox.rs`.
    #[test]
    fn probe_sandbox_argv_is_the_fixed_profile() {
        let config = BrowserConfig {
            executable: PathBuf::from("/opt/browser/chrome"),
            timeout: Duration::from_millis(2500),
            tools: crate::cef_tools::SandboxTools {
                bwrap: PathBuf::from("/test/bwrap"),
                timeout: PathBuf::from("/usr/test/timeout"),
                sh: PathBuf::from("/usr/test/sh"),
            },
        };
        let command = sandbox_command(
            &config,
            Path::new("/opt/browser"),
            Path::new("/browser/chrome"),
        );
        let mut argv = vec![command.get_program().to_str().expect("UTF-8 program")];
        argv.extend(
            command
                .get_args()
                .map(|a| a.to_str().expect("UTF-8 argument")),
        );
        assert_eq!(
            argv,
            [
                "/test/bwrap",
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
                "134217728",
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
                "--ro-bind",
                "/opt/browser",
                "/browser",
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
                "/usr/test/timeout",
                "--signal=KILL",
                "2.5s",
                "/usr/test/sh",
                "-c",
                "exec \"$1\" --headless --disable-gpu --no-first-run --no-default-browser-check --disable-background-networking --disable-component-update --disable-sync --disable-extensions --disable-breakpad --disable-crash-reporter --disable-dev-shm-usage --mute-audio --user-data-dir=/tmp/profile --remote-debugging-pipe about:blank 3<&0 4>&1 0</dev/null 1>/dev/null",
                "web-probe",
                "/browser/chrome",
            ]
        );
    }

    #[test]
    fn required_protocol_fields_are_explicit_errors() {
        for value in [json!({}), json!({"data":12}), json!({"data":null})] {
            assert!(field(&value, "data").is_err(), "input {value}");
        }
    }
    fn descendants(pid: u32, output: &mut Vec<u32>) {
        let path = format!("/proc/{pid}/task/{pid}/children");
        if let Ok(children) = std::fs::read_to_string(path) {
            for child in children.split_whitespace() {
                let child: u32 = child.parse().expect("kernel child PID");
                output.push(child);
                descendants(child, output);
            }
        }
    }

    fn assert_not_live(pids: &[u32]) {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let live: Vec<_> = pids
                .iter()
                .filter(|pid| {
                    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                        return false;
                    };
                    // Dead namespace descendants may briefly remain zombies awaiting the
                    // host init's reap. They own no files, memory mappings, or executable work.
                    !stat
                        .rsplit_once(") ")
                        .is_some_and(|(_, fields)| fields.starts_with('Z'))
                })
                .collect();
            if live.is_empty() {
                return;
            }
            assert!(
                Instant::now() < until,
                "owned processes remain live: {live:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires explicit WLR_WEB_CHROMIUM and Linux browser sandbox"]
    fn isolated_namespace_profile_stop_drop_and_idle_deadline() {
        let executable = std::env::var_os("WLR_WEB_CHROMIUM").expect("explicit browser executable");
        let config = BrowserConfig::new(Path::new(&executable))
            .expect("browser")
            .with_timeout(Duration::from_secs(4))
            .expect("deadline");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
        for mode in ["stop", "drop", "idle"] {
            let mut probe = WebProbe::launch(
                &config,
                WebAssets::open(&root, "index.html").expect("assets"),
                Viewport::new(32, 24).expect("viewport"),
            )
            .expect("isolated launch");
            let supervisor = probe.child.as_ref().expect("owned process").id();
            let mut pids = vec![supervisor];
            descendants(supervisor, &mut pids);
            assert!(
                pids.len() > 2,
                "Chromium created owned descendants: {pids:?}"
            );
            let host_network =
                std::fs::read_link("/proc/self/ns/net").expect("host network namespace");
            assert!(
                pids.iter()
                    .any(|pid| std::fs::read_link(format!("/proc/{pid}/ns/net"))
                        .is_ok_and(|net| net != host_network)),
                "browser must have a distinct network namespace"
            );
            // The profile exists in a sandbox's private tmpfs, not on the host.
            // Access via proc is only a test observation by the owning host process.
            let profile = pids
                .iter()
                .map(|pid| PathBuf::from(format!("/proc/{pid}/root/tmp/profile")))
                .find(|path| path.is_dir())
                .expect("private profile observable in owned mount namespace");
            let canary = std::env::temp_dir()
                .join(format!("wlr-web-host-canary-{}-{mode}", std::process::id()));
            std::fs::write(&canary, "controlled host canary")
                .expect("write controlled host canary");
            let sandbox_root = profile
                .parent()
                .expect("private tmp")
                .parent()
                .expect("sandbox root");
            let visible_canary =
                sandbox_root.join(canary.strip_prefix("/").expect("absolute canary path"));
            let hidden = !visible_canary.exists();
            std::fs::remove_file(&canary).expect("remove host canary");
            assert!(
                hidden,
                "controlled host canary absent from browser mount namespace"
            );
            match mode {
                "stop" => probe.stop().expect("normal stop and reap"),
                "idle" => {
                    std::thread::sleep(Duration::from_millis(4200));
                    assert_not_live(&pids);
                    assert!(
                        probe.capture_after(Duration::ZERO).is_err(),
                        "expired idle session cannot return a frame"
                    );
                }
                _ => {}
            }
            drop(probe);
            assert_not_live(&pids);
            assert!(!profile.exists(), "private tmpfs profile gone after {mode}");
            assert!(
                !Path::new(&format!("/proc/{supervisor}")).exists(),
                "supervisor was reaped after {mode}"
            );
        }
    }
}
