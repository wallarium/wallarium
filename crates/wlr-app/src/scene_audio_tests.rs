//! Exclusive native oracles. These tests never change the default sink or save PCM.
use super::*;
use anyhow::{Context, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
};
use wlr_audio::{
    MonitorCapture, MonitorTarget, Playback, PlaybackOptions, PlaybackState, SubmitStatus,
};
use wlr_content::{ImageEffect, Scene};

fn sink() -> Result<String> {
    let sink =
        std::env::var("WLR_AUDIO_TEST_SINK").context("explicit parent-owned test sink required")?;
    ensure!(sink.starts_with("wlr_audio_test_"), "refuse non-test sink");
    ensure!(inputs(&sink)? == 0, "test sink must be idle before oracle");
    Ok(sink)
}
fn inputs(sink: &str) -> Result<usize> {
    Ok(input_ids(sink)?.len())
}
fn input_ids(sink: &str) -> Result<Vec<String>> {
    let list = |kind: &str| -> Result<String> {
        let output = Command::new("/usr/bin/timeout")
            .args(["2s", "/usr/bin/pactl", "list", "short", kind])
            .output()?;
        ensure!(output.status.success(), "bounded native inventory failed");
        Ok(String::from_utf8(output.stdout)?)
    };
    let sinks = list("sinks")?;
    let index = sinks
        .lines()
        .find_map(|line| {
            let mut f = line.split_whitespace();
            let id = f.next()?;
            (f.next()? == sink).then_some(id)
        })
        .context("owned sink missing")?;
    Ok(list("sink-inputs")?
        .lines()
        .filter(|line| line.split_whitespace().nth(1) == Some(index))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect())
}
fn project(variable: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os(variable)
            .with_context(|| format!("{variable} must select the unmodified project"))?,
    )
    .canonicalize()?)
}
fn fixture() -> PathBuf {
    std::env::var_os("WLR_SCENE_AUDIO_FIXTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../artifacts/audio-daily-scene")
        })
}
fn finish(result: Result<()>, cleanup: Result<()>) -> Result<()> {
    crate::web::finish(result, cleanup)
}
fn idle(sink: &str) -> Result<()> {
    let start = Instant::now();
    while inputs(sink)? != 0 {
        ensure!(
            start.elapsed() < Duration::from_secs(2),
            "native scene inputs remained after stop"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Distinct from a handoff oracle: pristine activation must keep its first native
/// generation and prepared PCM, rather than entering seek/recovery at origin zero.
#[test]
#[ignore = "exclusive ENV-owned sink and first-party WLR_SCENE_AUDIO_INITIAL_FIXTURE; outer25s bound"]
fn pristine_zero_activation_keeps_first_native_generation_and_positive_pcm() -> Result<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let root = project("WLR_SCENE_AUDIO_INITIAL_FIXTURE")?;
    let scene = wlr_content::load_scene(&root, None)?;
    ensure!(
        scene.sounds.len() == 1
            && scene.sounds[0].assets.len() == 1
            && scene.sounds[0].volume == 1.
            && !scene.sounds[0].start_silent
            && scene.sounds[0].playback_mode == wlr_content::SoundPlaybackMode::Loop,
        "exact first-party continuous-tone one-loop fixture required"
    );
    let sink = sink()?;
    let allowed = Arc::new(AtomicBool::new(false));
    let policy = crate::audio::GroupPolicy::new(
        &root,
        Some(&format!("initial-zero-{}", std::process::id())),
    )?
    .held(Arc::clone(&allowed));
    let mut sounds = SceneSounds::new(
        &scene,
        PlaybackOptions {
            sink: Some(sink.clone()),
            volume: 1.,
            muted: false,
        },
        policy.client(),
        wlr_video::PrepareCancel::new(),
    )?
    .context("autoplay sound required")?;
    let mut monitor = None;
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !sounds.prepared_for_activation() {
            sounds.update(Duration::ZERO)?;
            ensure!(Instant::now() < deadline, "held CPU preparation deadline");
            std::thread::sleep(Duration::from_millis(1));
        }
        ensure!(
            sounds.session.is_none() && inputs(&sink)? == 0,
            "held preparation must not open native output"
        );
        monitor = Some(MonitorCapture::new(MonitorTarget::MonitorSource(format!(
            "{sink}.monitor"
        )))?);
        allowed.store(true, Ordering::Release);
        sounds.update(Duration::ZERO)?;
        let first = sounds
            .session
            .as_ref()
            .context("first activated owner")?
            .snapshot();
        let generation = first.playback.generation;
        ensure!(
            generation != 0 && !first.recovering,
            "pristine zero activation must not begin retirement/recovery: {first:?}"
        );
        let mut positive = std::collections::BTreeSet::new();
        let mut input_id = None;
        let mut last_inventory = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            sounds.update(Duration::ZERO)?;
            let snapshot = sounds
                .session
                .as_ref()
                .context("retained initial owner")?
                .snapshot();
            ensure!(
                snapshot.playback.generation == generation && !snapshot.recovering,
                "initial owner must survive Connecting through positive PCM: {snapshot:?}"
            );
            let now = Instant::now();
            let spectrum = monitor
                .as_ref()
                .context("private output monitor")?
                .snapshot(now);
            if spectrum.state == SpectrumState::Fresh && spectrum.rms.iter().all(|rms| *rms > 0.01)
            {
                positive.insert(spectrum.sequence);
            }
            if last_inventory
                .is_none_or(|last| now.duration_since(last) >= Duration::from_millis(50))
            {
                let ids = input_ids(&sink)?;
                ensure!(ids.len() <= 1, "multiple native inputs for initial owner");
                if let Some(expected) = &input_id {
                    ensure!(
                        ids.first() == Some(expected),
                        "initial native input disappeared or changed"
                    );
                } else if let Some(id) = ids.first() {
                    input_id = Some(id.to_owned());
                }
                last_inventory = Some(now);
            }
            if positive.len() >= 5
                && input_id.is_some()
                && snapshot.playback.state == PlaybackState::Playing
            {
                eprintln!(
                    "initial-zero first_generation={generation} retained_native_input={input_id:?} fresh_positive_windows={}",
                    positive.len()
                );
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "initial generation did not deliver positive PCM"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    })();
    let sound_stop = sounds.stop();
    sounds.finish_shutdown(sound_stop.is_err());
    let monitor_stop: Result<()> = monitor
        .as_mut()
        .map_or(Ok(()), |monitor| Ok(monitor.stop()?));
    finish(
        result,
        finish(sound_stop, finish(monitor_stop, idle(&sink))),
    )
}

/// A bounded external source. PCM goes directly to the server and never to disk.
struct Stimulus {
    playback: Playback,
    frames: u64,
    total: u64,
    phases: Vec<[bool; 2]>,
    scene_legacy_grid: bool,
}
impl Stimulus {
    fn new(sink: &str, phases: Vec<[bool; 2]>) -> Result<Self> {
        let total = phases.len() as u64 * 72_000;
        Ok(Self {
            playback: Playback::new(PlaybackOptions {
                sink: Some(sink.into()),
                volume: 1.,
                muted: false,
            })?,
            frames: 0,
            total,
            phases,
            scene_legacy_grid: false,
        })
    }
    fn scene_legacy(sink: &str, phases: Vec<[bool; 2]>) -> Result<Self> {
        let mut producer = Self::new(sink, phases)?;
        producer.scene_legacy_grid = true;
        Ok(producer)
    }
    fn feed(&mut self) -> Result<()> {
        for _ in 0..32 {
            if self.frames >= self.total {
                break;
            }
            let mut block = [0.; 960];
            for (frame, channels) in block.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let n = self.frames + frame as u64;
                let phase = self.phases[(n / 72_000) as usize];
                // Only Scene spectrum consumers use ordinary dual tones on its legacy-selected bins.
                // Playback remains48k; the server converts this Scene stream to44.1k.
                let tone = if self.scene_legacy_grid {
                    let time = n as f64 / 48000.;
                    (0.1 * (std::f64::consts::TAU * (44100. * 6. / 1024.) * time).sin()
                        + 0.1 * (std::f64::consts::TAU * (44100. * 14. / 1024.) * time).sin())
                        as f32
                } else {
                    (std::f64::consts::TAU * 35.15625 * n as f64 / 48000.).sin() as f32
                };
                channels[0] = if phase[0] { tone } else { 0. };
                channels[1] = if phase[1] { tone } else { 0. };
            }
            match self
                .playback
                .submit(&block, Duration::from_secs_f64(self.frames as f64 / 48000.))?
            {
                SubmitStatus::Accepted => self.frames += 480,
                SubmitStatus::Full => break,
            }
        }
        if self.frames >= 4800 {
            self.playback.start();
        }
        ensure!(
            self.playback.snapshot().state != PlaybackState::Failed,
            "stimulus failed: {:?}",
            self.playback.snapshot()
        );
        Ok(())
    }
}
impl Drop for Stimulus {
    fn drop(&mut self) {
        let _ = self.playback.stop();
    }
}

