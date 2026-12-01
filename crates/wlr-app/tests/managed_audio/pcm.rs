use super::*;
use std::time::Duration;
use wlr_audio::frames::frame_time;

fn nz(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}
fn key(id: u64) -> SourceKey {
    SourceKey {
        request: nz(id),
        epoch: nz(id),
        media_origin_frame: 0,
    }
}
fn block(id: u64, ordinal: u64) -> ScenePcmBlock {
    ScenePcmBlock {
        epoch: id,
        ordinal,
        first_media_frame: ordinal * BLOCK as u64,
        samples: vec![id as f32 / 10.; BLOCK * 2],
    }
}
fn reserve(id: u64, frames: usize) -> Reserve {
    let mut reserve =
        Reserve::new(key(id), Gain::new(1., false).unwrap(), RESERVE_CAP_FRAMES).unwrap();
    for ordinal in 0..frames.div_ceil(BLOCK) as u64 {
        assert!(matches!(
            reserve.admit(block(id, ordinal)).unwrap(),
            Admission::Accepted
        ));
    }
    reserve
}

#[test]
fn old_samples_continue_until_actual_join_withdrawal_and_fresh_submit() {
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES + BLOCK));
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    assert!(handoff.fresh_submit(nz(2)).is_err());
    assert!(handoff.producer_joined_clean(nz(2), nz(1)).is_err());
    handoff.begin_producer_retirement(nz(2)).unwrap();
    assert!(matches!(
        handoff.active_mut().admit(block(1, 0)).unwrap(),
        Admission::Stale
    ));
    for stage in [
        CutStage::RetiringProducer,
        CutStage::AwaitingVisualWithdrawal,
        CutStage::AwaitingFreshSubmit,
    ] {
        assert_eq!(handoff.stage(), Some(stage));
        assert!(matches!(
            handoff
                .pump(|samples, _| {
                    assert!(samples.iter().all(|sample| *sample == 0.1));
                    Ok(SubmitStatus::Accepted)
                })
                .unwrap(),
            Pump::Accepted { frames: BLOCK }
        ));
        match stage {
            CutStage::RetiringProducer => {
                assert!(handoff.producer_joined_clean(nz(99), nz(1)).is_err());
                handoff.producer_joined_clean(nz(2), nz(1)).unwrap();
            }
            CutStage::AwaitingVisualWithdrawal => {
                assert!(handoff.visual_withdrawn(nz(99)).is_err());
                handoff.visual_withdrawn(nz(2)).unwrap();
            }
            CutStage::AwaitingFreshSubmit => handoff.fresh_submit(nz(2)).unwrap(),
            _ => unreachable!(),
        }
    }
    let cut = handoff.next_output_frame();
    let Pump::Cut(receipt) = handoff
        .pump(|samples, pts| {
            assert!(samples.iter().all(|sample| *sample == 0.2));
            assert_eq!(pts, frame_time(cut));
            Ok(SubmitStatus::Accepted)
        })
        .unwrap()
    else {
        panic!("missing actual accepted B cut");
    };
    assert_eq!(receipt.output_frame, cut);
    assert_eq!(receipt.media_origin_frame, 0);
    assert_eq!(receipt.output_generation, nz(7));
    assert_eq!(receipt.local_frame(cut - 1).unwrap(), None);
    assert_eq!(receipt.local_frame(cut + 48_000).unwrap(), Some(48_000));
}

#[test]
fn actual_reserve_bounds_and_unmodified_full_credit() {
    let mut queue = Reserve::new(key(1), Gain::new(0.5, false).unwrap(), BLOCK).unwrap();
    assert!(matches!(
        queue.admit(block(1, 0)).unwrap(),
        Admission::Accepted
    ));
    let Admission::Full(returned) = queue.admit(block(1, 1)).unwrap() else {
        panic!("expected Full");
    };
    assert!(
        returned.samples.iter().all(|sample| *sample == 0.1),
        "Full cannot double-apply gain"
    );
    queue.accepted_front();
    assert!(matches!(
        queue.admit(returned).unwrap(),
        Admission::Accepted
    ));
    assert!(
        queue
            .front()
            .unwrap()
            .samples
            .iter()
            .all(|sample| *sample == 0.05)
    );
    assert!(queue.admit(block(1, 3)).is_err());
    let mut handoff = Handoff::new(nz(7), reserve(1, BLOCK));
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    assert!(
        handoff.begin_producer_retirement(nz(2)).is_err(),
        "missing real A reserve"
    );
    assert_eq!(handoff.stage(), Some(CutStage::Preparing));
}

