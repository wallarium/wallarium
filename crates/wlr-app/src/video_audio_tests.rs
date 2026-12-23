use super::*;
use std::{fs, os::unix::fs::DirBuilderExt, process::Command};

#[path = "video_audio_recovery_tests.rs"]
mod recovery_tests;

#[test]
#[ignore = "requires an explicitly owned Pulse sink and real audio/video project"]
fn common_poll_preserves_real_decoder_cleanup_failures_and_only_operational_faults_fall_back()
-> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit owned sink required")?;
    anyhow::ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    let project =
        std::env::var_os("WLR_AUDIO_GROUP_PROJECT").context("real audio/video project required")?;
    let root = std::path::Path::new(&project).canonicalize()?;
    let metadata = wlr_content::load_project(&root)?;
    anyhow::ensure!(
        metadata.kind() == wlr_content::ProjectKind::Video,
        "video project required"
    );
    for fault in [
        wlr_video::AudioTestFault::DecoderPanic,
        wlr_video::AudioTestFault::DecoderCleanup,
        wlr_video::AudioTestFault::DecoderTimeout,
        wlr_video::AudioTestFault::OperationalDecode,
    ] {
        let mut playback = LiveVideoPlayback::new(
            wlr_content::open_project_file(&root, metadata.file())?,
            Some(wlr_audio::PlaybackOptions {
                sink: Some(sink.clone()),
                volume: 0.2,
                muted: false,
            }),
        )?;
        let proof = (|| -> Result<()> {
            let LiveVideoPlayback::Audio { session, .. } = &mut playback else {
                bail!("audio stream required")
            };
            session.inject_audio_test_fault(fault)?;
            if matches!(fault, wlr_video::AudioTestFault::OperationalDecode) {
                anyhow::ensure!(
                    playback.poll(Duration::ZERO)?.is_none(),
                    "first operational poll transitions to anchored fallback"
                );
                let LiveVideoPlayback::Audio { session, fallback } = &playback else {
                    unreachable!()
                };
                anyhow::ensure!(*fallback, "successful retirement must permit fallback");
                let retired = session.playback_snapshot();
                eprintln!(
                    "IR03 retirement availability retained: state={:?}, diagnostic={:?}",
                    retired.state, retired.error
                );
                anyhow::ensure!(
                    owned_sink_input_count(&sink)? == 0,
                    "native input remained after successful retirement"
                );
                let anchor = retired.played.context("fallback clock anchor")?;
                let started = Instant::now();
                let mut last = anchor;
                let mut frames = 0;
                while started.elapsed() < Duration::from_millis(400) {
                    if let Some(frame) = playback.poll(started.elapsed())? {
                        anyhow::ensure!(
                            frame.pts >= anchor,
                            "fallback reset behind its clock anchor"
                        );
                        frames += 1;
                    }
                    let LiveVideoPlayback::Audio { session, fallback } = &playback else {
                        unreachable!()
                    };
                    let snapshot = session.playback_snapshot();
                    let clock = snapshot.played.context("fallback clock disappeared")?;
                    anyhow::ensure!(*fallback && clock >= last, "fallback clock moved backwards");
                    anyhow::ensure!(
                        matches!(
                            snapshot.state,
                            wlr_audio::PlaybackState::Stopped | wlr_audio::PlaybackState::Failed
                        ) && snapshot.queued_frames == 0,
                        "retired audio must remain terminal with no queued PCM: {snapshot:?}"
                    );
                    anyhow::ensure!(
                        owned_sink_input_count(&sink)? == 0,
                        "native audio input reopened during fallback"
                    );
                    last = clock;
                    std::thread::sleep(Duration::from_millis(10));
                }
                anyhow::ensure!(
                    frames > 0 && last > anchor,
                    "anchored fallback did not advance video"
                );
                eprintln!(
                    "IR03 real common.poll operational fault: anchor={anchor:?}, last={last:?}, video_frames={frames}, native audio inputs remained0, terminal availability retained"
                );
            } else {
                for attempt in 0..2 {
                    let error = match playback.poll(Duration::from_millis(attempt)) {
                        Err(error) => error,
                        Ok(_) => bail!("real decoder cleanup failure must escape common.poll"),
                    };
                    anyhow::ensure!(
                        matches!(
                            error.downcast_ref::<wlr_video::VideoAudioError>(),
                            Some(wlr_video::VideoAudioError::Cleanup(_))
                        ),
                        "initial cleanup type lost: {error:#}"
                    );
                    let LiveVideoPlayback::Audio { fallback, .. } = &playback else {
                        unreachable!()
                    };
                    anyhow::ensure!(
                        !fallback,
                        "cleanup failure was silently converted to video fallback"
                    );
                }
                let LiveVideoPlayback::Audio { session, .. } = &mut playback else {
                    unreachable!()
                };
                for _ in 0..2 {
                    anyhow::ensure!(
                        matches!(
                            session.enter_video_fallback(),
                            Err(wlr_video::VideoAudioError::Cleanup(_))
                        ),
                        "session retirement fault must remain sticky even after worker eventually joins"
                    );
                }
                eprintln!(
                    "IR03 real common.poll {fault:?}: first/repeated typed Cleanup, fallbackfalse, explicit repeated retirement Cleanup"
                );
            }
            Ok(())
        })();
        // Panic/cleanup fixtures intentionally preserve a cleanup diagnostic while
        // still retiring all real children. A timeout worker may now join normally.
        let cleanup = playback.stop();
        if matches!(
            fault,
            wlr_video::AudioTestFault::OperationalDecode
                | wlr_video::AudioTestFault::DecoderTimeout
        ) {
            crate::web::finish(proof, cleanup)?;
        } else {
            proof?;
            let error = match cleanup {
                Err(error) => error,
                Ok(()) => {
                    bail!("injected cleanup failure must remain visible on explicit owner stop")
                }
            };
            anyhow::ensure!(
                error.downcast_ref::<wlr_video::VideoAudioError>().is_some(),
                "typed explicit cleanup diagnostic lost"
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires explicit test-owned Pulse sink, FFmpeg and Vulkan"]
fn actual_audio_master_marker_pixels_track_independent_monitor_transitions() -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit test-owned sink required")?;
    anyhow::ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    struct Fixture(std::path::PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let directory = std::env::temp_dir().join(format!("wlr-av-marker-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&directory)?;
    let root = Fixture(directory);
    let path = root.0.join("marker.mkv");
    let status = Command::new("/usr/bin/ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=16x16:r=20:d=1.2,drawbox=c=red:t=fill:enable='gte(mod(t,0.6),0.3)'",
            "-f",
            "lavfi",
            "-i",
            "aevalsrc=if(gte(mod(t\\,0.6)\\,0.3)\\,0.5*sin(2*PI*750*t)\\,0):s=48000:d=1.2",
            "-c:v",
            "ffv1",
            "-pix_fmt",
            "bgr0",
            "-threads",
            "1",
            "-c:a",
            "pcm_f32le",
            "-y",
        ])
        .arg(&path)
        .status()?;
    anyhow::ensure!(status.success(), "marker fixture generation failed");
    let mut monitor = wlr_audio::MonitorCapture::new(wlr_audio::MonitorTarget::MonitorSource(
        format!("{sink}.monitor"),
    ))?;
    let result = (|| -> Result<()> {
        let mut playback = LiveVideoPlayback::new(
            File::open(&path)?,
            Some(wlr_audio::PlaybackOptions {
                sink: Some(sink.clone()),
                volume: 0.5,
                muted: false,
            }),
        )?;
        let proof = (|| -> Result<()> {
            anyhow::ensure!(playback.has_audio_master(), "fixture audio stream missing");
            let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
            let mut renderer =
                wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
            let started = Instant::now();
            let mut visual = None;
            let mut audible = None;
            let mut visual_edges = Vec::new();
            let mut audible_edges = Vec::new();
            let mut initial_black = false;
            let mut initial_fresh_silence = false;
            let mut last_clock = Duration::ZERO;
            while started.elapsed() < Duration::from_secs(8) {
                if let Some(on) =
                    tick_pixels(&mut playback, &mut renderer, &gpu, started.elapsed())?
                {
                    if visual.is_none() {
                        initial_black = !on;
                    }
                    if visual.is_some_and(|old| old != on) {
                        visual_edges.push((on, Instant::now()));
                    }
                    visual = Some(on);
                }
                let snapshot = monitor.snapshot(Instant::now());
                if snapshot.state == wlr_audio::SpectrumState::Fresh {
                    let on = snapshot.rms[0] > 0.05;
                    if audible.is_none() {
                        initial_fresh_silence = !on;
                    }
                    if audible.is_some_and(|old| old != on) {
                        audible_edges.push((on, Instant::now()));
                    }
                    audible = Some(on);
                }
                let session = healthy_session(&playback)?;
                if let Some(clock) = session.playback_snapshot().played {
                    anyhow::ensure!(clock >= last_clock, "audio clock moved backwards");
                    last_clock = clock;
                }
                if visual_edges.len() >= 12
                    && audible_edges.len() >= 12
                    && session.completed_loops() >= 3
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(34));
            }
            anyhow::ensure!(
                initial_black && initial_fresh_silence,
                "initial GPU black/Fresh monitor silence baseline missing"
            );
            anyhow::ensure!(
                visual_edges.len() >= 12 && audible_edges.len() >= 12,
                "need12 ordered edges across three complete cycles: visual {}, audible {}",
                visual_edges.len(),
                audible_edges.len()
            );
            let loops = healthy_session(&playback)?.completed_loops();
            anyhow::ensure!(
                loops >= 3 && last_clock >= Duration::from_millis(3600),
                "three full cycles not completed: loops={loops}, clock={last_clock:?}"
            );
            let mut max_lag = Duration::ZERO;
            // Ordered one-to-one matching: no nearest-neighbor reuse or cycle alias.
            for (index, ((visual_on, at), (audio_on, other))) in
                visual_edges.iter().zip(&audible_edges).take(12).enumerate()
            {
                anyhow::ensure!(visual_on == audio_on, "edge{index} polarity mismatch");
                let lag = at
                    .duration_since(started)
                    .abs_diff(other.duration_since(started));
                anyhow::ensure!(
                    lag <= Duration::from_millis(200),
                    "edge{index} actual pixel/monitor lag {lag:?}"
                );
                max_lag = max_lag.max(lag);
                eprintln!(
                    "AV pair={index} on={visual_on} gpu_ms={} monitor_ms={} lag_ms={:.3}",
                    at.duration_since(started).as_millis(),
                    other.duration_since(started).as_millis(),
                    lag.as_secs_f64() * 1000.
                );
            }
            eprintln!(
                "AV normal loops={loops} clock={last_clock:?} max_lag={max_lag:?}; no underflow/fallback"
            );

            if let LiveVideoPlayback::Audio { session, .. } = &mut playback {
                session.pause();
            }
            let paused_pixels = renderer.capture(&gpu, [16, 16])?;
            // Allow cork propagation, then demand a stable clock/image and drained silence.
            let pause_started = Instant::now();
            let mut anchor = None;
            let mut drained = QuietWindows::default();
            while pause_started.elapsed() < Duration::from_millis(650) {
                tick_pixels(&mut playback, &mut renderer, &gpu, started.elapsed())?;
                let session = healthy_session(&playback)?;
                let clock = session
                    .playback_snapshot()
                    .played
                    .context("paused clock missing")?;
                if pause_started.elapsed() >= Duration::from_millis(150) {
                    let anchor = *anchor.get_or_insert(clock);
                    anyhow::ensure!(
                        clock.abs_diff(anchor) <= Duration::from_millis(30),
                        "paused clock advanced"
                    );
                    anyhow::ensure!(
                        renderer.capture(&gpu, [16, 16])? == paused_pixels,
                        "paused GPU image changed"
                    );
                    let snapshot = monitor.snapshot(Instant::now());
                    drained.observe(snapshot, pause_started + Duration::from_millis(150))?;
                }
                std::thread::sleep(Duration::from_millis(34));
            }
            drained.finish(pause_started + Duration::from_millis(500))?;
            let anchor = anchor.context("pause anchor missing")?;
            if let LiveVideoPlayback::Audio { session, .. } = &mut playback {
                session.start();
            }
            await_red_pair(
                &mut playback,
                &mut renderer,
                &gpu,
                &monitor,
                started,
                anchor,
            )?;
            eprintln!("AV pause/resume anchored={anchor:?}, stable GPU and drained monitor");

            playback.stop()?;
            let stop_started = Instant::now();
            let mut stopped_silent = QuietWindows::default();
            while stop_started.elapsed() < Duration::from_millis(650) {
                let snapshot = monitor.snapshot(Instant::now());
                stopped_silent.observe(snapshot, stop_started + Duration::from_millis(150))?;
                std::thread::sleep(Duration::from_millis(34));
            }
            stopped_silent.finish(stop_started + Duration::from_millis(500))?;
            // Old source is explicitly stopped before the new owned session exists.
            playback = LiveVideoPlayback::new(
                File::open(&path)?,
                Some(wlr_audio::PlaybackOptions {
                    sink: Some(sink.clone()),
                    volume: 0.5,
                    muted: false,
                }),
            )?;
            await_red_pair(
                &mut playback,
                &mut renderer,
                &gpu,
                &monitor,
                Instant::now(),
                Duration::ZERO,
            )?;
            eprintln!(
                "AV explicit stop/restart: old monitor drained, new session first marker paired"
            );
            Ok(())
        })();
        let cleanup = playback.stop();
        crate::web::finish(proof, cleanup)
    })();
    let cleanup = monitor.stop().map_err(anyhow::Error::from);
    crate::web::finish(result, cleanup)
}

fn healthy_session(playback: &LiveVideoPlayback) -> Result<&wlr_video::VideoAudioSession> {
    let LiveVideoPlayback::Audio { session, fallback } = playback else {
        bail!("audio route lost");
    };
    let snapshot = session.playback_snapshot();
    anyhow::ensure!(
        !fallback && snapshot.error.is_none(),
        "normal AV proof became unavailable: {snapshot:?}, fallback={fallback}"
    );
    Ok(session)
}
#[derive(Debug, Default)]
struct TickWork {
    count: u64,
    previous: Option<Instant>,
    max_gap: Duration,
    poll_total: Duration,
    poll_max: Duration,
    readback_total: Duration,
    readback_max: Duration,
}
#[derive(Debug, Clone, Copy)]
struct ObservedPixels {
    on: bool,
    source_pts: i64,
    captured_at: Instant,
}
fn measured_tick_pixels(
    playback: &mut LiveVideoPlayback,
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    elapsed: Duration,
    work: &mut TickWork,
) -> Result<Option<ObservedPixels>> {
    let start = Instant::now();
    if let Some(previous) = work.previous {
        work.max_gap = work.max_gap.max(start.duration_since(previous));
    }
    work.previous = Some(start);
    work.count = work.count.saturating_add(1);
    let frame = playback.poll(elapsed)?;
    let poll = start.elapsed();
    work.poll_total = work.poll_total.saturating_add(poll);
    work.poll_max = work.poll_max.max(poll);
    if let Some(frame) = frame {
        let capture = Instant::now();
        renderer.upload(gpu, view(&frame))?;
        let pixels = renderer.capture(gpu, [16, 16])?;
        let readback = capture.elapsed();
        work.readback_total = work.readback_total.saturating_add(readback);
        work.readback_max = work.readback_max.max(readback);
        return Ok(Some(ObservedPixels {
            on: pixels[0] > 180 && pixels[1] < 40 && pixels[2] < 40,
            source_pts: frame.source_pts,
            captured_at: Instant::now(),
        }));
    }
    Ok(None)
}
fn tick_pixels(
    playback: &mut LiveVideoPlayback,
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    elapsed: Duration,
) -> Result<Option<bool>> {
    if let Some(frame) = playback.poll(elapsed)? {
        renderer.upload(gpu, view(&frame))?;
        let pixels = renderer.capture(gpu, [16, 16])?;
        return Ok(Some(pixels[0] > 180 && pixels[1] < 40 && pixels[2] < 40));
    }
    Ok(None)
}
fn await_red_pair(
    playback: &mut LiveVideoPlayback,
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    monitor: &wlr_audio::MonitorCapture,
    source: Instant,
    anchor: Duration,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut red = None;
    let mut tone = None;
    while Instant::now() < deadline {
        if tick_pixels(playback, renderer, gpu, source.elapsed())? == Some(true) {
            red.get_or_insert(Instant::now());
        }
        let snapshot = monitor.snapshot(Instant::now());
        if snapshot.state == wlr_audio::SpectrumState::Fresh && snapshot.rms[0] > 0.05 {
            tone.get_or_insert(Instant::now());
        }
        let session = healthy_session(playback)?;
        if let (Some(red), Some(tone)) = (red, tone) {
            anyhow::ensure!(
                if red >= tone {
                    red.duration_since(tone)
                } else {
                    tone.duration_since(red)
                } <= Duration::from_millis(200),
                "resumed/restarted pixel and monitor marker differ"
            );
            anyhow::ensure!(
                session
                    .playback_snapshot()
                    .played
                    // The pause falls about 100 ms into the 300 ms before the marker.
                    .is_some_and(|clock| clock >= anchor + Duration::from_millis(100)),
                "resume did not advance anchored clock"
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(34));
    }
    bail!("no resumed/restarted marker pair")
}

#[derive(Default)]
struct QuietWindows {
    generation: Option<u64>,
    sequence: Option<u64>,
    count: usize,
    last_capture: Option<Instant>,
}
impl QuietWindows {
    fn observe(&mut self, snapshot: wlr_audio::SpectrumSnapshot, cutoff: Instant) -> Result<()> {
        if snapshot.state != wlr_audio::SpectrumState::Fresh {
            return Ok(());
        }
        let Some(captured_at) = snapshot.captured_at.filter(|at| *at >= cutoff) else {
            return Ok(());
        };
        anyhow::ensure!(
            self.generation
                .is_none_or(|generation| generation == snapshot.generation),
            "monitor generation changed during quiet observation"
        );
        if self
            .sequence
            .is_some_and(|sequence| snapshot.sequence <= sequence)
        {
            return Ok(());
        }
        anyhow::ensure!(
            snapshot.rms.iter().all(|value| *value < 0.001),
            "tone after pause/stop cutoff: {:?}",
            snapshot.rms
        );
        self.generation = Some(snapshot.generation);
        self.sequence = Some(snapshot.sequence);
        self.count += 1;
        self.last_capture = Some(captured_at);
        Ok(())
    }
    fn finish(&self, observed_through: Instant) -> Result<()> {
        anyhow::ensure!(
            self.count >= 5 && self.last_capture.is_some_and(|at| at >= observed_through),
            "need >=5 distinct Fresh quiet windows throughout pause/stop observation, count={}",
            self.count
        );
        Ok(())
    }
}
#[test]
fn quiet_oracle_rejects_later_tone_and_never_counts_repeated_or_pre_cutoff_snapshot() {
    let now = Instant::now();
    let mut quiet = QuietWindows::default();
    let mut snapshot = wlr_audio::SpectrumSnapshot::zero(wlr_audio::SpectrumState::Fresh, 1);
    snapshot.captured_at = Some(now - Duration::from_millis(1));
    quiet.observe(snapshot, now).unwrap();
    assert_eq!(quiet.count, 0);
    snapshot.captured_at = Some(now);
    snapshot.sequence = 1;
    quiet.observe(snapshot, now).unwrap();
    quiet.observe(snapshot, now).unwrap();
    assert_eq!(quiet.count, 1);
    snapshot.sequence = 2;
    snapshot.rms[0] = 0.2;
    assert!(quiet.observe(snapshot, now).is_err());
    assert!(quiet.finish(now).is_err());
}

fn owned_sink_input_count(sink: &str) -> Result<usize> {
    let list = |kind: &str| -> Result<String> {
        let output = Command::new("/usr/bin/timeout")
            .args(["2s", "/usr/bin/pactl", "list", "short", kind])
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "bounded owned-sink inventory failed"
        );
        Ok(String::from_utf8(output.stdout)?)
    };
    let sinks = list("sinks")?;
    let index = sinks
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink).then_some(index)
        })
        .context("owned test sink missing")?;
    Ok(list("sink-inputs")?
        .lines()
        .filter(|line| line.split_whitespace().nth(1) == Some(index))
        .count())
}

