//! Pulse fixtures scoped to the ignored-test gate's server.
//!
//! Every fallible call returns its cause instead of panicking, so a caller that cleans up
//! by `Result` (`wlr-app` web tests) still stops its own children and playback, and every
//! `pactl` and `pw-cli` run is bounded in time, so a hung client fails the call instead of
//! hanging the test.

use std::{
    io::{self, Read},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Bound on one `pactl` or `pw-cli` run against the gate's server.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long `kill_sink_input` waits for the destroyed input to leave the listing.
const KILL_SETTLE: Duration = Duration::from_secs(3);

/// Returns the gate's Pulse server address from `PULSE_SERVER`, checked to be an absolute Unix socket.
pub fn server() -> io::Result<String> {
    let server = std::env::var("PULSE_SERVER").map_err(|_| {
        io::Error::other(
            "the audio gate supplies PULSE_SERVER: tools/ignored_gate.py run --group audio",
        )
    })?;
    if !server.starts_with("unix:/") {
        return Err(io::Error::other(format!(
            "the audio gate supplies an absolute Unix Pulse socket: {server:?}"
        )));
    }
    Ok(server)
}

/// Runs `command` for at most `limit` and returns its trimmed stdout; a failed status,
/// non-UTF-8 output or an overrun (the child is killed) is an error naming the command.
fn run_bounded(mut command: Command, limit: Duration) -> io::Result<String> {
    let name = format!("{command:?}");
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io::Error::other(format!("spawn {name}: {error}")))?;
    // Drained on their own threads so a large listing cannot fill the pipe and stall
    // the child; on overrun they are left to end with the killed child's pipes.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                pipe.read_to_end(&mut bytes)?;
            }
            io::Result::Ok(bytes)
        })
    };
    let stdout = drain(child.stdout.take().map(|pipe| Box::new(pipe) as _));
    let stderr = drain(child.stderr.take().map(|pipe| Box::new(pipe) as _));
    let deadline = Instant::now() + limit;
    let status = loop {
        let polled = child.try_wait();
        match polled {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match polled {
                    Err(error) => io::Error::other(format!("wait for {name}: {error}")),
                    Ok(_) => io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{name} exceeded {limit:?}"),
                    ),
                });
            }
        }
    };
    let collect = |reader: thread::JoinHandle<io::Result<Vec<u8>>>| {
        reader
            .join()
            .map_err(|_| io::Error::other(format!("read output of {name}: reader panicked")))?
    };
    let stdout = collect(stdout)?;
    let stderr = collect(stderr)?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{name} failed ({status}): {}",
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    String::from_utf8(stdout)
        .map(|text| text.trim().to_owned())
        .map_err(|_| io::Error::other(format!("{name} printed non-UTF-8 output")))
}

fn pactl_within(server: &str, args: &[&str], limit: Duration) -> io::Result<String> {
    let mut command = Command::new("pactl");
    // Untranslated labels: kill_sink_input reads the long sink-input listing.
    command
        .env("LC_ALL", "C")
        .args(["--server", server])
        .args(args);
    run_bounded(command, limit)
}

/// Runs `pactl` against `server` for at most 2 s and returns its trimmed output.
pub fn pactl(server: &str, args: &[&str]) -> io::Result<String> {
    pactl_within(server, args, CLIENT_TIMEOUT)
}

/// A module loaded on the gate's server, unloaded on drop.
pub struct OwnedModule {
    server: String,
    index: Option<String>,
}

impl OwnedModule {
    /// Loads a module on the gate's server with the `pactl` arguments `args`.
    pub fn load(args: &[&str]) -> io::Result<Self> {
        let server = server()?;
        let index = pactl(&server, args)?;
        Ok(Self {
            server,
            index: Some(index),
        })
    }

    /// Unloads the module from the gate's server.
    pub fn unload(mut self) -> io::Result<()> {
        match self.index.take() {
            Some(index) => pactl(&self.server, &["unload-module", &index]).map(drop),
            None => Ok(()),
        }
    }
}

impl Drop for OwnedModule {
    fn drop(&mut self) {
        if let Some(index) = &self.index {
            // Best effort while unwinding or after an early return: the gate tears the
            // whole server down at the end of the run.
            let _ = pactl(&self.server, &["unload-module", index]);
        }
    }
}

