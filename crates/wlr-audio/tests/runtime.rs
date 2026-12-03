//! Playback and recovery tests on the ignored-test gate's isolated Pulse server.
mod support;

use std::{
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use support::{OwnedNullSink, pactl, server};
use wlr_audio::{
    MonitorCapture, MonitorTarget, Playback, PlaybackOptions, SpectrumSnapshot, SpectrumState,
    SubmitStatus,
};

fn pump(playback: &Playback, frames: &mut u64, duration: Duration, feed: bool) {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if feed {
            let pcm: Vec<f32> = (0..480)
                .flat_map(|i| {
                    let t = (*frames + i) as f32 / 48_000.;
                    [
                        0.5 * (std::f32::consts::TAU * 750. * t).sin(),
                        0.25 * (std::f32::consts::TAU * 3000. * t).sin(),
                    ]
                })
                .collect();
            match playback
                .submit(&pcm, Duration::from_secs_f64(*frames as f64 / 48_000.))
                .unwrap()
            {
                SubmitStatus::Accepted => *frames += 480,
                SubmitStatus::Full => {}
            }
        }
        assert!(
            playback.snapshot().error.is_none(),
            "{:?}",
            playback.snapshot()
        );
        thread::sleep(Duration::from_millis(2));
    }
}
fn band(hz: f32) -> usize {
    match hz as u32 {
        750 => 33,
        3000 => 46,
        6000 => 52,
        _ => panic!("test uses only independently specified probe frequencies"),
    }
}
fn tone(s: &SpectrumSnapshot, gain: f32) {
    assert_eq!(s.state, SpectrumState::Fresh);
    assert_eq!(s.stereo_bands()[110], s.right[46]);
    assert!(
        (s.rms[0] - 0.5 * gain / 2_f32.sqrt()).abs() < 0.025,
        "left RMS {s:?}"
    );
    assert!(
        (s.rms[1] - 0.25 * gain / 2_f32.sqrt()).abs() < 0.025,
        "right RMS {s:?}"
    );
    assert!(
        (s.left[band(750.)] - 0.5 * gain).abs() < 0.035,
        "left band {s:?}"
    );
    assert!(
        (s.right[band(3000.)] - 0.25 * gain).abs() < 0.035,
        "right band {s:?}"
    );
    assert!(
        s.left[band(3000.)] < 0.015 && s.right[band(750.)] < 0.015,
        "channel separation {s:?}"
    );
}
#[test]
#[ignore = "needs the gate's null sink WLR_AUDIO_TEST_SINK"]
fn private_null_sink_playback_monitor() {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").expect("explicit private sink required");
    assert!(sink.starts_with("wlr_audio_test_"));
    let mut monitor = MonitorCapture::new(MonitorTarget::Sink(sink.clone())).unwrap();
    let mut playback = Playback::new(PlaybackOptions {
        sink: Some(sink),
        volume: 1.,
        muted: false,
    })
    .unwrap();
    let mut frames = 0;
    playback.start();
    pump(&playback, &mut frames, Duration::from_secs(3), true);
    let full = monitor.snapshot(Instant::now());
    tone(&full, 1.);
    let clock = playback.snapshot().played.unwrap();
    playback.set_volume(0.5).unwrap();
    pump(&playback, &mut frames, Duration::from_millis(700), true);
    let half = monitor.snapshot(Instant::now());
    tone(&half, 0.5);
    let mute_started = Instant::now();
    playback.set_muted(true);
    let mut mute_tail_ms = None;
    for _ in 0..80 {
        pump(&playback, &mut frames, Duration::from_millis(10), true);
        let silent = monitor.snapshot(Instant::now());
        if silent.state == SpectrumState::Fresh
            && silent.generation == half.generation
            && silent.sequence > half.sequence
            && silent.captured_at.is_some_and(|at| at >= mute_started)
            && silent.rms.iter().all(|v| *v < 0.001)
        {
            mute_tail_ms = Some(mute_started.elapsed().as_millis());
            break;
        }
    }
    assert!(
        mute_tail_ms.is_some_and(|v| v <= 550),
        "queued mute tail {mute_tail_ms:?}"
    );
    assert!(playback.snapshot().played.unwrap() > clock);
    playback.pause();
    pump(&playback, &mut frames, Duration::from_millis(150), false);
    let paused = playback.snapshot().played.unwrap();
    pump(&playback, &mut frames, Duration::from_millis(150), false);
    let pause_delta_ms = playback
        .snapshot()
        .played
        .unwrap()
        .abs_diff(paused)
        .as_millis();
    assert!(pause_delta_ms < 5);
    playback.set_muted(false);
    playback.start();
    pump(&playback, &mut frames, Duration::from_millis(800), true);
    let resumed = monitor.snapshot(Instant::now());
    tone(&resumed, 0.5);
    assert_eq!(resumed.generation, half.generation);
    assert!(resumed.sequence > half.sequence);
    let underrun_baseline = playback.snapshot().underruns;
    let gap_started = Instant::now();
    while playback.snapshot().error.is_none() && gap_started.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(2));
    }
    let starved = playback.snapshot();
    assert!(
        starved.underruns > underrun_baseline,
        "underflow {starved:?}"
    );
    assert_eq!(starved.state, wlr_audio::PlaybackState::Failed);
    assert_eq!(starved.queued_frames, 0);
    let late_marker: Vec<f32> = (0..480)
        .flat_map(|i| {
            let v = 0.9 * (std::f32::consts::TAU * 6000. * i as f32 / 48_000.).sin();
            [v, v]
        })
        .collect();
    assert!(
        playback
            .submit(
                &late_marker,
                Duration::from_secs_f64(frames as f64 / 48_000.)
            )
            .is_err()
    );
    let mut late_marker_peak = 0_f32;
    let mut fresh_marker_windows = 0;
    let mut last_sequence = resumed.sequence;
    let observe = Instant::now();
    while observe.elapsed() < Duration::from_millis(700) {
        let spectrum = monitor.snapshot(Instant::now());
        if spectrum.state == SpectrumState::Fresh
            && spectrum.generation == resumed.generation
            && spectrum.sequence > last_sequence
            && spectrum.captured_at.is_some_and(|at| at >= gap_started)
        {
            last_sequence = spectrum.sequence;
            fresh_marker_windows += 1;
            late_marker_peak = late_marker_peak
                .max(spectrum.left[band(6000.)])
                .max(spectrum.right[band(6000.)]);
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        fresh_marker_windows >= 5,
        "no fresh post-gap monitor evidence"
    );
    assert!(
        late_marker_peak < 0.01,
        "late marker leaked: {late_marker_peak}"
    );
    assert_eq!(playback.snapshot().played, starved.played);
    let stop = Instant::now();
    assert!(
        playback.stop().is_err(),
        "terminal underflow remains visible on join"
    );
    playback.stop().unwrap();
    monitor.stop().unwrap();
    let stop_ms = stop.elapsed().as_millis();
    assert!(stop_ms < 500);
    println!(
        "AUDIO_RUNTIME_METRICS {{\"full_rms\":{:?},\"half_rms\":{:?},\"mute_tail_ms\":{},\"pause_delta_ms\":{},\"underruns\":{},\"late_marker_peak\":{},\"fresh_marker_windows\":{},\"stop_ms\":{}}}",
        full.rms,
        half.rms,
        mute_tail_ms.unwrap(),
        pause_delta_ms,
        starved.underruns,
        late_marker_peak,
        fresh_marker_windows,
        stop_ms
    );
}

