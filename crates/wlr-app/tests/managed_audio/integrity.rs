//! Exact Handoff OUTPUT-seam controls, not Video decode/native continuity proof.
//! Wire as a child of src/managed_audio/pcm.rs; production visibility is unchanged.
//! The original native FLAG and its unchanged FFT oracle remain separate evidence.

use super::*;
use std::{io::Read, path::Path, time::Duration};
use wlr_audio::frames::frame_time;

const TOTAL: usize = 192_000;
const CUT: usize = 7 * BLOCK;

#[derive(Clone, Copy, Debug)]
enum Side {
    A,
    B,
}

enum Fixture {
    Counter,
    Original { a: Vec<[i16; 2]>, b: Vec<[i16; 2]> },
}

impl Fixture {
    fn frame(&self, side: Side, index: usize) -> [i16; 2] {
        assert!(
            index < TOTAL + RESERVE_CAP_FRAMES,
            "bounded fixture frame lookup"
        );
        match self {
            Self::Counter => {
                let magnitude = i16::try_from(8192 + index / 16).expect("counter fits PCM16");
                match side {
                    Side::A => [magnitude, -magnitude],
                    Side::B => [-magnitude, magnitude],
                }
            }
            Self::Original { a, b } => {
                let frames = match side {
                    Side::A => a,
                    Side::B => b,
                };
                frames[index % frames.len()]
            }
        }
    }
}

fn floats(frame: [i16; 2]) -> [f32; 2] {
    frame.map(|sample| f32::from(sample) / 32768.)
}

#[derive(Clone, Copy, Debug)]
enum Mutation {
    None,
    Zero240 { left: bool, right: bool },
    DeleteCompensated(usize),
    DuplicateCompensated(usize),
    Origin(usize),
    HalfGain(usize),
    ChannelSwap,
    ContinueA,
}

/// Mutates producer PCM, which then flows through the actual Reserve/Handoff.
/// Metadata still truthfully says B origin0: the exact sample oracle must catch
/// the corruption independently of otherwise valid block/receipt identities.
fn producer_frame(
    fixture: &Fixture,
    side: Side,
    index: usize,
    cut: usize,
    mutation: Mutation,
) -> [f32; 2] {
    if matches!(side, Side::A) {
        return floats(fixture.frame(side, index));
    }
    let source_index = match mutation {
        Mutation::Origin(offset) => index + offset,
        Mutation::DeleteCompensated(count) if (BLOCK..4 * BLOCK).contains(&index) => index + count,
        Mutation::DuplicateCompensated(count) if (BLOCK..4 * BLOCK).contains(&index) => {
            index - count
        }
        _ => index,
    };
    let mut frame = floats(if matches!(mutation, Mutation::ContinueA) {
        fixture.frame(Side::A, cut + index)
    } else {
        fixture.frame(Side::B, source_index)
    });
    match mutation {
        Mutation::Zero240 { left, right } if index < 240 => {
            if left {
                frame[0] = 0.;
            }
            if right {
                frame[1] = 0.;
            }
        }
        Mutation::HalfGain(channel) => frame[channel] *= 0.5,
        Mutation::ChannelSwap => frame.swap(0, 1),
        _ => {}
    }
    frame
}

fn key(request: u64, epoch: u64) -> SourceKey {
    SourceKey {
        request: NonZeroU64::new(request).unwrap(),
        epoch: NonZeroU64::new(epoch).unwrap(),
        media_origin_frame: 0,
    }
}

struct Feed {
    key: SourceKey,
    ordinal: u64,
    frame: usize,
    side: Side,
}

impl Feed {
    fn fill(
        &mut self,
        reserve: &mut Reserve,
        target: usize,
        fixture: &Fixture,
        cut: usize,
        mutation: Mutation,
    ) {
        while reserve.frames() < target {
            assert!(
                reserve.has_credit(),
                "bounded reserve must grant full-block credit"
            );
            let samples = (self.frame..self.frame + BLOCK)
                .flat_map(|index| producer_frame(fixture, self.side, index, cut, mutation))
                .collect();
            assert!(matches!(
                reserve
                    .admit(ScenePcmBlock {
                        epoch: self.key.epoch.get(),
                        ordinal: self.ordinal,
                        first_media_frame: self.frame as u64,
                        samples,
                    })
                    .unwrap(),
                Admission::Accepted
            ));
            self.ordinal += 1;
            self.frame += BLOCK;
        }
    }
}