#[derive(Debug)]
struct Roi {
    index: usize,
    base: [u8; 3],
    masks: [f64; 2],
}
fn rick_roi(scene: &Scene) -> Result<Vec<Roi>> {
    ensure!(
        scene.images.len() == 1 && scene.particles.is_empty(),
        "actual authored one-image scene required"
    );
    let image = &scene.images[0];
    ensure!(
        image.effects.len() == 2
            && image.color == [1.; 4]
            && image.angles == [0.; 3]
            && image.scale == [1.; 3],
        "actual pulse profile changed"
    );
    let texture = match &image.source {
        wlr_content::ImageSource::Texture(texture) => texture,
        wlr_content::ImageSource::TextureWithInfo { .. } => {
            anyhow::bail!("padded pulse ROI requires an independent logical-size texture oracle")
        }
        wlr_content::ImageSource::Raw(_) => {
            anyhow::bail!("raw pulse ROI requires the original decoded texture fixture")
        }
        wlr_content::ImageSource::AuthoredBase(_) => {
            anyhow::bail!("authored pulse ROI requires the original decoded texture fixture")
        }
        wlr_content::ImageSource::Video(_) => {
            anyhow::bail!("video pulse ROI has no decoded texture fixture")
        }
    };
    let mut masks = Vec::new();
    for (index, effect) in image.effects.iter().enumerate() {
        let ImageEffect::AudioPulse(p) = effect else {
            anyhow::bail!("actual authored pulse required")
        };
        ensure!(
            p.channel == 3
                && p.frequencies == [0, 1]
                && p.bounds == [0.5, 1.]
                && p.exponent == 1.
                && p.blend_mode == if index == 0 { 31 } else { 9 },
            "authored response profile changed"
        );
        ensure!(
            p.tints == [[1.; 3]; 2] && !p.pulse_alpha && p.pulse_color,
            "authored color profile changed"
        );
        ensure!(
            (p.amount - if index == 0 { 1.48 } else { 1. }).abs() < 0.00001,
            "authored amount changed"
        );
        let mask = p.mask.as_ref().context("actual authored mask missing")?;
        eprintln!(
            "authored mask{index} decoded {}x{}, base {}x{}",
            mask.width, mask.height, texture.width, texture.height
        );
        masks.push(mask);
    }
    let mut roi = Vec::new();
    for (index, pixel) in texture
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .step_by(17)
    {
        let mask = [
            mask_red(masks[0], index, texture.width, texture.height),
            mask_red(masks[1], index, texture.width, texture.height),
        ];
        if pixel[3] == 255
            && pixel[..3].iter().copied().max().unwrap_or(0) <= 90
            && pixel[..3].iter().copied().max().unwrap_or(0) >= 24
            && mask[0] + mask[1] > 0.8
        {
            roi.push(Roi {
                index,
                base: [pixel[0], pixel[1], pixel[2]],
                masks: mask,
            });
            if roi.len() == 16 {
                break;
            }
        }
    }
    ensure!(
        roi.len() == 16,
        "authored image lacks independently useful masked ROI"
    );
    for (index, pixel) in texture
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .enumerate()
        .step_by(19)
    {
        let mask = [
            mask_red(masks[0], index, texture.width, texture.height),
            mask_red(masks[1], index, texture.width, texture.height),
        ];
        if pixel[3] == 255
            && pixel[..3].iter().copied().max().unwrap_or(0) >= 24
            && mask[0] + mask[1] < 0.001
        {
            roi.push(Roi {
                index,
                base: [pixel[0], pixel[1], pixel[2]],
                masks: mask,
            });
            if roi.len() == 24 {
                break;
            }
        }
    }
    ensure!(
        roi.len() == 24,
        "authored image lacks unmasked negative-control ROI"
    );
    eprintln!("Rick authored ROI chosen before native device activation: {roi:?}");
    Ok(roi)
}
fn mask_red(mask: &wlr_content::DecodedImage, index: usize, width: u32, height: u32) -> f64 {
    // Native-size source pixels land at texel centers. The mask can have a
    // different resolution; independently evaluate clamp-to-edge bilinear red.
    let x =
        ((index % width as usize) as f64 + 0.5) / f64::from(width) * f64::from(mask.width) - 0.5;
    let y =
        ((index / width as usize) as f64 + 0.5) / f64::from(height) * f64::from(mask.height) - 0.5;
    let sample = |dx: i64, dy: i64| {
        f64::from(
            mask.rgba[((dy.clamp(0, i64::from(mask.height) - 1) as usize * mask.width as usize)
                + dx.clamp(0, i64::from(mask.width) - 1) as usize)
                * 4],
        ) / 255.
    };
    let x0 = x.floor() as i64;
    let y0 = y.floor() as i64;
    let tx = x - x.floor();
    let ty = y - y.floor();
    let top = sample(x0, y0) * (1. - tx) + sample(x0 + 1, y0) * tx;
    let bottom = sample(x0, y0 + 1) * (1. - tx) + sample(x0 + 1, y0 + 1) * tx;
    top * (1. - ty) + bottom * ty
}
fn expected_pixel(roi: &Roi, response: f64) -> [u8; 3] {
    let quantize = |v: f64| (v.clamp(0., 1.) * 255.).round() / 255.;
    std::array::from_fn(|channel| {
        let base = f64::from(roi.base[channel]) / 255.;
        // Authored first pass: blend31=A+B*opacity; mask then UNORM target.
        let first = quantize(base + base * (response * 1.48) * roi.masks[0]);
        // Authored second pass: blend9=mix(A,min(A+B,1),opacity), then mask.
        (quantize(first + ((first * 2.).min(1.) - first) * response * roi.masks[1]) * 255.).round()
            as u8
    })
}
fn authored_response(bands: &wlr_content::AudioSpectrum) -> f64 {
    let [left, right] = &bands.bands16;
    let average = f64::from(left[0] + left[1] + right[0] + right[1]) / 4.;
    let t = ((average - 0.5) * 2.).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn native_state_allowed(state: PlaybackState, recovering: bool, established: bool) -> bool {
    if established {
        state == PlaybackState::Playing && !recovering
    } else {
        state != PlaybackState::Failed || recovering
    }
}
#[test]
fn expected_initial_retirement_does_not_admit_failure_after_healthy_baseline() {
    assert!(
        native_state_allowed(PlaybackState::Failed, true, false),
        "initial seek retires the empty native owner"
    );
    assert!(native_state_allowed(PlaybackState::Connecting, true, false));
    assert!(native_state_allowed(PlaybackState::Playing, false, true));
    assert!(
        !native_state_allowed(PlaybackState::Failed, false, false),
        "nonrecovering startup failure remains fatal"
    );
    assert!(
        !native_state_allowed(PlaybackState::Failed, true, true),
        "established retirement remains unexpected"
    );
    assert!(!native_state_allowed(PlaybackState::Playing, true, true));
    assert!(!native_state_allowed(
        PlaybackState::Connecting,
        false,
        true
    ));
}

#[test]
fn independent_authored_blend_oracle_checks_mask_and_per_pass_quantization() {
    let roi = Roi {
        index: 0,
        base: [64, 32, 16],
        masks: [1., 0.],
    };
    assert_eq!(expected_pixel(&roi, 0.), [64, 32, 16]);
    assert_eq!(expected_pixel(&roi, 1.), [159, 79, 40]);
    assert_eq!(
        authored_response(&wlr_content::AudioSpectrum::from_bands16(
            [1.; 16], [0.; 16]
        )),
        0.
    );
    assert_eq!(
        authored_response(&wlr_content::AudioSpectrum::from_bands16(
            [1.; 16], [1.; 16]
        )),
        1.
    );
}

#[test]
#[ignore = "requires explicit owned sink, unmodified Rick project/shared assets and Vulkan"]
fn actual_rick_authored_pulse_responds_to_real_monitor_stereo_and_returns_to_silence() -> Result<()>
{
    let root = project("WLR_SCENE_REACTIVE_PROJECT")?;
    let shared = project("WLR_SHARED_ASSETS")?;
    let scene = wlr_content::load_scene(&root, Some(&shared))?;
    let roi = rick_roi(&scene)?;
    let sink = sink()?;
    let mut monitor = SceneMonitor::new(&format!("{sink}.monitor"))?;
    let result = (|| -> Result<()> {
        let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
        let mut renderer =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)?;
        let phases = vec![
            [false, false],
            [true, false],
            [false, true],
            [true, true],
            [false, false],
            [true, true],
            [false, true],
            [true, false],
            [false, false],
        ];
        let mut producer = Stimulus::scene_legacy(&sink, phases.clone())?;
        let proof = (|| -> Result<()> {
            let start = Instant::now();
            let mut checked = 0;
            while checked < phases.len() && start.elapsed() < Duration::from_secs(20) {
                producer.feed()?;
                let played = producer
                    .playback
                    .snapshot()
                    .played
                    .unwrap_or_default()
                    .as_secs_f64();
                let phase = (played / 1.5).floor() as usize;
                let within = played % 1.5;
                // Service interpolation throughout the phase, not only at assertion time.
                // This5ms CPU oracle loop is not a display-rate claim.
                let now = Instant::now();
                let bands = monitor.sample(now);
                if phase == checked && (0.65..1.05).contains(&within) {
                    let snapshot = monitor.capture.snapshot(now);
                    if snapshot.state == SpectrumState::Fresh
                        && snapshot
                            .captured_at
                            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(150))
                    {
                        let active = phases[checked];
                        let matched = (0..2).all(|c| {
                            if active[c] {
                                // Two distinct0.1-amplitude sines: sqrt((a²+a²)/2)=0.1.
                                // Allow bounded server conversion/observation variation.
                                (snapshot.rms[c] - 0.1).abs() < 0.015
                            } else {
                                snapshot.rms[c] < 0.002
                            }
                        });
                        if matched {
                            let response = authored_response(&bands);
                            ensure!(
                                if active == [true, true] {
                                    response > 0.15
                                } else {
                                    response < 0.01
                                },
                                "authored stereo threshold classification phase{checked}: response{response}, rms{:?}",
                                snapshot.rms
                            );
                            renderer.set_audio_spectrum(&bands)?;
                            let pixels = renderer.capture(
                                &gpu,
                                [scene.width, scene.height],
                                Duration::ZERO,
                                0,
                            )?;
                            let mut changed = 0;
                            for sample in &roi {
                                let expected = expected_pixel(sample, response);
                                let actual = &pixels[sample.index * 4..sample.index * 4 + 3];
                                ensure!(
                                    actual.iter().zip(expected).all(|(a, e)| a.abs_diff(e) <= 3),
                                    "phase{checked}, ROI{}, actual{actual:?}, independent expected{expected:?}, response{response}",
                                    sample.index
                                );
                                changed += usize::from(
                                    actual
                                        .iter()
                                        .zip(sample.base)
                                        .any(|(a, b)| a.abs_diff(b) > 3),
                                );
                            }
                            ensure!(
                                if active == [true, true] {
                                    changed >= 8
                                } else {
                                    changed == 0
                                },
                                "phase{checked} ROI changed{changed}"
                            );
                            eprintln!(
                                "Rick phase{checked} active{active:?} monitorseq{} rms{:?} response{response} changed{changed}",
                                snapshot.sequence, snapshot.rms
                            );
                            checked += 1;
                        }
                    }
                }
                ensure!(
                    phase <= checked,
                    "ordered authored phase skipped at{played}s, next{checked}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            ensure!(
                checked == phases.len(),
                "only{checked} authored monitor phases observed"
            );
            Ok(())
        })();
        finish(proof, producer.playback.stop().map_err(Into::into))
    })();
    let cleanup = finish(monitor.stop(), idle(&sink));
    finish(result, cleanup)
}

