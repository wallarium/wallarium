//! Opt-in lifecycle proof against owned temporary output devices only.
use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};
use wlr_audio::{MonitorCapture, MonitorTarget, SpectrumSnapshot, SpectrumState};

fn pactl(args: &[&str]) -> String {
    let output = Command::new("pactl")
        .args(args)
        .output()
        .expect("run pactl");
    assert!(
        output.status.success(),
        "pactl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("UTF-8 pactl output")
        .trim()
        .to_owned()
}
struct OwnedSink {
    name: String,
    module: Option<String>,
}
impl OwnedSink {
    fn load(&mut self) {
        assert!(self.module.is_none());
        self.module = Some(pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={}", self.name),
            "rate=48000",
            "channels=2",
        ]));
    }
    fn unload(&mut self) {
        if let Some(module) = &self.module {
            pactl(&["unload-module", module]);
            self.module = None;
        }
    }
}
impl Drop for OwnedSink {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            let _ = Command::new("pactl")
                .args(["unload-module", &module])
                .status();
        }
    }
}
fn until(
    capture: &MonitorCapture,
    predicate: impl Fn(&SpectrumSnapshot) -> bool,
) -> SpectrumSnapshot {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = capture.snapshot(Instant::now());
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "monitor timeout: {snapshot:?}, {:?}",
            capture.failure_reason()
        );
        thread::sleep(Duration::from_millis(5));
    }
}
fn zero(snapshot: &SpectrumSnapshot) {
    assert_eq!(snapshot.left, [0.; 64]);
    assert_eq!(snapshot.right, [0.; 64]);
    assert_eq!(snapshot.rms, [0.; 2]);
    assert_eq!(snapshot.peak, [0.; 2]);
}
#[test]
#[ignore = "requires WLR_AUDIO_MONITOR_RUNTIME=1 and authorizes an owned temporary null sink"]
fn owned_monitor_disconnect_reconnect_and_input_rejection() {
    assert_eq!(
        std::env::var("WLR_AUDIO_MONITOR_RUNTIME").as_deref(),
        Ok("1")
    );
    let default_sink = pactl(&["get-default-sink"]);
    let default_source = pactl(&["get-default-source"]);
    let mut sink = OwnedSink {
        name: format!("wlr_audio_test_monitor_{}", std::process::id()),
        module: None,
    };
    sink.load();
    let mut capture = MonitorCapture::new(MonitorTarget::Sink(sink.name.clone())).unwrap();
    let initial = until(&capture, |s| s.state == SpectrumState::Fresh);
    zero(&initial);
    sink.unload();
    let loss_started = Instant::now();
    let unavailable = until(&capture, |s| {
        s.state == SpectrumState::Unavailable && capture.failure_reason().is_some()
    });
    zero(&unavailable);
    let loss_ms = loss_started.elapsed().as_millis();
    let advanced = until(&capture, |s| s.generation > initial.generation);
    zero(&advanced);
    sink.load();
    let recovery_started = Instant::now();
    let recovered = until(&capture, |s| {
        s.state == SpectrumState::Fresh && s.generation > initial.generation
    });
    zero(&recovered);
    assert!(capture.failure_reason().is_none());
    let recovery_ms = recovery_started.elapsed().as_millis();
    let stop_started = Instant::now();
    capture.stop().unwrap();
    let stop_ms = stop_started.elapsed().as_millis();
    assert!(stop_ms <= 500, "stop took {stop_ms} ms");
    assert_eq!(
        capture.snapshot(Instant::now()).state,
        SpectrumState::Stopped
    );
    // Introspection only: establish that this existing default source is a real input.
    // MonitorCapture must reject it before creating any record stream.
    let sources = pactl(&["list", "sources"]);
    let input_verified = sources.split("Source #").any(|block| {
        block
            .lines()
            .any(|line| line.trim() == format!("Name: {default_source}"))
            && block
                .lines()
                .any(|line| line.trim() == "Monitor of Sink: n/a")
    });
    assert!(
        input_verified,
        "test requires the existing default source to be a non-monitor input"
    );
    let mut rejected =
        MonitorCapture::new(MonitorTarget::MonitorSource(default_source.clone())).unwrap();
    let rejection = until(&rejected, |s| {
        s.state == SpectrumState::Unavailable && rejected.failure_reason().is_some()
    });
    zero(&rejection);
    assert!(
        rejected
            .failure_reason()
            .unwrap()
            .contains("source is not an output monitor")
    );
    rejected.stop().unwrap();
    sink.unload();
    assert_eq!(pactl(&["get-default-sink"]), default_sink);
    assert_eq!(pactl(&["get-default-source"]), default_source);
    let artifact = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../artifacts/audio/monitor-reconnect-runtime.json");
    std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
    std::fs::write(artifact, format!("{{\"initial_generation\":{},\"recovered_generation\":{},\"loss_ms\":{loss_ms},\"recovery_ms\":{recovery_ms},\"stop_ms\":{stop_ms},\"real_input_rejected_before_capture\":true,\"defaults_unchanged\":true}}\n", initial.generation, recovered.generation)).unwrap();
}
/// Source-outputs (record streams) currently attached to `source`, by `pactl` short listing.
fn record_streams_on(source: &str) -> usize {
    let index = pactl(&["list", "short", "sources"])
        .lines()
        .find(|line| line.split('\t').nth(1) == Some(source))
        .and_then(|line| line.split('\t').next().map(str::to_owned))
        .expect("owned monitor source listed");
    pactl(&["list", "short", "source-outputs"])
        .lines()
        .filter(|line| line.split('\t').nth(1) == Some(index.as_str()))
        .count()
}
#[test]
#[ignore = "requires WLR_AUDIO_MONITOR_RUNTIME=1 and authorizes an owned temporary null sink"]
fn owned_monitor_pause_releases_stream_and_resume_returns_fresh_data() {
    assert_eq!(
        std::env::var("WLR_AUDIO_MONITOR_RUNTIME").as_deref(),
        Ok("1")
    );
    let mut sink = OwnedSink {
        name: format!("wlr_audio_test_pause_{}", std::process::id()),
        module: None,
    };
    sink.load();
    let monitor = format!("{}.monitor", sink.name);
    let mut capture = MonitorCapture::new(MonitorTarget::Sink(sink.name.clone())).unwrap();
    let initial = until(&capture, |s| s.state == SpectrumState::Fresh);
    // pipewire-pulse stalls new client connections for several seconds shortly
    // after a null sink appears (observed with plain `pactl info`, independent of
    // this crate). Let it settle so the resume reconnect measures this code.
    thread::sleep(Duration::from_secs(10));
    assert_eq!(capture.snapshot(Instant::now()).state, SpectrumState::Fresh);
    assert_eq!(record_streams_on(&monitor), 1);
    capture.set_paused(true);
    let paused = until(&capture, |s| s.state == SpectrumState::Unavailable);
    zero(&paused);
    let deadline = Instant::now() + Duration::from_secs(2);
    while record_streams_on(&monitor) != 0 {
        assert!(Instant::now() < deadline, "paused capture kept its stream");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_millis(1200));
    let still = capture.snapshot(Instant::now());
    assert_eq!(still.state, SpectrumState::Unavailable);
    assert_eq!(
        still.generation, paused.generation,
        "no reconnects while paused"
    );
    let resumed_at = Instant::now();
    capture.set_paused(false);
    let resumed = until(&capture, |s| {
        s.state == SpectrumState::Fresh && s.generation > initial.generation
    });
    zero(&resumed);
    assert!(capture.failure_reason().is_none());
    let resume_ms = resumed_at.elapsed().as_millis();
    let stop_started = Instant::now();
    capture.stop().unwrap();
    let stop_ms = stop_started.elapsed().as_millis();
    assert!(stop_ms <= 500, "stop took {stop_ms} ms");
    sink.unload();
    eprintln!("pause/resume runtime: resume_to_fresh_ms={resume_ms} stop_ms={stop_ms}");
}
