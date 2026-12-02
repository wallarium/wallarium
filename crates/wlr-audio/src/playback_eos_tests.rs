//! Source controls only: injected outcomes do not prove a native Pulse drain.
use super::*;
use std::sync::Barrier;

fn held_worker() -> (Playback, mpsc::Sender<WorkerOutcome>) {
    let shared = Arc::new(Shared {
        control: Mutex::new(Control {
            pcm: VecDeque::new(),
            base_pts: None,
            accepted: 0,
            native_written: 0,
            finish: None,
            volume: 1.,
            muted: false,
            running: true,
            policy_paused: false,
            paused_at: None,
            observed: None,
            underrun_policy: UnderrunPolicy::Retire,
            stall: None,
            snapshot: PlaybackSnapshot::default(),
        }),
        cancelled: AtomicBool::new(false),
        underruns: AtomicU64::new(0),
        underflow_notifications: AtomicU64::new(0),
        terminal_underflows: AtomicU64::new(0),
    });
    let (send, receive) = mpsc::channel();
    (
        Playback {
            shared,
            worker: Some(Worker::spawn(move || receive.recv().unwrap()).unwrap()),
            operational_fault: None,
            cleanup_fault: None,
            retirement_started: None,
            finish_fault: None,
            finish_report: None,
        },
        send,
    )
}
fn release(playback: &mut Playback, send: mpsc::Sender<WorkerOutcome>) {
    send.send(WorkerOutcome::operational(Ok(()))).unwrap();
    playback.retire().unwrap();
}
fn wait_finished(playback: &mut Playback) {
    let deadline = Instant::now() + Duration::from_secs(1);
    assert!(playback.worker.as_mut().unwrap().wait_until(deadline));
}
#[test]
fn retire_joins_finished_worker() {
    for _ in 0..64 {
        let (mut playback, send) = held_worker();
        release(&mut playback, send);
        assert!(!playback.retirement_pending());
        assert_eq!(playback.snapshot().state, PlaybackState::Stopped);
    }

    let (mut playback, send) = held_worker();
    assert!(matches!(
        playback.retire_with_timeout(Duration::from_millis(20)),
        Err(AudioError::Timeout("joining playback"))
    ));
    assert!(playback.retirement_pending());
    release(&mut playback, send);
    assert!(!playback.retirement_pending());
}
#[test]
fn submit_and_finish_share_one_atomic_boundary() {
    for _ in 0..32 {
        let (mut playback, send) = held_worker();
        let gate = Arc::new(Barrier::new(2));
        let mut producer = thread::scope(|scope| {
            let submit = Playback {
                shared: Arc::clone(&playback.shared),
                worker: None,
                operational_fault: None,
                cleanup_fault: None,
                retirement_started: None,
                finish_fault: None,
                finish_report: None,
            };
            let submit_gate = Arc::clone(&gate);
            let producer = scope.spawn(move || {
                submit_gate.wait();
                let result = submit.submit(&[0.25; 2], Duration::ZERO);
                (submit, result)
            });
            gate.wait();
            playback.begin_finish().unwrap();
            let (producer, result) = producer.join().unwrap();
            let accepted = result.is_ok();
            let control = playback.shared.control.lock().unwrap();
            assert_eq!(control.finish.unwrap().final_frame, u64::from(accepted));
            assert_eq!(control.pcm.len(), if accepted { 2 } else { 0 });
            producer
        });
        assert!(playback.submit(&[0.25; 2], Duration::ZERO).is_err());
        // Transfer the sole worker owner before either test view is dropped.
        producer.worker = playback.worker.take();
        release(&mut producer, send);
    }
}
#[test]
fn final_frame_requires_every_accepted_native_write_and_no_padding() {
    let (mut playback, send) = held_worker();
    playback
        .submit(&[0.25, -0.25, 0.75, -0.75], Duration::from_secs(7))
        .unwrap();
    playback.begin_finish().unwrap();
    let mut control = playback.shared.control.lock().unwrap();
    assert_eq!(control.finish.unwrap().final_frame, 2);
    assert_eq!(
        control.pcm.iter().copied().collect::<Vec<_>>(),
        [0.25, -0.25, 0.75, -0.75]
    );
    assert!(finish_ready(&control).is_none());
    control.pcm.clear(); // Models a write in flight; queue empty alone is insufficient.
    assert!(finish_ready(&control).is_none());
    control.native_written = 1;
    assert!(finish_ready(&control).is_none());
    control.native_written = 2;
    assert_eq!(finish_ready(&control).unwrap().final_frame, 2);
    drop(control);
    release(&mut playback, send);
}
#[test]
fn paused_finish_is_nondestructive_and_resume_uses_same_pcm() {
    let (mut playback, send) = held_worker();
    playback.submit(&[0.5; 2], Duration::ZERO).unwrap();
    playback.pause();
    assert!(playback.begin_finish().is_err());
    assert_eq!(playback.snapshot().queued_frames, 1);
    assert!(playback.shared.control.lock().unwrap().finish.is_none());
    playback.start();
    playback.begin_finish().unwrap();
    release(&mut playback, send);
}
#[test]
fn empty_finish_is_explicit_and_join_still_required() {
    let (mut playback, send) = held_worker();
    playback.pause();
    playback.begin_finish().unwrap();
    assert!(playback.poll_finish().unwrap().is_none());
    assert!(playback.retirement_pending());
    let report = PlaybackFinishReport {
        generation: 0,
        final_frame: 0,
        base_pts: None,
        empty: true,
        drained: false,
        terminal_underflows: 0,
    };
    send.send(WorkerOutcome {
        operational_fault: None,
        cleanup: Ok(()),
        finish: Some(report.clone()),
    })
    .unwrap();
    wait_finished(&mut playback);
    assert!(playback.retirement_pending());
    assert_eq!(playback.poll_finish().unwrap(), Some(report.clone()));
    assert!(!playback.retirement_pending());
    assert_eq!(playback.poll_finish().unwrap(), Some(report));
}
#[test]
fn terminal_underflow_never_clears_underflow_before_final_write() {
    let (mut playback, send) = held_worker();
    playback.submit(&[0.5; 2], Duration::ZERO).unwrap();
    playback.begin_finish().unwrap();
    let mut control = playback.shared.control.lock().unwrap();
    record_underflow(&playback.shared, &mut control, 1, Some(0));
    control.native_written = 1;
    control.pcm.clear();
    record_underflow(&playback.shared, &mut control, 1, Some(8));
    assert_eq!(playback.shared.underruns.load(Ordering::Acquire), 1);
    assert_eq!(
        playback.shared.terminal_underflows.load(Ordering::Acquire),
        1
    );
    drop(control);
    assert_eq!(playback.snapshot().terminal_underflows, 1);
    assert_eq!(playback.snapshot().underruns, 1);
    release(&mut playback, send);
}
#[test]
fn deadline_does_not_reset_and_timeout_retains_owner_for_cleanup() {
    let (mut playback, send) = held_worker();
    playback.begin_finish().unwrap();
    let deadline = playback
        .shared
        .control
        .lock()
        .unwrap()
        .finish
        .unwrap()
        .deadline;
    playback.begin_finish().unwrap();
    assert_eq!(
        playback
            .shared
            .control
            .lock()
            .unwrap()
            .finish
            .unwrap()
            .deadline,
        deadline
    );
    assert!(playback.poll_finish().unwrap().is_none());
    playback
        .shared
        .control
        .lock()
        .unwrap()
        .finish
        .as_mut()
        .unwrap()
        .deadline = Instant::now();
    assert!(matches!(
        playback.poll_finish(),
        Err(AudioError::Timeout(_))
    ));
    assert!(playback.retirement_pending());
    assert!(playback.poll_finish().is_err());
    send.send(WorkerOutcome::operational(Ok(()))).unwrap();
    wait_finished(&mut playback);
    playback.poll_retire().unwrap().unwrap();
    assert!(!playback.retirement_pending());
    assert!(playback.poll_finish().is_err());
    assert_eq!(playback.snapshot().state, PlaybackState::Failed);
}
#[test]
fn cancellation_or_missing_worker_evidence_never_reports_clean_eos() {
    for cancel in [true, false] {
        let (mut playback, send) = held_worker();
        playback.begin_finish().unwrap();
        if cancel {
            assert!(playback.poll_retire().unwrap().is_none());
        }
        send.send(WorkerOutcome::operational(Ok(()))).unwrap();
        wait_finished(&mut playback);
        assert!(playback.poll_finish().is_err());
        playback.retire().unwrap();
        assert!(!playback.retirement_pending());
        assert!(playback.poll_finish().is_err());
    }
}
#[test]
fn cleanup_failure_stays_failure_after_actual_join() {
    let (mut playback, send) = held_worker();
    playback.begin_finish().unwrap();
    send.send(WorkerOutcome {
        operational_fault: None,
        cleanup: Err(AudioError::Backend("injected disconnect error".into())),
        finish: None,
    })
    .unwrap();
    wait_finished(&mut playback);
    assert!(playback.poll_finish().is_err());
    assert!(!playback.retirement_pending());
    assert!(playback.poll_retire().is_err());
    assert!(playback.poll_finish().is_err());
}
#[test]
fn earlier_operational_fault_rejects_seal_and_remains_sticky() {
    let (mut playback, send) = held_worker();
    playback.shared.control.lock().unwrap().snapshot.error = Some("earlier fault".into());
    assert!(playback.begin_finish().is_err());
    assert!(playback.shared.control.lock().unwrap().finish.is_none());
    release(&mut playback, send);
    assert_eq!(playback.snapshot().error.as_deref(), Some("earlier fault"));
}

