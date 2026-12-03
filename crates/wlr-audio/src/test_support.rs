//! Pulse fixtures scoped to the ignored-test gate's server.

use std::{
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

/// Returns the gate's Pulse server address from `PULSE_SERVER`, checked to be an absolute Unix socket.
pub fn server() -> String {
    let server = std::env::var("PULSE_SERVER")
        .expect("the audio gate supplies PULSE_SERVER: tools/ignored_gate.py run --group audio");
    assert!(
        server.starts_with("unix:/"),
        "the audio gate supplies an absolute Unix Pulse socket: {server:?}"
    );
    server
}

fn pactl_command(server: &str, args: &[&str]) -> Command {
    let mut command = Command::new("pactl");
    // Untranslated labels: kill_sink_input reads the long sink-input listing.
    command
        .env("LC_ALL", "C")
        .args(["--server", server])
        .args(args);
    command
}

/// Runs `pactl` against `server` and returns its trimmed output, panicking on failure.
pub fn pactl(server: &str, args: &[&str]) -> String {
    let output = pactl_command(server, args).output().expect("run pactl");
    assert!(
        output.status.success(),
        "pactl {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 pactl output")
        .trim()
        .to_owned()
}

/// A module loaded on the gate's server, unloaded on drop.
pub struct OwnedModule {
    server: String,
    index: Option<String>,
}

impl OwnedModule {
    /// Loads a module on the gate's server with the `pactl` arguments `args`.
    pub fn load(args: &[&str]) -> Self {
        let server = server();
        let index = pactl(&server, args);
        Self {
            server,
            index: Some(index),
        }
    }

    /// Unloads the module from the gate's server, panicking on failure.
    pub fn unload(mut self) {
        if let Some(index) = &self.index {
            pactl(&self.server, &["unload-module", index]);
            self.index = None;
        }
    }
}

impl Drop for OwnedModule {
    fn drop(&mut self) {
        if let Some(index) = &self.index {
            let _ = pactl_command(&self.server, &["unload-module", index]).output();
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
    pub fn create(name: String) -> Self {
        let mut sink = Self { name, module: None };
        sink.load();
        sink
    }

    /// Loads the sink again after `unload`.
    pub fn load(&mut self) {
        assert!(self.module.is_none(), "sink {} already loaded", self.name);
        self.module = Some(OwnedModule::load(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={}", self.name),
            "format=float32le",
            "rate=48000",
            "channels=2",
        ]));
    }

    /// Removes the sink from the gate's server, keeping the name for a later `load`.
    pub fn unload(&mut self) {
        if let Some(module) = self.module.take() {
            module.unload();
        }
    }
}

fn sink_index(name: &str) -> u32 {
    pactl(&server(), &["list", "short", "sinks"])
        .lines()
        .find_map(|line| {
            let mut fields = line.split('\t');
            let index = fields.next()?;
            (fields.next() == Some(name)).then(|| index.parse().expect("numeric sink index"))
        })
        .expect("owned sink exists")
}

/// Lists the sink inputs attached to the sink `name` on the gate's server.
pub fn sink_inputs(name: &str) -> Vec<u32> {
    let sink = sink_index(name).to_string();
    pactl(&server(), &["list", "short", "sink-inputs"])
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let index = fields.next()?;
            (fields.next() == Some(sink.as_str()))
                .then(|| index.parse().expect("numeric sink-input index"))
        })
        .collect()
}

/// Kills one sink input on the gate's server, as `pa_context_kill_sink_input` would: its
/// client gets "Entity killed". pactl has no kill command, so the stream node behind the
/// input is destroyed through the PipeWire socket next to the Pulse socket.
pub fn kill_sink_input(index: u32) {
    let server = server();
    let listing = pactl(&server, &["list", "sink-inputs"]);
    let node = listing
        .split("Sink Input #")
        .find_map(|block| {
            let (header, properties) = block.split_once('\n')?;
            (header.trim() == index.to_string()).then(|| {
                properties.lines().find_map(|line| {
                    line.trim()
                        .strip_prefix("object.id = \"")?
                        .strip_suffix('"')
                        .map(str::to_owned)
                })
            })?
        })
        .unwrap_or_else(|| panic!("sink input {index} with a PipeWire node id"));
    let remote = Path::new(server.strip_prefix("unix:").expect("checked by server()"))
        .parent()
        .and_then(Path::parent)
        .expect("the gate's socket is <runtime dir>/pulse/native")
        .join("pipewire-0");
    let output = Command::new("pw-cli")
        .arg("-r")
        .arg(&remote)
        .args(["destroy", &node])
        .output()
        .expect("run pw-cli");
    assert!(
        output.status.success(),
        "pw-cli destroy {node} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // pw-cli also exits 0 when no object matched: wait for the input to go away.
    let deadline = Instant::now() + Duration::from_secs(3);
    while pactl(&server, &["list", "short", "sink-inputs"])
        .lines()
        .any(|line| line.split('\t').next() == Some(index.to_string().as_str()))
    {
        assert!(
            Instant::now() < deadline,
            "sink input {index} survived destroying node {node}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
