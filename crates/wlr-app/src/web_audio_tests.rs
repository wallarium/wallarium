use super::*;
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    process::{Command, Stdio},
};
use wlr_audio::MonitorTarget;

#[test]
#[ignore = "requires explicit test-owned Pulse sink, enforced CEF helper/runtime and Vulkan"]
fn actual_monitor_to_web_listener_to_wgpu_stereo_and_silence() -> Result<()> {
    monitor_listener_proof(false)
}
#[test]
#[ignore = "requires explicit test-owned sink, CEF helper/runtime and Vulkan"]
fn startup_muted_authored_web_retains_external_monitor_reactivity_without_playback() -> Result<()> {
    monitor_listener_proof(true)
}
fn monitor_listener_proof(startup_muted: bool) -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit test-owned sink required")?;
    anyhow::ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let helper = std::env::var_os("WLR_CEF_HELPER").context("WLR_CEF_HELPER required")?;
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("WLR_CEF_RUNTIME required")?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-listener");
    let composed = if startup_muted {
        let fixture = PrivateFixture::new("wlr-muted-authored-listener")?;
        fs::copy(root.join("main.js"), fixture.0.join("main.js"))?;
        let mut html = fs::read_to_string(root.join("index.html"))?;
        html.push_str("<audio id=authored src=tone.wav autoplay loop></audio><script>document.getElementById('authored').play();</script>");
        fs::write(fixture.0.join("index.html"), html)?;
        fs::write(
            fixture.0.join("project.json"),
            r#"{"type":"web","file":"index.html"}"#,
        )?;
        write_authored_wav(&fixture.0.join("tone.wav"))?;
        Some(fixture)
    } else {
        None
    };
    let root = composed
        .as_ref()
        .map_or(root.as_path(), |fixture| fixture.0.as_path());
    let options = crate::audio::AudioOptions {
        volume: if startup_muted { 50 } else { 0 },
        mute: startup_muted,
        sink: Some(sink.clone()),
        source: Some(format!("{sink}.monitor")),
        ..Default::default()
    };
    let policy = WebAudioPolicy::new(&options, "preview", options.effective_volume("preview"));
    let config = policy.configure(
        CefConfig::new(Path::new(&helper), Path::new(&runtime))?
            .with_timeout(Duration::from_secs(15))?,
    );
    if startup_muted {
        anyhow::ensure!(
            owned_sink_inputs(&sink)?.is_empty(),
            "owned sink must be idle before muted page"
        );
    }

    let assets = WebAssets::open(root, "index.html")?;
    let mut playback = WebPlayback::launch(&config, assets, Viewport::new(128, 128)?)?;
    let result = (|| -> Result<()> {
        policy.attach(&mut playback)?;
        anyhow::ensure!(
            playback.pcm.is_none() && playback.monitor.is_some(),
            "muted policy must omit authored playback and preserve MONITOR"
        );
        let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
        let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
        let first = playback.first_frame()?;
        renderer.upload(&gpu, view(&first)?)?;
        playback.recycle_paint(first)?;
        let black = renderer.capture(&gpu, [128, 128])?;
        anyhow::ensure!(
            black.as_chunks::<4>().0.iter().all(|p| p[..3] == [0, 0, 0]),
            "no-producer control must be black"
        );

        if startup_muted {
            anyhow::ensure!(
                owned_sink_inputs(&sink)?.is_empty(),
                "authored muted page created a native stream"
            );
        }

        struct RawDirectory(std::path::PathBuf);
        impl Drop for RawDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let directory =
            std::env::temp_dir().join(format!("wlr-web-monitor-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let directory = RawDirectory(directory);
        let raw = directory.0.join("stimulus.f32");
        let mut file = std::io::BufWriter::new(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&raw)?,
        );
        // First cycle L750,R3000,silence; second swaps order. Every tone has
        // amplitude0.5. No bins are injected into monitor or browser.
        for cycle in 0..2 {
            for phase in 0..3 {
                let frames = if phase == 2 { 48_000 } else { 72_000 };
                let active = if phase == 2 {
                    None
                } else {
                    Some(if cycle == 0 { phase } else { 1 - phase })
                };
                for frame in 0..frames {
                    let hz = if active == Some(0) { 750. } else { 3000. };
                    let tone = 0.5 * (std::f32::consts::TAU * hz * frame as f32 / 48_000.).sin();
                    for channel in 0..2 {
                        let value = if active == Some(channel) { tone } else { 0. };
                        file.write_all(&value.to_le_bytes())?;
                    }
                }
            }
        }
        file.flush()?;
        drop(file);
        // Declared before measurement: paplay/server startup must be <=500ms.
        // Allow another250ms for FFT/bridge/paint. Accept only the stimulus
        // interior starting750ms after each nominal phase, never an early blackout.
        let launched = Instant::now();
        let mut producer = Command::new("/usr/bin/paplay")
            .args([
                "--raw",
                "--format=float32le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=50",
                "--device",
            ])
            .arg(&sink)
            .arg(&raw)
            .stdin(Stdio::null())
            .spawn()?;
        let proof = (|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(12);
            let mut phase = 0;
            let mut first_tone = None;
            while Instant::now() < deadline && phase < 6 {
                playback.update()?;
                let monitor = playback
                    .monitor
                    .as_ref()
                    .context("attached monitor")?
                    .snapshot(Instant::now());
                if first_tone.is_none()
                    && monitor.state == SpectrumState::Fresh
                    && monitor.rms[0] > 0.05
                {
                    let captured_at = monitor.captured_at.context("fresh monitor timestamp")?;
                    let startup = captured_at
                        .checked_duration_since(launched)
                        .context("unexpected pre-producer sound in owned sink")?;
                    anyhow::ensure!(
                        startup <= Duration::from_millis(500),
                        "producer/monitor startup exceeded declared500ms: {startup:?}"
                    );
                    first_tone = Some(captured_at);
                    if startup_muted {
                        let inputs = owned_sink_inputs(&sink)?;
                        anyhow::ensure!(
                            inputs.len() == 1,
                            "only external producer may own a native input during muted reaction"
                        );
                        eprintln!(
                            "startup-mute external_native_input={} authored_inputs=0 effective_volume=0 monitor_preserved=true",
                            inputs[0]
                        );
                    }
                    eprintln!(
                        "monitor-web-wgpu first_tone_capture_ms={}",
                        startup.as_millis()
                    );
                }
                if let Some(frame) = playback.take_frame() {
                    renderer.upload(&gpu, view(&frame)?)?;
                    playback.recycle_paint(frame)?;
                    let pixels = renderer.capture(&gpu, [128, 128])?;
                    let observed = Instant::now();
                    let elapsed = observed.duration_since(launched);
                    let cycle_start = Duration::from_secs((phase / 3 * 4) as u64);
                    let offset = [0, 1500, 3000][phase % 3];
                    let phase_start = cycle_start + Duration::from_millis(offset);
                    let phase_end = phase_start
                        + Duration::from_millis(if phase % 3 == 2 { 1000 } else { 1500 });
                    let capture = monitor.captured_at;
                    let in_window = elapsed >= phase_start + Duration::from_millis(750)
                        && elapsed <= phase_end
                        && monitor.state == SpectrumState::Fresh
                        && capture.is_some_and(|at| {
                            at >= launched + phase_start + Duration::from_millis(500)
                                && observed.duration_since(at) <= Duration::from_millis(250)
                        });
                    // Independent logarithmic band oracle, not the analyzer's band_edges().
                    let column = |hz: f64| ((hz / 20.).ln() / 1000_f64.ln() * 64.).floor() as usize;
                    let height = |x: usize, rgb: [u8; 3]| {
                        (0..128)
                            .filter(|y| pixels[(y * 128 + x) * 4..][..3] == rgb)
                            .count()
                    };
                    let left = height(column(750.), [255, 0, 0]);
                    let right = height(64 + column(3000.), [0, 0, 255]);
                    let expected = if phase < 3 {
                        phase % 3
                    } else {
                        [1, 0, 2][phase % 3]
                    };
                    let monitor_matches = match expected {
                        0 => monitor.rms[0] > 0.2 && monitor.rms[1] < 0.01,
                        1 => monitor.rms[1] > 0.2 && monitor.rms[0] < 0.01,
                        _ => monitor.rms.iter().all(|value| *value < 0.001),
                    };
                    let matched = in_window
                        && monitor_matches
                        && match expected {
                            0 => (58..=70).contains(&left) && channel_black(&pixels, 64..128),
                            1 => (58..=70).contains(&right) && channel_black(&pixels, 0..64),
                            _ => pixels
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .all(|p| p[..3] == [0, 0, 0]),
                        };
                    if matched {
                        if startup_muted {
                            anyhow::ensure!(
                                owned_sink_inputs(&sink)?.len() == 1,
                                "muted page introduced authored native playback"
                            );
                        }
                        eprintln!(
                            "monitor-web-wgpu phase={phase} gpu_ms={} monitor_capture_ms={} monitor_state={:?} nominal_ms={}..{} left_height={left} right_height={right}",
                            elapsed.as_millis(),
                            capture
                                .expect("matched fresh timestamp")
                                .duration_since(launched)
                                .as_millis(),
                            monitor.state,
                            phase_start.as_millis(),
                            phase_end.as_millis()
                        );
                        phase += 1;
                    }
                }
                std::thread::sleep(playback.update_interval());
            }
            anyhow::ensure!(
                phase == 6,
                "only {phase}/6 independently observed PCM/image phases"
            );
            Ok(())
        })();
        let cleanup = (|| -> Result<()> {
            if producer.try_wait()?.is_none() {
                producer.kill()?;
            }
            producer.wait()?;
            Ok(())
        })();
        let result = finish(proof, cleanup);
        if startup_muted {
            let deadline = Instant::now() + Duration::from_secs(1);
            let quiet = (|| -> Result<()> {
                while !owned_sink_inputs(&sink)?.is_empty() {
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "external producer input survived shutdown"
                    );
                    playback.update()?;
                    std::thread::sleep(playback.update_interval());
                }
                eprintln!(
                    "startup-mute native stream counts:0 authored,1 external during fresh reaction,0 after producer stop"
                );
                Ok(())
            })();
            finish(result, quiet)
        } else {
            result
        }
    })();
    let cleanup = playback.stop();
    finish(result, cleanup)
}

