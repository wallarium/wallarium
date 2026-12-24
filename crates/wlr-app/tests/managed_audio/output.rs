use super::*;

#[test]
fn stored_cpu_reserve_cannot_become_native_queue_lead() {
    let now = Instant::now();
    // One whole lead (START_FRAMES) is the most ever accepted ahead.
    let lead = START_FRAMES;
    let block = BLOCK as u64;
    let connecting = PlaybackSnapshot::default();
    assert!(lead_available(&connecting, lead - block, now).unwrap());
    assert!(!lead_available(&connecting, lead, now).unwrap());
    assert!(!lead_available(&connecting, 96_000, now).unwrap());
    let mut playing = PlaybackSnapshot {
        state: PlaybackState::Playing,
        consumed: Some(Duration::from_secs(2)),
        timing_at: Some(now),
        ..PlaybackSnapshot::default()
    };
    assert!(lead_available(&playing, 96_000 + lead - block, now).unwrap());
    assert!(!lead_available(&playing, 96_000 + lead, now).unwrap());
    playing.timing_at = Some(now - SERVICE_BOUND - Duration::from_nanos(1));
    assert!(
        !lead_available(&playing, 96_000, now).unwrap(),
        "stale native clock grants no admission"
    );
}

#[test]
fn native_observation_has_checked_age_and_integer_sample_mapping() {
    let now = Instant::now();
    let mut snapshot = PlaybackSnapshot {
        state: PlaybackState::Playing,
        played: Some(Duration::from_secs(1)),
        timing_at: Some(now - Duration::from_millis(10)),
        ..PlaybackSnapshot::default()
    };
    assert_eq!(observed_frame(&snapshot, now).unwrap(), Some(48_480));
    // Evidence refreshed after the tick read `now` is fresh (age zero), never
    // missing: dropping it was the stale-clock root cause (decision `manager/evidence-newer-than-tick-race`).
    snapshot.timing_at = Some(now + Duration::from_nanos(1));
    assert_eq!(observed_frame(&snapshot, now).unwrap(), Some(48_000));
    snapshot.timing_at = Some(now - SERVICE_BOUND - Duration::from_nanos(1));
    assert_eq!(observed_frame(&snapshot, now).unwrap(), None);
    snapshot.timing_at = Some(now);
    snapshot.state = PlaybackState::Ready;
    assert_eq!(observed_frame(&snapshot, now).unwrap(), Some(48_000));
}

#[test]
fn actual_actor_join_preserves_operational_failure_and_panic_across_repeated_polls() {
    for panics in [false, true] {
        let (commands, _receiver) = mpsc::sync_channel(1);
        let (_sender, events) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            assert!(!panics, "injected actor panic with no resource owners");
            Retirement {
                operational_fault: Some("injected primary failure".into()),
                layers: None,
            }
        });
        let mut output = Output {
            commands,
            events,
            join: Some(join),
            terminal: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            exiting: Arc::new(AtomicBool::new(false)),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while !output.join.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        for _ in 0..2 {
            let result = output.poll_join();
            if panics {
                assert!(
                    result.is_err(),
                    "joined panic cannot become a later clean ACK"
                );
            } else {
                assert_eq!(
                    result.unwrap().unwrap().operational_fault.as_deref(),
                    Some("injected primary failure")
                );
            }
        }
        assert!(
            output.join.is_none(),
            "actual JoinHandle must be consumed exactly once"
        );
    }
}

