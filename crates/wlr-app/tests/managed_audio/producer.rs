//! Ignored real CPU Content -> Worker -> Video/FFmpeg -> Reserve/Handoff proof.
//! No GPU, native playback, sink, lease or compositor is created. The visual
//! withdrawal/submission notifications below are explicitly synthetic test inputs.
//! The test runner must pin the test ELF and the fixed /usr/bin/ffprobe and
//! /usr/bin/ffmpeg hashes, and enforce an outer process deadline. Conversion
//! differences FAIL;
//! there is no normalization, rounding, fitted tolerance or replacement reference.

use super::super::pcm::{Admission, Handoff, Pump, Reserve};
use super::super::{BLOCK, Gain, PREFIX_FRAMES, RESERVE_CAP_FRAMES, RESERVE_FRAMES};
use super::*;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    num::NonZeroU64,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::atomic::AtomicU64,
};
use wlr_audio::SubmitStatus;

const TOTAL: usize = 192_000;
const CUT: usize = 7 * BLOCK;
static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

#[test]
fn first_clean_join_observation_must_precede_deadline_and_timely_ack_stays_idempotent() {
    fn finished(since: Instant) -> Worker {
        let (_block_sender, blocks) = mpsc::sync_channel(1);
        let (_event_sender, events) = mpsc::sync_channel(1);
        let join = thread::spawn(|| Outcome {
            clean: true,
            fault: None,
        });
        let bound = Instant::now() + Duration::from_secs(1);
        while !join.is_finished() {
            assert!(Instant::now() < bound);
            thread::yield_now();
        }
        Worker {
            key: key(31, 303),
            cancelled: Arc::new(AtomicBool::new(false)),
            prepare_cancel: wlr_video::PrepareCancel::new(),
            producer_cancel: Arc::new(OnceLock::new()),
            blocks,
            events,
            join: Some(join),
            retiring_since: Some(since),
            cleanup_fault: None,
            joined_clean: false,
            operational_fault: None,
        }
    }
    let at = Instant::now();
    let budget = RESTART_BOUND + CLEANUP_BOUND + SERVICE_BOUND;
    let mut timely = finished(at);
    assert!(
        timely
            .poll_join_at(at + budget - Duration::from_nanos(1))
            .unwrap()
            .is_some()
    );
    assert!(timely.join.is_none());
    assert!(
        timely
            .poll_join_at(at + budget + Duration::from_secs(10))
            .unwrap()
            .is_some(),
        "accepted timely ACK is idempotent"
    );
    for late in [at + budget, at + budget + Duration::from_nanos(1)] {
        let mut worker = finished(at);
        assert!(
            worker.poll_join_at(late).is_err(),
            "first late observation cannot prove in-budget cleanup"
        );
        assert!(
            worker.join.is_none(),
            "late actual owner must still be joined"
        );
        assert!(
            worker.poll_join_at(late + Duration::from_secs(1)).is_err(),
            "late cleanup must not erase deadline failure"
        );
    }
}

fn key(request: u64, epoch: u64) -> SourceKey {
    SourceKey {
        request: NonZeroU64::new(request).unwrap(),
        epoch: NonZeroU64::new(epoch).unwrap(),
        media_origin_frame: 0,
    }
}

fn counter(frame: usize, b: bool) -> [i16; 2] {
    assert!(frame < TOTAL, "bounded first-party PCM16 source");
    let value = i16::try_from(8192 + frame / 16).expect("bounded PCM16 counter");
    if b { [-value, value] } else { [value, -value] }
}

struct Fixture(PathBuf);