fn channel_black(pixels: &[u8], columns: std::ops::Range<usize>) -> bool {
    (0..128).all(|y| {
        columns
            .clone()
            .all(|x| pixels[(y * 128 + x) * 4..][..3] == [0, 0, 0])
    })
}
#[test]
fn opposite_channel_oracle_rejects_duplicate_tone_at_any_band() {
    let mut pixels = vec![0; 128 * 128 * 4];
    assert!(channel_black(&pixels, 64..128));
    // The previously unchecked blue750Hz duplicate, not the expected R3000Hz bin.
    pixels[(127 * 128 + 97) * 4 + 2] = 255;
    assert!(!channel_black(&pixels, 64..128));
    pixels.fill(0);
    pixels[(127 * 128 + 46) * 4] = 255;
    assert!(!channel_black(&pixels, 0..64));
}

#[test]
#[ignore = "requires explicit test-owned Pulse sink, enforced CEF helper/runtime"]
fn actual_authored_web_pcm_to_native_playback_to_independent_monitor() -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit test-owned sink required")?;
    anyhow::ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let helper = std::env::var_os("WLR_CEF_HELPER").context("WLR_CEF_HELPER required")?;
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("WLR_CEF_RUNTIME required")?;
    let path = std::env::temp_dir().join(format!("wlr-web-authored-pcm-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let fixture = Fixture(path);
    let authored = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-playback");
    for name in ["index.html", "main.js"] {
        fs::copy(authored.join(name), fixture.0.join(name))?;
    }
    write_authored_wav(&fixture.0.join("tone.wav"))?;
    let config = CefConfig::new(Path::new(&helper), Path::new(&runtime))?
        .with_timeout(Duration::from_secs(15))?
        .with_local_audio();
    let mut monitor = MonitorCapture::new(MonitorTarget::MonitorSource(format!("{sink}.monitor")))?;
    let result = (|| -> Result<()> {
        // Initialize GPU before authored PCM starts; cold adapter setup must not
        // starve the browser's bounded200ms audio ingress during fault injection.
        let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
        let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
        let assets = WebAssets::open(&fixture.0, "index.html")?;
        let proof_started = Instant::now();
        let mut playback = WebPlayback::launch(&config, assets, Viewport::new(128, 128)?)?;
        playback.attach_playback(wlr_audio::PlaybackOptions {
            sink: Some(sink.clone()),
            volume: 0.5,
            muted: false,
        });
        let proof = (|| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut sustained = SustainedWindows::default();
            let mut pcm_generation = None;
            while Instant::now() < deadline {
                playback.update()?;
                let snapshot = monitor.snapshot(Instant::now());
                let status = playback
                    .pcm
                    .as_ref()
                    .context("positive PCM route missing")?
                    .status();
                anyhow::ensure!(!status.1, "positive PCM phase became terminal");
                if let Some(generation) = status.0 {
                    let expected = *pcm_generation.get_or_insert(generation);
                    anyhow::ensure!(generation == expected, "positive PCM generation changed");
                }
                let band = |hz: f64| ((hz / 20.).ln() / 1000_f64.ln() * 64.).floor() as usize;
                let peak = |values: &[f32; 64]| {
                    values
                        .iter()
                        .enumerate()
                        .max_by(|a, b| a.1.total_cmp(b.1))
                        .map(|(i, _)| i)
                        .unwrap()
                };
                let valid = snapshot.state == SpectrumState::Fresh
                    && snapshot.captured_at.is_some_and(|at| at >= proof_started)
                    && (0.070..=0.105).contains(&snapshot.rms[0])
                    && (0.030..=0.055).contains(&snapshot.rms[1])
                    && peak(&snapshot.left).abs_diff(band(440.)) <= 1
                    && peak(&snapshot.right).abs_diff(band(1760.)) <= 1;
                if sustained.observe(
                    snapshot.generation,
                    snapshot.sequence,
                    snapshot.captured_at,
                    valid,
                ) {
                    eprintln!(
                        "authored-web-pcm→native→MONITOR rms={:?} peak_bands={}/{} generation={} sequence={} unique_windows={} capture_span_ms={}",
                        snapshot.rms,
                        peak(&snapshot.left),
                        peak(&snapshot.right),
                        snapshot.generation,
                        snapshot.sequence,
                        sustained.count,
                        snapshot
                            .captured_at
                            .expect("valid capture")
                            .duration_since(sustained.since.expect("valid span origin"))
                            .as_millis()
                    );
                    return prove_fault_isolated_from_paint(
                        &mut playback,
                        &monitor,
                        &sink,
                        &gpu,
                        &mut renderer,
                    );
                }
                std::thread::sleep(playback.update_interval());
            }
            bail!(
                "authored web PCM did not produce declared stereo RMS/bands on owned MONITOR: {:?}",
                monitor.failure_reason()
            )
        })();
        let cleanup = playback.stop();
        finish(proof, cleanup)
    })();
    let cleanup = monitor.stop().map_err(anyhow::Error::from);
    finish(result, cleanup)
}

