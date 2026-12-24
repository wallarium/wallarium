//! One automatic session recovery scenario; native execution is separately serialized.
use super::*;

/// Only ends a command that hangs: on a busy machine starting Python alone took 3 s.
const HANG: &str = "60s";

// Modules have no JSON index on this server. The exact sink's owner_module
// supplies the numeric ID; complete module arguments independently identify it.
fn recovery_module_identity(
    sinks: &str,
    modules: &str,
    module: &str,
    sink: &str,
) -> Result<&'static str> {
    let output = Command::new("/usr/bin/timeout")
        .args([HANG, "/usr/bin/python3", "-I", "-c", r#"import json,re,sys
sink_name,module_id=sys.argv[1],int(sys.argv[2])
sinks,modules=json.loads(sys.argv[3]),json.loads(sys.argv[4])
assert isinstance(sinks,list) and isinstance(modules,list)
token='sink_name='+sink_name
mention=re.compile(r'(?<![A-Za-z0-9_.:-])'+re.escape(token)+r'(?![A-Za-z0-9_.:-])')
ss=[x for x in sinks if isinstance(x,dict) and x.get('name')==sink_name]
mm=[x for x in modules if isinstance(x,dict) and isinstance(x.get('argument'),str) and mention.search(x['argument'])]
if not ss and not mm:
 print('gone')
elif len(ss)==1 and len(mm)==1 and isinstance(ss[0].get('owner_module'),int) and not isinstance(ss[0]['owner_module'],bool) and ss[0]['owner_module']==module_id and mm[0].get('name')=='module-null-sink' and '\n' not in mm[0]['argument'] and '\r' not in mm[0]['argument'] and mm[0]['argument'].split()==[token,'rate=48000','channels=2']:
 print('owned')
else:
 print('different')
"#]).arg(sink).arg(module).arg(sinks).arg(modules).output()?;
    anyhow::ensure!(
        output.status.success(),
        "owned module/sink metadata parser failed"
    );
    match std::str::from_utf8(&output.stdout)?.trim() {
        "owned" => Ok("owned"),
        "gone" => Ok("gone"),
        "different" => Ok("different"),
        _ => bail!("invalid owned module identity result"),
    }
}
#[test]
fn recovery_module_identity_binds_no_index_modules_to_exact_sink_owner() -> Result<()> {
    // Representative actual metadata types: load-module returns a string ID,
    // sink owner_module is numeric, and module JSON has no index at all.
    let sink = r#"{"name":"wlr_audio_test_owner","owner_module":536870916,"index":3249}"#;
    let module = r#"{"name":"module-null-sink","argument":"sink_name=wlr_audio_test_owner rate=48000 channels=2","usage_counter":0,"properties":{}}"#;
    let sinks = format!("[{sink}]");
    let modules = format!("[{module}]");
    let check =
        |ss: &str, mm: &str| recovery_module_identity(ss, mm, "536870916", "wlr_audio_test_owner");
    assert_eq!(check(&sinks, &modules)?, "owned");
    let unrelated = r#"{"name":"module-filter-apply","argument":"unrelated \" quote\nwrapped"}"#;
    assert_eq!(check(&sinks, &format!("[{unrelated},{module}]"))?, "owned");
    for (ss, mm) in [
        (sinks.replace("536870916", "536870917"), modules.clone()),
        (
            sinks.replace("\"owner_module\":536870916,", ""),
            modules.clone(),
        ),
        (sinks.replace("536870916", "\"536870916\""), modules.clone()),
        (format!("[{sink},{sink}]"), modules.clone()),
        (sinks.clone(), format!("[{module},{module}]")),
        (
            sinks.clone(),
            modules.replace("module-null-sink", "module-remap-sink"),
        ),
        (
            sinks.clone(),
            modules.replace("channels=2", "channels=2 extra=1"),
        ),
        (
            sinks.clone(),
            modules.replace("channels=2", "channels=2\\nextra=1"),
        ),
        (
            sinks.clone(),
            format!(
                "[{module},{{\"name\":\"other\",\"argument\":\"description=\\\"sink_name=wlr_audio_test_owner rate=48000 channels=2\\\"\"}}]"
            ),
        ),
        ("[]".into(), modules.clone()),
        (sinks.clone(), "[]".into()),
    ] {
        assert_eq!(
            check(&ss, &mm)?,
            "different",
            "metadata ownership must fail closed"
        );
    }
    assert_eq!(check("[]", "[]")?, "gone");
    Ok(())
}

struct RecoveryRoute {
    name: String,
    module: Option<String>,
    sink_index: Option<String>,
}
impl RecoveryRoute {
    fn command(args: &[&str]) -> Result<String> {
        let output = Command::new("/usr/bin/timeout")
            .args([HANG, "/usr/bin/pactl"])
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "owned route command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }
    fn new() -> Result<Self> {
        let base = std::env::var("WLR_AUDIO_TEST_SINK").context("explicit native slot required")?;
        anyhow::ensure!(base.starts_with("wlr_audio_test_"), "refuse non-test route");
        let route = Self {
            name: format!("wlr_audio_test_session_recovery_{}", std::process::id()),
            module: None,
            sink_index: None,
        };
        route.assert_absent()?;
        Ok(route)
    }
    fn assert_absent(&self) -> Result<()> {
        let sinks = Self::command(&["list", "short", "sinks"])?;
        anyhow::ensure!(
            !sinks
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(self.name.as_str())),
            "owned missing route unexpectedly exists"
        );
        if let Some(index) = &self.sink_index {
            let inputs = Self::command(&["list", "short", "sink-inputs"])?;
            anyhow::ensure!(
                !inputs
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some(index)),
                "removed owned route retains an input"
            );
        }
        Ok(())
    }
    fn load(&mut self) -> Result<()> {
        self.assert_absent()?;
        let sink = format!("sink_name={}", self.name);
        let module = Self::command(&[
            "load-module",
            "module-null-sink",
            &sink,
            "rate=48000",
            "channels=2",
        ])?;
        let module = module.trim();
        anyhow::ensure!(
            !module.is_empty() && module.bytes().all(|b| b.is_ascii_digit()),
            "invalid owned module ID"
        );
        self.module = Some(module.to_owned());
        eprintln!(
            "AD05 owned-route loaded sink={} module={module} pid={}",
            self.name,
            std::process::id()
        );
        let sinks = Self::command(&["list", "short", "sinks"])?;
        self.sink_index = Some(
            sinks
                .lines()
                .find_map(|line| {
                    let mut fields = line.split_whitespace();
                    let index = fields.next()?;
                    (fields.next()? == self.name).then(|| index.to_owned())
                })
                .context("loaded owned route missing")?,
        );
        Ok(())
    }
    fn process_input_count() -> Result<usize> {
        let inventory = Self::command(&["--format=json", "list", "sink-inputs"])?;
        // Parse in a bounded existing Python process: wlr-app has no JSON dependency.
        // Persist only the exact test PID's count, never the user's input inventory.
        let output = Command::new("/usr/bin/timeout")
            .args([HANG, "/usr/bin/python3", "-c",
                "import json,sys; print(sum(str(x.get('properties',{}).get('application.process.id',''))==sys.argv[1] for x in json.loads(sys.argv[2])))"])
            .arg(std::process::id().to_string()).arg(inventory).output()?;
        anyhow::ensure!(
            output.status.success(),
            "owned input inventory parser failed"
        );
        let count: usize = std::str::from_utf8(&output.stdout)?.trim().parse()?;
        Ok(count)
    }
    fn assert_process_inputs_retired() -> Result<()> {
        let count = Self::process_input_count()?;
        anyhow::ensure!(
            count == 0,
            "test PID still owns {count} native playback inputs, including moved streams"
        );
        Ok(())
    }
    fn unload(&mut self) -> Result<()> {
        if let Some(module) = &self.module {
            // Pulse module IDs can be reused. Revalidate the exact current module,
            // including the complete sink_name token, before any destructive call.
            let sinks = Self::command(&["--format=json", "list", "sinks"])?;
            let modules = Self::command(&["--format=json", "list", "modules"])?;
            let ownership = recovery_module_identity(&sinks, &modules, module, &self.name)?;
            if ownership == "gone" {
                self.assert_absent()?;
                Self::assert_process_inputs_retired()?;
                self.module = None;
                return Ok(());
            }
            anyhow::ensure!(
                ownership == "owned",
                "refuse unloading reused/unverified module ID {module} for {}",
                self.name
            );
            Self::command(&["unload-module", module])?;
            eprintln!(
                "AD05 owned-route unloaded sink={} module={module} pid={}",
                self.name,
                std::process::id()
            );
            self.module = None;
        }
        self.assert_absent()
    }
}
impl Drop for RecoveryRoute {
    fn drop(&mut self) {
        let _ = self.unload();
    }
}