struct ResyncFixture(std::path::PathBuf);
impl ResyncFixture {
    fn new(label: &str) -> Result<Self> {
        let directory =
            std::env::temp_dir().join(format!("wlr-av-resync-{label}-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        let fixture = Self(directory);
        let status = Command::new("/usr/bin/timeout").args(["10s", "/usr/bin/ffmpeg", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
            "color=c=black:s=16x16:r=20:d=2,drawbox=c=red:t=fill:enable='between(t,0.3,0.55)+between(t,0.9,1.15)+between(t,1.5,1.75)'",
            "-f", "lavfi", "-i", "aevalsrc=if(between(t\\,0.3\\,0.6)+between(t\\,0.9\\,1.2)+between(t\\,1.5\\,1.8)\\,0.5*sin(2*PI*750*t)\\,0):s=48000:d=2.3",
            "-c:v", "ffv1", "-pix_fmt", "bgr0", "-threads", "1", "-c:a", "pcm_f32le", "-y"])
            .arg(fixture.0.join("marker.mkv")).status()?;
        anyhow::ensure!(
            status.success(),
            "bounded unequal-duration fixture generation failed"
        );
        Ok(fixture)
    }
    fn open(&self, sink: &str) -> Result<LiveVideoPlayback> {
        LiveVideoPlayback::new(
            File::open(self.0.join("marker.mkv"))?,
            Some(wlr_audio::PlaybackOptions {
                sink: Some(sink.to_owned()),
                volume: 0.5,
                muted: false,
            }),
        )
    }
}
impl Drop for ResyncFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn resync_sink() -> Result<String> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit owned sink required")?;
    anyhow::ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    anyhow::ensure!(
        owned_sink_input_count(&sink)? == 0,
        "owned sink must start idle"
    );
    Ok(sink)
}
fn audio_session_mut(
    playback: &mut LiveVideoPlayback,
) -> Result<&mut wlr_video::VideoAudioSession> {
    let LiveVideoPlayback::Audio {
        session,
        fallback: false,
    } = playback
    else {
        bail!("normal audio route required")
    };
    Ok(session)
}

#[test]
#[ignore = "requires explicit owned Pulse sink and real FFmpeg seek workers"]
fn common_resync_seek_worker_cleanup_and_panic_are_sticky_typed_fatal() -> Result<()> {
    let sink = resync_sink()?;
    let fixture = ResyncFixture::new("cleanup")?;
    for fault in [
        wlr_video::AudioTestFault::DecoderCleanup,
        wlr_video::AudioTestFault::DecoderPanic,
    ] {
        let mut playback = fixture.open(&sink)?;
        let proof = (|| -> Result<()> {
            let started = Instant::now();
            loop {
                playback.poll(started.elapsed())?;
                let snapshot = healthy_session(&playback)?.playback_snapshot();
                if snapshot.state == wlr_audio::PlaybackState::Playing
                    && snapshot
                        .played
                        .is_some_and(|time| time >= Duration::from_millis(200))
                {
                    break;
                }
                anyhow::ensure!(
                    started.elapsed() < Duration::from_secs(3),
                    "healthy pre-resync baseline missing"
                );
                std::thread::sleep(Duration::from_millis(8));
            }
            let session = audio_session_mut(&mut playback)?;
            session.inject_next_resync_audio_test_fault(fault)?;
            session.seek_to_media(Duration::from_millis(700))?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let first = loop {
                match playback.poll(started.elapsed()) {
                    Err(error) => break error,
                    Ok(_) => {
                        anyhow::ensure!(
                            Instant::now() < deadline,
                            "new seek worker fault never reached common.poll"
                        );
                        anyhow::ensure!(
                            matches!(
                                &playback,
                                LiveVideoPlayback::Audio {
                                    fallback: false,
                                    ..
                                }
                            ),
                            "seek cleanup became fallback"
                        );
                    }
                }
                std::thread::sleep(Duration::from_millis(8));
            };
            anyhow::ensure!(
                matches!(
                    first.downcast_ref::<wlr_video::VideoAudioError>(),
                    Some(wlr_video::VideoAudioError::Cleanup(_))
                ),
                "first new-worker cleanup type lost: {first:#}"
            );
            let generation = audio_session_mut(&mut playback)?
                .playback_snapshot()
                .generation;
            let control = Instant::now();
            while control.elapsed() < Duration::from_millis(400) {
                let error = playback
                    .poll(started.elapsed())
                    .err()
                    .context("repeated cleanup poll unexpectedly succeeded")?;
                anyhow::ensure!(
                    matches!(
                        error.downcast_ref::<wlr_video::VideoAudioError>(),
                        Some(wlr_video::VideoAudioError::Cleanup(_))
                    ),
                    "repeated cleanup type lost: {error:#}"
                );
                let session = audio_session_mut(&mut playback)?;
                anyhow::ensure!(
                    session.playback_snapshot().generation == generation,
                    "cleanup reopened native playback"
                );
                anyhow::ensure!(
                    matches!(
                        session.enter_video_fallback(),
                        Err(wlr_video::VideoAudioError::Cleanup(_))
                    ),
                    "failed seek retirement allowed fallback"
                );
                std::thread::sleep(Duration::from_millis(8));
            }
            eprintln!(
                "AR01 new resync worker {fault:?}: initial/repeated common.poll Cleanup, no fallback/reopen generation={generation}"
            );
            Ok(())
        })();
        let cleanup = playback.stop();
        let expected_cleanup = if matches!(
            cleanup
                .as_ref()
                .err()
                .and_then(|error| error.downcast_ref::<wlr_video::VideoAudioError>()),
            Some(wlr_video::VideoAudioError::Cleanup(_))
        ) {
            Ok(())
        } else {
            crate::web::finish(
                Err(anyhow::anyhow!(
                    "explicit seek-worker cleanup fault disappeared or changed type"
                )),
                cleanup,
            )
        };
        let native = owned_sink_input_count(&sink).and_then(|count| {
            anyhow::ensure!(count == 0, "fault test leaked owned native playback");
            Ok(())
        });
        crate::web::finish(proof, crate::web::finish(expected_cleanup, native))?;
    }
    Ok(())
}

// Fixture source origin is zero; all checks use its independent 48kHz mapping.
fn eligible_partial_first_pulse(
    submit: wlr_video::RecoverySubmitSnapshot,
    requested: Instant,
    media: Duration,
) -> bool {
    let Some(before) = submit.before.checked_duration_since(requested) else {
        return false;
    };
    let Some(after) = submit.after.checked_duration_since(requested) else {
        return false;
    };
    let Some(source) = submit.source_pts_ns else {
        return false;
    };
    if before > after
        || before < Duration::from_millis(700)
        || after >= Duration::from_millis(1000)
        || submit.consumed_frames == 0
        || submit.consumed_frames != submit.submitted_frames
        || submit.submitted_frames > 480
        || source < 0
    {
        return false;
    }
    let source_frame =
        i128::from(source) * 48_000 / 1_000_000_000 + submit.block_used_frames as i128;
    let source_end = source_frame + submit.consumed_frames as i128;
    let mapped = source_frame + submit.epoch_frames;
    let pts = (submit.media_pts.as_nanos() * 48_000 / 1_000_000_000) as i128;
    source_frame >= 14_400
        && source_end <= 28_800
        && (mapped - pts).abs() <= 1
        && submit.media_pts.abs_diff(submit.target) <= Duration::from_millis(1)
        && submit.target
            >= media
                .saturating_add(before)
                .saturating_sub(Duration::from_millis(1))
        && submit.target
            <= media
                .saturating_add(after)
                .saturating_add(Duration::from_millis(1))
}
fn partial_onset_within_commit_bound(
    submit: wlr_video::RecoverySubmitSnapshot,
    capture: Instant,
) -> bool {
    capture >= submit.after
        && capture
            .checked_duration_since(submit.before)
            .is_some_and(|lag| lag <= Duration::from_millis(200))
}
#[test]
fn partial_first_pulse_requires_actual_decoded_in_interval_commit() {
    let requested = Instant::now();
    let media = Duration::from_millis(350);
    let good = wlr_video::RecoverySubmitSnapshot {
        before: requested + Duration::from_millis(850),
        after: requested + Duration::from_millis(851),
        media_pts: Duration::from_millis(1200),
        target: Duration::from_millis(1200),
        source_pts_ns: Some(440_000_000),
        block_used_frames: 480,
        consumed_frames: 480,
        submitted_frames: 480,
        epoch_frames: 36_000,
    };
    assert!(eligible_partial_first_pulse(good, requested, media));
    let wide = wlr_video::RecoverySubmitSnapshot {
        after: requested + Duration::from_millis(950),
        ..good
    };
    assert!(
        !partial_onset_within_commit_bound(wide, requested + Duration::from_millis(1100)),
        "wide submit bracket cannot extend 200ms bound beyond before"
    );
    assert!(
        !partial_onset_within_commit_bound(wide, requested + Duration::from_millis(900)),
        "capture before confirmed completion is not eligible"
    );
    assert!(partial_onset_within_commit_bound(
        wide,
        requested + Duration::from_millis(1050)
    ));

    assert!(!eligible_partial_first_pulse(
        wlr_video::RecoverySubmitSnapshot {
            consumed_frames: 0,
            ..good
        },
        requested,
        media
    ));
    assert!(!eligible_partial_first_pulse(
        wlr_video::RecoverySubmitSnapshot {
            after: requested + Duration::from_millis(1001),
            ..good
        },
        requested,
        media
    ));
    assert!(!eligible_partial_first_pulse(
        wlr_video::RecoverySubmitSnapshot {
            source_pts_ns: Some(100_000_000),
            ..good
        },
        requested,
        media
    ));
    assert!(!eligible_partial_first_pulse(
        wlr_video::RecoverySubmitSnapshot {
            before: requested + Duration::from_millis(1050),
            after: requested + Duration::from_millis(1051),
            ..good
        },
        requested,
        media
    ));
    assert!(!eligible_partial_first_pulse(
        wlr_video::RecoverySubmitSnapshot {
            target: Duration::from_millis(1300),
            ..good
        },
        requested,
        media
    ));
}

#[test]
#[ignore = "requires explicit owned Pulse sink, FFmpeg and Vulkan; delayed actual seek PCM"]
fn one_shot_source_handoff_with_delayed_pcm_preserves_unequal_loop_marker_pairs() -> Result<()> {
    let sink = resync_sink()?;
    let fixture = ResyncFixture::new("delay")?;
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
    let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let mut monitor = wlr_audio::MonitorCapture::new(wlr_audio::MonitorTarget::MonitorSource(
        format!("{sink}.monitor"),
    ))?;
    let result = (|| -> Result<()> {
        let mut playback = fixture.open(&sink)?;
        let proof = (|| -> Result<()> {
            let started = Instant::now();
            let mut baseline_work = TickWork::default();
            let mut recovery_work = TickWork::default();
            let mut red = false;
            loop {
                if let Some(on) = measured_tick_pixels(
                    &mut playback,
                    &mut renderer,
                    &gpu,
                    started.elapsed(),
                    &mut baseline_work,
                )? {
                    red = on.on;
                }
                let snapshot = monitor.snapshot(Instant::now());
                if red
                    && snapshot.state == wlr_audio::SpectrumState::Fresh
                    && snapshot.rms[0] > 0.05
                {
                    break;
                }
                anyhow::ensure!(
                    started.elapsed() < Duration::from_secs(3),
                    "healthy GPU/monitor baseline missing"
                );
                healthy_session(&playback)?;
                std::thread::sleep(Duration::from_millis(8));
            }
            // The handoff hint must describe the actually observed visual phase,
            // not merely a hardcoded phase after an unrelated warm red frame.
            let baseline = loop {
                let observed = measured_tick_pixels(
                    &mut playback,
                    &mut renderer,
                    &gpu,
                    started.elapsed(),
                    &mut baseline_work,
                )?;
                let now = Instant::now();
                let snapshot = monitor.snapshot(now);
                let session = healthy_session(&playback)?;
                if let Some(observed) = observed
                    && observed.source_pts == 1_900_000_000
                    && !observed.on
                    && !session.recovery_snapshot().recovering
                    && session.playback_snapshot().state == wlr_audio::PlaybackState::Playing
                    && snapshot.state == wlr_audio::SpectrumState::Fresh
                    && snapshot.rms.iter().all(|value| *value < 0.001)
                    && snapshot.captured_at.is_some_and(|at| {
                        now.checked_duration_since(at)
                            .is_some_and(|age| age <= Duration::from_millis(150))
                    })
                {
                    eprintln!(
                        "AR02 observed_handoff_baseline={observed:?} monitor_captured_at={:?} monitor_generation={}",
                        snapshot.captured_at, snapshot.generation
                    );
                    break observed;
                }
                anyhow::ensure!(
                    started.elapsed() < Duration::from_secs(3),
                    "exact healthy source1.900 BLACK/Fresh quiet baseline missing"
                );
                std::thread::sleep(Duration::from_millis(8));
            };
            let session = audio_session_mut(&mut playback)?;
            let old_generation = session.playback_snapshot().generation;
            let media = session
                .playback_snapshot()
                .played
                .context("healthy media anchor missing")?;
            session.inject_next_resync_audio_delay(Duration::from_millis(400))?;
            let requested = Instant::now();
            // Exactly one hint. Repeating it would restart/coalesce away the actual
            // delayed-worker counterexample this oracle is intended to exercise.
            eprintln!("AR02 requested={requested:?} media={media:?} source_pts_ns=1900000000");
            session.seek_to_source_at(media, 1_900_000_000)?;
            let mut new_generation = None;
            let mut gate_since = None;
            let mut first_accepted = None;
            let mut quiet = QuietWindows::default();
            let mut visual = Some(baseline.on);
            let mut observed_post_seek_black = !baseline.on;
            let mut monitor_generation = None;
            let mut audible = None;
            let mut visual_edges = Vec::new();
            let mut audible_edges = Vec::new();
            while requested.elapsed() < Duration::from_secs(6) {
                let pixel = measured_tick_pixels(
                    &mut playback,
                    &mut renderer,
                    &gpu,
                    started.elapsed(),
                    &mut recovery_work,
                )?;
                let LiveVideoPlayback::Audio { session, fallback } = &playback else {
                    bail!("audio route lost during recovery")
                };
                anyhow::ensure!(!fallback, "resync unexpectedly entered fallback");
                let native = session.playback_snapshot();
                if native.generation != old_generation {
                    let expected = *new_generation.get_or_insert(native.generation);
                    anyhow::ensure!(
                        native.generation == expected,
                        "delayed handoff reopened repeatedly"
                    );
                    gate_since.get_or_insert_with(Instant::now);
                    if native.queued_frames > 0 || native.state == wlr_audio::PlaybackState::Playing
                    {
                        first_accepted.get_or_insert_with(Instant::now);
                    }
                }
                let snapshot = monitor.snapshot(Instant::now());
                if first_accepted.is_none() && requested.elapsed() >= Duration::from_millis(150) {
                    quiet.observe(snapshot, requested + Duration::from_millis(150))?;
                }
                // Observe actual pixels even while PCM is gated. The first
                // recovered red frame is an edge only against observed black,
                // never an assumed initial false value.
                if let Some(observed) = pixel {
                    let on = observed.on;
                    if !on {
                        observed_post_seek_black = true;
                    }
                    // Native Ready/Playing is validated separately. Keeping
                    // the observed transition timestamp avoids losing a rise
                    // delivered before uncork becomes visible as Playing.
                    if observed_post_seek_black
                        && (on || !visual_edges.is_empty())
                        && visual.is_some_and(|old| old != on)
                    {
                        visual_edges.push((on, observed.captured_at));
                    }
                    visual = Some(on);
                }
                if snapshot.state == wlr_audio::SpectrumState::Fresh
                    && snapshot
                        .captured_at
                        .is_some_and(|at| at >= requested + Duration::from_millis(150))
                {
                    let expected_generation =
                        *monitor_generation.get_or_insert(snapshot.generation);
                    anyhow::ensure!(
                        snapshot.generation == expected_generation,
                        "MONITOR generation changed during ordered edge collection"
                    );
                    let on = snapshot.rms[0] > 0.05;
                    if audible.is_some_and(|old| old != on) {
                        audible_edges.push((on, snapshot.captured_at.unwrap()));
                    }
                    audible = Some(on);
                }
                if visual_edges.len() >= 8 && audible_edges.len() >= 8 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            eprintln!(
                "AR02 collected expected_ms={:?} gpu_edges={:?} monitor_edges={:?} native_generation={new_generation:?} gate_start_ms={:?} first_accepted_ms={:?} quiet_windows={} completed_loops={}",
                [700, 1000, 1300, 1600, 1900, 2200, 3000, 3300],
                visual_edges
                    .iter()
                    .map(|(on, at)| (*on, at.duration_since(requested)))
                    .collect::<Vec<_>>(),
                audible_edges
                    .iter()
                    .map(|(on, at)| (*on, at.duration_since(requested)))
                    .collect::<Vec<_>>(),
                gate_since.map(|at| at.duration_since(requested)),
                first_accepted.map(|at| at.duration_since(requested)),
                quiet.count,
                audio_session_mut(&mut playback)?.completed_loops(),
            );
            eprintln!(
                "AR02 warmed_baseline_work={baseline_work:?} recovery_work={recovery_work:?}"
            );
            let held = first_accepted
                .context("new PCM never became accepted")?
                .duration_since(gate_since.context("new native generation missing")?);
            anyhow::ensure!(
                held >= Duration::from_millis(350),
                "400ms seek delivery gate was not actually held: {held:?}"
            );
            anyhow::ensure!(
                quiet.count >= 3,
                "old native tail did not drain during actual PCM gate"
            );
            anyhow::ensure!(
                observed_post_seek_black,
                "actual post-seek black GPU baseline missing"
            );
            anyhow::ensure!(
                visual_edges.len() >= 8 && audible_edges.len() >= 8,
                "need8 ordered pixel/monitor edges across unequal loop boundary"
            );
            let recovery_submit = audio_session_mut(&mut playback)?.recovery_submit_snapshot();
            let partial_first = recovery_submit
                .filter(|submit| eligible_partial_first_pulse(*submit, requested, media));
            eprintln!(
                "AR02 recovery_submit={recovery_submit:?} partial_first_eligible={}",
                partial_first.is_some()
            );
            // Source1.9 + advancing wall time, period=max(V2.0,A2.3)=2.3.
            // First on=.3 of next loop =>700ms; another full boundary at2700ms.
            for (index, expected_ms) in [700, 1000, 1300, 1600, 1900, 2200, 3000, 3300]
                .into_iter()
                .enumerate()
            {
                let (gpu_on, at) = visual_edges[index];
                let (audio_on, capture) = audible_edges[index];
                anyhow::ensure!(
                    gpu_on == (index % 2 == 0) && audio_on == gpu_on,
                    "ordered edge{index} polarity mismatch"
                );
                let gpu_time = at.duration_since(requested);
                let audio_time = capture.duration_since(requested);
                let expected = Duration::from_millis(expected_ms);
                anyhow::ensure!(
                    gpu_time.abs_diff(audio_time) <= Duration::from_millis(200),
                    "actual GPU/monitor edge{index} differs by >200ms: GPU={gpu_time:?}, MONITOR={audio_time:?}, expected={expected:?}, gate={held:?}"
                );
                let audible_matches = if index == 0
                    && let Some(submit) = partial_first
                {
                    partial_onset_within_commit_bound(submit, capture)
                } else {
                    audio_time.abs_diff(expected) <= Duration::from_millis(200)
                };
                anyhow::ensure!(
                    gpu_time.abs_diff(expected) <= Duration::from_millis(200) && audible_matches,
                    "edge{index} reset/false2s-cycle: expected={expected:?}, GPU={gpu_time:?}, MONITOR={audio_time:?}"
                );
                eprintln!(
                    "AR02 edge={index} on={gpu_on} expected_ms={expected_ms} gpu_ms={} monitor_ms={} gate_ms={}",
                    gpu_time.as_millis(),
                    audio_time.as_millis(),
                    held.as_millis()
                );
            }
            anyhow::ensure!(
                healthy_session(&playback)?.completed_loops() >= 1,
                "actual post-seek loop boundary not completed"
            );
            Ok(())
        })();
        let cleanup = playback.stop();
        crate::web::finish(proof, cleanup)
    })();
    let cleanup = monitor.stop().map_err(anyhow::Error::from);
    crate::web::finish(result, cleanup)
}
