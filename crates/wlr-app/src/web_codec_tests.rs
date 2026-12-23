//! Short encoded-media proofs through CLI audio policy, common PCM playback and native MONITOR.
//! Correlation here compares spectra against known synthetic tones, never captured raw waveforms.
use super::*;
use std::process::{Command, Stdio};
use wlr_audio::{MonitorTarget, PlaybackState, SpectrumAnalyzer};

#[test]
#[ignore = "requires parent-owned idle WLR_AUDIO_TEST_SINK and frozen WLR_CEF_HELPER/WLR_CEF_RUNTIME"]
fn authored_mp3_via_policy_to_native_monitor() -> Result<()> {
    codec_monitor_proof("mp3.html", "MP3")
}
#[test]
#[ignore = "requires parent-owned idle WLR_AUDIO_TEST_SINK and frozen WLR_CEF_HELPER/WLR_CEF_RUNTIME"]
fn authored_ogg_vorbis_via_policy_to_native_monitor() -> Result<()> {
    codec_monitor_proof("vorbis.html", "Ogg Vorbis")
}
#[test]
#[ignore = "requires parent-owned idle WLR_AUDIO_TEST_SINK and frozen WLR_CEF_HELPER/WLR_CEF_RUNTIME"]
fn authored_flac_via_policy_to_native_monitor() -> Result<()> {
    codec_monitor_proof("flac.html", "FLAC")
}