/// A 48 kHz stereo f32 null sink on the gate's server, unloaded on drop.
pub struct OwnedNullSink {
    /// The sink's name on the gate's server.
    pub name: String,
    module: Option<OwnedModule>,
}

impl OwnedNullSink {
    /// Creates the null sink `name` on the gate's server.
    pub fn create(name: String) -> io::Result<Self> {
        let mut sink = Self { name, module: None };
        sink.load()?;
        Ok(sink)
    }

    /// Loads the sink again after `unload`.
    pub fn load(&mut self) -> io::Result<()> {
        if self.module.is_some() {
            return Err(io::Error::other(format!(
                "sink {} already loaded",
                self.name
            )));
        }
        self.module = Some(OwnedModule::load(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={}", self.name),
            "format=float32le",
            "rate=48000",
            "channels=2",
        ])?);
        Ok(())
    }

    /// Removes the sink from the gate's server, keeping the name for a later `load`.
    pub fn unload(&mut self) -> io::Result<()> {
        match self.module.take() {
            Some(module) => module.unload(),
            None => Ok(()),
        }
    }
}

/// Splits a tab-separated `pactl list short` line into its index and second field.
fn short_fields(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split('\t');
    Some((fields.next()?, fields.next()?))
}

fn parse_index(index: &str, what: &str) -> io::Result<u32> {
    index
        .parse()
        .map_err(|_| io::Error::other(format!("non-numeric {what} index {index:?}")))
}

fn sink_index(server: &str, name: &str) -> io::Result<u32> {
    let sinks = pactl(server, &["list", "short", "sinks"])?;
    let index = sinks
        .lines()
        .filter_map(short_fields)
        .find_map(|(index, sink)| (sink == name).then_some(index))
        .ok_or_else(|| {
            io::Error::other(format!("owned sink {name} is not on the gate's server"))
        })?;
    parse_index(index, "sink")
}

/// Lists the sink inputs attached to the sink `name` on the gate's server.
pub fn sink_inputs(name: &str) -> io::Result<Vec<u32>> {
    let server = server()?;
    let sink = sink_index(&server, name)?.to_string();
    pactl(&server, &["list", "short", "sink-inputs"])?
        .lines()
        .filter_map(short_fields)
        .filter(|(_, owner)| *owner == sink)
        .map(|(index, _)| parse_index(index, "sink-input"))
        .collect()
}

/// Kills one sink input on the gate's server, as `pa_context_kill_sink_input` would: its
/// client gets "Entity killed". pactl has no kill command, so the stream node behind the
/// input is destroyed through the PipeWire socket next to the Pulse socket.
///
/// Returns within about 7 s: two bounded 2 s client runs, then at most 3 s waiting for the
/// input to leave the listing, each listing bounded by what is left of those 3 s.
pub fn kill_sink_input(index: u32) -> io::Result<()> {
    let server = server()?;
    let wanted = index.to_string();
    let listing = pactl(&server, &["list", "sink-inputs"])?;
    let node = listing
        .split("Sink Input #")
        .find_map(|block| {
            let (header, properties) = block.split_once('\n')?;
            (header.trim() == wanted).then(|| {
                properties.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("object.id = \"")?
                        .strip_suffix('"')
                        .map(str::to_owned)
                })
            })?
        })
        .ok_or_else(|| io::Error::other(format!("sink input {index} with a PipeWire node id")))?;
    let remote = Path::new(server.strip_prefix("unix:").unwrap_or(&server))
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| {
            io::Error::other(format!(
                "the gate's socket is <runtime dir>/pulse/native, not {server}"
            ))
        })?
        .join("pipewire-0");
    let mut destroy = Command::new("pw-cli");
    destroy.arg("-r").arg(&remote).args(["destroy", &node]);
    run_bounded(destroy, CLIENT_TIMEOUT)?;
    // pw-cli also exits 0 when no object matched: wait for the input to go away.
    let deadline = Instant::now() + KILL_SETTLE;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("sink input {index} survived destroying node {node}"),
            ));
        }
        let inputs = pactl_within(&server, &["list", "short", "sink-inputs"], left)?;
        if !inputs
            .lines()
            .filter_map(short_fields)
            .any(|(input, _)| input == wanted)
        {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
}
