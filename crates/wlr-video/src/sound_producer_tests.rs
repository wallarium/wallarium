//! CPU mixer/ownership controls; no Pulse, GPU or external media process.
use super::*;

fn source(samples: Vec<f32>, gain: f32) -> Sound {
    let mut decoder = crate::audio::completed_decoder();
    decoder.stop().unwrap();
    Sound {
        decoder,
        standby: crate::audio::LoopStandby::default(),
        volume: gain,
        looping: false,
        random: None,
        gate: None,
        pcm: samples.into(),
        eof: true,
        first_pts: Some(0),
        loop_frames: None,
        decoded_frames: 0,
        skip: 0,
        had_audio: true,
        restart_gate: None,
    }
}
fn prepared(sounds: Vec<Sound>) -> PreparedSceneSound {
    PreparedSceneSound {
        sounds: Some(sounds),
        pending_probe: None,
        cleanup_fault: None,
        retirement_started: false,
        retiring_since: None,
    }
}
fn block(producer: &mut SceneSoundProducer) -> ScenePcmBlock {
    match producer.poll_block().unwrap() {
        ScenePcmPoll::Block(block) => block,
        other => panic!("expected actual mixer block: {other:?}"),
    }
}

#[test]
fn producer_origin_zero_retains_prefix_once_and_real_partial_tail() {
    let samples: Vec<f32> = (0..750)
        .flat_map(|index| {
            let left = index as f32 / 1000.;
            [left, -left]
        })
        .collect();
    let mut prepared = prepared(vec![source(samples.clone(), 1.)]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(91).unwrap(), 0)
        .unwrap();
    assert!(prepared.sounds.is_none());
    let first = block(&mut producer);
    assert_eq!(
        (first.epoch, first.ordinal, first.first_media_frame),
        (91, 0, 0)
    );
    assert_eq!(first.samples, samples[..960]);
    let tail = block(&mut producer);
    assert_eq!(
        (tail.epoch, tail.ordinal, tail.first_media_frame),
        (91, 1, 480)
    );
    assert_eq!(tail.samples, samples[960..]);
    assert!(matches!(producer.poll_block().unwrap(), ScenePcmPoll::Eof));
    assert!(matches!(producer.poll_block().unwrap(), ScenePcmPoll::Eof));
    assert_eq!((producer.ordinal, producer.media_frame), (2, 750));
    assert!(producer.poll_stop().unwrap());
}

#[test]
fn producer_mix_uses_authored_gain_final_clip_and_ended_sources() {
    let mut prepared = prepared(vec![
        source(vec![0.8, -0.8, 0.4, -0.4], 0.5),
        source(vec![0.8, -0.8], 1.),
    ]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    assert_eq!(block(&mut producer).samples, [1., -1., 0.2, -0.2]);
    assert!(matches!(producer.poll_block().unwrap(), ScenePcmPoll::Eof));
}

#[test]
fn producer_nonfinite_input_is_terminal_even_with_zero_gain() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut prepared = prepared(vec![source(vec![bad, 0.], 0.)]);
        let mut producer = prepared
            .take_producer(NonZeroU64::new(1).unwrap(), 0)
            .unwrap();
        assert!(matches!(
            producer.poll_block(),
            Err(SceneSoundError::Source { index: 0, .. })
        ));
        assert!(matches!(
            producer.poll_block(),
            Err(SceneSoundError::Producer(_))
        ));
        assert_eq!((producer.ordinal, producer.media_frame), (0, 0));
        producer.stop().unwrap();
    }
}

#[test]
fn producer_external_cancel_is_terminal_not_an_admission_fence_or_eof() {
    let mut prepared = prepared(vec![source(vec![0.25; 1500], 1.)]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let already_owned = block(&mut producer);
    let cancel = producer.cancel_handle();
    std::thread::spawn(move || cancel.cancel()).join().unwrap();
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Producer(_))
    ));
    assert_eq!(already_owned.samples, vec![0.25; 960]);
    assert_eq!((producer.ordinal, producer.media_frame), (1, 480));
    assert!(producer.poll_stop().unwrap());
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Producer(_))
    ));
}

#[test]
fn producer_invalid_explicit_origin_preserves_prepared_owner_and_prefix() {
    let mut prepared = prepared(vec![source(vec![0.25; 960], 1.)]);
    assert!(
        prepared
            .take_producer(NonZeroU64::new(1).unwrap(), u64::MAX)
            .is_err()
    );
    assert_eq!(prepared.sounds.as_ref().unwrap()[0].pcm.len(), 960);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    assert_eq!(block(&mut producer).samples, vec![0.25; 960]);
}