#[test]
fn failed_b_clock_preserves_a_waits_for_cancelled_join_and_terminal_backpressure_retains_owner() {
    struct Gates(Vec<SyncSender<()>>);
    impl Drop for Gates {
        fn drop(&mut self) {
            for gate in &self.0 {
                let _ = gate.try_send(());
            }
        }
    }
    let a = SourceKey::new(1, 1).unwrap();
    let b = SourceKey::new(2, 2).unwrap();
    let (active, release_a) = Worker::cpu_held(a);
    let (candidate, release_b) = Worker::cpu_held(b);
    let gain = Gain::new(1., false).unwrap();
    let mut handoff = Handoff::new(
        NonZeroU64::new(7).unwrap(),
        Reserve::new(a, gain, RESERVE_CAP_FRAMES).unwrap(),
    );
    handoff
        .prepare(Reserve::new(b, gain, RESERVE_CAP_FRAMES).unwrap())
        .unwrap();
    let (events, receiver) = mpsc::sync_channel(64);
    let (active_clock, active_receiver) = Writer::pair(
        super::super::ipc::Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap(),
    )
    .unwrap();
    let (candidate_clock, candidate_receiver) = Writer::pair(
        super::super::ipc::Identity::new(2, "0123456789abcdef0123456789abcdef").unwrap(),
    )
    .unwrap();
    let mut actor = Running {
        initial: a,
        initial_presented: false,
        initial_ready: true,
        standing_since: None,
        active,
        candidate: Some(Candidate {
            key: b,
            clock: candidate_clock,
            replacement: Some(Replacement {
                worker: candidate,
                source: Source::Held,
            }),
            ready: true,
            reserve_ready: false,
        }),
        retired: Vec::new(),
        path: Path::Started(Box::new(Started {
            handoff,
            native: None,
            episode: None,
        })),
        group: crate::audio::GroupClient::cpu_held(),
        sink: None,
        started: false,
        pause: Pause::Off,
        stopped: false,
        fault: None,
        clock_at: None,
        cut_deadline: None,
        retirement_requested: Some(b.request),
        cancelling: None,
        last_cancelled: None,
        finish: None,
        active_request: a.request,
        active_clock,
        stall: Stall::default(),
        clock_domain: super::super::clock::Domain::new().unwrap(),
        events: Events {
            sender: events,
            wake: crate::wake::Waker::new().unwrap(),
        },
        sound: SoundHub::default(),
        recovery: Recovery::simulated(Vec::new()),
        rate: RateControl::default(),
    };
    // Move gate senders after the actor so unwinding closes both before its
    // workers' emergency join; test failure cannot detach or deadlock the owners.
    let mut gates = Gates(vec![release_a, release_b]);
    assert!(actor.probe_candidate_clock().unwrap());
    drop(candidate_receiver);
    assert!(!actor.probe_candidate_clock().unwrap());
    assert!(
        matches!(receiver.try_recv().unwrap(), Event::CandidateFailed {request,..} if request==b.request)
    );
    assert!(actor.retirement_requested.is_none());
    assert!(actor.candidate.is_none() && actor.retired.len() == 1);
    let reserve = actor.path.handoff_mut().unwrap().active_mut();
    for ordinal in 0..super::super::RESERVE_FRAMES.div_ceil(BLOCK) as u64 {
        assert!(matches!(
            reserve
                .admit(wlr_video::ScenePcmBlock {
                    epoch: 1,
                    ordinal,
                    first_media_frame: ordinal * BLOCK as u64,
                    samples: vec![0.25; BLOCK * 2]
                })
                .unwrap(),
            Admission::Accepted
        ));
    }
    actor.tick(Instant::now()).unwrap();
    actor.reap_retired().unwrap();
    assert!(
        receiver.try_recv().is_err(),
        "cancellation intent is not a joined ACK"
    );
    assert!(matches!(
        actor
            .path
            .handoff_mut()
            .unwrap()
            .pump(|samples, _| {
                assert!(samples.iter().all(|sample| *sample == 0.25));
                Ok(wlr_audio::SubmitStatus::Accepted)
            })
            .unwrap(),
        Pump::Accepted { .. }
    ));
    gates.0[1].send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        actor.reap_retired().unwrap();
        if let Ok(event) = receiver.try_recv() {
            assert!(
                matches!(event, Event::CandidateCancelled { request, epoch } if request==b.request && epoch==b.epoch)
            );
            break;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(actor.retired.is_empty());
    actor
        .command(Command::CancelPreparation(b.request))
        .unwrap();
    assert!(
        receiver.try_recv().is_err(),
        "known repeated cancel is idempotent without another ACK"
    );
    actor.finish = Some(Finish::Draining);
    assert!(
        actor.command(Command::Pause(true)).is_err(),
        "post-seal pause must cancel generation rather than silently keep draining"
    );
    assert!(
        !actor.paused(),
        "terminal pause error cannot pretend to be a resumable successful pause"
    );
    // Exercise the production publisher without native I/O: clocks go only to
    // the bounded datagram endpoint, never the transactional controller queue.
    let receipt = CutReceipt::parse(&serde_json::json!({"request":1,"generation":7,"output_frame":0,"epoch":1,"origin":0,"ordinal":1}),1).unwrap();
    actor.active_clock.cut(receipt).unwrap();
    let start = Instant::now();
    for index in 0..110 {
        let now = start + SERVICE_BOUND * index;
        actor
            .publish_clock(
                &PlaybackSnapshot {
                    generation: 7,
                    state: PlaybackState::Playing,
                    played: Some(Duration::ZERO),
                    timing_at: Some(now),
                    ..PlaybackSnapshot::default()
                },
                false,
                now,
            )
            .unwrap();
    }
    assert!(
        receiver.try_recv().is_err(),
        "5.5 seconds of clock publications cannot fill the 64-event controller queue"
    );
    let mut additional = 0;
    while actor.active_clock.send(None).unwrap() {
        additional += 1;
        assert!(additional < 10_000);
    }
    let end = End {
        boundary: Boundary {
            generation: 7,
            frame: 480,
        },
        at: super::super::clock::monotonic_ns().unwrap(),
    };
    actor.active_clock.end(end).unwrap();
    let deadline = Instant::now() + MAX_OUTPUT_LEAD;
    actor.finish = Some(Finish::Delivering { deadline });
    actor.deliver_terminal(deadline, Instant::now()).unwrap();
    assert!(
        !actor.stopped && matches!(actor.finish, Some(Finish::Delivering { .. })),
        "WouldBlock must retain the terminal actor"
    );
    active_receiver.set_nonblocking(true).unwrap();
    let mut bytes = [0; super::super::ipc::MAX_PACKET + 1];
    loop {
        match active_receiver.recv(&mut bytes) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("{error}"),
        }
    }
    for attempted in [deadline, deadline + Duration::from_nanos(1)] {
        assert!(
            actor.deliver_terminal(deadline, attempted).is_err(),
            "a writable queue cannot bypass an expired original deadline"
        );
        assert!(!actor.stopped);
        assert_eq!(
            active_receiver.recv(&mut bytes).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    actor.deliver_terminal(deadline, Instant::now()).unwrap();
    assert!(
        actor.stopped,
        "actor may retire after its sticky final snapshot is queued"
    );
    let count = active_receiver.recv(&mut bytes).unwrap();
    let final_snapshot =
        super::super::ipc::Snapshot::parse(&bytes[..count], actor.active_clock.identity()).unwrap();
    assert_eq!(final_snapshot.ended, Some(end));
    // Synthetic accepted cut isolates the actual owner-transfer/error boundary.
    // A held B must remain in actor fields when its receiver closes after probe.
    let c = SourceKey::new(3, 3).unwrap();
    let (candidate, release_c) = Worker::cpu_held(c);
    let (clock, closed_receiver) = Writer::pair(
        super::super::ipc::Identity::new(3, "0123456789abcdef0123456789abcdef").unwrap(),
    )
    .unwrap();
    actor.candidate = Some(Candidate {
        key: c,
        clock,
        replacement: Some(Replacement {
            worker: candidate,
            source: Source::Held,
        }),
        ready: false,
        reserve_ready: false,
    });

    actor.stopped = false;
    drop(closed_receiver);
    let (done, returned) = mpsc::sync_channel(1);
    let watchdog_fired = Arc::new(AtomicBool::new(false));
    let watchdog_flag = Arc::clone(&watchdog_fired);
    // A second test-only release capability bounds even the broken blocking-Drop
    // implementation; normal production owns the cancellation token, not a timer.
    let watchdog_release = release_c.clone();
    gates.0.push(release_c);
    let receipt = CutReceipt::parse(&serde_json::json!({"request":3,"generation":7,"output_frame":480,"epoch":3,"origin":0,"ordinal":2}),3).unwrap();
    let result = thread::scope(|scope| {
        scope.spawn(move || {
            if returned.recv_timeout(Duration::from_secs(1)).is_err() {
                watchdog_flag.store(true, Ordering::Release);
                let _ = watchdog_release.try_send(());
            }
        });
        let result = actor.install_cut(receipt);
        let _ = done.try_send(());
        result
    });
    assert!(result.is_err() && !watchdog_fired.load(Ordering::Acquire));
    assert_eq!(actor.active.key(), c);
    assert_eq!(
        actor.retired.len(),
        1,
        "both producer owners remain anchored before fallible publication"
    );
    actor.fail(result.unwrap_err());
    assert!(actor.stopped);
    gates.0[2].send(()).unwrap();
    gates.0[0].send(()).unwrap();
}

#[test]
fn empty_replacement_preserves_the_playing_reserve_and_acknowledges_after_join() {
    let a = SourceKey::new(1, 1).unwrap();
    let b = SourceKey::new(2, 2).unwrap();
    let gain = Gain::new(1., false).unwrap();
    let mut reserve = Reserve::new(a, gain, RESERVE_CAP_FRAMES).unwrap();
    assert!(matches!(
        reserve
            .admit(wlr_video::ScenePcmBlock {
                epoch: a.epoch.get(),
                ordinal: 0,
                first_media_frame: 0,
                samples: vec![0.25; BLOCK * 2],
            })
            .unwrap(),
        Admission::Accepted
    ));
    let mut handoff = Handoff::new(NonZeroU64::new(7).unwrap(), reserve);
    handoff
        .prepare(Reserve::new(b, gain, RESERVE_CAP_FRAMES).unwrap())
        .unwrap();
    let (events, receiver) = mpsc::sync_channel(64);
    let clock = |key: SourceKey| {
        Writer::pair(
            super::super::ipc::Identity::new(key.request.get(), "0123456789abcdef0123456789abcdef")
                .unwrap(),
        )
        .unwrap()
    };
    let (active_clock, _active_receiver) = clock(a);
    let (candidate_clock, _candidate_receiver) = clock(b);
    let clock_domain = super::super::clock::Domain::new().unwrap();
    let wake = crate::wake::Waker::new().unwrap();
    let (active, release_a) = Worker::cpu_held(a);
    let (replacement, release_b) = Worker::cpu_no_sources(b);
    let mut actor = Running {
        initial: a,
        initial_presented: true,
        initial_ready: true,
        standing_since: None,
        active,
        candidate: Some(Candidate {
            key: b,
            clock: candidate_clock,
            replacement: Some(Replacement {
                worker: replacement,
                source: Source::Held,
            }),
            ready: false,
            reserve_ready: false,
        }),
        retired: Vec::new(),
        path: Path::Started(Box::new(Started {
            handoff,
            native: None,
            episode: None,
        })),
        group: crate::audio::GroupClient::cpu_held(),
        sink: None,
        started: true,
        pause: Pause::Off,
        stopped: false,
        fault: None,
        clock_at: None,
        cut_deadline: None,
        retirement_requested: None,
        cancelling: None,
        last_cancelled: None,
        finish: None,
        active_request: a.request,
        active_clock,
        stall: Stall::default(),
        clock_domain,
        events: Events {
            sender: events,
            wake,
        },
        sound: SoundHub::default(),
        recovery: Recovery::simulated(Vec::new()),
        rate: RateControl::default(),
    };
    // Release the join gates first on unwind.
    let (_release_a, release_b) = (release_a, release_b);
    actor.tick(Instant::now()).unwrap();

    assert!(
        matches!(receiver.try_recv().unwrap(), Event::NoSources(request) if request == b.request)
    );
    assert!(actor.candidate.is_none());
    assert!(!actor.stopped && actor.fault.is_none());
    assert_eq!(actor.active_request, a.request);
    assert_eq!(actor.active.key(), a);
    let handoff = actor.path.handoff().unwrap();
    assert_eq!(handoff.stage(), None);
    assert_eq!(handoff.active().frames(), BLOCK);
    assert_eq!(actor.retired.len(), 1);
    actor.reap_retired().unwrap();
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));

    release_b.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !actor.retired.is_empty() {
        actor.reap_retired().unwrap();
        assert!(Instant::now() < deadline, "empty replacement never joined");
        thread::yield_now();
    }
    assert!(matches!(
        receiver.try_recv().unwrap(),
        Event::CandidateCancelled { request, epoch } if request == b.request && epoch == b.epoch
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
}

#[test]
fn retransmitting_native_observation_keeps_original_timestamp() {
    let domain = super::super::clock::Domain::new().unwrap();
    let at = Instant::now();
    let snapshot = PlaybackSnapshot {
        generation: 7,
        state: PlaybackState::Playing,
        played: Some(Duration::from_secs(1)),
        timing_at: Some(at),
        ..PlaybackSnapshot::default()
    };
    let first = native_observation(&snapshot, 50_000, at, &domain)
        .unwrap()
        .unwrap();
    let repeated = native_observation(&snapshot, 50_000, at + Duration::from_millis(40), &domain)
        .unwrap()
        .unwrap();
    assert_eq!(first, repeated);
    assert_eq!(first.frame, 48_000);
    assert!(
        native_observation(
            &snapshot,
            50_000,
            at + SERVICE_BOUND + Duration::from_nanos(1),
            &domain
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn missing_native_evidence_retries_next_tick_instead_of_spending_a_period() {
    // Replay of the observed failure: one due tick (every 50 ms) lands while
    // native timing evidence is unavailable. Before the fix the actor re-sent
    // the old observation and waited another full period, so the renderer saw
    // a ~100 ms+ old observation. Now only fresh evidence spends the period.
    let start = Instant::now();
    let tick = Duration::from_millis(5);
    let mut last = None;
    let mut fresh_at = Vec::new();
    let mut sends = 0;
    for step in 0..200_u32 {
        let now = start + tick * step;
        // Evidence is missing on exactly the ticks 50..=55 ms and 300..=320 ms.
        let ms = step * 5;
        let fresh = !((50..=55).contains(&ms) || (300..=320).contains(&ms));
        if clock_due(last, now) && clock_sendable(last, now, fresh) {
            last = Some(now);
            sends += 1;
            if fresh {
                fresh_at.push(ms);
            }
        }
    }
    let worst = fresh_at
        .windows(2)
        .map(|pair| pair[1] - pair[0])
        .max()
        .unwrap();
    assert!(
        worst <= 75,
        "fresh publication gap {worst} ms; times {fresh_at:?}"
    );
    assert_eq!(fresh_at[..3], [0, 60, 110], "retry lands on the next tick");
    // Keepalive still flows while evidence is missing for a whole extra period.
    let mut last = Some(start);
    let now = start + 2 * SERVICE_BOUND;
    assert!(clock_due(last, now) && clock_sendable(last, now, false));
    last = Some(start + SERVICE_BOUND);
    assert!(!clock_sendable(last, now, false));
    assert!((19..=21).contains(&sends), "{sends} sends in 1 s");
}

#[test]
fn native_evidence_newer_than_the_tick_is_fresh_not_missing() {
    // Root cause of "native media observation stale": the actor reads `now`
    // before `Playback::snapshot()`, and the native thread may refresh
    // `timing_at` in between. That evidence must publish, not be dropped.
    let domain = super::super::clock::Domain::new().unwrap();
    let now = Instant::now();
    let snapshot = PlaybackSnapshot {
        generation: 7,
        state: PlaybackState::Playing,
        played: Some(Duration::from_secs(1)),
        consumed: Some(Duration::from_secs(1)),
        timing_at: Some(now + Duration::from_micros(300)),
        ..PlaybackSnapshot::default()
    };
    let observation = native_observation(&snapshot, 50_000, now, &domain)
        .unwrap()
        .expect("newer evidence is the freshest observation");
    assert_eq!(observation.frame, 48_000);
    assert_eq!(
        observation.at,
        domain.at(now + Duration::from_micros(300)).unwrap(),
        "native evidence time is preserved, not replaced by the tick time"
    );
    assert_eq!(observed_frame(&snapshot, now).unwrap(), Some(48_000));
    assert!(lead_available(&snapshot, 48_000 + 4_000, now).unwrap());
    assert_eq!(
        evidence_age(now, now + Duration::from_millis(3)),
        Some(Duration::ZERO)
    );
    assert_eq!(evidence_age(now + SERVICE_BOUND, now), Some(SERVICE_BOUND));
    assert_eq!(
        evidence_age(now + SERVICE_BOUND + Duration::from_nanos(1), now),
        None
    );
}

#[test]
fn underrun_lead_counts_only_the_application_queue() {
    let now = Instant::now();
    // Last reply at 100 ms, 200 ms accepted, 20 ms still queued in the
    // application: the server is empty, so 180 ms were consumed.
    let underrun = PlaybackSnapshot {
        state: PlaybackState::Underrun,
        consumed: Some(Duration::from_millis(100)),
        timing_at: Some(now),
        queued_frames: 960,
        ..PlaybackSnapshot::default()
    };
    assert!(lead_available(&underrun, 9_600, now).unwrap());
    // The application queue alone is still bounded by the lead.
    let queued = PlaybackSnapshot {
        queued_frames: START_FRAMES as usize,
        ..underrun.clone()
    };
    assert!(!lead_available(&queued, 9_600, now).unwrap());
    // Before any timing evidence the refill is still granted.
    let blind = PlaybackSnapshot {
        consumed: None,
        timing_at: None,
        ..underrun.clone()
    };
    assert!(lead_available(&blind, 4_800, now).unwrap());
    // Paused is not an underrun: the lead counts from what the server
    // took (100 ms = 4800 frames), so one whole lead past it grants nothing.
    let paused = PlaybackSnapshot {
        state: PlaybackState::Ready,
        ..underrun
    };
    assert!(lead_available(&paused, 4_800 + START_FRAMES - BLOCK as u64, now).unwrap());
    assert!(!lead_available(&paused, 4_800 + START_FRAMES, now).unwrap());
}

/// A hold is measured, never a fault by itself (decision `audio/stall-degradation-wallclock`): the actor
/// degrades once it reaches `DEGRADE_AFTER`; a resume starts a new episode.
#[test]
fn underrun_hold_is_measured_and_resets_on_resume() {
    let start = Instant::now();
    let snapshot = |state| PlaybackSnapshot {
        state,
        ..PlaybackSnapshot::default()
    };
    let mut stall = Stall::default();
    assert_eq!(
        stall.observe(&snapshot(PlaybackState::Playing), start),
        None
    );
    assert_eq!(
        stall.observe(&snapshot(PlaybackState::Underrun), start),
        Some(Duration::ZERO)
    );
    let late = start + DEGRADE_AFTER - Duration::from_millis(1);
    assert!(
        stall
            .observe(&snapshot(PlaybackState::Underrun), late)
            .unwrap()
            < DEGRADE_AFTER
    );
    // Resume ends the episode; a new one is measured from its own start.
    let resumed = start + DEGRADE_AFTER;
    assert_eq!(
        stall.observe(&snapshot(PlaybackState::Playing), resumed),
        None
    );
    assert_eq!(
        stall.observe(&snapshot(PlaybackState::Underrun), resumed),
        Some(Duration::ZERO)
    );
    assert_eq!(
        stall.observe(
            &snapshot(PlaybackState::Underrun),
            resumed + Duration::from_secs(5)
        ),
        Some(Duration::from_secs(5)),
        "a long hold is reported, the caller decides"
    );
    assert_eq!(stall.episodes, 2);
    stall.reset();
    assert_eq!(
        stall.observe(
            &snapshot(PlaybackState::Underrun),
            resumed + Duration::from_secs(6)
        ),
        Some(Duration::ZERO),
        "a new native stream starts without a hold"
    );
}

/// Decision `audio/headroom-from-written-before-timing`: a running stream before its first timing reply is fed
/// against what it has written, exactly one lead of application queue deep.
#[test]
fn running_stream_without_timing_counts_the_lead_from_written_frames() {
    let now = Instant::now();
    let blind = |queued: u64| PlaybackSnapshot {
        state: PlaybackState::Playing,
        consumed: None,
        timing_at: None,
        queued_frames: queued as usize,
        ..PlaybackSnapshot::default()
    };
    let block = BLOCK as u64;
    assert!(lead_available(&blind(0), 96_000, now).unwrap());
    assert!(lead_available(&blind(START_FRAMES - block), 96_000, now).unwrap());
    assert!(!lead_available(&blind(START_FRAMES), 96_000, now).unwrap());
}

#[test]
fn stop_wakes_an_actor_blocked_on_commands() {
    let bound = Duration::from_millis(100);
    let (output, _events, commands) = Output::cpu_channel();
    let (ready, waiting) = mpsc::sync_channel(0);
    let (received, done) = mpsc::channel();
    let actor = thread::spawn(move || {
        ready.send(()).unwrap();
        let _ = received.send(commands.recv());
    });
    waiting.recv().unwrap();
    output.stop();
    let command = done.recv_timeout(bound);
    drop(output);
    actor.join().unwrap();
    assert!(matches!(
        command.expect("stop wakes the command receiver"),
        Ok(Command::Stop)
    ));

    let (output, _events, commands) = Output::cpu_channel();
    for _ in 0..8 {
        assert!(output.command(Command::SetMuted(true)).is_ok());
    }
    let (stopped, done) = mpsc::channel();
    let stopper = thread::spawn(move || {
        output.stop();
        let _ = stopped.send(output.cancelled.load(Ordering::Acquire));
    });
    let cancelled = done.recv_timeout(bound);
    drop(commands);
    stopper.join().unwrap();
    assert!(cancelled.expect("stop returns even while the command queue is full"));
}

fn output_that_retires_at_stop() -> Output {
    let (mut output, _events, _commands) = Output::cpu_channel();
    let cancelled = Arc::clone(&output.cancelled);
    output.join = Some(thread::spawn(move || {
        while !cancelled.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        Retirement {
            operational_fault: None,
            layers: None,
        }
    }));
    output
}

/// Dropping the handle waits for an actor that ends at stop, and gives up on
/// one that does not (held in quarantine or a native call) after
/// `DROP_JOIN_BOUND` instead of hanging the dropping thread.
#[test]
fn dropping_an_output_waits_for_its_actor_only_within_the_bound() {
    let bound = Output::DROP_JOIN_BOUND;
    let output = output_that_retires_at_stop();
    let started = Instant::now();
    drop(output);
    assert!(
        started.elapsed() < bound / 2,
        "an actor that ends at stop is joined at once: {:?}",
        started.elapsed()
    );

    let (output, release) = Output::cpu_stuck_actor();
    let (dropped, done) = mpsc::channel();
    let started = Instant::now();
    thread::spawn(move || {
        drop(output);
        let _ = dropped.send(started.elapsed());
    });
    let waited = done.recv_timeout(bound + Duration::from_secs(3));
    drop(release);
    let waited = waited.expect("dropping the handle of a stuck actor returns");
    assert!(
        waited >= bound && waited < bound + Duration::from_secs(1),
        "{waited:?}"
    );
}

#[test]
fn releasing_three_stuck_outputs_uses_one_deadline_even_including_drop() {
    let [
        (first, release_first),
        (second, release_second),
        (third, release_third),
    ] = std::array::from_fn(|_| Output::cpu_stuck_actor());
    let mut outputs = [first, second, third];
    let bound = Output::DROP_JOIN_BOUND;
    let started = Instant::now();
    let detached = Output::release_all(&mut outputs, bound);
    assert!(
        outputs
            .iter()
            .all(|output| { output.cancelled.load(Ordering::Acquire) && output.join.is_none() })
    );
    // Keep the actors blocked until dropping their former owners has returned.
    drop(outputs);
    let elapsed = started.elapsed();
    drop([release_first, release_second, release_third]);
    assert_eq!(detached, 3);
    assert!(
        elapsed >= bound && elapsed < bound + Duration::from_secs(1),
        "{elapsed:?}"
    );
}

#[test]
fn releasing_outputs_cancels_all_actors_before_waiting_for_the_stuck_one() {
    let (stuck, release) = Output::cpu_stuck_actor();
    let mut outputs = [
        stuck,
        output_that_retires_at_stop(),
        output_that_retires_at_stop(),
    ];
    let bound = Output::DROP_JOIN_BOUND;
    let started = Instant::now();
    let detached = Output::release_all(&mut outputs, bound);
    drop(outputs);
    let elapsed = started.elapsed();
    drop(release);
    assert_eq!(detached, 1);
    assert!(elapsed < bound + Duration::from_secs(1), "{elapsed:?}");
}