#[test]
fn pause_stop_and_backend_loss_never_cut_or_manufacture_pcm() {
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES));
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    handoff.pause(true);
    assert!(handoff.begin_producer_retirement(nz(2)).is_err());
    assert_eq!(
        handoff
            .pump(|_, _| panic!("paused must not submit"))
            .unwrap(),
        Pump::Paused
    );
    handoff.pause(false);
    handoff.begin_producer_retirement(nz(2)).unwrap();
    assert!(
        handoff.cancel_preparation(nz(2)).is_err(),
        "retired CPU cannot be revived"
    );
    handoff.invalidate();
    assert!(
        handoff
            .pump(|_, _| panic!("invalidated must not submit"))
            .is_err()
    );
    assert!(handoff.fresh_submit(nz(2)).is_err());
    assert_eq!(handoff.next_output_frame(), 0);
}

#[test]
fn reversible_cancel_preserves_live_a_and_gain_changes_at_pcm_cut_only() {
    let mut handoff = Handoff::new(nz(7), reserve(1, BLOCK));
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    handoff.cancel_preparation(nz(2)).unwrap();
    assert!(handoff.active.admitting);
    assert_eq!(handoff.stage(), None);
    assert_eq!(
        frame_time(48_001),
        Duration::from_secs(1) + Duration::from_nanos(20_833)
    );
    assert!(Gain::new(f32::NAN, false).is_err());
    let mut muted = Reserve::new(key(2), Gain::new(1., true).unwrap(), BLOCK).unwrap();
    assert!(matches!(
        muted.admit(block(2, 0)).unwrap(),
        Admission::Accepted
    ));
    assert!(
        muted
            .front()
            .unwrap()
            .samples
            .iter()
            .all(|sample| *sample == 0.)
    );
    let mut invalid = block(2, 1);
    invalid.samples[4] = f32::INFINITY;
    assert!(muted.admit(invalid).is_err());
}

#[test]
fn declared_short_finite_prefix_cuts_exact_tail_without_inventing_padding() {
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES + BLOCK));
    assert!(matches!(
        handoff.pump(|_, _| Ok(SubmitStatus::Accepted)).unwrap(),
        Pump::Accepted { frames: BLOCK }
    ));
    let mut short = Reserve::new(key(2), Gain::new(1., false).unwrap(), BLOCK).unwrap();
    short.mark_eof();
    short
        .admit(ScenePcmBlock {
            epoch: 2,
            ordinal: 0,
            first_media_frame: 0,
            samples: vec![0.75; 137 * 2],
        })
        .unwrap();
    assert!(short.prefix_ready());
    handoff.prepare(short).unwrap();
    handoff.begin_producer_retirement(nz(2)).unwrap();
    handoff.producer_joined_clean(nz(2), nz(1)).unwrap();
    handoff.visual_withdrawn(nz(2)).unwrap();
    handoff.fresh_submit(nz(2)).unwrap();
    let before = handoff.next_output_frame();
    assert!(matches!(
        handoff
            .pump(|samples, pts| {
                assert_eq!(samples.len(), 274);
                assert!(samples.iter().all(|sample| *sample == 0.75));
                assert_eq!(pts, frame_time(before));
                Ok(SubmitStatus::Accepted)
            })
            .unwrap(),
        Pump::Cut(_)
    ));
    assert_eq!(handoff.next_output_frame(), before + 137);
    assert!(handoff.active().ended());
    assert_eq!(
        handoff
            .pump(|_, _| panic!("EOF must submit no synthetic padding"))
            .unwrap(),
        Pump::Empty
    );
}