#[test]
fn producer_ordinal_overflow_does_not_release_or_consume_pcm() {
    let mut prepared = prepared(vec![source(vec![0.25; 960], 1.)]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    producer.ordinal = u64::MAX;
    assert!(producer.poll_block().is_err());
    assert_eq!(producer.sounds[0].pcm.len(), 960);
    assert_eq!(producer.media_frame, 0);
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Producer(_))
    ));
}

#[test]
fn producer_cleanup_attempts_other_actual_owners_after_first_fault_and_stays_fatal() {
    for bad in [
        crate::audio::cleanup_failed_decoder(),
        crate::audio::panicking_decoder(),
    ] {
        let mut first = source(Vec::new(), 1.);
        first.decoder = bad;
        let (pending, release) = crate::audio::timeout_decoder();
        let mut second = source(Vec::new(), 1.);
        second.decoder = pending;
        let mut prepared = prepared(vec![first, second]);
        let mut producer = prepared
            .take_producer(NonZeroU64::new(1).unwrap(), 0)
            .unwrap();
        // A first fault may still be finishing. Both owners must be visited now.
        let _ = producer.poll_stop();
        assert!(producer.sounds[1].decoder.retirement_pending());
        assert!(matches!(
            producer.sounds[1].decoder.poll_block().unwrap(),
            AudioPoll::Eof
        ));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while producer.retirement_pending() {
            let _ = producer.poll_stop();
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(matches!(
            producer.poll_stop(),
            Err(SceneSoundError::Cleanup(_))
        ));
        assert!(matches!(
            producer.poll_block(),
            Err(SceneSoundError::Cleanup(_))
        ));
        assert!(matches!(producer.stop(), Err(SceneSoundError::Cleanup(_))));
    }
}

#[test]
fn producer_aggregate_timeout_remains_fatal_after_actual_later_join() {
    let (decoder, release) = crate::audio::timeout_decoder();
    let mut sound = source(Vec::new(), 1.);
    sound.decoder = decoder;
    let mut prepared = prepared(vec![sound]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    producer.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(matches!(
        producer.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while producer.retirement_pending() {
        let _ = producer.poll_stop();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(matches!(
        producer.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Cleanup(_))
    ));
}

#[test]
fn producer_pending_never_consumes_partial_pcm_or_advances_credit() {
    let mut sound = source(vec![0.25; 100], 1.);
    sound.eof = false;
    let mut prepared = prepared(vec![sound]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    // Exercise the same readiness/mix stage used by public poll after source fill.
    assert!(matches!(
        producer.poll_mixed_block(producer.now()).unwrap(),
        ScenePcmPoll::Pending
    ));
    assert_eq!((producer.ordinal, producer.media_frame), (0, 0));
    assert_eq!(producer.sounds[0].pcm.len(), 100);
    producer.sounds[0].eof = true;
    let tail = producer.poll_mixed_block(producer.now()).unwrap();
    let ScenePcmPoll::Block(tail) = tail else {
        panic!("missing actual final PCM")
    };
    assert_eq!(tail.samples, vec![0.25; 100]);
    assert!(matches!(
        producer.poll_mixed_block(producer.now()).unwrap(),
        ScenePcmPoll::Eof
    ));
}

#[test]
fn producer_cancel_between_actual_eof_fill_and_restart_prevents_new_worker() {
    let mut sound = source(Vec::new(), 1.);
    sound.eof = false;
    sound.looping = true;
    sound.decoded_frames = 480;
    let (entered, seen) = std::sync::mpsc::sync_channel(1);
    let (release, wait) = std::sync::mpsc::sync_channel(1);
    sound.restart_gate = Some((entered, wait));
    let mut prepared = prepared(vec![sound]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let cancel = producer.cancel_handle();
    let worker = std::thread::spawn(move || {
        let error = producer.poll_block().unwrap_err();
        (producer, error)
    });
    seen.recv_timeout(Duration::from_secs(1)).unwrap();
    cancel.cancel();
    release.send(()).unwrap();
    let (mut producer, error) = worker.join().unwrap();
    assert!(matches!(
        error,
        SceneSoundError::Source {
            index: 0,
            error: VideoError::Cancelled
        }
    ));
    assert!(!producer.retirement_pending());
    assert_eq!((producer.ordinal, producer.media_frame), (0, 0));
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Producer(_))
    ));
    assert!(producer.poll_stop().unwrap());
}

#[test]
fn producer_nonzero_initializes_one_real_source_per_poll_without_relabeling_prefix() {
    let mut first = source(vec![0.25; 960], 1.);
    first.loop_frames = Some(100);
    let mut second = source(vec![0.5; 960], 1.);
    second.loop_frames = Some(150);
    let mut prepared = prepared(vec![first, second]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(3).unwrap(), 200)
        .unwrap();
    assert_eq!(producer.initializing, Some(0));
    // Explicit request is beyond both once-only source ends. Actual resume marks
    // each ended and discards the prepared prefix; it must not label prefix as200.
    assert!(matches!(
        producer.poll_block().unwrap(),
        ScenePcmPoll::Pending
    ));
    assert_eq!(producer.initializing, Some(1));
    assert!(producer.sounds[0].pcm.is_empty());
    assert_eq!(producer.sounds[1].pcm.len(), 960);
    assert!(matches!(
        producer.poll_block().unwrap(),
        ScenePcmPoll::Pending
    ));
    assert_eq!(producer.initializing, None);
    assert!(matches!(producer.poll_block().unwrap(), ScenePcmPoll::Eof));
    assert_eq!((producer.ordinal, producer.media_frame), (0, 200));
}

#[test]
fn producer_prepared_pending_retirement_revokes_transfer_and_activation_with_retained_pcm() {
    let (decoder, release) = crate::audio::timeout_decoder();
    let mut sound = source(vec![0.25; 960], 1.);
    sound.decoder = decoder;
    let mut prepared = prepared(vec![sound]);
    assert!(!prepared.poll_stop().unwrap());
    assert!(prepared.retiring_since.is_some());
    assert_eq!(prepared.sounds.as_ref().unwrap()[0].pcm.len(), 960);
    for origin in [0, 100] {
        assert!(matches!(
            prepared.take_producer(NonZeroU64::new(1).unwrap(), origin),
            Err(SceneSoundError::Input(
                "prepared sounds retirement already started"
            ))
        ));
    }
    // Invalid native options would otherwise be inspected during activation.
    // The lifecycle gate must return its own error before creating Playback.
    let options = PlaybackOptions {
        sink: None,
        volume: f32::NAN,
        muted: false,
    };
    assert!(matches!(
        prepared.activate(options, None),
        Err(SceneSoundError::Input(
            "prepared sounds retirement already started"
        ))
    ));
    assert_eq!(prepared.sounds.as_ref().unwrap()[0].pcm.len(), 960);
    release.send(()).unwrap();
    prepared.stop().unwrap();
    assert!(matches!(
        prepared.take_producer(NonZeroU64::new(1).unwrap(), 0),
        Err(SceneSoundError::Input(
            "prepared sounds retirement already started"
        ))
    ));
}

#[test]
fn producer_prepared_late_join_is_not_a_clean_deadline_ack() {
    let (decoder, release) = crate::audio::timeout_decoder();
    let mut sound = source(Vec::new(), 1.);
    sound.decoder = decoder;
    let mut prepared = prepared(vec![sound]);
    assert!(!prepared.poll_stop().unwrap());
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !prepared.sounds.as_ref().unwrap()[0]
        .decoder
        .worker_finished()
    {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    // Controlled clock seam: owner really finished, but no clean ACK was observed
    // before the aggregate acceptance deadline. Next call must still join it.
    prepared.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(matches!(
        prepared.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(
        !prepared.sounds.as_ref().unwrap()[0]
            .decoder
            .retirement_pending()
    );
    assert!(matches!(
        prepared.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(matches!(
        prepared.take_producer(NonZeroU64::new(1).unwrap(), 0),
        Err(SceneSoundError::Cleanup(_))
    ));
}

#[test]
fn producer_late_join_is_not_a_clean_deadline_ack() {
    let (decoder, release) = crate::audio::timeout_decoder();
    let mut sound = source(Vec::new(), 1.);
    sound.decoder = decoder;
    let mut prepared = prepared(vec![sound]);
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    assert!(!producer.poll_stop().unwrap());
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !producer.sounds[0].decoder.worker_finished() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    producer.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(matches!(
        producer.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(!producer.retirement_done);
    assert!(matches!(
        producer.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Cleanup(_))
    ));
}

#[test]
fn producer_clean_retirement_ack_is_idempotent_despite_a_late_clock() {
    let mut prepared = prepared(vec![source(Vec::new(), 1.)]);
    assert!(prepared.poll_stop().unwrap());
    assert!(prepared.retirement_started);
    assert!(prepared.sounds.is_none());
    assert!(prepared.retiring_since.is_none());
    // Inject a stale old unresolved clock. Clean terminal state takes priority;
    // advancing wall time after a clean ACK cannot resurrect an ownership fault.
    prepared.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(prepared.poll_stop().unwrap());
    let mut next = self::prepared(vec![source(Vec::new(), 1.)]);
    let mut producer = next.take_producer(NonZeroU64::new(1).unwrap(), 0).unwrap();
    assert!(producer.poll_stop().unwrap());
    assert!(producer.retirement_done);
    assert!(producer.retiring_since.is_none());
    producer.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    assert!(producer.poll_stop().unwrap());
    assert!(matches!(
        producer.poll_block(),
        Err(SceneSoundError::Producer(_))
    ));
}

fn preparation_inputs(count: usize) -> Vec<SceneSoundInput> {
    (0..count)
        .map(|_| SceneSoundInput {
            input: File::open("/dev/null").unwrap(),
            looping: false,
            volume: 1.,
            random: None,
        })
        .collect()
}
fn first_pcm() -> Result<AudioPoll, VideoError> {
    Ok(AudioPoll::Block(crate::AudioBlock {
        samples: vec![0.25; 960],
        source_pts_ns: 0,
    }))
}
fn drain_failure(failure: &mut SceneSoundPrepareFailure) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let _ = failure.poll_stop();
        if !failure.retirement_pending() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "controlled preparation owner not joined"
        );
        std::thread::yield_now();
    }
}

#[test]
fn owned_preparation_second_open_error_retains_first_decoder_and_primary() {
    let (decoder, release) = crate::audio::controlled_first_audio(first_pcm());
    let mut first = Some(decoder);
    let mut failure = SceneSoundSession::prepare_owned_with(
        preparation_inputs(2),
        &crate::PrepareCancel::new(),
        |_, _| match first.take() {
            Some(decoder) => Ok(AudioSource::Decoder(decoder)),
            None => Err(VideoError::Protocol("second source probe failure").into()),
        },
    )
    .unwrap_err();
    let retained = failure.retirement_pending();
    let count = failure.prepared.sounds.as_ref().unwrap().len();
    let prefix = failure.prepared.sounds.as_ref().unwrap()[0].pcm.len();
    release.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(
        retained,
        "first actual decoder JoinHandle must survive the failure"
    );
    assert_eq!((count, prefix), (1, 960));
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Protocol("second source probe failure")
        }
    ));
    assert!(
        failure.poll_stop().unwrap(),
        "clean retirement preserves operational failure separately"
    );
}

#[test]
fn owned_preparation_first_audio_cancellation_retains_current_decoder() {
    let (decoder, release) = crate::audio::controlled_first_audio(first_pcm());
    let control = crate::PrepareCancel::new();
    let mut decoder = Some(decoder);
    let mut failure =
        SceneSoundSession::prepare_owned_with(preparation_inputs(1), &control, |_, control| {
            control.cancel();
            Ok(AudioSource::Decoder(decoder.take().unwrap()))
        })
        .unwrap_err();
    let retained = failure.retirement_pending();
    release.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(retained);
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 0,
            error: VideoError::Cancelled
        }
    ));
    assert!(failure.poll_stop().unwrap());
}

