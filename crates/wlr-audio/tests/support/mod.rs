//! Pulse fixtures scoped to the ignored-test gate's server.

use std::process::Command;

pub(super) fn server() -> String {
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
    // Untranslated labels: runtime.rs reads the long sink-input listing.
    command
        .env("LC_ALL", "C")
        .args(["--server", server])
        .args(args);
    command
}

pub(super) fn pactl(server: &str, args: &[&str]) -> String {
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

pub(super) struct OwnedModule {
    server: String,
    index: Option<String>,
}

impl OwnedModule {
    pub(super) fn load(args: &[&str]) -> Self {
        let server = server();
        let index = pactl(&server, args);
        Self {
            server,
            index: Some(index),
        }
    }

    pub(super) fn unload(mut self) {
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

pub(super) struct OwnedNullSink {
    pub(super) name: String,
    module: Option<OwnedModule>,
}

impl OwnedNullSink {
    pub(super) fn create(name: String) -> Self {
        let mut sink = Self { name, module: None };
        sink.load();
        sink
    }

    pub(super) fn load(&mut self) {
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

    pub(super) fn unload(&mut self) {
        if let Some(module) = self.module.take() {
            module.unload();
        }
    }
}