fn pactl(arguments: &[&str]) -> Result<String> {
    let mut child = Command::new("pactl")
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.into());
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("bounded owned-sink census timed out");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let output = child.wait_with_output()?;
    anyhow::ensure!(output.status.success(), "owned-sink census failed");
    anyhow::ensure!(output.stdout.len() <= 64 * 1024, "census exceeded bounds");
    Ok(String::from_utf8(output.stdout)?)
}
fn owned_inputs(sink: &str) -> Result<Vec<u32>> {
    let sinks = pactl(&["list", "short", "sinks"])?;
    let index = sinks
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let index = fields.next()?;
            (fields.next()? == sink).then_some(index)
        })
        .context("parent-owned sink missing")?
        .parse::<u32>()?;
    let inputs = pactl(&["list", "short", "sink-inputs"])?;
    let mut owned = Vec::new();
    for line in inputs.lines() {
        let mut fields = line.split_whitespace();
        let input = fields.next().context("input census index missing")?;
        let target = fields.next().context("input census sink missing")?;
        if target.parse::<u32>()? == index {
            owned.push(input.parse()?);
        }
    }
    owned.sort_unstable();
    Ok(owned)
}
fn peak(values: &[f32; 64]) -> usize {
    values
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(index, _)| index)
}
fn cosine(left: &[f32; 64], right: &[f32; 64]) -> f64 {
    let dot: f64 = left
        .iter()
        .zip(right)
        .map(|(a, b)| f64::from(*a) * f64::from(*b))
        .sum();
    let norm = |values: &[f32; 64]| {
        values
            .iter()
            .map(|v| f64::from(*v).powi(2))
            .sum::<f64>()
            .sqrt()
    };
    let denominator = norm(left) * norm(right);
    if denominator > 0. {
        dot / denominator
    } else {
        0.
    }
}
fn template() -> SpectrumSnapshot {
    // Fixtures declare amplitude .25; the real WebAudioPolicy applies gain .5.
    let samples: Vec<f32> = (0..2048)
        .flat_map(|frame| {
            let time = f64::from(frame) / 48_000.;
            [
                (0.125 * (std::f64::consts::TAU * 440. * time).sin()) as f32,
                (0.125 * (std::f64::consts::TAU * 1760. * time).sin()) as f32,
            ]
        })
        .collect();
    SpectrumAnalyzer::new(0)
        .push(&samples, Instant::now())
        .expect("finite synthetic stereo")
        .expect("one complete template window")
}
struct Oracle {
    template: SpectrumSnapshot,
}
impl Oracle {
    fn correlations(&self, snapshot: &SpectrumSnapshot) -> [f64; 4] {
        [
            cosine(&snapshot.left, &self.template.left),
            cosine(&snapshot.right, &self.template.right),
            cosine(&snapshot.left, &self.template.right),
            cosine(&snapshot.right, &self.template.left),
        ]
    }
    fn valid(&self, snapshot: &SpectrumSnapshot, after: Instant) -> bool {
        let correlation = self.correlations(snapshot);
        // Bands of the pink-noise table, by hand: 440Hz→16,1760Hz→36.
        snapshot.state == SpectrumState::Fresh
            && snapshot.captured_at.is_some_and(|at| at >= after)
            && snapshot.rms.iter().all(|rms| (0.070..=0.105).contains(rms))
            && peak(&snapshot.left).abs_diff(16) <= 1
            && peak(&snapshot.right).abs_diff(36) <= 1
            && correlation[0] >= 0.95
            && correlation[1] >= 0.95
            && correlation[2] <= 0.10
            && correlation[3] <= 0.10
            && snapshot.left[16] > snapshot.left[36] * 10.
            && snapshot.right[36] > snapshot.right[16] * 10.
    }
}
#[derive(Default)]
struct Windows {
    generation: Option<u64>,
    sequence: Option<u64>,
    first: Option<Instant>,
    count: u64,
    span: Duration,
}
impl Windows {
    fn observe(&mut self, snapshot: &SpectrumSnapshot, valid: bool) -> bool {
        if self.generation != Some(snapshot.generation) {
            *self = Self {
                generation: Some(snapshot.generation),
                ..Self::default()
            };
        }
        if !valid {
            if self.sequence.is_none_or(|last| snapshot.sequence > last) {
                self.sequence = Some(snapshot.sequence);
            }
            self.first = None;
            self.count = 0;
            self.span = Duration::ZERO;
            return false;
        }
        if self.sequence.is_some_and(|last| snapshot.sequence <= last) {
            return false;
        }
        self.sequence = Some(snapshot.sequence);
        let Some(at) = snapshot.captured_at else {
            return false;
        };
        self.count += 1;
        self.span = at.saturating_duration_since(*self.first.get_or_insert(at));
        self.count >= 5 && self.span >= Duration::from_millis(500)
    }
}
fn codec_monitor_proof(entry: &str, codec: &str) -> Result<()> {
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").context("parent-owned idle sink required")?;
    anyhow::ensure!(
        sink.starts_with("wlr_audio_test_")
            && sink.len() <= 255
            && sink
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte)),
        "refuse non-test sink"
    );
    let helper = std::env::var_os("WLR_CEF_HELPER").context("frozen WLR_CEF_HELPER required")?;
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").context("frozen WLR_CEF_RUNTIME required")?;
    anyhow::ensure!(
        owned_inputs(&sink)?.is_empty(),
        "parent-owned codec sink must be idle"
    );
    let options = crate::audio::AudioOptions {
        volume: 50,
        sink: Some(sink.clone()),
        ..Default::default()
    };
    options.validate()?;
    let policy = WebAudioPolicy::new(&options, "preview", options.effective_volume("preview"));
    let config = policy.configure(
        CefConfig::new(Path::new(&helper), Path::new(&runtime))?
            .with_timeout(Duration::from_secs(15))?,
    );
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-codecs");
    let assets = WebAssets::open(&root, entry)?;
    let oracle = Oracle {
        template: template(),
    };
    let mut monitor = MonitorCapture::new(MonitorTarget::MonitorSource(format!("{sink}.monitor")))?;
    let result = (|| -> Result<()> {
        let proof_started = Instant::now();
        let (mut playback, page) = WebPlayback::launch(&config, assets, Viewport::new(128, 128)?)?;
        let proof = (|| -> Result<()> {
            policy.attach(&mut playback)?;
            anyhow::ensure!(
                playback.pcm.is_some(),
                "real policy omitted common PCM owner"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut windows = Windows::default();
            let mut browser_generation = None;
            let mut native_generation = None;
            let mut input = None;
            let mut paints = 0;
            let mut latest = monitor.snapshot(Instant::now());
            while Instant::now() < deadline {
                playback.update()?;
                if let Some(paint) = playback.take_frame(&page)? {
                    playback.recycle_paint(paint)?;
                    paints += 1;
                }
                let pcm = playback
                    .pcm
                    .as_ref()
                    .context("common PCM owner disappeared")?;
                let (generation, terminal, _) = pcm.status();
                anyhow::ensure!(!terminal, "{codec}: PCM became terminal");
                if browser_generation.is_some() {
                    anyhow::ensure!(
                        generation == browser_generation,
                        "{codec}: active browser PCM epoch disappeared/changed"
                    );
                }
                if let Some(generation) = generation {
                    let expected = *browser_generation.get_or_insert(generation);
                    anyhow::ensure!(
                        generation == expected,
                        "{codec}: browser PCM generation changed"
                    );
                }
                if let Some(snapshot) = pcm.native_snapshot() {
                    anyhow::ensure!(
                        snapshot.error.is_none(),
                        "{codec}: native fault: {:?}",
                        snapshot.error
                    );
                    if let Some(expected) = native_generation {
                        anyhow::ensure!(
                            snapshot.generation == expected
                                && snapshot.state == PlaybackState::Playing,
                            "{codec}: active native epoch/state changed: {:?}",
                            snapshot
                        );
                    }
                    if snapshot.state == PlaybackState::Playing {
                        let expected = *native_generation.get_or_insert(snapshot.generation);
                        anyhow::ensure!(
                            snapshot.generation == expected,
                            "{codec}: native epoch changed"
                        );
                        if input.is_none() {
                            let inputs = owned_inputs(&sink)?;
                            anyhow::ensure!(
                                inputs.len() == 1,
                                "{codec}: expected one native playback owner"
                            );
                            input = Some(inputs[0]);
                        }
                    }
                } else {
                    anyhow::ensure!(
                        native_generation.is_none(),
                        "{codec}: native owner disappeared during positive proof"
                    );
                }
                latest = monitor.snapshot(Instant::now());
                if windows.observe(&latest, oracle.valid(&latest, proof_started))
                    && paints > 0
                    && browser_generation.is_some()
                    && native_generation.is_some()
                    && playback
                        .pcm
                        .as_ref()
                        .and_then(|pcm| pcm.native_snapshot())
                        .is_some_and(|snapshot| {
                            snapshot.state == PlaybackState::Playing
                                && Some(snapshot.generation) == native_generation
                                && snapshot.error.is_none()
                        })
                {
                    anyhow::ensure!(
                        owned_inputs(&sink)? == input.into_iter().collect::<Vec<_>>(),
                        "{codec}: native owner changed or overlapped"
                    );
                    eprintln!(
                        "CODEC_COMMON_MONITOR codec={codec} entry={entry} policy_gain=.5 browser_generation={browser_generation:?} native_generation={native_generation:?} input={input:?} monitor_generation={} sequence={} unique_fresh={} capture_span_ms={} rms={:?} peaks={}/{} spectral_cosine_L_R_crossL_crossR={:?} paints={paints}",
                        latest.generation,
                        latest.sequence,
                        windows.count,
                        windows.span.as_millis(),
                        latest.rms,
                        peak(&latest.left),
                        peak(&latest.right),
                        oracle.correlations(&latest)
                    );
                    return Ok(());
                }
                std::thread::sleep(playback.update_interval());
            }
            bail!(
                "{codec}: no sustained codec→policy→common PCM→native MONITOR proof: state={:?} rms={:?} correlations={:?} monitor_error={:?}",
                latest.state,
                latest.rms,
                oracle.correlations(&latest),
                monitor.failure_reason()
            )
        })();
        finish(proof, playback.stop())
    })();
    let result = finish(
        result,
        monitor.stop().context("stopping independent codec MONITOR"),
    );
    let cleanup = (|| -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !owned_inputs(&sink)?.is_empty() {
            anyhow::ensure!(
                Instant::now() < deadline,
                "codec native input survived explicit cleanup"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    })();
    finish(result, cleanup)
}

#[test]
fn codec_oracle_rejects_silence_swapped_and_duplicate_channels_without_native_work() {
    let oracle = Oracle {
        template: template(),
    };
    let mut matching = oracle.template;
    let after = Instant::now();
    matching.captured_at = Some(after);
    assert!(oracle.valid(&matching, after));
    let mut swapped = matching;
    std::mem::swap(&mut swapped.left, &mut swapped.right);
    assert!(!oracle.valid(&swapped, after));
    let mut duplicate = matching;
    duplicate.right = duplicate.left;
    assert!(!oracle.valid(&duplicate, after));
    assert!(!oracle.valid(
        &SpectrumSnapshot::zero(SpectrumState::Unavailable, 1),
        after
    ));
    matching.left.fill(0.);
    matching.right.fill(0.);
    matching.rms = [0.; 2];
    assert!(!oracle.valid(&matching, after));
}
#[test]
fn codec_window_oracle_requires_unique_generation_local_fresh_half_second() {
    let mut windows = Windows::default();
    let mut snapshot = template();
    let start = Instant::now();
    snapshot.generation = 1;
    snapshot.sequence = 1;
    snapshot.captured_at = Some(start);
    assert!(!windows.observe(&snapshot, true));
    for _ in 0..20 {
        assert!(!windows.observe(&snapshot, true));
    }
    for sequence in 2..=5 {
        snapshot.sequence = sequence;
        snapshot.captured_at = Some(start + Duration::from_millis(sequence * 50));
        assert!(!windows.observe(&snapshot, true));
    }
    snapshot.sequence = 6;
    snapshot.captured_at = Some(start + Duration::from_millis(500));
    assert!(windows.observe(&snapshot, true));
    snapshot.generation = 2;
    snapshot.sequence = 1;
    assert!(!windows.observe(&snapshot, true));
    assert_eq!(windows.count, 1);
}