#[test]
#[ignore = "requires artifacts/audio-daily-scene generated from local original pulse shader sources, an owned sink and a real decoder/monitor"]
fn authored_scene_sound_objects_keep_distinct_gains_across_loops_restart_and_mute() -> Result<()> {
    let root = fixture().canonicalize()?;
    let scene = wlr_content::load_scene(&root, None)?;
    ensure!(
        scene.sounds.len() == 2
            && scene.sounds.iter().all(|sound| sound.assets.len() == 1
                && sound.playback_mode == wlr_content::SoundPlaybackMode::Loop
                && !sound.start_silent),
        "two separately authored loop objects required"
    );
    ensure!(
        scene.sounds[0].volume == 0.5 && scene.sounds[1].volume == 0.25,
        "fixture gain changed"
    );
    let sink = sink()?;
    // Two independently constructed production lifetimes verify restart without a
    // retained native input. Each lease is finished only after aggregate shutdown.
    for restart in 0..2 {
        let policy = crate::audio::GroupPolicy::new(
            &root,
            Some(&format!("scene-native-{}-{restart}", std::process::id())),
        )?;
        let mut sounds = SceneSounds::new(
            &scene,
            PlaybackOptions {
                sink: Some(sink.clone()),
                volume: 1.,
                muted: false,
            },
            policy.client(),
            wlr_video::PrepareCancel::new(),
        )?
        .context("authored sound session")?;
        let mut monitor = SceneMonitor::new(&format!("{sink}.monitor"))?;
        let result = (|| -> Result<()> {
            let start = Instant::now();
            let mut previous = 0;
            let mut left = 0;
            let mut right = 0;
            let mut left_cycles = std::collections::BTreeSet::new();
            let mut right_cycles = std::collections::BTreeSet::new();
            let mut sequence = 0;
            let mut generation = None;
            let mut inventoried = false;
            while start.elapsed() < Duration::from_secs(8) {
                sounds.update(start.elapsed())?;
                if let Some(session) = &sounds.session {
                    let state = session.snapshot();
                    ensure!(
                        native_state_allowed(
                            state.playback.state,
                            state.recovering,
                            generation.is_some()
                        ),
                        "authored scene sound became unhealthy: {state:?}"
                    );
                    if let Some(old) = generation {
                        ensure!(
                            !state.recovering && state.playback.generation == old,
                            "unexpected recovery after positive Fresh/Playing baseline: {state:?}"
                        );
                    }
                    if state.playback.state == PlaybackState::Playing && !state.recovering {
                        ensure!(
                            state.active_streams == 2,
                            "both authored loops must remain active"
                        );
                    }
                }
                let now = Instant::now();
                let snapshot = monitor.capture.snapshot(now);
                if snapshot.state == SpectrumState::Fresh
                    && snapshot.sequence > sequence
                    && snapshot
                        .captured_at
                        .is_some_and(|at| now.duration_since(at) < Duration::from_millis(150))
                {
                    sequence = snapshot.sequence;
                    let [l, r] = snapshot.rms;
                    let class = if (l - 0.07070864).abs() < 0.003 && r < 0.001 {
                        1
                    } else if (r - 0.03535505).abs() < 0.002 && l < 0.001 {
                        2
                    } else if l < 0.001 && r < 0.001 {
                        0
                    } else {
                        3
                    };
                    // Activation intentionally seeks asynchronously. Admit startup
                    // recovery only until positive real PCM and Playing coexist.
                    if generation.is_none()
                        && (class == 1 || class == 2)
                        && let Some(session) = &sounds.session
                    {
                        let state = session.snapshot();
                        if state.playback.state == PlaybackState::Playing && !state.recovering {
                            generation = Some(state.playback.generation);
                            ensure!(
                                inputs(&sink)? == 1,
                                "two authored objects must share one mixer stream"
                            );
                            inventoried = true;
                        }
                    }
                    if generation.is_some() && class != previous {
                        let cycle = sounds
                            .session
                            .as_ref()
                            .context("positive source missing")?
                            .snapshot()
                            .media_position
                            .as_millis()
                            / 1200;
                        if class == 1 && left_cycles.insert(cycle) {
                            left += 1;
                        } else if class == 2 && right_cycles.insert(cycle) {
                            right += 1;
                        }
                        eprintln!("authored native marker cycle{cycle}");
                        eprintln!(
                            "scene sound restart{restart} marker{class} RMS{:?} seq{sequence}",
                            snapshot.rms
                        );
                        previous = class;
                    }
                    if left_cycles.intersection(&right_cycles).count() >= 3
                        && sounds.session.as_ref().is_some_and(|s| {
                            s.snapshot().media_position >= Duration::from_millis(3600)
                        })
                    {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            ensure!(
                left_cycles.intersection(&right_cycles).count() >= 3 && inventoried,
                "three complete paired marker cycles required, L{left}/R{right}, paired{}, native{inventoried}",
                left_cycles.intersection(&right_cycles).count()
            );
            Ok(())
        })();
        let stop = sounds.stop();
        sounds.finish_shutdown(stop.is_err());
        let cleanup = finish(finish(stop, monitor.stop()), idle(&sink));
        finish(result, cleanup)?;
    }
    muted_scene_retains_external_monitor_reactivity(&scene, &root, &sink)
}

fn muted_scene_retains_external_monitor_reactivity(
    scene: &Scene,
    root: &Path,
    sink: &str,
) -> Result<()> {
    let policy =
        crate::audio::GroupPolicy::new(root, Some(&format!("scene-muted-{}", std::process::id())))?;
    let mut sounds = SceneSounds::new(
        scene,
        PlaybackOptions {
            sink: Some(sink.into()),
            volume: 1.,
            muted: true,
        },
        policy.client(),
        wlr_video::PrepareCancel::new(),
    )?
    .context("muted authored session")?;
    let mut monitor = SceneMonitor::new(&format!("{sink}.monitor"))?;
    let result = (|| -> Result<()> {
        let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None)?;
        let mut renderer =
            wlr_render::SceneRenderer::new(&gpu, scene, wgpu::TextureFormat::Rgba8Unorm)?;
        let start = Instant::now();
        let mut quiet = 0;
        let mut sequence = 0;
        let mut ready: Option<(Instant, u64, Duration)> = None;
        let mut advanced = false;
        while start.elapsed() < Duration::from_secs(3) {
            sounds.update(start.elapsed())?;
            let now = Instant::now();
            if let Some(session) = &sounds.session {
                let state = session.snapshot();
                ensure!(
                    native_state_allowed(state.playback.state, state.recovering, ready.is_some()),
                    "muted source failed: {state:?}"
                );
                if let Some((_, generation, clock)) = ready {
                    ensure!(
                        !state.recovering
                            && state.playback.state == PlaybackState::Playing
                            && state.playback.generation == generation
                            && state.active_streams == 2,
                        "muted source lost healthy native generation: {state:?}"
                    );
                    advanced = state.media_position >= clock + Duration::from_millis(300);
                } else if !state.recovering
                    && state.playback.state == PlaybackState::Playing
                    && state.active_streams == 2
                {
                    ensure!(
                        inputs(sink)? == 1,
                        "muted authored source must have one active mixer before external source"
                    );
                    ready = Some((
                        Instant::now(),
                        state.playback.generation,
                        state.media_position,
                    ));
                }
            }
            let snapshot = monitor.capture.snapshot(now);
            if ready.is_some_and(|(at, _, _)| {
                snapshot.captured_at.is_some_and(|captured| {
                    captured >= at + Duration::from_millis(250)
                        && now.duration_since(captured) < Duration::from_millis(150)
                })
            }) && snapshot.state == SpectrumState::Fresh
                && snapshot.sequence > sequence
            {
                sequence = snapshot.sequence;
                ensure!(
                    snapshot.rms.iter().all(|v| *v < 0.001),
                    "active muted authored tracks leaked PCM: {:?}",
                    snapshot.rms
                );
                quiet += 1;
            }
            if quiet >= 8 && advanced {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let (_, muted_generation, _) = ready.context("muted Playing/native baseline missing")?;
        ensure!(
            quiet >= 8 && advanced,
            "fresh post-activation quiet windows or advancing muted clock missing"
        );
        eprintln!(
            "muted generation{muted_generation}: active_streams2 native_inputs1 fresh_quiet_windows{quiet} clock_advanced300ms=true"
        );
        renderer.set_audio_spectrum(&wlr_content::AudioSpectrum::SILENT)?;
        let baseline = renderer.capture(&gpu, [64, 32], Duration::ZERO, 0)?;
        let mut producer = Stimulus::scene_legacy(sink, vec![[true, false], [false, false]])?;
        let proof = (|| -> Result<()> {
            let started = Instant::now();
            let mut reacted = false;
            let mut returned = false;
            while started.elapsed() < Duration::from_secs(5) {
                producer.feed()?;
                sounds.update(start.elapsed())?;
                let state = sounds
                    .session
                    .as_ref()
                    .context("muted production source disappeared")?
                    .snapshot();
                ensure!(
                    !state.recovering
                        && state.playback.state == PlaybackState::Playing
                        && state.playback.generation == muted_generation
                        && state.active_streams == 2,
                    "muted native source changed while external monitor reacted: {state:?}"
                );
                let now = Instant::now();
                let bands = monitor.sample(now);
                let snapshot = monitor.capture.snapshot(now);
                let played = producer
                    .playback
                    .snapshot()
                    .played
                    .unwrap_or_default()
                    .as_secs_f64();
                if (0.6..1.1).contains(&played)
                    && snapshot.state == SpectrumState::Fresh
                    && (snapshot.rms[0] - 0.1).abs() < 0.015
                    && snapshot.rms[1] < 0.001
                    && !reacted
                {
                    renderer.set_audio_spectrum(&bands)?;
                    let pixels = renderer.capture(&gpu, [64, 32], Duration::ZERO, 0)?;
                    let mut changed = 0;
                    for y in 0..32 {
                        for x in 0..64 {
                            let i = (y * 64 + x) * 4;
                            if x < 32 {
                                changed += usize::from(pixels[i..i + 3] != baseline[i..i + 3]);
                            } else {
                                ensure!(
                                    pixels[i..i + 3] == baseline[i..i + 3],
                                    "authored mask leaked into inactive half"
                                );
                            }
                        }
                    }
                    ensure!(
                        changed == 32 * 32,
                        "muted playback blocked independent MONITOR-driven authored response"
                    );
                    reacted = true;
                }
                if played > 2.1
                    && snapshot.state == SpectrumState::Fresh
                    && snapshot.rms.iter().all(|v| *v < 0.001)
                {
                    renderer.set_audio_spectrum(&bands)?;
                    ensure!(
                        renderer.capture(&gpu, [64, 32], Duration::ZERO, 0)? == baseline,
                        "fresh silence did not restore authored image"
                    );
                    returned = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            ensure!(
                reacted && returned,
                "independent monitor reaction/silence incomplete"
            );
            Ok(())
        })();
        finish(proof, producer.playback.stop().map_err(Into::into))
    })();
    let stop = sounds.stop();
    sounds.finish_shutdown(stop.is_err());
    finish(result, finish(finish(stop, monitor.stop()), idle(sink)))
}

#[test]
#[ignore = "requires unmodified Rick project/shared assets; CPU only, opens no device"]
fn actual_rick_roi_preflight_without_devices() -> Result<()> {
    let root = project("WLR_SCENE_REACTIVE_PROJECT")?;
    let shared = project("WLR_SHARED_ASSETS")?;
    let scene = wlr_content::load_scene(&root, Some(&shared))?;
    let roi = rick_roi(&scene)?;
    ensure!(
        roi.iter()
            .all(|sample| expected_pixel(sample, 0.) == sample.base),
        "silence must preserve every authored ROI pixel"
    );
    Ok(())
}

#[test]
#[ignore = "requires artifacts/audio-daily-scene generated from local original pulse shader sources and an exclusive owned sink for the scheduling gap and decoded monitor markers"]
fn healthy_scene_sound_gap_retires_old_pcm_and_resumes_at_frozen_visual_anchor() -> Result<()> {
    let root = fixture().canonicalize()?;
    let scene = wlr_content::load_scene(&root, None)?;
    let sink = sink()?;
    let policy =
        crate::audio::GroupPolicy::new(&root, Some(&format!("scene-gap-{}", std::process::id())))?;
    let mut sounds = SceneSounds::new(
        &scene,
        PlaybackOptions {
            sink: Some(sink.clone()),
            volume: 1.,
            muted: false,
        },
        policy.client(),
        wlr_video::PrepareCancel::new(),
    )?
    .context("authored gap source")?;
    let mut monitor = SceneMonitor::new(&format!("{sink}.monitor"))?;
    let result = (|| -> Result<()> {
        let active_start = Instant::now();
        let (frozen, old_generation) = loop {
            ensure!(
                active_start.elapsed() < Duration::from_secs(8),
                "positive healthy pre-gap baseline timed out"
            );
            let visual = active_start.elapsed();
            sounds.update(visual)?;
            let now = Instant::now();
            let observed = monitor.capture.snapshot(now);
            if let Some(session) = &sounds.session {
                let state = session.snapshot();
                ensure!(
                    native_state_allowed(state.playback.state, state.recovering, false),
                    "pre-gap startup failed: {state:?}"
                );
                let phase = visual.as_secs_f64() % 1.2;
                if visual >= Duration::from_millis(1200)
                    && (0.32..0.42).contains(&phase)
                    && !state.recovering
                    && state.playback.state == PlaybackState::Playing
                    && state.active_streams == 2
                    && observed.state == SpectrumState::Fresh
                    && observed
                        .captured_at
                        .is_some_and(|at| now.duration_since(at) < Duration::from_millis(150))
                    && (observed.rms[0] - 0.07070864).abs() < 0.003
                    && observed.rms[1] < 0.001
                {
                    ensure!(
                        inputs(&sink)? == 1,
                        "one healthy native mixer required before gap"
                    );
                    break (visual, state.playback.generation);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let gap_start = Instant::now();
        // This is a real dispatch gap, while the active visual clock remains frozen.
        std::thread::sleep(Duration::from_millis(2150));
        let now = Instant::now();
        let drained = monitor.capture.snapshot(now);
        ensure!(
            drained.state == SpectrumState::Fresh
                && drained
                    .captured_at
                    .is_some_and(|at| at >= gap_start + Duration::from_secs(1)
                        && now.duration_since(at) < Duration::from_millis(150))
                && drained.rms.iter().all(|r| *r < 0.001),
            "old queued PCM did not drain to fresh silence during scheduling gap: {drained:?}"
        );
        eprintln!(
            "QA07 positive generation{old_generation}, frozen_visual{frozen:?}, actual_gap{:?}, fresh_old_tail_rms{:?}",
            gap_start.elapsed(),
            drained.rms
        );
        let resumed = Instant::now();
        sounds.update_with_discontinuity(frozen, true)?;
        let mut native_zero = inputs(&sink)? == 0;
        let mut new_generation = None;
        let mut sequence = 0;
        let mut left = std::collections::BTreeSet::new();
        let mut right = std::collections::BTreeSet::new();
        let mut quiet = std::collections::BTreeSet::new();
        while resumed.elapsed() < Duration::from_secs(8) {
            ensure!(
                new_generation.is_some() || resumed.elapsed() <= Duration::from_secs(5),
                "first positive replacement did not meet the five-second resume deadline"
            );
            let visual = frozen + resumed.elapsed();
            sounds.update(visual)?;
            let now = Instant::now();
            let observed = monitor.capture.snapshot(now);
            let state = sounds
                .session
                .as_ref()
                .context("gap source disappeared")?
                .snapshot();
            ensure!(
                native_state_allowed(
                    state.playback.state,
                    state.recovering,
                    new_generation.is_some()
                ),
                "gap recovery source unhealthy: {state:?}"
            );
            if let Some(generation) = new_generation {
                ensure!(
                    state.playback.generation == generation,
                    "unexpected second native generation after anchored baseline"
                );
            } else if !native_zero {
                let count = inputs(&sink)?;
                ensure!(count <= 1, "old and new native owners overlapped");
                native_zero = count == 0;
            }
            if !state.recovering
                && state.playback.state == PlaybackState::Playing
                && state.playback.generation != old_generation
                && observed.state == SpectrumState::Fresh
                && observed.sequence > sequence
                && observed.captured_at.is_some_and(|at| {
                    at >= resumed && now.duration_since(at) < Duration::from_millis(150)
                })
            {
                sequence = observed.sequence;
                let played = state
                    .playback
                    .played
                    .context("anchored audible clock missing")?;
                ensure!(
                    played >= frozen,
                    "native media reset below frozen visual anchor: {played:?} < {frozen:?}"
                );
                ensure!(
                    played.abs_diff(visual) <= Duration::from_millis(200),
                    "new audible clock followed wall gap or reset instead of frozen anchor: native{played:?}, visual{visual:?}"
                );
                let phase = played.as_secs_f64() % 1.2;
                let cycle = played.as_millis() / 1200;
                let expected = if (0.30..0.45).contains(&phase) {
                    Some((1, [0.07070864, 0.]))
                } else if (0.80..0.95).contains(&phase) {
                    Some((2, [0., 0.03535505]))
                } else if (0.04..0.14).contains(&phase) {
                    Some((0, [0., 0.]))
                } else {
                    None
                };
                if let Some((class, expected)) = expected {
                    ensure!(
                        observed
                            .rms
                            .iter()
                            .zip(expected)
                            .all(|(actual, want)| (*actual - want).abs()
                                < if want == 0. { 0.001 } else { 0.003 }),
                        "anchored marker correspondence failed: clock{played:?}, phase{phase}, expected{expected:?}, observed{:?}",
                        observed.rms
                    );
                    if class != 0 && new_generation.is_none() {
                        ensure!(
                            native_zero,
                            "native-zero retirement barrier was not observed before new positive source"
                        );
                        ensure!(
                            inputs(&sink)? == 1,
                            "anchored replacement must own exactly one native mixer"
                        );
                        let first_positive = resumed.elapsed();
                        ensure!(
                            first_positive <= Duration::from_secs(5),
                            "first positive Fresh/Playing/native1 replacement exceeded five seconds: {first_positive:?}"
                        );
                        new_generation = Some(state.playback.generation);
                        eprintln!(
                            "QA07 first positive replacement after resume: {first_positive:?}"
                        );
                        eprintln!(
                            "QA07 replacement generation{}, one native mixer, frozen anchor{frozen:?}",
                            state.playback.generation
                        );
                    }
                    if new_generation.is_some() {
                        let inserted = match class {
                            1 => left.insert(cycle),
                            2 => right.insert(cycle),
                            _ => quiet.insert(cycle),
                        };
                        if inserted {
                            eprintln!(
                                "QA07 anchored cycle{cycle} marker{class} media{played:?} visual{visual:?} RMS{:?}",
                                observed.rms
                            );
                        }
                    }
                }
            }
            if left.intersection(&right).count() >= 2 && quiet.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        ensure!(
            native_zero
                && new_generation.is_some()
                && left.intersection(&right).count() >= 2
                && quiet.len() >= 2,
            "anchored recovery incomplete: old_zero{native_zero}, new{new_generation:?}, paired_cycles{}, quiet_cycles{}",
            left.intersection(&right).count(),
            quiet.len()
        );
        Ok(())
    })();
    let stop = sounds.stop();
    sounds.finish_shutdown(stop.is_err());
    finish(result, finish(finish(stop, monitor.stop()), idle(&sink)))
}