#[derive(Debug)]
struct AcceptedBlock {
    output_frame: u64,
    frames: usize,
    pts: Duration,
    epoch: u64,
    producer_ordinal: u64,
    media_frame: u64,
    output_ordinal: u64,
}

struct Emission {
    samples: Vec<f32>,
    blocks: Vec<AcceptedBlock>,
    cut: Option<CutReceipt>,
}

fn emit(handoff: &mut Handoff, output: &mut Emission, full_first: bool) {
    let cutting = handoff.stage() == Some(CutStage::Eligible);
    let reserve = if cutting {
        &handoff.candidate.as_ref().unwrap().reserve
    } else {
        handoff.active()
    };
    let block = reserve.front().expect("real producer block required");
    let mut evidence = AcceptedBlock {
        output_frame: handoff.next_output_frame(),
        frames: block.samples.len() / 2,
        pts: Duration::ZERO,
        epoch: block.epoch,
        producer_ordinal: block.ordinal,
        media_frame: block.first_media_frame,
        output_ordinal: 0,
    };
    // This bounded snapshot deliberately observes a Full retry of the exact
    // front block, not merely matching first/last samples or matching energy.
    let front = block.samples.clone();
    if full_first {
        let ordinal = handoff.accepted_ordinal;
        let frames = handoff.next_output_frame();
        assert_eq!(
            handoff
                .pump(|samples, pts| {
                    assert!(samples == front.as_slice(), "exact Full front block");
                    assert_eq!(pts, frame_time(frames));
                    Ok(SubmitStatus::Full)
                })
                .unwrap(),
            Pump::Full
        );
        assert_eq!(handoff.next_output_frame(), frames);
        assert_eq!(handoff.accepted_ordinal, ordinal);
        assert_eq!(handoff.stage() == Some(CutStage::Eligible), cutting);
    }
    let result = handoff
        .pump(|samples, pts| {
            assert!(
                samples == front.as_slice(),
                "Full must retain the complete front block"
            );
            evidence.pts = pts;
            output.samples.extend_from_slice(samples);
            Ok(SubmitStatus::Accepted)
        })
        .unwrap();
    evidence.output_ordinal = handoff.accepted_ordinal;
    output.blocks.push(evidence);
    match result {
        Pump::Cut(receipt) => assert!(output.cut.replace(receipt).is_none(), "one cut only"),
        Pump::Accepted { .. } => assert!(!cutting),
        other => panic!("expected real accepted PCM, got {other:?}"),
    }
}

fn emitted(fixture: &Fixture, cut: usize, mutation: Mutation) -> Emission {
    assert!(cut > 0 && cut < TOTAL && cut.is_multiple_of(BLOCK));
    let a = key(17, 101);
    let b = key(18, 202);
    let gain = Gain::new(1., false).unwrap();
    let mut active = Reserve::new(a, gain, RESERVE_CAP_FRAMES).unwrap();
    let mut feed_a = Feed {
        key: a,
        ordinal: 0,
        frame: 0,
        side: Side::A,
    };
    feed_a.fill(&mut active, RESERVE_FRAMES, fixture, cut, Mutation::None);
    let mut handoff = Handoff::new(NonZeroU64::new(9).unwrap(), active);
    let mut output = Emission {
        samples: Vec::with_capacity(TOTAL * 2),
        blocks: Vec::with_capacity(TOTAL / BLOCK),
        cut: None,
    };
    while handoff.next_output_frame() < cut as u64 {
        let first = handoff.next_output_frame() == 0;
        emit(&mut handoff, &mut output, first);
        feed_a.fill(
            handoff.active_mut(),
            RESERVE_FRAMES,
            fixture,
            cut,
            Mutation::None,
        );
    }
    let mut candidate = Reserve::new(b, gain, RESERVE_CAP_FRAMES).unwrap();
    let mut feed_b = Feed {
        key: b,
        ordinal: 0,
        frame: 0,
        side: Side::B,
    };
    feed_b.fill(&mut candidate, PREFIX_FRAMES, fixture, cut, mutation);
    handoff.prepare(candidate).unwrap();
    assert_eq!(
        handoff.begin_producer_retirement(b.request).unwrap(),
        a.epoch
    );
    handoff.producer_joined_clean(b.request, a.epoch).unwrap();
    handoff.visual_withdrawn(b.request).unwrap();
    handoff.fresh_submit(b.request).unwrap();
    while handoff.next_output_frame() < TOTAL as u64 {
        let cutting = handoff.stage() == Some(CutStage::Eligible);
        emit(&mut handoff, &mut output, cutting);
        feed_b.fill(handoff.active_mut(), PREFIX_FRAMES, fixture, cut, mutation);
    }
    assert_eq!(handoff.next_output_frame(), TOTAL as u64);
    handoff.stop();
    output
}