#[test]
fn delayed_pre_final_native_index_is_a_fault_after_final_write() {
    let (mut playback, send) = held_worker();
    playback.submit(&[0.5; 4], Duration::ZERO).unwrap();
    playback.begin_finish().unwrap();
    let mut control = playback.shared.control.lock().unwrap();
    // An underrun at frame1 was delayed until after the client wrote frame2.
    control.native_written = 2;
    control.pcm.clear();
    record_underflow(&playback.shared, &mut control, 1, Some(8));
    assert_eq!(playback.shared.underruns.load(Ordering::Acquire), 1);
    assert_eq!(
        playback.shared.terminal_underflows.load(Ordering::Acquire),
        0
    );
    record_underflow(&playback.shared, &mut control, 1, Some(16));
    assert_eq!(playback.shared.underruns.load(Ordering::Acquire), 1);
    assert_eq!(
        playback.shared.terminal_underflows.load(Ordering::Acquire),
        1
    );
    assert_eq!(control.snapshot.last_underflow_index, Some(16));
    drop(control);
    release(&mut playback, send);
}
#[test]
fn unknown_batched_unaligned_or_overflowed_underflow_never_becomes_terminal() {
    for (notices, index, final_frame) in [
        (1, None, 1),
        (2, Some(8), 1),
        (1, Some(9), 1),
        (1, Some(u64::MAX - 7), 1),
        (1, Some(u64::MAX - 7), u64::MAX),
    ] {
        let (mut playback, send) = held_worker();
        playback.begin_finish().unwrap();
        let mut control = playback.shared.control.lock().unwrap();
        control.finish.as_mut().unwrap().final_frame = final_frame;
        control.native_written = final_frame;
        record_underflow(&playback.shared, &mut control, notices, index);
        assert_eq!(playback.shared.underruns.load(Ordering::Acquire), notices);
        assert_eq!(
            playback.shared.terminal_underflows.load(Ordering::Acquire),
            0
        );
        drop(control);
        release(&mut playback, send);
    }
}