/// Playback rate (decision `audio/rate-scaled-reserve`): the replacement budget is wall-clock time,
/// so at 4x the reserve must hold four times the media frames before a
/// destructive replacement may retire the producer, and admits that much.
#[test]
fn the_reserve_at_four_x_holds_four_times_the_replacement_budget() {
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES));
    assert!(handoff.reserve_ready());
    handoff.request_rate(400);
    assert!(!handoff.reserve_ready(), "1x depth is not enough at 4x");
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    assert!(handoff.begin_producer_retirement(nz(2)).is_err());
    let mut ordinal = RESERVE_FRAMES.div_ceil(BLOCK) as u64;
    while handoff.active().has_credit() {
        assert!(matches!(
            handoff.active_mut().admit(block(1, ordinal)).unwrap(),
            Admission::Accepted
        ));
        ordinal += 1;
    }
    let held = handoff.active().frames();
    assert!(held >= 4 * RESERVE_FRAMES, "{held} frames admitted at 4x");
    assert!(handoff.reserve_ready());
    handoff.begin_producer_retirement(nz(2)).unwrap();
}

/// A fragment the native queue refused is resubmitted as produced: the
/// stretcher does not consume the block a second time.
#[test]
fn a_refused_fragment_does_not_advance_the_stretcher_twice() {
    let mut handoff = Handoff::new(nz(7), reserve(1, 4 * BLOCK));
    handoff.request_rate(50);
    let mut first = Vec::new();
    assert_eq!(
        handoff
            .pump(|samples, _| {
                first = samples.to_vec();
                Ok(SubmitStatus::Full)
            })
            .unwrap(),
        Pump::Full
    );
    let consumed = handoff.stretcher().consumed_frames();
    assert_eq!(handoff.stretcher().rate(), 50);
    assert!(!first.is_empty());
    let Pump::Accepted { frames } = handoff
        .pump(|samples, _| {
            assert_eq!(samples, first.as_slice(), "the same fragment again");
            Ok(SubmitStatus::Accepted)
        })
        .unwrap()
    else {
        panic!("resubmission accepted");
    };
    assert_eq!(handoff.stretcher().consumed_frames(), consumed);
    assert_eq!(handoff.next_output_frame(), frames as u64);
    // Blocks leave the reserve once the stretcher has them and their whole
    // output (if any) is accepted: at most the fragment's block is still held.
    let held = handoff.active().frames() as u64 + consumed;
    assert!(
        (4 * BLOCK as u64..=5 * BLOCK as u64).contains(&held),
        "{held}"
    );
}

/// A cut at 0.5x: the new source's map starts at the cut's output frame and
/// media origin and keeps the rate; the old source's map is gone.
#[test]
fn a_cut_at_half_speed_restarts_the_map_at_the_cut() {
    use super::super::rate::Mapping;
    use wlr_audio::tempo::Segment;
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES + BLOCK));
    handoff.request_rate(50);
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    handoff.begin_producer_retirement(nz(2)).unwrap();
    let accept = |handoff: &mut Handoff| handoff.pump(|_, _| Ok(SubmitStatus::Accepted)).unwrap();
    assert!(matches!(accept(&mut handoff), Pump::Accepted { .. }));
    assert_eq!(
        handoff.timeline().segments(),
        [Segment {
            output: 0,
            media: 0,
            rate: 50
        }]
    );
    handoff.producer_joined_clean(nz(2), nz(1)).unwrap();
    handoff.visual_withdrawn(nz(2)).unwrap();
    handoff.fresh_submit(nz(2)).unwrap();
    let cut = handoff.next_output_frame();
    let Pump::Cut(receipt) = accept(&mut handoff) else {
        panic!("missing the cut");
    };
    assert_eq!(receipt.output_frame, cut);
    assert_eq!(receipt.media_origin_frame, 0);
    assert_eq!(
        handoff.timeline().segments(),
        [Segment {
            output: cut,
            media: 0,
            rate: 50
        }]
    );
    assert_eq!(handoff.stretcher().rate(), 50);
    assert_eq!(
        handoff.mapping(Some(receipt), cut + 960),
        Some(Mapping {
            media: 480,
            rate: 50,
            next: None
        })
    );
    // Before the cut is audible, the renderer of the new source sits at its origin.
    assert_eq!(
        handoff
            .mapping(Some(receipt), cut - 1)
            .map(|mapping| mapping.media),
        Some(0)
    );
    assert_eq!(handoff.output_at(480).unwrap(), cut + 960);
}