#[derive(Debug, PartialEq, Eq)]
enum Failure {
    FrameCount,
    NonFinite { sample: usize },
    Sample { frame: usize, channel: usize },
    Evidence,
}

/// Independent scalar reference: no Reserve, queue or block traversal is reused.
/// Every stereo sample through the final tail frame is compared, without FFT,
/// normalization, rounding, tolerance, phase alignment or ignored edge windows.
fn exact_samples(
    samples: &[f32],
    fixture: &Fixture,
    cut: usize,
) -> std::result::Result<(), Failure> {
    if samples.len() != TOTAL * 2 {
        return Err(Failure::FrameCount);
    }
    for frame in 0..TOTAL {
        let expected = floats(if frame < cut {
            fixture.frame(Side::A, frame)
        } else {
            fixture.frame(Side::B, frame - cut)
        });
        for (channel, expected_sample) in expected.into_iter().enumerate() {
            let sample = frame * 2 + channel;
            if !samples[sample].is_finite() {
                return Err(Failure::NonFinite { sample });
            }
            if samples[sample].to_bits() != expected_sample.to_bits() {
                return Err(Failure::Sample { frame, channel });
            }
        }
    }
    Ok(())
}

fn exact_evidence(output: &Emission, cut: usize) -> std::result::Result<(), Failure> {
    let Some(receipt) = output.cut else {
        return Err(Failure::Evidence);
    };
    if receipt.request.get() != 18
        || receipt.output_generation.get() != 9
        || receipt.output_frame != cut as u64
        || receipt.producer_epoch.get() != 202
        || receipt.media_origin_frame != 0
        || receipt.accepted_ordinal != (cut / BLOCK + 1) as u64
        || output.blocks.len() != TOTAL / BLOCK
    {
        return Err(Failure::Evidence);
    }
    for (index, block) in output.blocks.iter().enumerate() {
        let frame = index * BLOCK;
        let local = if frame < cut { frame } else { frame - cut };
        if block.output_frame != frame as u64
            || block.frames != BLOCK
            || block.pts != Duration::from_nanos(frame as u64 * 1_000_000_000 / 48_000)
            || block.output_ordinal != index as u64 + 1
            || block.epoch != if frame < cut { 101 } else { 202 }
            || block.producer_ordinal != (local / BLOCK) as u64
            || block.media_frame != local as u64
        {
            return Err(Failure::Evidence);
        }
    }
    Ok(())
}

#[test]
fn counter_handoff_has_exact_stereo_tail_b_origin_zero_and_epoch_ordinal_evidence() {
    let mut output = emitted(&Fixture::Counter, CUT, Mutation::None);
    assert_eq!(
        exact_samples(&output.samples, &Fixture::Counter, CUT),
        Ok(())
    );
    assert_eq!(exact_evidence(&output, CUT), Ok(()));
    // Shape and the final sample are part of the oracle, not an unscored tail.
    let last = output.samples.len() - 1;
    output.samples[last] = 0.;
    assert_eq!(
        exact_samples(&output.samples, &Fixture::Counter, CUT),
        Err(Failure::Sample {
            frame: TOTAL - 1,
            channel: 1
        })
    );
    output.samples.pop();
    assert_eq!(
        exact_samples(&output.samples, &Fixture::Counter, CUT),
        Err(Failure::FrameCount)
    );
}

#[test]
fn counter_detects_every_required_corruption_after_actual_handoff_pump() {
    let cases = [
        Mutation::Zero240 {
            left: true,
            right: true,
        },
        Mutation::Zero240 {
            left: true,
            right: false,
        },
        Mutation::Zero240 {
            left: false,
            right: true,
        },
        Mutation::DeleteCompensated(240),
        Mutation::DuplicateCompensated(240),
        Mutation::DeleteCompensated(256),
        Mutation::DuplicateCompensated(256),
        Mutation::Origin(1),
        Mutation::Origin(32),
        Mutation::Origin(64),
        Mutation::HalfGain(0),
        Mutation::HalfGain(1),
        Mutation::ChannelSwap,
        Mutation::ContinueA,
    ];
    for mutation in cases {
        let output = emitted(&Fixture::Counter, CUT, mutation);
        assert_eq!(
            exact_evidence(&output, CUT),
            Ok(()),
            "valid metadata for {mutation:?}"
        );
        assert!(
            matches!(
                exact_samples(&output.samples, &Fixture::Counter, CUT),
                Err(Failure::Sample { .. })
            ),
            "counter failed to identify {mutation:?}"
        );
    }
}