impl Fixture {
    fn directory() -> Result<Self> {
        let directory = std::env::temp_dir().join(format!(
            "wlr-real-managed-producer-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&directory)?;
        Ok(Self(directory))
    }

    fn new() -> Result<Self> {
        let fixture = Self::directory()?;
        for (name, b) in [("a", false), ("b", true)] {
            let project = fixture.0.join(name);
            fs::DirBuilder::new().mode(0o700).create(&project)?;
            write_private(
                &project.join("project.json"),
                br#"{"type":"scene","file":"scene.json","title":"First-party exact counter"}"#,
            )?;
            // Sound-only loading must not require visual assets or a renderer.
            write_private(&project.join("scene.json"),
                br#"{"objects":[{"sound":["counter.wav"],"playbackmode":"single","volume":1.0,"startsilent":false}]}"#)?;
            write_wav(&project.join("counter.wav"), b)?;
        }
        Ok(fixture)
    }

    fn recipe(&self, name: &str) -> Result<Recipe> {
        let project = self.0.join(name);
        let resolved =
            crate::project_selection::resolve(&project, &std::collections::BTreeMap::new())?;
        Ok(Recipe {
            assets: None,
            resolved,
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_private(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    new_private(path)?.write_all(bytes)?;
    Ok(())
}

fn write_wav(path: &Path, b: bool) -> Result<()> {
    let data_bytes = u32::try_from(TOTAL * 4)?;
    let mut output = BufWriter::new(new_private(path)?);
    output.write_all(b"RIFF")?;
    output.write_all(&(36 + data_bytes).to_le_bytes())?;
    output.write_all(b"WAVEfmt ")?;
    output.write_all(&16u32.to_le_bytes())?;
    output.write_all(&1u16.to_le_bytes())?;
    output.write_all(&2u16.to_le_bytes())?;
    output.write_all(&48_000u32.to_le_bytes())?;
    output.write_all(&192_000u32.to_le_bytes())?;
    output.write_all(&4u16.to_le_bytes())?;
    output.write_all(&16u16.to_le_bytes())?;
    output.write_all(b"data")?;
    output.write_all(&data_bytes.to_le_bytes())?;
    for frame in 0..TOTAL {
        for sample in counter(frame, b) {
            output.write_all(&sample.to_le_bytes())?;
        }
    }
    output.flush()?;
    Ok(())
}

/// Workers are declared before the fixture so normal field destruction joins
/// both workers before removing any files. Drop cancels both before either join;
/// it is failure cleanup only, not a clean retirement assertion or bounded gate.
struct OwnedRun {
    workers: [Worker; 2],
    _fixture: Fixture,
}

impl OwnedRun {
    fn new(a: SourceKey, b: SourceKey) -> Result<Self> {
        let fixture = Fixture::new()?;
        let first = Worker::spawn(a, fixture.recipe("a")?, Default::default())?;
        let second = Worker::spawn(b, fixture.recipe("b")?, Default::default())?;
        Ok(Self {
            workers: [first, second],
            _fixture: fixture,
        })
    }
}

impl Drop for OwnedRun {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            worker.cancel();
        }
        // Worker::Drop joins any retained handle. The outer test deadline bounds
        // pathological cleanup; fixture removal cannot race an unjoined worker.
    }
}

#[derive(Default)]
struct ProducerCursor {
    ready: bool,
    eof: bool,
    ordinal: u64,
    frame: u64,
}

fn fill(
    worker: &mut Worker,
    reserve: &mut Reserve,
    cursor: &mut ProducerCursor,
    target: usize,
    b: bool,
    deadline: Instant,
) -> Result<()> {
    while reserve.frames() < target {
        ensure!(
            Instant::now() < deadline,
            "real CPU producer aggregate deadline"
        );
        while let Some(event) = worker.poll_event()? {
            match event {
                Event::Ready => {
                    ensure!(!cursor.ready, "duplicate real producer Ready");
                    cursor.ready = true;
                }
                Event::Eof => cursor.eof = true,
                Event::Layers(_) => anyhow::bail!("counter fixture is not a layer scene"),
                Event::NoSources => anyhow::bail!("counter fixture has no autoplay source"),
                Event::Fault(error) => anyhow::bail!("real CPU producer fault: {error}"),
            }
        }
        let Some(block) = worker.poll_block() else {
            ensure!(!cursor.eof, "real producer EOF before requested PCM tail");
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        ensure!(cursor.ready, "real block before Ready");
        ensure!(
            block.epoch == worker.key().epoch.get()
                && block.ordinal == cursor.ordinal
                && block.first_media_frame == cursor.frame,
            "real producer epoch/ordinal/origin discontinuity"
        );
        ensure!(
            block.samples.len() == BLOCK * 2,
            "counter decoder block boundary differs"
        );
        ensure!(
            cursor.frame + BLOCK as u64 <= TOTAL as u64,
            "producer exceeded finite WAV tail"
        );
        // Verify the real FFmpeg/mixer output before reserve gain processing.
        for (offset, samples) in block.samples.as_chunks::<2>().0.iter().enumerate() {
            let frame = cursor.frame as usize + offset;
            for (channel, expected) in counter(frame, b).into_iter().enumerate() {
                let actual = samples[channel];
                let expected = f32::from(expected) / 32768.;
                ensure!(
                    actual.is_finite() && actual.to_bits() == expected.to_bits(),
                    "real decoded PCM16 mismatch at frame{frame}/channel{channel}"
                );
            }
        }
        ensure!(
            reserve.has_credit(),
            "test must respect real producer credit"
        );
        ensure!(
            matches!(reserve.admit(block)?, Admission::Accepted),
            "real producer block unexpectedly refused"
        );
        cursor.ordinal += 1;
        cursor.frame += BLOCK as u64;
    }
    Ok(())
}

fn joined(worker: &mut Worker) -> Result<JoinedProducer> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(proof) = worker.poll_join()? {
            return Ok(proof);
        }
        ensure!(
            Instant::now() < deadline,
            "real CPU worker clean-join deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn invalid_metadata_reports_operational_fault_but_empty_and_silent_sources_join_cleanly()
-> Result<()> {
    // These paths cannot reach Video preparation: invalid project kind refuses
    // in Content; empty/silent input returns NoSources before creating a decoder.
    // The silent asset is deliberately invalid media so accidental decode fails.
    for case in ["invalid-kind", "empty", "silent"] {
        let fixture = Fixture::directory()?;
        let project = &fixture.0;
        let project_json: &[u8] = if case == "invalid-kind" {
            br#"{"type":"video","file":"nonexistent-media"}"#
        } else {
            br#"{"type":"scene","file":"scene.json"}"#
        };
        write_private(&project.join("project.json"), project_json)?;
        if case == "silent" {
            write_private(
                &project.join("poison.bin"),
                b"not media; decoder must not open",
            )?;
            write_private(&project.join("scene.json"),
                br#"{"objects":[{"sound":["poison.bin"],"playbackmode":"single","startsilent":true}]}"#)?;
        } else {
            write_private(&project.join("scene.json"), br#"{"objects":[]}"#)?;
        }
        let resolved =
            crate::project_selection::resolve(project, &std::collections::BTreeMap::new())?;
        let source = key(31, 303);
        // Worker is declared after Fixture: failure cleanup joins before files
        // disappear. No blocking Drop is used as a successful test assertion.
        let mut worker = Worker::spawn(
            source,
            Recipe {
                assets: None,
                resolved,
            },
            Default::default(),
        )?;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = worker.poll_event()? {
                match event {
                    Event::Fault(reason) if case == "invalid-kind" => {
                        ensure!(
                            !reason.is_empty(),
                            "invalid metadata fault needs a diagnostic"
                        );
                    }
                    Event::NoSources if case != "invalid-kind" => {}
                    _ => anyhow::bail!("unexpected no-device preparation event for {case}"),
                }
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "no-device preparation event deadline for {case}"
            );
            thread::sleep(Duration::from_millis(1));
        }
        let proof = joined(&mut worker)?;
        ensure!(
            proof.key == source && worker.join.is_none(),
            "no-device case requires actual joined ownership proof"
        );
        ensure!(
            proof.operational_fault.is_some() == (case == "invalid-kind"),
            "operational failure must remain distinct from clean owner retirement"
        );
        ensure!(
            worker.producer_cancel.get().is_none(),
            "no Video producer should exist"
        );
        ensure!(
            worker.poll_block().is_none(),
            "no-source/fault case must manufacture no PCM"
        );
        ensure!(
            worker.poll_event()?.is_none(),
            "no extra Ready/EOF event in no-device case"
        );
    }
    Ok(())
}

struct Output {
    samples: Vec<f32>,
    accepted_blocks: u64,
    cut_seen: bool,
}

fn pump(handoff: &mut Handoff, output: &mut Output, full_first: bool, b: SourceKey) -> Result<()> {
    let frame = handoff.next_output_frame();
    let pts = Duration::from_nanos(frame * 1_000_000_000 / 48_000);
    if full_first {
        let count = output.samples.len();
        ensure!(
            handoff.pump(|samples, actual_pts| {
                ensure!(
                    samples.len() == BLOCK * 2 && actual_pts == pts,
                    "Full retry source/PTS"
                );
                Ok(SubmitStatus::Full)
            })? == Pump::Full,
            "real PCM Full expected"
        );
        ensure!(
            handoff.next_output_frame() == frame && output.samples.len() == count,
            "Full consumed PCM or output timeline"
        );
    }
    let result = handoff.pump(|samples, actual_pts| {
        ensure!(
            samples.len() == BLOCK * 2 && actual_pts == pts,
            "accepted PCM shape/PTS"
        );
        output.samples.extend_from_slice(samples);
        Ok(SubmitStatus::Accepted)
    })?;
    output.accepted_blocks += 1;
    match result {
        Pump::Accepted { frames } => ensure!(frames == BLOCK, "real accepted block size"),
        Pump::Cut(receipt) => {
            ensure!(
                !output.cut_seen
                    && frame == CUT as u64
                    && receipt.request == b.request
                    && receipt.output_generation.get() == 9
                    && receipt.output_frame == frame
                    && receipt.producer_epoch == b.epoch
                    && receipt.media_origin_frame == 0
                    && receipt.accepted_ordinal == output.accepted_blocks,
                "actual PCM cut request/generation/ordinal/epoch/B0 receipt mismatch"
            );
            output.cut_seen = true;
        }
        other => anyhow::bail!("unexpected actual CPU PCM pump state: {other:?}"),
    }
    ensure!(
        handoff.next_output_frame() == frame + BLOCK as u64,
        "accepted real PCM timeline advance"
    );
    Ok(())
}

#[test]
#[ignore = "ENV-only real FFmpeg CPU producers; bind tool/test ELFs and use bounded outer runner; no audio device"]
fn real_content_video_producers_emit_exact_a0_b0_handoff_and_full_tail_then_join() -> Result<()> {
    ensure!(
        CUT + RESERVE_FRAMES <= TOTAL,
        "bounded counter A WAV must cover cut plus the actual reserve"
    );
    let a = key(17, 101);
    let b = key(18, 202);
    let mut run = OwnedRun::new(a, b)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let gain = Gain::new(1., false)?;
    let mut cursor_a = ProducerCursor::default();
    let mut cursor_b = ProducerCursor::default();
    let mut active = Reserve::new(a, gain, RESERVE_CAP_FRAMES)?;
    fill(
        &mut run.workers[0],
        &mut active,
        &mut cursor_a,
        RESERVE_FRAMES,
        false,
        deadline,
    )?;
    let mut handoff = Handoff::new(NonZeroU64::new(9).unwrap(), active);
    let mut output = Output {
        samples: Vec::with_capacity(TOTAL * 2),
        accepted_blocks: 0,
        cut_seen: false,
    };
    while handoff.next_output_frame() < CUT as u64 {
        let first = handoff.next_output_frame() == 0;
        pump(&mut handoff, &mut output, first, b)?;
        fill(
            &mut run.workers[0],
            handoff.active_mut(),
            &mut cursor_a,
            RESERVE_FRAMES,
            false,
            deadline,
        )?;
    }
    let mut candidate = Reserve::new(b, gain, RESERVE_CAP_FRAMES)?;
    fill(
        &mut run.workers[1],
        &mut candidate,
        &mut cursor_b,
        PREFIX_FRAMES,
        true,
        deadline,
    )?;
    handoff.prepare(candidate)?;
    let revoked_epoch = handoff.begin_producer_retirement(b.request)?;
    ensure!(
        revoked_epoch == a.epoch,
        "exact old producer revoked before cancellation"
    );
    run.workers[0].cancel();
    let old = joined(&mut run.workers[0])?;
    ensure!(old.key == a, "actual joined old source identity");
    ensure!(
        old.operational_fault.is_none(),
        "real old producer had an operational fault"
    );
    ensure!(
        run.workers[0].join.is_none(),
        "actual old JoinHandle consumed"
    );
    handoff.producer_joined_clean(b.request, old.key.epoch)?;
    // Only these two visual notifications are synthetic: this CPU test does not
    // prove actual withdrawal, compositor order, audio audibility or A/V timing.
    handoff.visual_withdrawn(b.request)?;
    handoff.fresh_submit(b.request)?;
    while handoff.next_output_frame() < TOTAL as u64 {
        ensure!(Instant::now() < deadline, "real handoff aggregate deadline");
        let first_b = !output.cut_seen;
        pump(&mut handoff, &mut output, first_b, b)?;
        let remaining = TOTAL - handoff.next_output_frame() as usize;
        if remaining > 0 {
            fill(
                &mut run.workers[1],
                handoff.active_mut(),
                &mut cursor_b,
                PREFIX_FRAMES.min(remaining),
                true,
                deadline,
            )?;
        }
    }
    handoff.active_mut().revoke();
    run.workers[1].cancel();
    let new = joined(&mut run.workers[1])?;
    ensure!(
        new.operational_fault.is_none(),
        "real new producer had an operational fault"
    );
    ensure!(
        new.key == b && run.workers[1].join.is_none(),
        "actual new worker joined"
    );
    handoff.stop();
    ensure!(
        cursor_a.ready && cursor_b.ready && cursor_a.ordinal > 0 && cursor_b.ordinal > 0,
        "both actual producer Ready and ordinal histories required"
    );
    ensure!(
        output.cut_seen
            && output.samples.len() == TOTAL * 2
            && output.accepted_blocks == (TOTAL / BLOCK) as u64,
        "complete actual PCM output tail/count required"
    );
    // Tiny independent timeline oracle, not the producer cursor, queue, block
    // traversal, FFT or a fitted decoder output. Every final-tail sample counts.
    for (frame, samples) in output.samples.as_chunks::<2>().0.iter().enumerate() {
        let expected = if frame < CUT {
            counter(frame, false)
        } else {
            counter(frame - CUT, true)
        };
        for (channel, expected) in expected.into_iter().enumerate() {
            let actual = samples[channel];
            let expected = f32::from(expected) / 32768.;
            ensure!(
                actual.is_finite() && actual.to_bits() == expected.to_bits(),
                "real Handoff PCM differs at frame{frame}/channel{channel}"
            );
        }
    }
    Ok(())
}