/// At 1x the map is the cut's identity: no mapping is published.
#[test]
fn one_x_publishes_no_map() {
    let mut handoff = Handoff::new(nz(7), reserve(1, 4 * BLOCK));
    handoff.request_rate(100);
    for _ in 0..3 {
        handoff.pump(|_, _| Ok(SubmitStatus::Accepted)).unwrap();
    }
    let cut = CutReceipt {
        request: nz(1),
        output_generation: nz(7),
        output_frame: 0,
        producer_epoch: nz(1),
        media_origin_frame: 0,
        accepted_ordinal: 1,
    };
    assert_eq!(handoff.mapping(Some(cut), 960), None);
    assert_eq!(handoff.output_at(960).unwrap(), 960);
}

/// A 440 Hz stereo tone: WSOLA has a real signal to search.
fn tone(epoch: u64, ordinal: u64, first_media_frame: u64) -> ScenePcmBlock {
    let samples = (0..BLOCK as u64)
        .flat_map(|frame| {
            let t = (first_media_frame + frame) as f32 / 48_000.;
            let value = (std::f32::consts::TAU * 440. * t).sin() * 0.3;
            [value, value]
        })
        .collect();
    ScenePcmBlock {
        epoch,
        ordinal,
        first_media_frame,
        samples,
    }
}

fn top_up_tone(reserve: &mut Reserve) {
    while reserve.has_credit() {
        let (ordinal, media) = reserve.cursor();
        let admitted = reserve
            .admit(tone(reserve.key.epoch.get(), ordinal, media))
            .unwrap();
        assert!(matches!(admitted, Admission::Accepted));
    }
}

/// The stretcher's own record of where its stream is: the stream starts at
/// `base` (output frame, media frame) — a cut, a restart or the first block —
/// and every `RateSwitch` counts from there.
struct Truth {
    base: (u64, u64),
    switches: usize,
    checked: usize,
}

impl Truth {
    /// The map holds the stretcher's stream exactly: its start and its last
    /// rate switch, 0 frames off.
    fn check(&mut self, handoff: &Handoff) {
        let timeline = handoff.timeline();
        // Heard history is forgotten; the start is checked while it is held.
        if timeline.segments()[0].output <= self.base.0 {
            assert_eq!(
                timeline.media_at(self.base.0),
                self.base.1,
                "stream start {:?} off the map {:?}",
                self.base,
                timeline.segments()
            );
        }
        if let Some(switch) = handoff.stretcher().rate_switch() {
            let output = self.base.0 + switch.output_frame;
            let media = self.base.1 + switch.input_frame;
            assert_eq!(
                (timeline.media_at(output), timeline.rate_at(output)),
                (media, switch.rate),
                "switch {switch:?} of stream {:?} off the map {:?}",
                self.base,
                timeline.segments()
            );
        }
        self.checked += 1;
    }
}

/// Pump `count` fragments (every third refused once with `Full`), checking
/// the map after each and hearing everything written.
fn play(handoff: &mut Handoff, truth: &mut Truth, count: usize) {
    for index in 0..count {
        top_up_tone(handoff.active_mut());
        let full = index % 3 == 2;
        let mut refused = false;
        loop {
            let pumped = handoff
                .pump(|_, _| {
                    Ok(if full && !refused {
                        refused = true;
                        SubmitStatus::Full
                    } else {
                        SubmitStatus::Accepted
                    })
                })
                .unwrap();
            truth.check(handoff);
            if pumped != Pump::Full {
                break;
            }
        }
        handoff.hear(handoff.next_output_frame());
    }
}