#[test]
fn sample_identity_does_not_substitute_for_cut_epoch_and_ordinal_evidence() {
    let mut output = emitted(&Fixture::Counter, CUT, Mutation::None);
    output.blocks[CUT / BLOCK].producer_ordinal += 1;
    assert_eq!(exact_evidence(&output, CUT), Err(Failure::Evidence));
    output.blocks[CUT / BLOCK].producer_ordinal = 0;
    output.blocks[CUT / BLOCK].epoch = 101;
    assert_eq!(exact_evidence(&output, CUT), Err(Failure::Evidence));
    output.blocks[CUT / BLOCK].epoch = 202;
    output.cut.as_mut().unwrap().media_origin_frame = 1;
    assert_eq!(exact_evidence(&output, CUT), Err(Failure::Evidence));
    output.cut.as_mut().unwrap().media_origin_frame = 0;
    assert_eq!(exact_evidence(&output, CUT), Ok(()));
    output.samples[0] = f32::NAN;
    assert_eq!(
        exact_samples(&output.samples, &Fixture::Counter, CUT),
        Err(Failure::NonFinite { sample: 0 })
    );
}

#[test]
fn pending_and_full_boundaries_never_manufacture_or_duplicate_pcm() {
    let a = key(17, 101);
    let reserve = Reserve::new(a, Gain::new(1., false).unwrap(), BLOCK).unwrap();
    let mut handoff = Handoff::new(NonZeroU64::new(9).unwrap(), reserve);
    for _ in 0..2 {
        assert_eq!(
            handoff
                .pump(|_, _| panic!("Pending producer supplied no PCM"))
                .unwrap(),
            Pump::Empty
        );
        assert_eq!(handoff.next_output_frame(), 0);
        assert_eq!(handoff.accepted_ordinal, 0);
    }
    let mut output = Emission {
        samples: Vec::new(),
        blocks: Vec::new(),
        cut: None,
    };
    for (ordinal, (start, frames)) in [(0, 17), (17, BLOCK - 17)].into_iter().enumerate() {
        let samples: Vec<_> = (start..start + frames)
            .flat_map(|frame| floats(Fixture::Counter.frame(Side::A, frame)))
            .collect();
        assert!(matches!(
            handoff
                .active_mut()
                .admit(ScenePcmBlock {
                    epoch: a.epoch.get(),
                    ordinal: ordinal as u64,
                    first_media_frame: start as u64,
                    samples,
                })
                .unwrap(),
            Admission::Accepted
        ));
        emit(&mut handoff, &mut output, true);
        assert_eq!(handoff.next_output_frame(), (start + frames) as u64);
        assert_eq!(handoff.accepted_ordinal, ordinal as u64 + 1);
        assert_eq!(
            handoff
                .pump(|_, _| panic!("Pending at a short block boundary must emit nothing"))
                .unwrap(),
            Pump::Empty
        );
    }
    assert_eq!(output.samples.len(), BLOCK * 2);
    assert_eq!(handoff.next_output_frame(), BLOCK as u64);
    assert_eq!(handoff.accepted_ordinal, 2);
    for (frame, samples) in output.samples.as_chunks::<2>().0.iter().enumerate() {
        assert!(
            *samples == floats(Fixture::Counter.frame(Side::A, frame)),
            "exact joined short-block sample at frame{frame}"
        );
    }
    assert_eq!(
        handoff
            .pump(|_, _| panic!("Pending after real block must emit nothing"))
            .unwrap(),
        Pump::Empty
    );
}