fn owned_sink_inputs(sink: &str) -> Result<Vec<u32>> {
    let list = |kind: &str| -> Result<String> {
        let result = Command::new("/usr/bin/timeout")
            .args(["2s", "/usr/bin/pactl", "list", "short", kind])
            .output()?;
        anyhow::ensure!(
            result.status.success(),
            "bounded ownedsink inventory failed"
        );
        Ok(String::from_utf8(result.stdout)?)
    };
    let sinks = list("sinks")?;
    let sink_index = sinks
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink).then_some(index)
        })
        .context("test-owned sink missing")?;
    list("sink-inputs")?
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink_index).then(|| index.parse::<u32>())
        })
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)
}
fn prove_fault_isolated_from_paint(
    playback: &mut WebPlayback,
    monitor: &MonitorCapture,
    sink: &str,
    gpu: &wlr_render::Gpu,
    renderer: &mut wlr_render::FrameRenderer,
) -> Result<()> {
    let helper = std::env::var_os("WLR_AUDIO_KILL_INPUT_HELPER")
        .context("trusted exact-index kill helper required for native fault proof")?;
    let inputs = owned_sink_inputs(sink)?;
    anyhow::ensure!(
        inputs.len() == 1,
        "fault injection requires exactly one ownedsink stream"
    );
    let initial = playback.pcm.as_ref().context("PCM route missing")?.status();
    anyhow::ensure!(
        initial.0.is_some() && !initial.1,
        "positive PCM route not active"
    );
    let native_generation = playback
        .pcm
        .as_ref()
        .and_then(|pcm| pcm.native_snapshot())
        .context("positive native generation missing")?
        .generation;
    let killed = Instant::now();
    let mut child = Command::new("/usr/bin/timeout")
        .arg("4s")
        .arg(helper)
        .arg(inputs[0].to_string())
        .stdin(Stdio::null())
        .spawn()?;
    let removal = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            // Continue servicing production ingress while the native helper verifies
            // removal (its own3s deadline); no test-induced PCM starvation.
            playback.update()?;
            if let Some(status) = child.try_wait()? {
                anyhow::ensure!(status.success(), "owned sink-input kill helper failed");
                return Ok(());
            }
            anyhow::ensure!(Instant::now() < deadline, "native kill helper exceeded4s");
            std::thread::sleep(playback.update_interval());
        }
    })();
    let cleanup = (|| -> Result<()> {
        if child.try_wait()?.is_none() {
            child.kill()?;
        }
        child.wait()?;
        Ok(())
    })();
    finish(removal, cleanup)?;
    anyhow::ensure!(
        owned_sink_inputs(sink)?.is_empty(),
        "retirement did not expose native0 before recovery"
    );
    let band = |hz: f64| ((hz / 20.).ln() / 1000_f64.ln() * 64.).floor() as usize;
    let peak = |values: &[f32; 64]| {
        values
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map(|(i, _)| i)
            .unwrap()
    };
    let deadline = killed + Duration::from_secs(5);
    let mut resized = false;
    let mut painted = None;
    let mut quiet_at = None;
    let mut recovered = SustainedWindows::default();
    let mut new_native_generation = None;
    while Instant::now() < deadline {
        playback.update()?;
        let pcm = playback.pcm.as_ref().context("PCM route lost")?;
        let status = pcm.status();
        anyhow::ensure!(
            status.0 == initial.0,
            "operational fault unexpectedly changed authored wire generation"
        );
        if !resized {
            playback.resize_scaled(wlr_web::CefViewport::new([129, 128], 120)?)?;
            resized = true;
        }
        if let Some(frame) = playback.take_frame() {
            if frame.width == 129 && frame.generation == playback.generation {
                renderer.upload(gpu, view(&frame)?)?;
                let pixels = renderer.capture(gpu, [129, 128])?;
                anyhow::ensure!(
                    pixels
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| p[..3] == [18, 52, 86]),
                    "authored postfault paint differs"
                );
                painted = Some((frame.sequence, frame.generation));
            }
            playback.recycle_paint(frame)?;
        }

        let snapshot = monitor.snapshot(Instant::now());
        if quiet_at.is_none()
            && snapshot.state == SpectrumState::Fresh
            && snapshot.captured_at.is_some_and(|at| at >= killed)
            && snapshot.rms.iter().all(|rms| *rms < 0.001)
        {
            let at = snapshot.captured_at.expect("Fresh quiet capture");
            anyhow::ensure!(
                at.duration_since(killed) <= Duration::from_secs(1),
                "old audio tail exceeded1s"
            );
            quiet_at.get_or_insert(at);
        }
        let native = playback.pcm.as_ref().and_then(|pcm| pcm.native_snapshot());
        let healthy = native.as_ref().is_some_and(|native| {
            native.generation != native_generation
                && native.state == wlr_audio::PlaybackState::Playing
                && native.underruns == 0
                && native.error.is_none()
        });
        let valid = healthy
            && quiet_at.is_some()
            && snapshot.state == SpectrumState::Fresh
            && snapshot.captured_at.is_some_and(|at| at >= killed)
            && (0.070..=0.105).contains(&snapshot.rms[0])
            && (0.030..=0.055).contains(&snapshot.rms[1])
            && peak(&snapshot.left).abs_diff(band(440.)) <= 1
            && peak(&snapshot.right).abs_diff(band(1760.)) <= 1;
        if recovered.observe(
            snapshot.generation,
            snapshot.sequence,
            snapshot.captured_at,
            valid,
        ) {
            new_native_generation = native.map(|native| native.generation);
            break;
        }
        std::thread::sleep(playback.update_interval());
    }
    let ids = owned_sink_inputs(sink)?;
    anyhow::ensure!(
        ids.len() == 1 && ids[0] != inputs[0],
        "recovery did not create exactly one NEW native input"
    );
    anyhow::ensure!(
        painted.is_some() && quiet_at.is_some() && new_native_generation.is_some(),
        "daily recovery paint/native0/quiet/freshnative proof incomplete"
    );
    eprintln!(
        "WEBPCM daily fault old_input={} old_native_generation={native_generation} new_input={} new_native_generation={new_native_generation:?} wire_generation={:?} tail_ms={} recovery_ms={} new_authored_paint={painted:?} capture_span>=500ms",
        inputs[0],
        ids[0],
        initial.0,
        quiet_at.unwrap().duration_since(killed).as_millis(),
        killed.elapsed().as_millis()
    );
    Ok(())
}