/// Request `rate` and play until it is heard.
fn change(handoff: &mut Handoff, truth: &mut Truth, rate: u16) {
    handoff.request_rate(rate);
    play(handoff, truth, 24);
    assert_eq!(
        handoff.timeline().rate_at(handoff.next_output_frame()),
        rate
    );
    truth.switches += 1;
}

/// With the real WSOLA stretcher: rate changes across the range, a cut and
/// a restart of the audio path (decision
/// `audio/stall-degradation-wallclock`). After every fragment the actor's map
/// agrees with the stretcher's own stream position to the frame — at the
/// stream start and at the last rate switch.
#[test]
fn the_map_follows_the_stretcher_exactly_through_changes_cuts_and_restarts() {
    let mut handoff = Handoff::new(nz(7), reserve(1, BLOCK));
    let mut truth = Truth {
        base: (0, 0),
        switches: 0,
        checked: 0,
    };
    for rate in [250, 37, 400, 100, 133] {
        change(&mut handoff, &mut truth, rate);
    }
    // Cut to source 2 at 1.33x.
    let reserve_two = {
        let mut reserve = Reserve::new(
            key(2),
            Gain::new(1., false).unwrap(),
            reserve_cap_frames(MAX_RATE),
        )
        .unwrap();
        while reserve.frames() < PREFIX_FRAMES {
            let (ordinal, media) = reserve.cursor();
            reserve.admit(tone(2, ordinal, media)).unwrap();
        }
        reserve
    };
    top_up_tone(handoff.active_mut());
    handoff.prepare(reserve_two).unwrap();
    handoff.begin_producer_retirement(nz(2)).unwrap();
    handoff.producer_joined_clean(nz(2), nz(1)).unwrap();
    handoff.visual_withdrawn(nz(2)).unwrap();
    handoff.fresh_submit(nz(2)).unwrap();
    let receipt = loop {
        if let Pump::Cut(receipt) = handoff.pump(|_, _| Ok(SubmitStatus::Accepted)).unwrap() {
            break receipt;
        }
    };
    truth.base = (receipt.output_frame, receipt.media_origin_frame);
    truth.check(&handoff);
    handoff.hear(handoff.next_output_frame());
    for rate in [25, 301] {
        change(&mut handoff, &mut truth, rate);
    }
    // Restart of the audio path at 3.01x (decision `audio/stall-degradation-wallclock`): a new reserve from a
    // media frame the map reaches only within a fraction of an output frame,
    // and a new stream from the first output frame at or past it.
    let written = handoff.next_output_frame();
    let mut media = handoff.timeline().media_at(written + 4_800);
    while handoff
        .timeline()
        .media_at(handoff.output_at(media).unwrap())
        == media
    {
        media += 1;
    }
    let restarted = SourceKey {
        media_origin_frame: media,
        ..key(2)
    };
    let mut reserve = Reserve::new(
        restarted,
        Gain::new(1., false).unwrap(),
        reserve_cap_frames(MAX_RATE),
    )
    .unwrap();
    top_up_tone(&mut reserve);
    handoff.replace_active(reserve).unwrap();
    let start = handoff.output_at(media).unwrap();
    handoff.rebase(start, 8).unwrap();
    truth.base = (start, media);
    play(&mut handoff, &mut truth, 4);
    for rate in [100, 77, 400] {
        change(&mut handoff, &mut truth, rate);
    }
    assert_eq!(truth.switches, 10);
    assert!(truth.checked > 200, "{} checks", truth.checked);
}