// Bounded test-only RIFF reader: requires real PCM16 stereo bytes, never uses a
// decoder or repairs/re-encodes the original fixture. The runner supplies both paths.
fn read_pcm16(path: &Path) -> Vec<[i16; 2]> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .expect("ENV fixture path")
        .take(1_048_577)
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.len() <= 1_048_576 && bytes.len() >= 12, "bounded WAV");
    assert_eq!(&bytes[..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"WAVE");
    let u32le = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(u32le(4) + 8, bytes.len(), "complete original WAV only");
    let mut cursor = 12usize;
    let mut format = false;
    let mut data = None;
    while cursor < bytes.len() {
        assert!(cursor + 8 <= bytes.len(), "complete chunk header");
        let count = u32le(cursor + 4);
        let start = cursor + 8;
        let end = start.checked_add(count).expect("bounded chunk extent");
        assert!(end <= bytes.len(), "complete chunk payload");
        match &bytes[cursor..cursor + 4] {
            b"fmt " => {
                assert!(!format && count >= 16);
                assert_eq!(&bytes[start..start + 4], &[1, 0, 2, 0], "PCM16 stereo");
                assert_eq!(u32le(start + 4), 48_000);
                assert_eq!(u32le(start + 8), 192_000);
                assert_eq!(&bytes[start + 12..start + 16], &[4, 0, 16, 0]);
                format = true;
            }
            b"data" => {
                assert!(data.replace((start, end)).is_none());
            }
            _ => {}
        }
        cursor = end.checked_add(count % 2).unwrap();
        assert!(cursor <= bytes.len(), "complete chunk padding");
    }
    assert!(format);
    let (start, end) = data.expect("original PCM data");
    assert_eq!((end - start) % 4, 0);
    assert_eq!((end - start) / 4, 96_000, "original two-second tone");
    bytes[start..end]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|frame| {
            [
                i16::from_le_bytes([frame[0], frame[1]]),
                i16::from_le_bytes([frame[2], frame[3]]),
            ]
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Calibration {
    Detected,
    Unidentifiable,
}

fn calibration(output: &Emission, fixture: &Fixture, cut: usize) -> Calibration {
    assert_eq!(exact_evidence(output, cut), Ok(()));
    match exact_samples(&output.samples, fixture, cut) {
        Ok(()) => Calibration::Unidentifiable,
        Err(Failure::Sample { .. }) => Calibration::Detected,
        other => panic!("invalid original calibration output: {other:?}"),
    }
}

#[test]
#[ignore = "ENV must bind exact original WAVs via WLR_MANAGED_AUDIO_FIXTURE_A/B; CPU output seam only"]
fn original_periodic_true_aliases_are_unidentifiable_never_false_green_controls() {
    let path_a = std::env::var_os("WLR_MANAGED_AUDIO_FIXTURE_A").expect("exact original A WAV");
    let path_b = std::env::var_os("WLR_MANAGED_AUDIO_FIXTURE_B").expect("exact original B WAV");
    let a = read_pcm16(Path::new(&path_a));
    let b = read_pcm16(Path::new(&path_b));
    assert!(a == b, "original fixtures share exact PCM");
    assert!(
        a.iter()
            .enumerate()
            .all(|(index, frame)| *frame == a[index % 64])
    );
    let fixture = Fixture::Original { a, b };
    let correct = emitted(&fixture, CUT, Mutation::None);
    assert_eq!(exact_samples(&correct.samples, &fixture, CUT), Ok(()));
    assert_eq!(exact_evidence(&correct, CUT), Ok(()));
    for mutation in [
        Mutation::Origin(64),
        Mutation::DeleteCompensated(256),
        Mutation::DuplicateCompensated(256),
    ] {
        assert_eq!(
            calibration(&emitted(&fixture, CUT, mutation), &fixture, CUT),
            Calibration::Unidentifiable,
            "true64-period alias {mutation:?}: UNIDENTIFIABLE"
        );
    }
    let even_cut = 8 * BLOCK; // divisible by64: uninterrupted A equals restarted B0.
    assert_eq!(
        calibration(
            &emitted(&fixture, even_cut, Mutation::ContinueA),
            &fixture,
            even_cut
        ),
        Calibration::Unidentifiable
    );
    for mutation in [
        Mutation::Zero240 {
            left: true,
            right: true,
        },
        Mutation::Zero240 {
            left: true,
            right: false,
        },
        Mutation::Zero240 {
            left: false,
            right: true,
        },
        Mutation::DeleteCompensated(240),
        Mutation::DuplicateCompensated(240),
        Mutation::Origin(1),
        Mutation::Origin(32),
        Mutation::HalfGain(0),
        Mutation::HalfGain(1),
        Mutation::ChannelSwap,
        Mutation::ContinueA,
    ] {
        assert_eq!(
            calibration(&emitted(&fixture, CUT, mutation), &fixture, CUT),
            Calibration::Detected,
            "identifiable original mutation {mutation:?}"
        );
    }
}