#[test]
fn owned_preparation_empty_first_audio_preserves_prior_owner() {
    let (first, release_first) = crate::audio::controlled_first_audio(first_pcm());
    let (second, release_second) = crate::audio::controlled_first_audio(Ok(AudioPoll::Eof));
    // The EOF decoder can join cleanly, while the already prepared first stays owned.
    release_second.send(()).unwrap();
    let mut decoders = [first, second].into_iter();
    let mut failure = SceneSoundSession::prepare_owned_with(
        preparation_inputs(2),
        &crate::PrepareCancel::new(),
        |_, _| Ok(AudioSource::Decoder(decoders.next().unwrap())),
    )
    .unwrap_err();
    let retained = failure.retirement_pending();
    release_first.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(retained);
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Protocol("empty prepared audio")
        }
    ));
    assert!(failure.poll_stop().unwrap());
}

#[test]
fn owned_preparation_cleanup_category_stays_sticky_after_actual_join() {
    let (decoder, release) = crate::audio::timeout_decoder();
    let mut sound = source(Vec::new(), 1.);
    sound.decoder = decoder;
    let mut failure =
        prepared(vec![sound]).into_failure(SceneSoundError::Cleanup("prior uncertainty".into()));
    let first_fault = matches!(failure.poll_stop(), Err(SceneSoundError::Cleanup(_)));
    release.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(first_fault);
    assert!(matches!(
        failure.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(!failure.retirement_pending());
}

#[test]
fn owned_preparation_timeout_visits_all_sources_and_late_join_stays_fatal() {
    let (slow, release) = crate::audio::timeout_decoder();
    let mut first = source(Vec::new(), 1.);
    first.decoder = slow;
    let mut second = source(Vec::new(), 1.);
    second.decoder = crate::audio::completed_decoder();
    let finished_deadline = Instant::now() + Duration::from_secs(1);
    while !second.decoder.worker_finished() {
        assert!(Instant::now() < finished_deadline);
        std::thread::yield_now();
    }
    let mut failure = prepared(vec![first, second]).into_failure(SceneSoundError::Input("primary"));
    // Start cancellation once; clock seam only makes that same deadline expired.
    let _ = failure.poll_stop();
    failure.prepared.retiring_since = Some(Instant::now() - Duration::from_secs(2));
    let fault = matches!(failure.poll_stop(), Err(SceneSoundError::Cleanup(_)));
    let other_joined = !failure.prepared.sounds.as_ref().unwrap()[1]
        .decoder
        .retirement_pending();
    release.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(
        fault && other_joined,
        "sticky fault must not skip another actual join"
    );
    assert!(matches!(
        failure.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
    assert!(matches!(failure.error(), SceneSoundError::Input("primary")));
}

#[cfg(unix)]
#[test]
fn owned_preparation_probe_transfers_child_deadline_and_late_reap_uncertainty() {
    let (probe_failure, gate, pid) = crate::process::delayed_probe_failure();
    let since = probe_failure.retiring_since.unwrap();
    let mut probe_failure = Some(probe_failure);
    let mut failure = SceneSoundSession::prepare_owned_with(
        preparation_inputs(1),
        &crate::PrepareCancel::new(),
        |_, _| Err(probe_failure.take().unwrap()),
    )
    .unwrap_err();
    let retained = failure.retirement_pending();
    let same_deadline = failure.prepared.retiring_since == Some(since);
    let first_fault = matches!(failure.poll_stop(), Err(SceneSoundError::Cleanup(_)));
    gate.store(true, Ordering::Release);
    drain_failure(&mut failure);
    assert!(retained && same_deadline && first_fault);
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "probe child must be reaped"
    );
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 0,
            error: VideoError::Cancelled
        }
    ));
    assert!(matches!(
        failure.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
}

#[test]
fn owned_preparation_guard_drop_waits_for_actual_worker_join() {
    let (decoder, release, cleanup_entered) = crate::audio::expired_retirement_decoder();
    let since = decoder.retirement_started().unwrap();
    let mut sound = source(Vec::new(), 1.);
    sound.decoder = decoder;
    let failure = prepared(vec![sound]).into_failure(SceneSoundError::Input("primary"));
    let expired_clock_imported =
        failure.prepared.retiring_since == Some(since) && since.elapsed() >= Duration::from_secs(1);
    let (done, wait) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        drop(failure);
        done.send(()).unwrap();
    });
    // Observe actual decoder cancellation, not merely scheduling the Drop thread.
    // Both normal bounded Drop deadlines are already expired, so only the failure
    // guard's emergency loop can keep the JoinHandle owned until explicit release.
    let entry = cleanup_entered.recv_timeout(Duration::from_secs(2));
    let blocked = matches!(
        wait.recv_timeout(Duration::from_millis(50)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    release.send(()).unwrap();
    if blocked {
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    worker.join().unwrap();
    assert!(entry.is_ok() && expired_clock_imported);
    assert!(
        blocked,
        "emergency failure guard must not detach an unfinished worker after normal deadlines expired"
    );
}

#[cfg(unix)]
#[test]
fn owned_preparation_guard_drop_waits_for_actual_probe_reap() {
    let (probe_failure, gate, pid) = crate::process::delayed_probe_failure();
    let mut probe_failure = Some(probe_failure);
    let failure = SceneSoundSession::prepare_owned_with(
        preparation_inputs(1),
        &crate::PrepareCancel::new(),
        |_, _| Err(probe_failure.take().unwrap()),
    )
    .unwrap_err();
    let (done, wait) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        drop(failure);
        done.send(()).unwrap();
    });
    let blocked = matches!(
        wait.recv_timeout(Duration::from_millis(50)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    gate.store(true, Ordering::Release);
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
    assert!(blocked);
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
}

#[test]
fn owned_preparation_failure_guard_is_send_and_preserves_original_without_owners() {
    fn assert_send<T: Send>() {}
    assert_send::<SceneSoundPrepareFailure>();
    let mut failure =
        SceneSoundSession::prepare_owned_cancellable(Vec::new(), &crate::PrepareCancel::new())
            .unwrap_err();
    assert!(!failure.retirement_pending());
    assert!(failure.poll_stop().unwrap());
    assert!(matches!(
        failure.error(),
        SceneSoundError::Input("requires one to eight sounds")
    ));
}

#[test]
fn owned_preparation_clean_probe_reap_does_not_reset_prior_shared_retirement_clock() {
    let (decoder, release) = crate::audio::controlled_first_audio(first_pcm());
    let mut first = Some(decoder);
    // Deterministic clock seam: the second probe already spent the shared
    // retirement budget before its clean reap. No elapsed-time sleep is needed.
    let since = Instant::now() - Duration::from_millis(1200);
    let mut failure = SceneSoundSession::prepare_owned_with(
        preparation_inputs(2),
        &crate::PrepareCancel::new(),
        |_, _| match first.take() {
            Some(decoder) => Ok(AudioSource::Decoder(decoder)),
            None => Err(crate::process::OwnedProcessFailure {
                error: VideoError::Cancelled,
                cleanup: None,
                pending: None,
                retiring_since: Some(since),
            }),
        },
    )
    .unwrap_err();
    let exact_clock = failure.prepared.retiring_since == Some(since);
    let expired = matches!(failure.poll_stop(), Err(SceneSoundError::Cleanup(_)));
    release.send(()).unwrap();
    drain_failure(&mut failure);
    assert!(
        exact_clock && expired,
        "clean probe reap must preserve elapsed shared budget for prior decoders"
    );
    assert!(matches!(
        failure.error(),
        SceneSoundError::Source {
            index: 1,
            error: VideoError::Cancelled
        }
    ));
    assert!(matches!(
        failure.poll_stop(),
        Err(SceneSoundError::Cleanup(_))
    ));
}

/// A 1 s 440 Hz looping WAV in its own temporary directory (removed by the caller).
fn one_second_loop(tag: &str) -> (std::path::PathBuf, PreparedSceneSound) {
    let root = std::env::temp_dir().join(format!("wlr-sound-{tag}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let path = root.join("loop.wav");
    assert!(
        std::process::Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:a",
                "pcm_s16le",
                "-n",
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let prepared = SceneSoundSession::prepare(vec![SceneSoundInput {
        input: File::open(&path).unwrap(),
        looping: true,
        volume: 1.,
        random: None,
    }])
    .unwrap();
    assert_eq!(
        prepared.sounds.as_ref().unwrap()[0].loop_frames,
        Some(48_000)
    );
    (root, prepared)
}

/// Pull blocks as the output would, one 480-frame step of `clock` per block
/// and at least `pace` of wall time apart, until `until`; panics if the
/// producer stays Pending for 2 s (a stall).
fn play_until(
    producer: &mut SceneSoundProducer,
    clock: &std::sync::atomic::AtomicU64,
    expected: &mut u64,
    until: u64,
    pace: Duration,
) {
    while *expected < until {
        clock.fetch_add(480, Ordering::AcqRel);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match producer.poll_block().unwrap() {
                ScenePcmPoll::Block(block) => {
                    assert_eq!(block.first_media_frame, *expected, "no media gap");
                    *expected += block.samples.len() as u64 / 2;
                    std::thread::sleep(pace);
                    break;
                }
                ScenePcmPoll::Pending => {
                    assert!(
                        Instant::now() < deadline,
                        "producer stalled at media frame {expected} (loop {} of 48000 frames)",
                        *expected / 48_000
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                ScenePcmPoll::Eof => panic!("a looping sound never ends"),
            }
        }
    }
}

/// A loop restart must not wait for a cold FFmpeg start (live: Winter Comfy,
/// 120 s mp3, 3 of 5 boundaries starved the output past its underrun bound).
///
/// The test clock is the output: it consumes one 480-frame block per step and
/// never waits. Every decoder the sound starts withholds its first block for
/// half a loop of that clock. A boundary that only then starts its decoder
/// stalls the producer at a fixed clock; a decoder started a loop earlier
/// is long released when the boundary arrives.
#[test]
fn producer_loop_boundaries_never_wait_for_a_slow_decoder_start() {
    let (root, mut prepared) = one_second_loop("standby");
    let length = 48_000;
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    producer.sounds[0].standby.start_delay = Some((Arc::clone(&clock), length / 2));
    play_until(
        &mut producer,
        &clock,
        &mut 0,
        4 * length + 480,
        Duration::ZERO,
    );
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// A loop boundary must not wait for the previous FFmpeg to exit (live: D++,
/// Winter Comfy, the second boundary at 240 s and every later one starved).
///
/// The decoder reports EOF only once its FFmpeg is reaped. An FFmpeg that
/// idled a whole cycle as the standby has its memory swapped out, and its
/// exit after the last block took seconds (state D, `folio_wait_bit_common`)
/// while the standby of the next cycle sat untouched. Here every decoder holds
/// its EOF for half a loop of the output clock after the last block: a
/// boundary that waits for it stalls at a fixed clock. A loop takes at least
/// 200 ms of wall time, so a real FFmpeg exit fits well inside one.
#[test]
fn producer_loop_boundaries_never_wait_for_the_previous_decoder_exit() {
    let (root, mut prepared) = one_second_loop("exit");
    let length = 48_000;
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let sound = &mut producer.sounds[0];
    sound.decoder.hold_eof(Arc::clone(&clock), length / 2);
    sound.standby.hold_eof(Arc::clone(&clock), length / 2);
    let pace = Duration::from_millis(2);
    play_until(&mut producer, &clock, &mut 0, 4 * length + 480, pace);
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// A standby blocks on its full queue for a whole cycle (120 s live). The
/// 5 s no-progress watchdog of the decode worker must not count that wait:
/// here the standby, and after the first boundary the next one, waits 6 s of
/// wall time before it takes over.
#[test]
fn producer_standby_waiting_past_the_progress_watchdog_still_takes_over() {
    let (root, mut prepared) = one_second_loop("idle");
    let length = 48_000;
    std::thread::sleep(Duration::from_secs(6));
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let clock = std::sync::atomic::AtomicU64::new(0);
    let mut expected = 0;
    play_until(
        &mut producer,
        &clock,
        &mut expected,
        3 * length / 2,
        Duration::ZERO,
    );
    std::thread::sleep(Duration::from_secs(6));
    play_until(
        &mut producer,
        &clock,
        &mut expected,
        3 * length + 480,
        Duration::ZERO,
    );
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// The standby starts only the lead before the end of the cycle, not for the
/// whole cycle (an idle standby swaps out; decision `audio/loop-boundary-last-block-swap`), and the boundary is
/// still seamless with a start latency shorter than the lead. Lead L/4 and
/// latency L/8 of the output clock; the standby prepared for the first cycle
/// under the default lead is replaced by one started under this lead.
#[test]
fn producer_standby_starts_only_the_lead_before_the_end() {
    let (root, mut prepared) = one_second_loop("lead");
    let length = 48_000;
    let lead = length / 4;
    let mut producer = prepared
        .take_producer(NonZeroU64::new(1).unwrap(), 0)
        .unwrap();
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let standby = &mut producer.sounds[0].standby;
    standby.stop().unwrap();
    standby.started_at.clear();
    standby.lead = Some(lead);
    standby.start_delay = Some((Arc::clone(&clock), lead / 2));
    play_until(
        &mut producer,
        &clock,
        &mut 0,
        4 * length + 480,
        Duration::ZERO,
    );
    let started = producer.sounds[0].standby.started_at.clone();
    assert!(started.len() >= 4, "one start per cycle: {started:?}");
    assert!(
        started
            .iter()
            .all(|&position| (length - lead..length).contains(&position)),
        "every start within the lead before the end: {started:?}"
    );
    producer.stop().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