#[test]
fn pause_after_seal_cancels_eos_and_cannot_resume_the_generation() {
    let (mut playback, send) = held_worker();
    playback.submit(&[0.5; 2], Duration::ZERO).unwrap();
    playback.begin_finish().unwrap();
    playback.pause();
    assert!(playback.shared.cancelled.load(Ordering::Acquire));
    assert!(!playback.shared.control.lock().unwrap().running);
    playback.start();
    assert!(!playback.shared.control.lock().unwrap().running);
    assert!(playback.submit(&[0.5; 2], frame_time(1)).is_err());
    let report = PlaybackFinishReport {
        generation: 0,
        final_frame: 1,
        base_pts: Some(Duration::ZERO),
        empty: false,
        drained: true,
        terminal_underflows: 0,
    };
    // Even a success receipt from a racing worker cannot override the pause.
    send.send(WorkerOutcome {
        operational_fault: None,
        cleanup: Ok(()),
        finish: Some(report),
    })
    .unwrap();
    wait_finished(&mut playback);
    assert!(playback.poll_finish().is_err());
    assert!(playback.retirement_pending());
    playback.poll_retire().unwrap().unwrap();
    assert!(!playback.retirement_pending());
    assert!(playback.poll_finish().is_err());
}

#[test]
fn retire_policy_still_rejects_pcm_after_a_running_underrun() {
    let (mut playback, send) = held_worker();
    playback.submit(&[0.5; 2], Duration::ZERO).unwrap();
    let mut control = playback.shared.control.lock().unwrap();
    record_underflow(&playback.shared, &mut control, 1, Some(8));
    drop(control);
    assert!(playback.submit(&[0.5; 2], frame_time(1)).is_err());
    assert!(playback.begin_finish().is_err());
    release(&mut playback, send);
}