const RECOVERY_PERIOD_NS: i128 = 2_300_000_000;
// Fixture timebase1ms plus one48kHz sample, fixed before native execution.
const SOURCE_PRECISION_NS: i128 = 1_000_000 + 20_834;
/// The null sink's monitor hands sound on in server quanta, behind the reported position:
/// 0..=114 ms in 312 marker edges. Within it a window may still hold the marker before.
const MONITOR_LAG_NS: i128 = 120_000_000;
struct RecoveryPixel {
    on: bool,
    source_pts: i64,
    media_pts: Duration,
    captured_at: Instant,
}
fn recovery_pixel(
    playback: &mut LiveVideoPlayback,
    renderer: &mut wlr_render::FrameRenderer,
    gpu: &wlr_render::Gpu,
    elapsed: Duration,
) -> Result<Option<RecoveryPixel>> {
    let Some(frame) = playback.poll(elapsed)? else {
        return Ok(None);
    };
    renderer.upload(gpu, view(&frame))?;
    let pixels = renderer.capture(gpu, [16, 16])?;
    Ok(Some(RecoveryPixel {
        on: pixels[0] > 180 && pixels[1] < 40 && pixels[2] < 40,
        source_pts: frame.source_pts,
        media_pts: frame.pts,
        captured_at: Instant::now(),
    }))
}
fn source_phase_matches(media: Duration, source: i64, original_delta: i128) -> bool {
    let expected = (media.as_nanos() as i128 - original_delta).rem_euclid(RECOVERY_PERIOD_NS);
    // Returned frames carry their own due PTS. During the authored2.0..2.3s
    // video hold there is no new frame; the last image is source1.95s.
    let observed = if expected >= 1_950_000_000 {
        1_950_000_000
    } else {
        expected
    };
    (i128::from(source) - observed).abs() <= SOURCE_PRECISION_NS
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerWindow {
    Tone,
    Quiet,
    Boundary,
}
fn marker_window(low: i128, high: i128) -> MarkerWindow {
    let tone = |time: i128| {
        let phase = time.rem_euclid(RECOVERY_PERIOD_NS);
        [
            (300_000_000, 600_000_000),
            (900_000_000, 1_200_000_000),
            (1_500_000_000, 1_800_000_000),
        ]
        .iter()
        .any(|(start, end)| (*start..=*end).contains(&phase))
    };
    for cycle in low.div_euclid(RECOVERY_PERIOD_NS)..=high.div_euclid(RECOVERY_PERIOD_NS) {
        for edge in [
            300_000_000,
            600_000_000,
            900_000_000,
            1_200_000_000,
            1_500_000_000,
            1_800_000_000,
        ] {
            if (low..=high).contains(&(cycle * RECOVERY_PERIOD_NS + edge)) {
                return MarkerWindow::Boundary;
            }
        }
    }
    if tone(low) {
        MarkerWindow::Tone
    } else {
        MarkerWindow::Quiet
    }
}
#[test]
fn recovery_phase_oracle_rejects_source_reset_and_models_fft_boundaries() {
    let delta = 4_600_000_000;
    assert!(source_phase_matches(
        Duration::from_millis(5500),
        900_000_000,
        delta
    ));
    assert!(!source_phase_matches(Duration::from_millis(5500), 0, delta));
    assert!(source_phase_matches(
        Duration::from_millis(6800),
        1_950_000_000,
        delta
    ));
    assert_eq!(marker_window(400_000_000, 450_000_000), MarkerWindow::Tone);
    assert_eq!(
        marker_window(2_250_000_000, 2_350_000_000),
        MarkerWindow::Quiet
    );
    assert_eq!(
        marker_window(580_000_000, 620_000_000),
        MarkerWindow::Boundary
    );
}

#[test]
#[ignore = "explicit sole native slot: own missing route, Vulkan/monitor, automatic session recovery"]
fn automatic_session_gap_recovers_ordered_pixels_and_monitor_then_stops_missing_route() -> Result<()>
{
    let mut route = RecoveryRoute::new()?;
    let fixture = ResyncFixture::new("automatic-recovery")?;
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
    let mut renderer = wlr_render::FrameRenderer::new(&gpu, wgpu::TextureFormat::Rgba8Unorm)?;
    let mut playback = fixture.open(&route.name)?;
    let mut monitor = None;
    let proof = (|| -> Result<()> {
        let started = Instant::now();
        let cold = Instant::now();
        loop {
            playback.poll(started.elapsed())?;
            let recovery = audio_session_mut(&mut playback)?.recovery_snapshot();
            if recovery.recovering && recovery.attempts >= 1 {
                break;
            }
            anyhow::ensure!(
                cold.elapsed() < Duration::from_secs(4),
                "cold missing route did not enter automatic retry: {recovery:?}"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        route.assert_absent()?;
        let positive = Instant::now(); // Deadline begins BEFORE route restoration.
        route.load()?;
        monitor = Some(wlr_audio::MonitorCapture::new(
            wlr_audio::MonitorTarget::MonitorSource(format!("{}.monitor", route.name)),
        )?);
        let capture = monitor.as_ref().expect("created monitor");
        let mut first_positive = None;
        let mut cold_sequence = None;
        let mut cold_generation = None;
        let mut cold_delta = None;
        let mut cold_windows = Vec::new();
        let mut cold_inventory = Vec::new();
        let mut cold_visual = None;
        let mut cold_positive = false;
        let mut cold_quiet = false;
        loop {
            let media_before = audio_session_mut(&mut playback)?
                .recovery_snapshot()
                .media_position;
            let pixel = recovery_pixel(&mut playback, &mut renderer, &gpu, started.elapsed())?;
            let session = audio_session_mut(&mut playback)?;
            let native = session.playback_snapshot();
            let media_after = session.recovery_snapshot().media_position;
            let now = Instant::now();
            let snapshot = capture.snapshot(now);
            if !session.recovery_snapshot().recovering
                && native.state == wlr_audio::PlaybackState::Playing
            {
                if let Some(pixel) = pixel {
                    cold_visual = Some(pixel.on);
                    cold_delta.get_or_insert(
                        pixel.media_pts.as_nanos() as i128 - i128::from(pixel.source_pts),
                    );
                }
                if snapshot.state == wlr_audio::SpectrumState::Fresh
                    && snapshot.captured_at.is_some_and(|at| at >= positive)
                    && cold_sequence.is_none_or(|old| snapshot.sequence > old)
                    && let Some(delta) = cold_delta
                {
                    let at = snapshot.captured_at.expect("Fresh timestamp");
                    let age = now.duration_since(at).as_nanos() as i128;
                    // A2048/48kHz FFT includes the preceding42.667ms. Media
                    // brackets retain measured poll/readback uncertainty.
                    let low =
                        media_before.as_nanos() as i128 - delta - age - 42_666_667 - MONITOR_LAG_NS;
                    let high = media_after.as_nanos() as i128 - delta - age;
                    let expected = marker_window(low, high);
                    let rms = snapshot.rms[0];
                    cold_inventory.push((at, snapshot.sequence, low, high, expected, rms));
                    let correct_positive =
                        expected == MarkerWindow::Tone && rms > 0.05 && cold_visual == Some(true);
                    if first_positive.is_none() && correct_positive {
                        anyhow::ensure!(
                            at <= positive + Duration::from_secs(5),
                            "cold firstcorrectpositive exceeded5s"
                        );
                        first_positive = Some(at);
                    }
                    if first_positive.is_some() {
                        let generation = *cold_generation.get_or_insert(snapshot.generation);
                        anyhow::ensure!(
                            snapshot.generation == generation,
                            "cold sustained monitor generation changed"
                        );
                        if let Some((last, _, _, _, _)) = cold_windows.last() {
                            anyhow::ensure!(
                                at.duration_since(*last) <= Duration::from_millis(150),
                                "cold sustained Fresh capture gap"
                            );
                        }
                        anyhow::ensure!(
                            rms.is_finite() && (0.0..=0.3).contains(&rms),
                            "invalid authored monitor RMS"
                        );
                        match expected {
                            MarkerWindow::Tone => {
                                anyhow::ensure!(rms > 0.05, "unexpected quiet inside expected tone")
                            }
                            MarkerWindow::Quiet => anyhow::ensure!(
                                rms < 0.001,
                                "unexpected tone inside expected quiet"
                            ),
                            MarkerWindow::Boundary => {}
                        }
                        cold_positive |= correct_positive;
                        cold_quiet |= expected == MarkerWindow::Quiet && rms < 0.001;
                        cold_windows.push((at, snapshot.sequence, low, high, rms));
                    }
                    cold_sequence = Some(snapshot.sequence);
                }
            }
            if let (Some((first, _, _, _, _)), Some((last, _, _, _, _))) =
                (cold_windows.first(), cold_windows.last())
                && cold_windows.len() >= 5
                && last.duration_since(*first) >= Duration::from_millis(500)
                && cold_positive
                && cold_quiet
            {
                break;
            }
            anyhow::ensure!(
                first_positive.is_some() || positive.elapsed() < Duration::from_secs(5),
                "cold firstpositive deadline"
            );
            anyhow::ensure!(
                positive.elapsed() < Duration::from_secs(8),
                "cold sustained expected marker span incomplete"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        eprintln!(
            "AD06 cold firstcorrectpositive_ms={} sustained_windows={cold_windows:?} all_windows={cold_inventory:?}",
            first_positive
                .expect("positive")
                .duration_since(positive)
                .as_secs_f64()
                * 1000.
        );
        // Anchor original whole-cycle mapping from an actual interior decoded/GPU
        // frame, not a recovered counter or a fitted PCM phase.
        let anchor_started = Instant::now();
        let (before, original_delta, anchor_bracket) = loop {
            let low = audio_session_mut(&mut playback)?
                .recovery_snapshot()
                .media_position;
            let pixel = recovery_pixel(&mut playback, &mut renderer, &gpu, started.elapsed())?;
            let current = audio_session_mut(&mut playback)?.recovery_snapshot();
            if let Some(pixel) = pixel
                && (900_000_000..=1_100_000_000).contains(&pixel.source_pts)
                && pixel.on
                && !current.recovering
                && current.media_position >= Duration::from_secs(1)
            {
                break (
                    current,
                    pixel.media_pts.as_nanos() as i128 - i128::from(pixel.source_pts),
                    (low, pixel.media_pts, pixel.source_pts),
                );
            }
            anyhow::ensure!(
                anchor_started.elapsed() < Duration::from_secs(4),
                "nonzero interior GPU anchor missing"
            );
            std::thread::sleep(Duration::from_millis(8));
        };
        anyhow::ensure!(
            owned_sink_input_count(&route.name)? == 1,
            "healthy session must own exactly one input"
        );
        anyhow::ensure!(
            RecoveryRoute::process_input_count()? == 1,
            "exact test-PID native input inventory lacks its positive control"
        );
        // Deliberate lack of dispatch: no session poll, not an explicit pause/seek.
        let gap = Instant::now();
        std::thread::sleep(Duration::from_secs(2));
        let resumed = Instant::now();
        let mut postgap_positive = None;
        let mut postgap_positive_bounds = None;
        let mut source_checks = Vec::new();
        let mut generation = None;
        let mut baseline = false;
        let mut pixels_on = None;
        let mut audio_on = None;
        let mut monitor_generation = None;
        let mut sequence = None;
        let mut visual_edges = Vec::new();
        let mut audio_edges = Vec::new();
        let mut last_source = None;
        while resumed.elapsed() < Duration::from_secs(8) {
            let media_before = audio_session_mut(&mut playback)?
                .recovery_snapshot()
                .media_position;
            let tick_started = Instant::now();
            let pixel = recovery_pixel(&mut playback, &mut renderer, &gpu, started.elapsed())?;
            let tick_work = tick_started.elapsed();
            let session = audio_session_mut(&mut playback)?;
            let recovery = session.recovery_snapshot();
            let native = session.playback_snapshot();
            let observed_at = Instant::now();
            let spectrum = capture.snapshot(observed_at);
            let fresh = spectrum.state == wlr_audio::SpectrumState::Fresh
                && spectrum.captured_at.is_some_and(|at| at >= resumed)
                && sequence.is_none_or(|old| spectrum.sequence > old);
            if fresh {
                let expected = *monitor_generation.get_or_insert(spectrum.generation);
                anyhow::ensure!(
                    spectrum.generation == expected,
                    "monitor owner changed during recovery oracle"
                );
                sequence = Some(spectrum.sequence);
            }
            // The stream ran dry during the gap and goes on from there, on the same or a new one.
            if !recovery.recovering && native.state == wlr_audio::PlaybackState::Playing {
                let expected = *generation.get_or_insert(recovery.generation);
                anyhow::ensure!(
                    recovery.generation == expected,
                    "unexpected repeated recovery during ordered pairs"
                );
                anyhow::ensure!(
                    recovery.media_position >= before.media_position,
                    "automatic recovery rewound media"
                );
                if fresh && spectrum.rms[0] > 0.05 && postgap_positive.is_none() {
                    let at = spectrum.captured_at.expect("Fresh timestamp");
                    let age = observed_at.duration_since(at).as_nanos() as i128;
                    let low = media_before.as_nanos() as i128
                        - original_delta
                        - age
                        - 42_666_667
                        - MONITOR_LAG_NS;
                    let high = recovery.media_position.as_nanos() as i128 - original_delta - age;
                    if marker_window(low, high) == MarkerWindow::Tone {
                        anyhow::ensure!(
                            at <= resumed + Duration::from_secs(5),
                            "postgap correct-phase MONITOR positive exceeded5s"
                        );
                        postgap_positive = Some(at);
                        postgap_positive_bounds =
                            Some((low, high, spectrum.sequence, spectrum.rms[0]));
                    }
                }
                if let Some(pixel) = pixel {
                    anyhow::ensure!(
                        source_phase_matches(pixel.media_pts, pixel.source_pts, original_delta),
                        "source reset/phase mismatch: media={:?} source={} delta={original_delta}",
                        pixel.media_pts,
                        pixel.source_pts
                    );
                    anyhow::ensure!(
                        pixel.media_pts <= recovery.media_position + tick_work
                            && pixel.media_pts + Duration::from_millis(50) + tick_work
                                >= media_before,
                        "returned frame inconsistent with measured media bracket"
                    );
                    source_checks.push((
                        pixel.media_pts,
                        pixel.source_pts,
                        pixel.media_pts.as_nanos() as i128 - original_delta,
                        (pixel.media_pts.as_nanos() as i128 - original_delta)
                            .rem_euclid(RECOVERY_PERIOD_NS),
                        media_before,
                        recovery.media_position,
                        tick_work,
                    ));
                    last_source = Some(pixel.source_pts);
                    if baseline && pixels_on.is_some_and(|old| old != pixel.on) {
                        visual_edges.push((pixel.on, pixel.captured_at));
                    }
                    pixels_on = Some(pixel.on);
                }
                if fresh {
                    let on = spectrum.rms[0] > 0.05;
                    if baseline && audio_on.is_some_and(|old| old != on) {
                        audio_edges.push((on, spectrum.captured_at.expect("Fresh timestamp")));
                    }
                    audio_on = Some(on);
                }
                // Both states are actually observed AFTER the gap. No assumed
                // false state, nearest-edge match or discarded first discrepancy.
                if !baseline && pixels_on == Some(false) && audio_on == Some(false) && fresh {
                    baseline = true;
                }
                if visual_edges.len() >= 6 && audio_edges.len() >= 6 {
                    break;
                }
            }
            anyhow::ensure!(
                postgap_positive.is_some() || resumed.elapsed() < Duration::from_secs(5),
                "no correct sound within five seconds after the gap"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        eprintln!(
            "AD05 gap={:?} anchor={:?} generation={generation:?} source={last_source:?} gpu={visual_edges:?} monitor={audio_edges:?} gapstart={gap:?} resumed={resumed:?} positive={postgap_positive:?} positive_bounds={postgap_positive_bounds:?} original_delta={original_delta} anchor_bracket={anchor_bracket:?} source_checks={source_checks:?}",
            resumed.duration_since(gap),
            before.media_position
        );
        anyhow::ensure!(
            baseline
                && postgap_positive.is_some()
                && visual_edges.len() >= 6
                && audio_edges.len() >= 6,
            "need three complete ordered recovered marker pulses"
        );
        for index in 0..6 {
            let (visual_on, visual_at) = visual_edges[index];
            let (audible_on, audible_at) = audio_edges[index];
            anyhow::ensure!(
                visual_on == (index % 2 == 0) && audible_on == visual_on,
                "recovery edge{index} polarity mismatch"
            );
            let lag = visual_at
                .checked_duration_since(audible_at)
                .unwrap_or_else(|| audible_at.duration_since(visual_at));
            eprintln!(
                "AD05 pair={index} on={visual_on} lag_ms={} GPU={visual_at:?} MONITOR={audible_at:?}",
                lag.as_secs_f64() * 1000.
            );
            anyhow::ensure!(
                lag <= Duration::from_millis(200),
                "recovery edge{index} exceeds200ms: GPU={visual_at:?} MONITOR={audible_at:?}"
            );
        }
        // Remove only this test's sink and exercise lifecycle while its explicit
        // route is unavailable. Never unload the caller's shared test sink.
        route.unload()?;
        let missing = Instant::now();
        eprintln!(
            "AD06 lifecycle=waiting-missing-recovery before={:?}",
            audio_session_mut(&mut playback)?.recovery_snapshot()
        );
        loop {
            playback.poll(started.elapsed())?;
            if audio_session_mut(&mut playback)?
                .recovery_snapshot()
                .recovering
            {
                break;
            }
            anyhow::ensure!(
                missing.elapsed() < Duration::from_secs(3),
                "sink removal did not trigger automatic recovery"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        let session = audio_session_mut(&mut playback)?;
        eprintln!(
            "AD06 lifecycle=pause-before recovery={:?}",
            session.recovery_snapshot()
        );
        session.pause();
        let paused = session.recovery_snapshot();
        eprintln!("AD06 lifecycle=pause-after recovery={paused:?}");
        let waiting = Instant::now();
        while waiting.elapsed() < Duration::from_millis(2200) {
            playback.poll(started.elapsed())?;
            let snapshot = audio_session_mut(&mut playback)?.recovery_snapshot();
            anyhow::ensure!(
                snapshot.generation == paused.generation
                    && snapshot.media_position == paused.media_position,
                "paused missing-route owner reopened or advanced"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        eprintln!("AD06 lifecycle=paused-observation-complete");
        audio_session_mut(&mut playback)?.start();
        eprintln!(
            "AD06 lifecycle=resume-after recovery={:?}",
            audio_session_mut(&mut playback)?.recovery_snapshot()
        );
        let resumed_missing = Instant::now();
        loop {
            playback.poll(started.elapsed())?;
            let snapshot = audio_session_mut(&mut playback)?.recovery_snapshot();
            if snapshot.generation != paused.generation {
                break;
            }
            anyhow::ensure!(
                resumed_missing.elapsed() < Duration::from_secs(3),
                "resume did not attempt missing-route recovery"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        eprintln!(
            "AD06 lifecycle=stop-before recovery={:?}",
            audio_session_mut(&mut playback)?.recovery_snapshot()
        );
        playback.stop()?;
        eprintln!("AD06 lifecycle=stop-after");
        let stopped = audio_session_mut(&mut playback)?
            .recovery_snapshot()
            .generation;
        let stopped_wait = Instant::now();
        while stopped_wait.elapsed() < Duration::from_millis(2200) {
            anyhow::ensure!(
                playback.poll(started.elapsed())?.is_none(),
                "stopped waiting session produced a frame"
            );
            anyhow::ensure!(
                audio_session_mut(&mut playback)?
                    .recovery_snapshot()
                    .generation
                    == stopped,
                "stopped waiting session reopened"
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        route.assert_absent()?;
        RecoveryRoute::assert_process_inputs_retired()?;
        eprintln!(
            "AD06 cold missing->positive PASS; paused missing route frozen; resume retried; explicit stop retained generation{stopped}"
        );
        Ok(())
    })();
    let playback_cleanup = playback.stop();
    let monitor_cleanup = monitor.as_mut().map_or(Ok(()), |monitor| {
        monitor.stop().map_err(anyhow::Error::from)
    });
    let route_cleanup = route.unload();
    let process_cleanup = RecoveryRoute::assert_process_inputs_retired();
    crate::web::finish(
        crate::web::finish(crate::web::finish(proof, playback_cleanup), monitor_cleanup),
        crate::web::finish(route_cleanup, process_cleanup),
    )
}