/// A Shared group's generation handoff (decision `shared/group-make-before-break`) delivers the
/// visual receipts back to back after the producer join: the output still
/// switches at one frame — every old block before it, every new one from it,
/// no frame written twice or skipped.
#[test]
fn group_generation_cut_with_back_to_back_receipts_is_gapless_without_overlap() {
    let mut handoff = Handoff::new(nz(7), reserve(1, RESERVE_FRAMES + BLOCK));
    handoff.prepare(reserve(2, PREFIX_FRAMES)).unwrap();
    let mut written: Vec<(Duration, f32)> = Vec::new();
    let mut record = |samples: &[f32], pts: Duration| {
        let first = samples[0];
        assert!(
            samples.iter().all(|sample| *sample == first),
            "a block never mixes the two generations"
        );
        written.push((pts, first));
        Ok(SubmitStatus::Accepted)
    };
    // The running generation plays while its producer retires.
    handoff.begin_producer_retirement(nz(2)).unwrap();
    for _ in 0..3 {
        assert!(matches!(
            handoff.pump(&mut record).unwrap(),
            Pump::Accepted { frames: BLOCK }
        ));
    }
    handoff.producer_joined_clean(nz(2), nz(1)).unwrap();
    handoff.visual_withdrawn(nz(2)).unwrap();
    handoff.fresh_submit(nz(2)).unwrap();
    let cut_frame = handoff.next_output_frame();
    let Pump::Cut(receipt) = handoff.pump(&mut record).unwrap() else {
        panic!("the next accepted block is the candidate's cut");
    };
    for _ in 0..2 {
        assert!(matches!(
            handoff.pump(&mut record).unwrap(),
            Pump::Accepted { frames: BLOCK }
        ));
    }
    assert_eq!(receipt.output_frame, cut_frame);
    assert_eq!(
        receipt.media_origin_frame, 0,
        "the new source starts at its own beginning"
    );
    for (index, (pts, _)) in written.iter().enumerate() {
        assert_eq!(
            *pts,
            frame_time(index as u64 * BLOCK as u64),
            "no gap and no overlap at block {index}"
        );
    }
    let cut_index = (cut_frame / BLOCK as u64) as usize;
    assert!(written[..cut_index].iter().all(|(_, value)| *value == 0.1));
    assert!(written[cut_index..].iter().all(|(_, value)| *value == 0.2));
}

/// A live volume or mute change (decision `audio/sound-belongs-to-wallpaper`)
/// scales PCM admitted after it, for the playing and the prepared source
/// alike; PCM admitted before it keeps its gain.
#[test]
fn live_gain_scales_later_pcm_of_the_playing_and_the_prepared_source() {
    let mut handoff = Handoff::new(nz(7), reserve(1, BLOCK));
    handoff.prepare(reserve(2, BLOCK)).unwrap();
    handoff.set_gain(Gain::new(0.5, false).unwrap());
    // The playing source: the admitted block keeps unity gain, the next one is halved.
    assert!(matches!(
        handoff.active_mut().admit(block(1, 1)).unwrap(),
        Admission::Accepted
    ));
    let active: Vec<f32> = handoff
        .active()
        .blocks
        .iter()
        .map(|block| block.samples[0])
        .collect();
    assert_eq!(active, [0.1, 0.05]);
    // The prepared source takes the same gain.
    let prepared = handoff.candidate_mut().expect("a prepared source");
    assert!(matches!(
        prepared.admit(block(2, 1)).unwrap(),
        Admission::Accepted
    ));
    assert_eq!(prepared.blocks.back().unwrap().samples[0], 0.1);
    // Mute silences later PCM of both.
    handoff.set_gain(Gain::new(0.5, true).unwrap());
    assert!(matches!(
        handoff.active_mut().admit(block(1, 2)).unwrap(),
        Admission::Accepted
    ));
    assert!(
        handoff
            .active()
            .blocks
            .back()
            .unwrap()
            .samples
            .iter()
            .all(|sample| *sample == 0.)
    );
    let prepared = handoff.candidate_mut().expect("a prepared source");
    assert!(matches!(
        prepared.admit(block(2, 2)).unwrap(),
        Admission::Accepted
    ));
    assert!(
        prepared
            .blocks
            .back()
            .unwrap()
            .samples
            .iter()
            .all(|sample| *sample == 0.)
    );
}