#[derive(Default)]
struct SustainedWindows {
    last: Option<(u64, u64)>,
    since: Option<Instant>,
    count: usize,
}
impl SustainedWindows {
    fn observe(
        &mut self,
        generation: u64,
        sequence: u64,
        captured_at: Option<Instant>,
        valid: bool,
    ) -> bool {
        if self.last.is_some_and(|(old, _)| old != generation) {
            *self = Self::default();
        }
        let is_new = self.last.is_none_or(|(_, old)| sequence > old);
        if is_new {
            self.last = Some((generation, sequence));
        }
        if !valid || captured_at.is_none() {
            self.since = None;
            self.count = 0;
            return false;
        }
        if !is_new {
            return false;
        }
        let captured_at = captured_at.expect("valid window has capture timestamp");
        let since = *self.since.get_or_insert(captured_at);
        self.count += 1;
        self.count >= 5
            && captured_at
                .checked_duration_since(since)
                .is_some_and(|span| span >= Duration::from_millis(500))
    }
}
#[test]
fn sustained_positive_needs_unique_capture_span_and_resets_after_mismatch_or_generation() {
    let now = Instant::now();
    let mut run = SustainedWindows::default();
    for sequence in 1..=5 {
        assert!(!run.observe(
            1,
            sequence,
            Some(now + Duration::from_millis(sequence * 40)),
            true
        ));
    }
    // Repeated snapshot cannot advance the proof even with an invented later timestamp.
    assert!(!run.observe(1, 5, Some(now + Duration::from_secs(2)), true));
    assert!(!run.observe(1, 6, Some(now + Duration::from_millis(539)), true));
    assert!(run.observe(1, 7, Some(now + Duration::from_millis(540)), true));
    assert!(!run.observe(1, 8, Some(now + Duration::from_millis(600)), false));
    assert!(!run.observe(1, 9, Some(now + Duration::from_millis(1200)), true));
    assert_eq!(run.count, 1);
    assert!(!run.observe(2, 1, Some(now + Duration::from_millis(2000)), true));
    assert_eq!(run.count, 1);
    assert_eq!(run.since, Some(now + Duration::from_millis(2000)));
}