#[test]
fn hold_policy_keeps_the_generation_after_a_running_underrun() {
    let (mut playback, send) = held_worker();
    playback.set_underrun_policy(UnderrunPolicy::Hold);
    playback.submit(&[0.5; 2], Duration::ZERO).unwrap();
    let mut control = playback.shared.control.lock().unwrap();
    record_underflow(&playback.shared, &mut control, 1, Some(8));
    drop(control);
    assert_eq!(playback.snapshot().underruns, 1);
    assert_eq!(
        playback.submit(&[0.5; 2], frame_time(1)).unwrap(),
        SubmitStatus::Accepted
    );
    assert!(playback.snapshot().recovery_reason.is_none());
    playback.begin_finish().unwrap();
    release(&mut playback, send);
}

#[test]
fn underrun_recovery_needs_server_reads_past_the_dry_point() {
    // Known underflow index: only reads beyond it prove playback resumed.
    let mut known = UnderrunRecovery::new(Some(800));
    assert!(!known.resumed(800));
    assert!(known.resumed(808));
    // Unknown or unaligned index: the first post-underflow reply is the
    // baseline, so a stale pre-underflow index can never end the hold.
    for index in [None, Some(803), Some(u64::MAX - 7)] {
        let mut fallback = UnderrunRecovery::new(index);
        assert!(!fallback.resumed(1_600));
        assert!(!fallback.resumed(1_600));
        assert!(fallback.resumed(1_608));
    }
}

#[test]
fn held_position_is_frozen_then_never_rewinds() {
    let (mut playback, send) = held_worker();
    let mut control = playback.shared.control.lock().unwrap();
    control.underrun_policy = UnderrunPolicy::Hold;
    let ms = Duration::from_millis;
    control.snapshot.played = Some(ms(80));
    control.stall = Some(Some(ms(80)));
    // Interpolated client time keeps running during the silence: held.
    assert_eq!(held_played(&control, Some(ms(140))), Some(ms(80)));
    control.stall = None;
    // Resumed, but the estimate still lags the published value: no rewind.
    assert_eq!(held_played(&control, Some(ms(70))), Some(ms(80)));
    assert_eq!(held_played(&control, Some(ms(95))), Some(ms(95)));
    // Retire keeps the raw estimate, as before.
    control.underrun_policy = UnderrunPolicy::Retire;
    assert_eq!(held_played(&control, Some(ms(70))), Some(ms(70)));
    drop(control);
    release(&mut playback, send);
}