#[test]
#[ignore = "needs the gate's isolated Pulse server (PULSE_SERVER); emits no PCM"]
fn missing_sink_fault_retires_without_cleanup_failure() {
    server();
    let sink = format!("wlr_audio_missing_retire_{}", std::process::id());
    let mut playback = Playback::new(PlaybackOptions {
        sink: Some(sink),
        ..PlaybackOptions::default()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while playback.snapshot().state != wlr_audio::PlaybackState::Failed && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(playback.snapshot().state, wlr_audio::PlaybackState::Failed);
    let report = playback.retire().unwrap();
    assert!(report.operational_fault.is_some());
    assert_eq!(playback.snapshot().state, wlr_audio::PlaybackState::Failed);
    assert!(playback.submit(&[0.; 960], Duration::ZERO).is_err());
    assert!(playback.retire().unwrap().operational_fault.is_some());
    println!(
        "RETIRE_RUNTIME operational_fault={:?}; cleanup=Ok; state=Failed; repeated_retire=Ok; PCM_submitted=0",
        report.operational_fault
    );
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

fn sink_inputs(name: &str) -> Vec<u32> {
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
fn kill_sink_input(index: u32) {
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

fn daily_retire(playback: &mut Playback) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if playback.poll_retire().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(playback.submit(&[0.; 960], Duration::ZERO).is_err());
}
fn daily_wait_failed(playback: &Playback) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while playback.snapshot().state != wlr_audio::PlaybackState::Failed && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(playback.snapshot().state, wlr_audio::PlaybackState::Failed);
}
fn daily_probe(playback: &Playback, monitor: &MonitorCapture, frames: &mut u64, marker: bool) {
    let start = Instant::now();
    let frequencies = if marker {
        [6000., 1500.]
    } else {
        [750., 3000.]
    };
    let (left, right, old_left, old_right) = if marker {
        (52, 40, 33, 46)
    } else {
        (33, 46, 52, 40)
    };
    let mut last_window = None;
    let mut first_valid = None;
    let mut valid_windows = 0;
    let mut capture_span = Duration::ZERO;
    let mut latest = monitor.snapshot(Instant::now());
    while start.elapsed() < Duration::from_millis(2500) {
        let pcm: Vec<f32> = (0..480)
            .flat_map(|i| {
                let t = (*frames + i) as f64 / 48_000.;
                [
                    (0.5 * (std::f64::consts::TAU * frequencies[0] * t).sin()) as f32,
                    (0.25 * (std::f64::consts::TAU * frequencies[1] * t).sin()) as f32,
                ]
            })
            .collect();
        match playback
            .submit(&pcm, Duration::from_secs_f64(*frames as f64 / 48_000.))
            .unwrap()
        {
            SubmitStatus::Accepted => *frames += 480,
            SubmitStatus::Full => {}
        }
        assert!(
            playback.snapshot().error.is_none(),
            "{:?}",
            playback.snapshot()
        );
        latest = monitor.snapshot(Instant::now());
        let window = (latest.generation, latest.sequence);
        if last_window != Some(window) {
            if last_window.is_some_and(|(generation, _)| generation != latest.generation) {
                first_valid = None;
                valid_windows = 0;
            }
            last_window = Some(window);
            let valid = latest.state == SpectrumState::Fresh
                && latest.captured_at.is_some_and(|at| at >= start)
                && (latest.rms[0] - 0.25 / 2_f32.sqrt()).abs() < 0.02
                && (latest.rms[1] - 0.125 / 2_f32.sqrt()).abs() < 0.02
                && (latest.left[left] - 0.25).abs() < 0.035
                && (latest.right[right] - 0.125).abs() < 0.035
                && latest.left[old_left] < 0.015
                && latest.right[old_right] < 0.015;
            if valid {
                valid_windows += 1;
                let at = latest.captured_at.unwrap();
                capture_span = at.saturating_duration_since(*first_valid.get_or_insert(at));
                if valid_windows >= 5 && capture_span >= Duration::from_millis(500) {
                    break;
                }
            } else {
                first_valid = None;
                valid_windows = 0;
                capture_span = Duration::ZERO;
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(
        valid_windows >= 5 && capture_span >= Duration::from_millis(500),
        "no sustained fresh declared marker within2.5s: windows={valid_windows} span={capture_span:?} spectrum={latest:?} monitor_error={:?}",
        monitor.failure_reason()
    );
    assert!(playback.snapshot().played.unwrap() >= Duration::from_secs(10));
    println!(
        "DAILY_FRESH generation={} media_ms={} rms={:?} marker={marker} capture_generation={} capture_sequence={} valid_windows={valid_windows} capture_span_ms={}",
        playback.snapshot().generation,
        playback.snapshot().played.unwrap().as_millis(),
        latest.rms,
        latest.generation,
        latest.sequence,
        capture_span.as_millis()
    );
}
#[test]
#[ignore = "needs the gate's isolated Pulse server (PULSE_SERVER) for its own null sink"]
fn daily_owned_sink_explicit_generation_recovery() {
    let mut sink = OwnedNullSink::create(format!("wlr_audio_test_daily_{}", std::process::id()));
    let mut monitor = MonitorCapture::new(MonitorTarget::Sink(sink.name.clone())).unwrap();
    let options = PlaybackOptions {
        sink: Some(sink.name.clone()),
        volume: 0.5,
        muted: false,
    };
    let mut playback = Playback::new(options.clone()).unwrap();
    let mut frames = 480_000;
    playback.start();
    daily_probe(&playback, &monitor, &mut frames, false);
    let initial_generation = playback.snapshot().generation;

    // Deliberate producer outage: no late PCM is replayed in this generation.
    daily_wait_failed(&playback);
    assert_eq!(
        playback.snapshot().recovery_reason,
        Some(wlr_audio::PlaybackRecoveryReason::Underrun)
    );
    daily_retire(&mut playback);
    assert!(
        sink_inputs(&sink.name).is_empty(),
        "old native input survived retirement"
    );
    playback = Playback::new(options.clone()).unwrap();
    assert!(playback.snapshot().generation > initial_generation);
    frames = 960_000;
    playback.start();
    daily_probe(&playback, &monitor, &mut frames, true);

    // Remove only our own sink; missing-route attempts must not fall back to hardware.
    let before_loss = playback.snapshot().generation;
    sink.unload();
    daily_wait_failed(&playback);
    assert_eq!(
        playback.snapshot().recovery_reason,
        Some(wlr_audio::PlaybackRecoveryReason::BackendUnavailable)
    );
    daily_retire(&mut playback);
    let mut missing = Playback::new(options.clone()).unwrap();
    daily_wait_failed(&missing);
    daily_retire(&mut missing);
    sink.load();
    assert!(sink_inputs(&sink.name).is_empty());
    playback = Playback::new(options.clone()).unwrap();
    assert!(playback.snapshot().generation > before_loss);
    frames = 1_440_000;
    playback.start();
    daily_probe(&playback, &monitor, &mut frames, false);

    // Kill the single input routed to this sink on the gate's server.
    let inputs = sink_inputs(&sink.name);
    assert_eq!(inputs.len(), 1);
    kill_sink_input(inputs[0]);
    assert!(sink_inputs(&sink.name).is_empty());
    daily_wait_failed(&playback);
    assert_eq!(
        playback.snapshot().recovery_reason,
        Some(wlr_audio::PlaybackRecoveryReason::BackendUnavailable)
    );
    let killed_generation = playback.snapshot().generation;
    daily_retire(&mut playback);
    playback = Playback::new(options).unwrap();
    assert!(playback.snapshot().generation > killed_generation);
    frames = 1_920_000;
    playback.start();
    daily_probe(&playback, &monitor, &mut frames, true);
    daily_retire(&mut playback);
    assert!(sink_inputs(&sink.name).is_empty());
    monitor.stop().unwrap();
    sink.unload();
    println!("DAILY_RECOVERY cleanup=Ok default_changes=0 raw_audio_saved=0");
}

#[test]
#[ignore = "needs the gate's isolated Pulse server (PULSE_SERVER) for its own null sink; emits no PCM"]
fn daily_group_fence_blocks_live_native_predecessor() {
    let mut sink = OwnedNullSink::create(format!("wlr_audio_test_group_{}", std::process::id()));
    let options = PlaybackOptions {
        sink: Some(sink.name.clone()),
        volume: 0.,
        muted: true,
    };
    let group = format!("daily-fence-{}", std::process::id());
    let wait_ready = |playback: &Playback| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while playback.snapshot().state == wlr_audio::PlaybackState::Connecting
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            playback.snapshot().state,
            wlr_audio::PlaybackState::Ready,
            "{:?}",
            playback.snapshot()
        );
    };
    let mut predecessor = Playback::new_grouped(options.clone(), group.clone()).unwrap();
    wait_ready(&predecessor);
    let initial_inputs = sink_inputs(&sink.name);
    assert_eq!(initial_inputs.len(), 1);
    let mut candidate = Playback::new_grouped(options.clone(), group.clone()).unwrap();
    daily_wait_failed(&candidate);
    assert_eq!(
        candidate.snapshot().recovery_reason,
        Some(wlr_audio::PlaybackRecoveryReason::BackendUnavailable)
    );
    assert_eq!(
        sink_inputs(&sink.name),
        initial_inputs,
        "fenced candidate opened an overlapping native input"
    );
    daily_retire(&mut candidate);
    daily_retire(&mut predecessor);
    assert!(sink_inputs(&sink.name).is_empty());
    let mut replacement = Playback::new_grouped(options, group).unwrap();
    wait_ready(&replacement);
    assert_eq!(sink_inputs(&sink.name).len(), 1);
    daily_retire(&mut replacement);
    assert!(sink_inputs(&sink.name).is_empty());
    sink.unload();
    println!(
        "DAILY_GROUP_FENCE live_predecessor=blocked native_overlap=0 replacement_after_retire=Ready PCM_submitted=0 cleanup=Ok"
    );
}