fn write_authored_wav(path: &Path) -> Result<()> {
    let mut wav = std::io::BufWriter::new(
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?,
    );
    let bytes = 48_000_u32 * 2 * 2;
    wav.write_all(b"RIFF")?;
    wav.write_all(&(36 + bytes).to_le_bytes())?;
    wav.write_all(b"WAVEfmt ")?;
    wav.write_all(&16_u32.to_le_bytes())?;
    wav.write_all(&1_u16.to_le_bytes())?;
    wav.write_all(&2_u16.to_le_bytes())?;
    wav.write_all(&48_000_u32.to_le_bytes())?;
    wav.write_all(&192_000_u32.to_le_bytes())?;
    wav.write_all(&4_u16.to_le_bytes())?;
    wav.write_all(&16_u16.to_le_bytes())?;
    wav.write_all(b"data")?;
    wav.write_all(&bytes.to_le_bytes())?;
    // Authored input amplitudes before measuring: L440Hz=.25,R1760Hz=.125.
    // Host gain=.5 => expected monitor RMS .088388/.044194, fixed tolerances below.
    for frame in 0..48_000 {
        for (hz, amplitude) in [(440., 0.25), (1760., 0.125)] {
            let value = (amplitude
                * (std::f32::consts::TAU * hz * frame as f32 / 48_000.).sin()
                * 32767.) as i16;
            wav.write_all(&value.to_le_bytes())?;
        }
    }
    wav.flush()?;
    drop(wav);
    Ok(())
}

struct PrivateFixture(std::path::PathBuf);
impl PrivateFixture {
    fn new(name: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for PrivateFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
