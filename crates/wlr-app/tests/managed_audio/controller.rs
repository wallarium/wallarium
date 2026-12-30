//! CPU transport/lifecycle controls. Audio and Wayland receipts are deliberately
//! synthetic; only the existing owned CPU child exit is an actual process barrier.
use super::*;
use crate::manager_runtime::group_runtime::{Launch, transitions::seam};
#[cfg(target_os = "linux")]
use crate::manager_runtime::tests::await_exit;
use crate::manager_runtime::tests::{Fixture, dispatch_request};

#[test]
fn controller_audio_classifies_selected_preset_with_the_same_explicit_local_allowlist() {
    let mut fixture = Fixture::new();
    let mut assignment = fixture.assignment("Preset");
    let base = assignment.project.clone();
    fs::write(
        base.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    let selected = fixture.root.join("preset");
    fs::create_dir(&selected).unwrap();
    fs::write(
        selected.join("project.json"),
        br#"{"dependency":"base","preset":{}}"#,
    )
    .unwrap();
    assignment.project = selected;
    assignment.dependencies.insert("base".into(), base);
    fixture.server.set_test_volume(&assignment, 100, false);
    let receiver = fixture
        .server
        .prepare_controller_audio(
            &assignment,
            Ticket {
                request: 9,
                connection: 0,
            },
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
    assert!(
        receiver.is_none() && fixture.server.audio.is_empty(),
        "Web preset must not create a managed Scene audio actor"
    );
    assignment.dependencies.clear();
    assert!(
        fixture
            .server
            .prepare_controller_audio(
                &assignment,
                Ticket {
                    request: 10,
                    connection: 0
                },
                "0123456789abcdef0123456789abcdef"
            )
            .is_err()
    );
}

#[test]
fn five_second_stalled_api_client_cannot_starve_direct_renderer_clock() {
    use crate::managed_audio::ipc::{Identity, Observation, Writer};
    use wlr_control::protocol::Request;

    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let revision = fixture.server.revision;
    let (stalled_request, _silent_client) = UnixStream::pair().unwrap();
    let (wire, _controller_peer) = UnixStream::pair().unwrap();
    let (control, control_thread) = WorkerControl::connect(
        wire,
        Ticket {
            request: 9,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control.set_controller_audio(true);
    control.prepared(1, 1, 4).unwrap();
    let identity = Identity::new(9, "0123456789abcdef0123456789abcdef").unwrap();
    let (mut writer, socket) = Writer::pair(identity).unwrap();
    let reader =
        crate::manager::audio_clock_reader::Reader::spawn(socket, identity, control.clone())
            .unwrap();
    let cut = audio::CutReceipt::parse(
        &json!({"request":9,"generation":7,"output_frame":0,"epoch":9,"origin":0,"ordinal":1}),
        9,
    )
    .unwrap();
    writer.cut(cut).unwrap();
    let (entered, entry) = mpsc::sync_channel(1);
    let mut samples = Vec::new();
    let (before, after, accept_timed_out) = thread::scope(|scope| {
        let request = scope.spawn(|| {
            let before = Instant::now();
            entered.try_send(before).unwrap();
            let result = dispatch_request(
                &mut fixture.server,
                &stalled_request,
                Request::Stop { outputs: None },
            );
            let error = result.expect_err("silent peer never accepts");
            let code = crate::manager_runtime::control::error_code(&error, false);
            (
                before,
                Instant::now(),
                code == wlr_control::protocol::ErrorCode::NotAccepted,
            )
        });
        let start = entry.recv_timeout(Duration::from_secs(1)).unwrap();
        while start.elapsed() < Duration::from_millis(5300) {
            let now = crate::managed_audio::clock::monotonic_ns().unwrap();
            let frame = u64::try_from(start.elapsed().as_nanos() * 48_000 / 1_000_000_000).unwrap();
            writer
                .send(Some(Observation {
                    generation: 7,
                    frame,
                    accepted: frame + 4800,
                    at: now,
                    running: true,
                    detached: false,
                    mapping: None,
                }))
                .unwrap();
            thread::sleep(Duration::from_millis(20));
            samples.push((Instant::now(), control.controller_media_time().ok()));
        }
        request.join().unwrap()
    });
    let clock_joined = reader.finish();
    let notification = control.finish(&Ok(()));
    let wire_joined = control_thread.join().unwrap();
    clock_joined.unwrap();
    notification.unwrap();
    wire_joined.unwrap();
    let duration = after.duration_since(before);
    // The versioned offer waits five seconds for the silent peer to accept.
    assert!(accept_timed_out && duration >= Duration::from_secs(5));
    assert_eq!(
        fixture.server.revision, revision,
        "silent peer never accepts"
    );
    // From the first observation the reader accepted. A clock without new ones
    // holds its position and is then lost, so one that ran for at least half of
    // the stall was served during it, however few samples a busy machine took.
    let positions: Vec<_> = samples
        .iter()
        .filter(|(at, _)| (before..=after).contains(at))
        .map(|(_, position)| *position)
        .skip_while(|position| position.is_none_or(|position| position.is_zero()))
        .collect();
    let positions: Option<Vec<_>> = positions.into_iter().collect();
    let positions = positions.expect("the clock is not lost during the offer stall");
    let (Some(first), Some(last)) = (positions.first(), positions.last()) else {
        panic!("no clock sample during the offer stall");
    };
    assert!(
        *last - *first >= duration / 2,
        "the clock ran from {first:?} to {last:?} in {duration:?}"
    );
    assert!(
        !control.stop_token().is_stopped(),
        "stalled API cannot stop A renderer"
    );
}

#[test]
fn joined_fault_after_silent_eos_releases_slot_and_requires_recovery() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut output, _events, _commands) = audio::Output::cpu_channel();
    output.cpu_retirement(Some("late terminal delivery failure".into()));
    let mut completed = slot(output, &assignment, 9);
    completed.phase = Phase::Live;
    completed.finishing = true;
    completed.eos_finished = true;
    let server = &mut fixture.server;
    server.audio.insert("A".into(), completed);
    let deadline = Instant::now() + Duration::from_secs(1);
    while server.audio.contains_key("A") && Instant::now() < deadline {
        server
            .poll_controller_audio()
            .expect("joined audio fault stays local to A");
        thread::yield_now();
    }
    assert!(
        !server.audio.contains_key("A"),
        "the joined audio actor still owns A's slot"
    );
    let failure = server
        .recovery_requirement("A")
        .cloned()
        .expect("EOS followed by a joined fault still requires recovery");
    assert!(
        failure
            .message
            .as_deref()
            .is_some_and(|message| message.contains("late terminal delivery failure")),
        "A's recovery record lost the actor fault: {failure:?}"
    );
    server
        .poll_controller_audio()
        .expect("poll succeeds again after the failed actor is released");
    assert!(!server.audio.contains_key("A"), "poll recreated A's slot");
    assert_eq!(
        server.recovery_requirement("A"),
        Some(&failure),
        "poll changed A's recovery record"
    );
}

fn binding() -> wlr_platform::VisualBinding {
    wlr_platform::VisualBinding {
        connection_generation: 3,
        surface_generation: 4,
        geometry_revision: 5,
        size: wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 640,
                height: 480,
            },
            css_size: [640, 480],
            scale120: 120,
        },
    }
}

fn slot(output: audio::Output, assignment: &Assignment, request: u64) -> Slot {
    Slot {
        output,
        paths: SourcePaths::with_project(
            crate::audio::canonical_project(&assignment.project).unwrap(),
            assignment.assets.as_deref(),
        ),
        prepared_paths: None,
        // The fixture wallpapers play at full volume.
        active_audible: true,
        prepared_audible: None,
        sink: None,
        actor_epoch: 100,
        active_request: 100,
        request,
        phase: Phase::Preparing,
        ready: false,
        reserve_ready: false,
        cut: None,
        initial_presented: true,
        withdrawal: None,
        critical_deadline: None,
        pending: VecDeque::new(),
        buffered_events: VecDeque::new(),
        failure: None,
        no_sources: false,
        silent_candidate: false,
        desktop_paused: false,
        desktop_muted: false,
        sent_desktop_muted: false,
        finishing: false,
        eos_finished: false,
        final_audio: None,
        health: None,
        rate: wlr_audio::tempo::RATE_ONE,
        active_rate: wlr_audio::tempo::RATE_ONE,
        cut_rate: None,
        applied_rate: Some(wlr_audio::tempo::RATE_ONE),
        generation_handoff: false,
        handover_old_visual: None,
        handover_tried: BTreeSet::new(),
        handover_pending: false,
    }
}

/// Decision `groups/status-audio-health-field`: `AudioHealth` reports change status only; a report of
/// another request is ignored, `Recovered` clears the degradation.
#[test]
fn audio_health_reports_only_mark_the_slot_degraded_and_recovered() {
    let fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let (output, _events, _commands) = audio::Output::cpu_channel();
    let mut slot = slot(output, &assignment, 100);
    let now = Instant::now();
    let request = nonzero(100).unwrap();
    slot.observe_health(
        nonzero(7).unwrap(),
        audio::AudioHealth::Degraded {
            reason: audio::DegradeReason::Starved,
            since_ms: 10,
            attempt: 1,
        },
        now,
    );
    assert!(
        slot.degraded().is_none(),
        "another request is not this slot's"
    );
    slot.observe_health(
        request,
        audio::AudioHealth::Degraded {
            reason: audio::DegradeReason::BackendUnavailable,
            since_ms: 1500,
            attempt: 2,
        },
        now,
    );
    let degraded = slot.degraded().expect("degraded").clone();
    assert_eq!(degraded.reason, "backend-unavailable");
    assert_eq!(degraded.attempts, 2);
    assert_eq!(
        now.duration_since(degraded.since),
        Duration::from_millis(1500)
    );
    assert_eq!(slot.phase, Phase::Preparing, "the transaction is untouched");
    slot.observe_health(
        request,
        audio::AudioHealth::Recovered {
            degraded_ms: 1600,
            attempts: 2,
        },
        now,
    );
    assert!(slot.degraded().is_none());
    // The actor's event carries the report the controller applies.
    let event = audio::Event::AudioHealth {
        request,
        health: audio::AudioHealth::Degraded {
            reason: audio::DegradeReason::SuspendGap,
            since_ms: 0,
            attempt: 1,
        },
    };
    let audio::Event::AudioHealth { request, health } = event else {
        unreachable!("constructed above");
    };
    slot.observe_health(request, health, now);
    assert_eq!(slot.degraded().unwrap().reason, "suspend-gap");
    assert_eq!(
        degrade_reason(audio::DegradeReason::DecoderFailed),
        "decoder-failed"
    );
}

#[test]
fn replacement_requires_join_exact_withdrawal_fresh_submit_cut_and_actual_old_exit_before_commit() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.server.set_test_volume(&assignment, 100, false);
    fixture.install(vec![assignment.clone()]);
    let (mut old, mut old_peer) = fixture.cpu_worker("A");
    old.ticket.request = 100;
    old.audio_hosted = true;
    old.visual = crate::manager_runtime::VisualRecord::reported(binding(), true);
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("A");
    let now = Instant::now();
    let first = fixture.server.state.begin(assignment.clone(), now).unwrap();
    let ticket = fixture
        .server
        .state
        .observed_connection(
            "A",
            first.request,
            1,
            Some(now + crate::manager::worker_prepare_limit(None)),
        )
        .unwrap();
    fixture
        .server
        .state
        .ready(
            "A",
            RenderReceipt {
                ticket,
                width: 1,
                height: 1,
                rgba_bytes: 4,
            },
            now,
        )
        .unwrap();
    candidate.ticket = ticket;
    candidate.audio_hosted = true;
    candidate.stage = Stage::Prepared;
    let (output, events, commands) = audio::Output::cpu_channel();
    fixture
        .server
        .audio
        .insert("A".into(), slot(output, &assignment, ticket.request));
    fixture.server.active.insert("A".into(), old);
    fixture.server.candidates.insert("A".into(), candidate);
    let request = nonzero(ticket.request).unwrap();

    events.send(AudioEvent::CandidateReady(request)).unwrap();
    events.send(AudioEvent::ReserveReady(request)).unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert!(
        matches!(commands.try_recv().unwrap(), AudioCommand::RetireProducer(value) if value == request)
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::RetiringProducer);
    assert!(fixture.server.active["A"].exit.is_none());
    assert_eq!(fixture.server.candidates["A"].stage, Stage::AudioHandoff);

    events
        .send(AudioEvent::ProducerJoined {
            request,
            epoch: nonzero(100).unwrap(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert!(matches!(
        commands.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let native_request = receive(&mut old_peer, 4096).unwrap();
    assert_eq!(native_request["command"], "withdraw-visual");
    let withdrawal = crate::manager_visual::request(&native_request["withdrawal"]).unwrap();
    assert_eq!(withdrawal.expected, binding());
    assert_eq!(withdrawal.sequence, ticket.request);
    assert_eq!(fixture.server.audio["A"].phase, Phase::Withdrawing);

    send(
        &mut old_peer,
        &json!({"event":"visual-withdrawn","request":100,"sequence":1,
        "receipt":crate::manager_visual::receipt_value(wlr_platform::VisualWithdrawalReceipt {
            request: withdrawal, binding: binding() })}),
    )
    .unwrap();
    fixture.server.poll().unwrap();
    assert!(
        matches!(commands.try_recv().unwrap(), AudioCommand::VisualWithdrawn(value) if value == request)
    );
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "activate"
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::Fresh);

    send(&mut candidate_peer, &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0})).unwrap();
    fixture.server.poll().unwrap();
    assert!(
        matches!(commands.try_recv().unwrap(), AudioCommand::VisualWindow { request: value, .. } if value == request)
    );
    assert!(
        matches!(commands.try_recv().unwrap(), AudioCommand::FreshSubmit(value) if value == request)
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::AwaitCut);
    assert_eq!(
        fixture.server.active["A"].stage,
        Stage::Active,
        "old process is retained through the accepted cut"
    );

    let cut = audio::CutReceipt::parse(
        &json!({"request":ticket.request,"generation":1,"output_frame":97440,
        "epoch":ticket.request,"origin":0,"ordinal":204}),
        ticket.request,
    )
    .unwrap();
    events.send(AudioEvent::Cut(cut)).unwrap();
    fixture.server.poll().unwrap();
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "audio-cut"
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::RetiringOld);
    assert!(
        fixture.server.state.outputs["A"].pending.is_some(),
        "cut is not durable commit"
    );

    send(
        &mut old_peer,
        &json!({"event":"retired","request":100,"clean":true,"ok":true}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.server.candidates["A"].stage != Stage::Confirming {
        fixture.server.poll().unwrap();
        assert!(
            Instant::now() < deadline,
            "actual owned child did not exit/join"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !fixture.server.active.contains_key("A"),
        "actual old Child barrier consumed"
    );
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "confirm-active"
    );
    assert!(fixture.server.state.outputs["A"].pending.is_some());
    send(&mut candidate_peer, &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1})).unwrap();
    fixture.server.poll().unwrap();
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "permit-audio"
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::Live);
    assert!(fixture.server.state.outputs["A"].pending.is_none());
    assert_eq!(fixture.server.active["A"].stage, Stage::Active);
}

/// Output A launches a wallpaper with a sound of its own: its worker, still
/// preparing its first frame, and the actor, whose source is not ready.
struct Launching {
    fixture: Fixture,
    ticket: Ticket,
    peer: UnixStream,
    events: std::sync::mpsc::SyncSender<AudioEvent>,
    commands: std::sync::mpsc::Receiver<AudioCommand>,
}

impl Launching {
    fn new() -> Self {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.server.set_test_volume(&assignment, 100, false);
        fixture.install(vec![assignment.clone()]);
        let (mut worker, peer) = fixture.cpu_worker("A");
        let now = Instant::now();
        let server = &mut fixture.server;
        let first = server.state.begin(assignment.clone(), now).unwrap();
        let limit = crate::manager::worker_prepare_limit(None);
        let ticket = server
            .state
            .observed_connection("A", first.request, 1, Some(now + limit))
            .unwrap();
        worker.ticket = ticket;
        worker.audio_hosted = true;
        worker.launched.sound = server.wallpaper_audio_for(&assignment);
        worker.stage = Stage::Preparing;
        server.enabled.insert("A".into());
        server.candidates.insert("A".into(), worker);
        let (output, events, commands) = audio::Output::cpu_channel();
        let mut starting = slot(output, &assignment, ticket.request);
        starting.actor_epoch = ticket.request;
        starting.active_request = ticket.request;
        starting.phase = Phase::Initial;
        starting.initial_presented = false;
        server.audio.insert("A".into(), starting);
        Self {
            fixture,
            ticket,
            peer,
            events,
            commands,
        }
    }

    /// The worker reports `event` of this launch.
    fn reports(&mut self, mut event: Value) {
        event["request"] = json!(self.ticket.request);
        event["sequence"] = json!(1);
        send(&mut self.peer, &event).unwrap();
        self.fixture.server.poll().unwrap();
    }

    fn prepared(&mut self) {
        self.reports(json!({"event":"prepared","width":1,"height":1,"rgba_bytes":4}));
    }

    fn confirmed(&mut self) {
        self.reports(json!({"event":"first-present-submitted","confirmation":0}));
        self.reports(json!({"event":"first-present-submitted","confirmation":1}));
    }

    fn next_command(&mut self) -> Value {
        receive(&mut self.peer, 4096).unwrap()["command"].take()
    }

    /// The change is committed, and its picture runs without sound.
    fn assert_shows_without_sound(&self) {
        let server = &self.fixture.server;
        let worker = &server.active["A"];
        assert_eq!(worker.stage, Stage::Active);
        assert!(!worker.audio_hosted && worker.audio_detached.is_some());
        let output = &server.state.outputs["A"];
        assert!(output.pending.is_none() && server.launch_stop("A").is_none());
        assert_eq!(
            server.output_sound_status("A").expect("sound status").state,
            wlr_control::protocol::AudioState::Disabled
        );
    }
}

/// The picture of a wallpaper never waits for the sound that starts with it:
/// it activates, shows and commits while the source still prepares, and the
/// sound starts only once the picture is confirmed.
#[test]
fn a_picture_shows_and_commits_while_its_own_sound_still_prepares() {
    let mut launching = Launching::new();
    launching.prepared();
    assert_eq!(launching.next_command(), "activate");
    launching.reports(json!({"event":"first-present-submitted","confirmation":0}));
    assert_eq!(launching.next_command(), "confirm-active");
    assert!(
        drained(&launching.commands).is_empty(),
        "no sound before the confirmed picture"
    );
    launching.reports(json!({"event":"first-present-submitted","confirmation":1}));
    assert_eq!(launching.next_command(), "permit-audio");
    let request = launching.ticket.request;
    assert_eq!(
        drained(&launching.commands),
        [format!("initial-presented:{request}")]
    );
    let server = &launching.fixture.server;
    assert_eq!(server.active["A"].stage, Stage::Active);
    assert!(server.state.outputs["A"].pending.is_none(), "committed");
    assert_eq!(server.audio["A"].phase, Phase::Initial);

    // The desktop pauses the output meanwhile: the starting actor hears it.
    let server = &mut launching.fixture.server;
    server.set_desktop_controller_audio("A", true).unwrap();
    assert_eq!(drained(&launching.commands), ["pause:true"]);

    let cut = audio::CutReceipt::parse(
        &json!({"request":request,"generation":1,"output_frame":0,
            "epoch":request,"origin":0,"ordinal":1}),
        request,
    )
    .unwrap();
    launching.events.send(AudioEvent::Cut(cut)).unwrap();
    launching.fixture.server.poll().unwrap();
    assert_eq!(launching.next_command(), "audio-cut");
    assert_eq!(launching.fixture.server.audio["A"].phase, Phase::Live);
}

/// A wallpaper without sound whose actor found that out only after it had let
/// the picture go on: no failed sound in the status, the slot just goes.
#[test]
fn a_late_empty_recipe_is_no_sound_failure() {
    let mut launching = Launching::new();
    launching.prepared();
    launching.confirmed();
    let request = nonzero(launching.ticket.request).unwrap();
    let cut = audio::CutReceipt::parse(
        &json!({"request":request,"generation":1,"output_frame":0,
            "epoch":request,"origin":0,"ordinal":1}),
        request.get(),
    )
    .unwrap();
    let health = audio::AudioHealth::Degraded {
        reason: audio::DegradeReason::Starved,
        since_ms: 0,
        attempt: 1,
    };
    for event in [
        AudioEvent::Cut(cut),
        AudioEvent::AudioHealth { request, health },
    ] {
        launching.events.send(event).unwrap();
    }
    launching.fixture.server.poll().unwrap();
    let server = &launching.fixture.server;
    let status = server.output_sound_status("A").expect("sound status");
    assert_eq!(status.state, wlr_control::protocol::AudioState::Degraded);

    launching
        .events
        .send(AudioEvent::NoSources(request))
        .unwrap();
    let server = &mut launching.fixture.server;
    server.audio.get_mut("A").unwrap().test_actor_retired();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.audio.contains_key("A") {
        server.poll().unwrap();
        assert!(Instant::now() < deadline, "the empty slot stays");
        thread::sleep(Duration::from_millis(1));
    }
    let worker = &server.active["A"];
    assert_eq!(worker.stage, Stage::Active);
    assert!(!worker.audio_hosted && worker.audio_detached.is_none());
    assert!(server.output_sound_status("A").is_none());
    assert!(server.recovery_requirement("A").is_none());
}

/// A sound that fails while it starts leaves the picture alone, whenever in
/// the launch it fails.
#[test]
fn a_sound_failing_as_it_starts_never_stops_its_picture() {
    let fault = || AudioEvent::Fault("CPU audio producer: broken track".into());
    // Before the picture is prepared.
    let mut launching = Launching::new();
    launching.events.send(fault()).unwrap();
    launching.fixture.server.poll().unwrap();
    assert_eq!(launching.next_command(), "audio-detach");
    launching.prepared();
    launching.confirmed();
    launching.assert_shows_without_sound();

    // Between its first and its confirmed frame.
    let mut launching = Launching::new();
    launching.prepared();
    launching.reports(json!({"event":"first-present-submitted","confirmation":0}));
    launching.events.send(fault()).unwrap();
    launching.fixture.server.poll().unwrap();
    launching.reports(json!({"event":"first-present-submitted","confirmation":1}));
    launching.assert_shows_without_sound();

    // The actor is gone when the confirmed picture starts it.
    let mut launching = Launching::new();
    launching.prepared();
    launching.reports(json!({"event":"first-present-submitted","confirmation":0}));
    drop(std::mem::replace(
        &mut launching.commands,
        std::sync::mpsc::channel().1,
    ));
    launching.reports(json!({"event":"first-present-submitted","confirmation":1}));
    launching.assert_shows_without_sound();

    // After the commit, while the source still prepares.
    let mut launching = Launching::new();
    launching.prepared();
    launching.confirmed();
    launching.events.send(fault()).unwrap();
    launching.fixture.server.poll().unwrap();
    launching.assert_shows_without_sound();
}

/// The sound of an independent output's candidate fails before the retirement
/// boundary. The common refusal path runs immediately: the previous assignment is
/// saved again and the output ends with one `failed`. Before, only the
/// candidate stopped; the rollback and the event waited for the worker's
/// own error, which a closed generation (`advance` returns early) never
/// reports.
#[test]
fn an_independent_sound_candidate_failure_rolls_the_change_back_at_once() {
    use wlr_control::protocol::{Event, RejectedCode, TransactionPhase};
    let mut fixture = Fixture::new();
    let old = fixture.assignment("A");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("A".into());
    // The previous wallpaper shows: the rollback keeps it.
    let (shown, peer) = fixture.cpu_worker("A");
    std::mem::forget(peer);
    fixture.server.active.insert("A".into(), shown);
    let mut next = fixture.assignment("A-next");
    next.output = "A".into();
    let server = &mut fixture.server;
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    server.desired.insert("A".into(), next);
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &["A".to_owned()].into());
    server.owe_transactions(&["A".to_owned()].into());
    let accepted = server.revision;
    let (output, events, _commands) = audio::Output::cpu_channel();
    server.audio.insert("A".into(), slot(output, &old, 9));
    events
        .send(AudioEvent::CandidateFailed {
            request: nonzero(9).unwrap(),
            reason: "controlled B decode failure".into(),
        })
        .unwrap();
    server.poll_controller_audio().unwrap();
    assert_eq!(server.desired["A"], old, "the previous assignment is back");
    assert!(server.revision > accepted);
    let failed: Vec<_> = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    code: Some(RejectedCode::ActivationFailed),
                    ..
                } if output == "A"
            )
        })
        .collect();
    assert_eq!(failed.len(), 1, "{:?}", server.events);
}

/// The sound of a wallpaper breaks as it hands over. It stops that wallpaper, and
/// none that was chosen since.
#[test]
fn a_broken_sound_stops_only_the_wallpaper_it_played_for() {
    for chosen_since in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        let server = &mut fixture.server;
        server.enabled.insert("A".into());
        let ticket = Ticket {
            request: 9,
            connection: 9,
        };
        server.recovery.test_hold_unfenced_generation("A", ticket);
        server.begin_tries(9, &["A".to_owned()]);
        if chosen_since {
            let wanted = crate::manager_runtime::topology_refusals::refusal_key(&assignment);
            server.attempts_of("A").unwrap().choose(wanted);
        }
        let (output, _events, _commands) = audio::Output::cpu_channel();
        let mut slot = slot(output, &assignment, 9);
        slot.phase = Phase::AwaitCut;
        let fault = anyhow::anyhow!("the cut came too late");
        server.fail_audio_slot("A", &mut slot, &fault).unwrap();
        assert_eq!(server.launch_stop("A").is_none(), chosen_since);
        let told = server.state.outputs["A"].last_failure.as_ref();
        assert_eq!(
            told.unwrap().code,
            wlr_control::protocol::ProblemCode::AudioFailed
        );
    }
}

/// Review K3 NB3: the rollback after a sound candidate failure cannot be
/// saved. The sound still moves to cancelling its candidate and the change
/// ends with its one `failed`; the failure is not the slot's, so the old
/// wallpaper is not stopped and the output needs no recovery.
#[test]
fn an_unsaved_rollback_after_a_sound_failure_keeps_the_old_wallpaper() {
    use wlr_control::protocol::{Event, TransactionPhase};
    let mut fixture = Fixture::new();
    let old = fixture.assignment("A");
    fixture.install(vec![old.clone()]);
    fixture.server.enabled.insert("A".into());
    let (shown, peer) = fixture.cpu_worker("A");
    std::mem::forget(peer);
    fixture.server.active.insert("A".into(), shown);
    let mut next = fixture.assignment("A-next");
    next.output = "A".into();
    let server = &mut fixture.server;
    let previous = server.desired_edit();
    let enabled = server.enabled.clone();
    server.desired.insert("A".into(), next);
    server.persist(None, true).unwrap();
    server.arm_rejections(&previous, &enabled, &["A".to_owned()].into());
    server.owe_transactions(&["A".to_owned()].into());
    let (output, events, _commands) = audio::Output::cpu_channel();
    server.audio.insert("A".into(), slot(output, &old, 9));
    events
        .send(AudioEvent::CandidateFailed {
            request: nonzero(9).unwrap(),
            reason: "controlled B decode failure".into(),
        })
        .unwrap();
    // The rollback cannot be saved.
    server.uncertain = true;
    server
        .poll_controller_audio()
        .expect("not the slot's failure");
    assert_eq!(server.audio["A"].phase, Phase::Cancelling);
    assert!(server.recovery_requirement("A").is_none());
    assert!(
        server.active["A"].stage != Stage::Retiring,
        "the old wallpaper is not stopped"
    );
    let failed = server
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Failed,
                    ..
                } if output == "A"
            )
        })
        .count();
    assert_eq!(failed, 1);
}

#[test]
fn reversible_candidate_failure_preserves_a_and_expired_visual_window_requires_recovery() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (output, events, commands) = audio::Output::cpu_channel();
    fixture
        .server
        .audio
        .insert("A".into(), slot(output, &assignment, 9));
    events
        .send(AudioEvent::CandidateFailed {
            request: nonzero(9).unwrap(),
            reason: "controlled B decode failure".into(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio["A"].phase, Phase::Cancelling);
    assert_eq!(fixture.server.audio["A"].request, 9);
    events
        .send(AudioEvent::CandidateReady(nonzero(9).unwrap()))
        .unwrap();
    events
        .send(AudioEvent::ReserveReady(nonzero(9).unwrap()))
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio["A"].phase, Phase::Cancelling);
    let next = assignment.clone();
    fixture.server.set_test_volume(&next, 100, false);
    assert!(
        fixture
            .server
            .prepare_controller_audio(
                &next,
                Ticket {
                    request: 10,
                    connection: 0
                },
                "0123456789abcdef0123456789abcdef",
            )
            .is_err(),
        "new producer remains blocked while cancelled B cleanup is unconfirmed"
    );
    events
        .send(AudioEvent::CandidateCancelled {
            request: nonzero(9).unwrap(),
            epoch: nonzero(9).unwrap(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio["A"].phase, Phase::Live);
    assert_eq!(fixture.server.audio["A"].request, 100);
    assert!(
        commands.try_recv().is_err(),
        "reversible failure must not send A Stop"
    );
    assert!(fixture.server.recovery_requirement("A").is_none());
    let slot = fixture.server.audio.get_mut("A").unwrap();
    slot.phase = Phase::AwaitCut;
    slot.critical_deadline = Some(Instant::now() - Duration::from_nanos(1));
    assert!(fixture.server.poll_controller_audio().is_err());
    assert_eq!(fixture.server.audio["A"].phase, Phase::Failed);
    assert!(fixture.server.output_requires_recovery("A"));
    // Sticky failure does not starve further process-retirement polling.
    fixture.server.poll_controller_audio().unwrap();
}

#[test]
fn external_cancel_discards_only_its_inflight_readiness_until_actual_worker_ack() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (output, events, commands) = audio::Output::cpu_channel();
    fixture
        .server
        .audio
        .insert("A".into(), slot(output, &assignment, 9));
    fixture.server.cancel_controller_candidate("A");
    assert!(
        matches!(commands.try_recv().unwrap(), AudioCommand::CancelPreparation(request) if request.get()==9)
    );
    events
        .send(AudioEvent::CandidateReady(nonzero(9).unwrap()))
        .unwrap();
    events
        .send(AudioEvent::ReserveReady(nonzero(9).unwrap()))
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio["A"].phase, Phase::Cancelling);
    assert!(fixture.server.recovery_requirement("A").is_none());
    events
        .send(AudioEvent::CandidateCancelled {
            request: nonzero(9).unwrap(),
            epoch: nonzero(9).unwrap(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio["A"].phase, Phase::Live);
    events
        .send(AudioEvent::CandidateReady(nonzero(99).unwrap()))
        .unwrap();
    assert!(
        fixture.server.poll_controller_audio().is_err(),
        "unrelated stale epoch must retain strict rejection"
    );
}

#[test]
fn recovery_revision_r5_full_pending_queue_refuses_prepare_without_fictitious_owner() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.server.set_test_volume(&assignment, 100, false);
    fixture.install(vec![assignment.clone()]);
    let active = Ticket {
        request: 100,
        connection: 0,
    };
    let candidate = Ticket {
        request: 101,
        connection: 0,
    };
    fixture
        .server
        .recovery
        .register(&assignment, active)
        .unwrap();
    fixture.server.recovery.bind_audio("A", active.request, 100);
    fixture
        .server
        .recovery
        .submit_audio("A", active.request, 100);
    fixture
        .server
        .recovery
        .register(&assignment, candidate)
        .unwrap();
    let (output, _events, commands) = audio::Output::cpu_channel();
    let mut live = slot(output, &assignment, active.request);
    live.phase = Phase::Live;
    // Keep the actual CPU command channel full and the maximum pending queue.
    // All commands precede B; no source recipe/native actor is constructed.
    for _ in 0..8 {
        assert!(live.output.command(AudioCommand::Pause(false)).is_ok());
        live.pending.push_back(AudioCommand::Pause(false));
    }
    fixture.server.audio.insert("A".into(), live);
    let error = fixture
        .server
        .prepare_controller_audio(&assignment, candidate, "0123456789abcdef0123456789abcdef")
        .unwrap_err();
    assert!(error.to_string().contains("audio intent queue exceeded"));
    fixture
        .server
        .recovery
        .abort_unsubmitted_audio(candidate.request);
    let status = fixture.server.recovery.status();
    let generations = status["generations"].as_array().unwrap();
    let a = generations
        .iter()
        .find(|owner| owner["request"] == 100)
        .unwrap();
    let b = generations
        .iter()
        .find(|owner| owner["request"] == 101)
        .unwrap();
    assert_eq!(a["audio"], "Submitted(100)");
    assert_eq!(b["audio"], "Retired(100)");
    let retained = &fixture.server.audio["A"];
    assert_eq!(retained.phase, Phase::Live);
    assert_eq!(retained.request, active.request);
    assert_eq!(retained.active_request, active.request);
    assert_eq!(retained.pending.len(), 8);
    for _ in 0..8 {
        assert!(matches!(
            commands.try_recv().unwrap(),
            AudioCommand::Pause(false)
        ));
    }
    assert!(
        commands.try_recv().is_err(),
        "candidate Prepare was never enqueued"
    );
}

#[test]
fn desktop_policy_audio_pause_retains_actor_and_blocks_destructive_replacement() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.server.set_test_volume(&assignment, 100, false);
    fixture.install(vec![assignment.clone()]);
    let (output, _events, commands) = audio::Output::cpu_channel();
    let mut live = slot(output, &assignment, 100);
    live.phase = Phase::Live;
    fixture.server.audio.insert("A".into(), live);
    fixture
        .server
        .set_desktop_controller_audio("A", true)
        .unwrap();
    assert!(matches!(
        commands.try_recv().unwrap(),
        AudioCommand::Pause(true)
    ));
    assert_eq!(fixture.server.audio["A"].actor_epoch, 100);
    assert_eq!(fixture.server.audio["A"].active_request, 100);
    assert_eq!(fixture.server.audio["A"].status()["pause_requested"], true);
    assert!(
        fixture
            .server
            .prepare_controller_audio(
                &assignment,
                Ticket {
                    request: 101,
                    connection: 0
                },
                "0123456789abcdef0123456789abcdef"
            )
            .is_err()
    );
    assert!(
        commands.try_recv().is_err(),
        "paused actor must not receive a destructive Prepare"
    );
    assert_eq!(fixture.server.audio["A"].phase, Phase::Live);
    fixture
        .server
        .set_desktop_controller_audio("A", false)
        .unwrap();
    assert!(matches!(
        commands.try_recv().unwrap(),
        AudioCommand::Pause(false)
    ));
    assert_eq!(
        fixture.server.audio["A"].actor_epoch, 100,
        "resume is not actor replacement"
    );
    fixture.server.audio.clear();
}

#[test]
fn desktop_mute_is_sent_once_and_reaches_an_initial_actor_before_first_playback() {
    use crate::manager_runtime::desktop_policy::{Global, Mode, Signal, SignalUpdate};
    let mut fixture = Fixture::new();
    let live = fixture.assignment("A");
    let initial = fixture.assignment("B");
    let (live_output, _live_events, live_commands) = audio::Output::cpu_channel();
    let (initial_output, _initial_events, initial_commands) = audio::Output::cpu_channel();
    let mut live = slot(live_output, &live, 100);
    live.phase = Phase::Live;
    let mut initial = slot(initial_output, &initial, 101);
    initial.phase = Phase::Initial;
    initial.initial_presented = false;
    let server = &mut fixture.server;
    server.audio.insert("A".into(), live);
    server.audio.insert("B".into(), initial);
    server.configure_desktop(Mode::Auto).unwrap();
    server
        .desktop
        .update(
            SignalUpdate::Global {
                reason: Global::OtherAudio,
                value: Signal::Known(true),
            },
            Instant::now(),
        )
        .unwrap();

    server.sync_controller_desktop_mute().unwrap();
    server.sync_controller_desktop_mute().unwrap();
    assert_eq!(drained(&live_commands), ["mute:true"]);
    assert!(drained(&initial_commands).is_empty());
    assert!(server.audio["B"].desktop_muted);
    server.group_audio_presented("B", 101).unwrap();
    assert_eq!(
        drained(&initial_commands),
        ["mute:true", "initial-presented:101"]
    );

    server.audio.clear();
}

/// Two independent outputs show one project: one playback group, one owner.
/// The second output must not get a hosted actor that waits for the lease and
/// never cuts media; it renders on its own clock without sound, so its
/// activation cannot stall in Confirming.
#[test]
fn second_output_of_owned_audio_group_is_not_hosted_and_cannot_stall_confirmation() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    // The same wallpaper on B: one key, one playback lease.
    let mut b = a.clone();
    b.output = "B".into();
    fixture.install(vec![a.clone(), b.clone()]);
    fixture.server.set_test_volume(&a, 30, false);
    let token = "0123456789abcdef0123456789abcdef";
    let ticket = |request| Ticket {
        request,
        connection: 0,
    };
    assert!(
        fixture
            .server
            .prepare_controller_audio(&a, ticket(1), token)
            .unwrap()
            .is_some(),
        "first output owns the group and hosts its audio"
    );
    let second = fixture
        .server
        .prepare_controller_audio(&b, ticket(2), token)
        .unwrap();
    let hosted_second = second.is_some() || fixture.server.audio.contains_key("B");
    for slot in fixture.server.audio.values_mut() {
        slot.stop();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !fixture.server.audio.is_empty() {
        assert!(Instant::now() < deadline, "test actors did not retire");
        let _ = fixture.server.poll_controller_audio();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !hosted_second,
        "a non-owner hosted actor never cuts media, so its renderer stalls in Confirming"
    );
}

/// Every command frame the peer of a worker has received so far.
fn sent_commands(peer: &mut UnixStream) -> Vec<String> {
    use std::io::Read;
    peer.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        match peer.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("reading worker commands: {error}"),
        }
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice::<Value>(line).unwrap()["command"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

struct SoundHandoverFixture {
    fixture: Fixture,
    successor: Assignment,
    leaving_peer: UnixStream,
    old_peer: UnixStream,
    events: mpsc::SyncSender<AudioEvent>,
    commands: mpsc::Receiver<AudioCommand>,
}

impl SoundHandoverFixture {
    fn new(same_project: bool) -> Self {
        Self::with_assignments(|_, owner, successor| {
            if same_project {
                successor.project.clone_from(&owner.project);
            }
        })
    }

    fn with_assignments(configure: impl FnOnce(&Path, &mut Assignment, &mut Assignment)) -> Self {
        let mut fixture = Fixture::new();
        let mut owner = fixture.assignment("A");
        let mut successor = fixture.assignment("B");
        configure(&fixture.root, &mut owner, &mut successor);
        fixture.install(vec![owner.clone(), successor.clone()]);
        // One sound per wallpaper: a successor showing the owner's wallpaper
        // plays the owner's volume.
        fixture.server.set_test_volume(&successor, 30, false);
        fixture.server.set_test_volume(&owner, 70, false);
        let (mut leaving, leaving_peer) = fixture.cpu_worker("A");
        leaving.ticket.request = 100;
        leaving.audio_hosted = true;
        let (mut old, old_peer) = fixture.cpu_worker("B");
        old.ticket.request = 101;
        old.visual = crate::manager_runtime::VisualRecord::reported(binding(), true);
        let server = &mut fixture.server;
        for (assignment, mut worker) in [(&owner, leaving), (&successor, old)] {
            worker.launched.sound = server.wallpaper_audio_for(assignment);
            server
                .recovery
                .test_hold_unfenced_generation(&assignment.output, worker.ticket);
            server.enabled.insert(assignment.output.clone());
            server.active.insert(assignment.output.clone(), worker);
        }
        server.recovery.bind_audio("A", 100, 100);
        server.recovery.submit_audio("A", 100, 100);
        let (output, events, commands) = audio::Output::cpu_channel();
        let slot = Slot::test_live(output, &owner.project, owner.assets.as_deref(), 100);
        server.audio.insert("A".into(), slot);
        Self {
            fixture,
            successor,
            leaving_peer,
            old_peer,
            events,
            commands,
        }
    }

    fn disable_owner(&mut self, worker: Worker) -> Ticket {
        seam::hand_in_output_candidate(worker);
        let server = &mut self.fixture.server;
        server.stop_outputs(&["A".to_owned()].into()).unwrap();
        assert_eq!(
            server.audio.keys().map(String::as_str).collect::<Vec<_>>(),
            ["B"],
            "the playing audio slot must move to B"
        );
        assert_eq!(
            server.state.outputs["B"]
                .pending
                .as_ref()
                .unwrap()
                .assignment,
            self.successor
        );
        assert_eq!(server.audio["B"].phase, Phase::Live);
        assert!(matches!(
            self.commands.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        send(
            &mut self.leaving_peer,
            &json!({"event":"retired","request":100,"clean":true,"ok":true}),
        )
        .unwrap();
        server.candidates["B"].ticket
    }

    // The CPU launch seam supplies a process, so exercise its clock preparation
    // directly with the assignment and ticket the manager selected.
    fn prepare(&mut self, ticket: Ticket) -> std::os::unix::net::UnixDatagram {
        let server = &mut self.fixture.server;
        server.recovery.register(&self.successor, ticket).unwrap();
        server.recovery.launch_finished(ticket);
        let receiver = server
            .prepare_controller_audio(&self.successor, ticket, "0123456789abcdef0123456789abcdef")
            .unwrap()
            .unwrap();
        let AudioCommand::Prepare(preparation) = self.commands.try_recv().unwrap() else {
            panic!("the original actor must prepare the new renderer");
        };
        assert_eq!(preparation.clock.identity().request.get(), ticket.request);
        assert!(preparation.continuation);
        let active_paths = &server.audio["B"].paths;
        assert_eq!(
            preparation.recipe.resolved.base_root(),
            active_paths.project.as_path()
        );
        assert_eq!(
            &preparation.recipe.assets,
            active_paths.assets.as_ref().unwrap()
        );
        assert!(self.commands.try_recv().is_err());
        server.candidates.get_mut("B").unwrap().audio_hosted = true;
        receiver
    }
}

/// Without a display the successor could not start its new process: the sound
/// stays with its owner and stops there (decision
/// `manager/compositor-loss-is-a-restart`).
#[cfg(target_os = "linux")]
#[test]
fn the_sound_does_not_move_while_launches_wait_for_a_display() {
    use wlr_platform::WatchedOutputs;
    for away in [WatchedOutputs::CompositorLost, WatchedOutputs::SessionOver] {
        let mut handover = SoundHandoverFixture::new(true);
        let server = &mut handover.fixture.server;
        crate::manager_runtime::output_registry::server_tests::played::report(server, away);
        server.stop_outputs(&["A".to_owned()].into()).unwrap();
        assert_eq!(server.audio["A"].phase, Phase::Stopping);
        assert_eq!(ledger_audio(server, 100), "Submitted(100)");
        assert!(!server.audio.contains_key("B"));
        assert!(!server.candidates.contains_key("B"));
        assert!(!server.launch_owed_for("B"));
    }
}

/// Linux only: the handover fixture needs a hosted native endpoint, which
/// other OSes refuse (`prepare_controller_audio_clock`).
#[test]
#[cfg(target_os = "linux")]
fn desktop_mute_moves_with_the_actor_and_can_clear_during_handover() {
    use crate::manager_runtime::desktop_policy::{Global, Mode, Signal, SignalUpdate};
    let mut handover = SoundHandoverFixture::new(true);
    let (worker, _peer) = handover.fixture.cpu_worker("B");
    let update = |server: &mut Server, muted| {
        server
            .desktop
            .update(
                SignalUpdate::Global {
                    reason: Global::OtherAudio,
                    value: Signal::Known(muted),
                },
                Instant::now(),
            )
            .unwrap();
        server.sync_controller_desktop_mute().unwrap();
    };
    handover
        .fixture
        .server
        .configure_desktop(Mode::Auto)
        .unwrap();
    update(&mut handover.fixture.server, true);
    assert_eq!(drained(&handover.commands), ["mute:true"]);
    let ticket = handover.disable_owner(worker);
    let _clock = handover.prepare(ticket);
    let server = &mut handover.fixture.server;
    assert!(server.audio["B"].desktop_muted);
    assert_eq!(server.audio["B"].phase, Phase::Preparing);
    update(server, false);
    update(server, false);
    assert_eq!(drained(&handover.commands), ["mute:false"]);
}

#[test]
#[cfg(target_os = "linux")]
fn changing_the_owners_assignment_hands_over_sound_before_preparing_its_replacement() {
    // Changes that make A leave the sound it shares with B. A change of the
    // wallpaper's own sound (volume, sink) changes B's too: no handover.
    for change in ["project", "assets", "kind"] {
        let mut handover = SoundHandoverFixture::new(true);
        let mut next = handover.fixture.server.desired["A"].clone();
        let _lease = crate::audio::GroupPolicy::new(&next.project, None)
            .unwrap()
            .acquire_owned()
            .unwrap()
            .unwrap();
        match change {
            "project" => {
                next.project = handover.fixture.assignment("next").project;
                // Another wallpaper, with a sound of its own.
                handover.fixture.server.set_test_volume(&next, 70, false);
            }
            "assets" => {
                let assets = handover.fixture.root.join("assets");
                fs::create_dir(&assets).unwrap();
                next.assets = Some(assets);
            }
            "kind" => {
                next.project = handover.fixture.assignment("web").project;
                fs::write(
                    next.project.join("project.json"),
                    br#"{"type":"web","file":"index.html"}"#,
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        let (a, _a_peer) = handover.fixture.cpu_worker("A");
        let (b, _b_peer) = handover.fixture.cpu_worker("B");
        seam::hand_in_output_candidate(a);
        seam::hand_in_output_candidate(b);
        let server = &mut handover.fixture.server;
        server.desired.insert("A".into(), next.clone());
        server.launch_owed(false).unwrap();
        assert!(!server.audio.contains_key("A"), "{change}");
        assert_eq!(server.audio["B"].actor_epoch, 100, "{change}");
        let replacement = server.candidates["A"].ticket;
        let successor = server.candidates["B"].ticket;
        let _clock = handover.prepare(successor);
        let server = &mut handover.fixture.server;
        let clock = server
            .prepare_controller_audio(&next, replacement, "0123456789abcdef0123456789abcdef")
            .unwrap();
        // A change of assets alone leaves the playback lease with B.
        if change == "project" {
            assert!(clock.is_some(), "{change}");
            assert_eq!(server.audio["A"].actor_epoch, replacement.request);
            server.stop_controller_audio("A");
            let deadline = Instant::now() + Duration::from_secs(2);
            while server.audio.contains_key("A") {
                server.poll_controller_audio().unwrap();
                assert!(Instant::now() < deadline, "new actor did not join");
                thread::yield_now();
            }
        } else {
            assert!(clock.is_none(), "{change}");
            assert!(!server.audio.contains_key("A"), "{change}");
        }
    }
}

#[test]
fn replacement_waits_for_the_departing_actor_to_join_when_nobody_can_take_it() {
    let mut handover = SoundHandoverFixture::new(false);
    let mut next = handover.fixture.assignment("next");
    next.output = "A".into();
    handover.fixture.server.set_test_volume(&next, 70, false);
    let (replacement, _peer) = handover.fixture.cpu_worker("A");
    seam::hand_in_output_candidate(replacement);
    let server = &mut handover.fixture.server;
    let old_pid = server.active["A"].owned.id();
    let launch = Launch::Output("A".into());
    server.desired.insert("A".into(), next.clone());
    server.launch_owed(false).unwrap();
    assert!(server.launches().contains(&launch));
    assert!(!server.candidates.contains_key("A"));
    assert_eq!(server.audio["A"].phase, Phase::Stopping);
    assert_eq!(ledger_audio(server, 100), "Submitted(100)");
    assert_eq!(
        drained(&handover.commands),
        ["stop"],
        "only Stop is sent while waiting for the actor to join"
    );

    server
        .audio
        .get_mut("A")
        .unwrap()
        .output
        .cpu_retirement(None);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !server.candidates.contains_key("A") {
        server.poll().unwrap();
        assert!(
            Instant::now() < deadline,
            "audio join did not unblock the launch"
        );
        thread::yield_now();
    }
    assert!(!server.launches().contains(&launch));
    assert!(!server.audio.contains_key("A"));
    assert_eq!(ledger_audio(server, 100), "Retired(100)");
    assert_eq!(server.active["A"].owned.id(), old_pid);
    assert_eq!(server.active["A"].stage, Stage::Active);
    assert_eq!(
        server.state.outputs["A"]
            .pending
            .as_ref()
            .unwrap()
            .assignment,
        next
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_crashed_owner_hands_over_sound_and_its_restart_is_silent() {
    let mut handover = SoundHandoverFixture::new(true);
    let owner = handover.fixture.server.desired["A"].clone();
    let _lease = crate::audio::GroupPolicy::new(&owner.project, None)
        .unwrap()
        .acquire_owned()
        .unwrap()
        .unwrap();
    let (successor, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(successor);
    let server = &mut handover.fixture.server;
    // The child exits without a retirement receipt while still Active.
    server
        .active
        .get_mut("A")
        .unwrap()
        .owned
        .force_kill()
        .unwrap();
    await_exit(&server.active["A"]);
    server.poll().unwrap();
    assert!(
        !server.active.contains_key("A"),
        "the owner's exit was missed"
    );
    assert!(!server.audio.contains_key("A"));
    assert_eq!(server.audio["B"].actor_epoch, 100);
    let successor = server.candidates["B"].ticket;
    let _clock = handover.prepare(successor);
    let server = &mut handover.fixture.server;
    assert!(!server.audio.contains_key(&owner.output));
    let restart = Ticket {
        request: 200,
        connection: 0,
    };
    let clock = server
        .prepare_controller_audio(&owner, restart, "0123456789abcdef0123456789abcdef")
        .unwrap();
    assert!(clock.is_none());
    assert!(!server.audio.contains_key("A"));
    assert_eq!(server.audio["B"].phase, Phase::Preparing);
    assert!(handover.commands.try_recv().is_err());
}

#[test]
#[cfg(target_os = "linux")]
fn a_released_shared_owner_hands_its_actor_to_an_independent_output() {
    let mut handover = SoundHandoverFixture::new(true);
    let (successor, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(successor);
    let server = &mut handover.fixture.server;
    let mut owner = server.desired["A"].clone();
    owner.output = "@shared:g".into();
    let ticket = Ticket {
        request: 102,
        connection: 0,
    };
    server.recovery.register(&owner, ticket).unwrap();
    server.recovery.launch_finished(ticket);
    server
        .recovery
        .transfer_audio(("A", 100), (&owner.output, 102), 100)
        .unwrap();
    let mut slot = server.audio.remove("A").unwrap();
    slot.active_request = 102;
    slot.request = 102;
    server.audio.insert(owner.output.clone(), slot);

    server.release_group_audio(&owner.output, 102);
    assert!(!server.audio.contains_key(&owner.output));
    assert_eq!(server.audio["B"].actor_epoch, 100);
    assert_eq!(ledger_audio(server, 102), "Retired(100)");
    assert_eq!(ledger_audio(server, 101), "Submitted(100)");
    let ticket = server.candidates["B"].ticket;
    let _clock = handover.prepare(ticket);
}

#[test]
fn an_independent_owner_retired_for_a_shared_merge_hands_over_sound() {
    let mut handover = SoundHandoverFixture::new(true);
    let (worker, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(worker);
    let server = &mut handover.fixture.server;
    server
        .retire_independent("A", Some(crate::manager_runtime::leave::Claim::OutputHeld))
        .unwrap();

    assert!(!server.audio.contains_key("A"));
    assert_eq!(server.audio["B"].actor_epoch, 100);
    assert_eq!(server.audio["B"].phase, Phase::Live);
    let ticket = server.candidates["B"].ticket;
    let _clock = handover.prepare(ticket);
}

#[test]
fn a_desktop_paused_owner_resumes_before_preparing_its_successor() {
    let mut handover = SoundHandoverFixture::new(true);
    let (worker, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(worker);
    let server = &mut handover.fixture.server;
    server.set_desktop_controller_audio("A", true).unwrap();
    assert_eq!(drained(&handover.commands), ["pause:true"]);
    server.stop_outputs(&["A".to_owned()].into()).unwrap();

    assert_eq!(drained(&handover.commands), ["pause:false"]);
    assert!(!server.audio["B"].desktop_paused);
    let ticket = server.candidates["B"].ticket;
    let _clock = handover.prepare(ticket);
}

#[test]
fn a_degraded_owner_defers_handover_until_the_actor_recovers() {
    let mut handover = SoundHandoverFixture::new(true);
    let (worker, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(worker);
    // A leaves the wallpaper it shares with B: its sound goes to B.
    let mut departing = handover.fixture.server.desired["A"].clone();
    departing.project = handover.fixture.assignment("next").project;
    let server = &mut handover.fixture.server;
    // B is paused too: a pause alone moves the sound only to a visible output.
    server
        .desktop
        .manual(&["A".into(), "B".into()], true)
        .unwrap();
    server.poll_desktop_policy().unwrap();
    assert_eq!(drained(&handover.commands), ["pause:true"]);
    let request = nonzero(100).unwrap();
    handover
        .events
        .send(AudioEvent::AudioHealth {
            request,
            health: audio::AudioHealth::Degraded {
                reason: audio::DegradeReason::Starved,
                since_ms: 0,
                attempt: 1,
            },
        })
        .unwrap();
    server.poll_controller_audio().unwrap();
    let launch_ready = server.output_audio_launch_ready(&departing);

    assert!(!server.candidates.contains_key("B"));
    assert!(!launch_ready);
    assert!(server.audio["A"].handover_pending);
    assert_eq!(drained(&handover.commands), ["pause:false"]);
    server.poll_desktop_policy().unwrap();
    server.poll_controller_audio().unwrap();
    assert!(!server.candidates.contains_key("B"));
    assert!(handover.commands.try_recv().is_err());

    handover
        .events
        .send(AudioEvent::AudioHealth {
            request,
            health: audio::AudioHealth::Recovered {
                degraded_ms: 100,
                attempts: 1,
            },
        })
        .unwrap();
    server.poll_controller_audio().unwrap();

    assert!(!server.audio.contains_key("A"));
    assert_eq!(server.audio["B"].actor_epoch, 100);
    let ticket = server.candidates["B"].ticket;
    let _clock = handover.prepare(ticket);
}

fn ledger_audio(server: &Server, request: u64) -> String {
    let status = server.recovery.status();
    status["generations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|generation| generation["request"] == request)
        .unwrap()["audio"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn disabling_the_owner_continues_its_actor_through_the_successors_independent_cut() {
    let mut handover = SoundHandoverFixture::new(true);
    let server = &mut handover.fixture.server;
    server.desktop.manual(&["B".into()], true).unwrap();
    server.poll_desktop_policy().unwrap();
    assert_eq!(sent_commands(&mut handover.old_peer), ["desktop-pause"]);

    let _candidate_peer = assert_owner_handover_through_independent_cut(&mut handover);

    let server = &mut handover.fixture.server;
    server.poll_desktop_policy().unwrap();
    assert_eq!(drained(&handover.commands), ["pause:true"]);
    assert!(server.audio["B"].desktop_paused);
}

/// не запускался: решение «без сборок» 2026-11-23
#[cfg(target_os = "linux")]
#[test]
fn disabling_the_owner_continues_sound_when_the_successor_uses_symlinks() {
    use std::os::unix::fs::symlink;

    let mut handover = SoundHandoverFixture::with_assignments(|root, owner, successor| {
        let project_link = root.join("project-link");
        symlink(&owner.project, &project_link).unwrap();
        successor.project = project_link;

        let assets = root.join("assets");
        let assets_link = root.join("assets-link");
        fs::create_dir(&assets).unwrap();
        symlink(&assets, &assets_link).unwrap();
        owner.assets = Some(assets);
        successor.assets = Some(assets_link);
    });
    assert_owner_handover_through_independent_cut(&mut handover);
}

/// не запускался: решение «без сборок» 2026-11-23
#[cfg(target_os = "linux")]
#[test]
fn disabling_the_owner_continues_sound_after_its_symlinks_are_retargeted() {
    use std::os::unix::fs::symlink;

    let mut handover = SoundHandoverFixture::with_assignments(|root, owner, successor| {
        let project_link = root.join("project-link");
        symlink(&owner.project, &project_link).unwrap();
        successor.project.clone_from(&owner.project);
        owner.project = project_link;

        let assets = root.join("assets");
        let assets_link = root.join("assets-link");
        fs::create_dir(&assets).unwrap();
        symlink(&assets, &assets_link).unwrap();
        owner.assets = Some(assets_link);
        successor.assets = Some(assets);
    });
    let root = &handover.fixture.root;
    let other_assets = root.join("other-assets");
    fs::create_dir(&other_assets).unwrap();
    for (link, other) in [
        (root.join("project-link"), root.join("project-B")),
        (root.join("assets-link"), other_assets),
    ] {
        fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
    }

    assert_owner_handover_through_independent_cut(&mut handover);
}

/// Returns the new B worker's peer: the caller keeps it open while it still
/// sends B commands.
fn assert_owner_handover_through_independent_cut(
    handover: &mut SoundHandoverFixture,
) -> UnixStream {
    let old_pid = handover.fixture.server.active["B"].owned.id();
    let actor_epoch = handover.fixture.server.audio["A"].actor_epoch;
    let (worker, mut candidate_peer) = handover.fixture.cpu_worker("B");
    let ticket = handover.disable_owner(worker);
    let _clock = handover.prepare(ticket);
    let server = &mut handover.fixture.server;
    assert_eq!(ledger_audio(server, 100), "Retired(100)");
    assert_eq!(ledger_audio(server, 101), "Submitted(100)");
    assert_eq!(ledger_audio(server, ticket.request), "Submitted(100)");
    assert_eq!(server.audio["B"].actor_epoch, actor_epoch);

    let deadline = Instant::now() + Duration::from_secs(2);
    while server.recovery.has_generation(100) {
        server.poll().unwrap();
        assert!(
            Instant::now() < deadline,
            "A did not retire while its former actor was still playing"
        );
        thread::sleep(Duration::from_millis(1));
    }

    send(
        &mut candidate_peer,
        &json!({"event":"configuring","request":ticket.request,"sequence":1}),
    )
    .unwrap();
    send(
        &mut candidate_peer,
        &json!({"event":"prepared","request":ticket.request,"sequence":1,
            "width":1,"height":1,"rgba_bytes":4}),
    )
    .unwrap();
    server.poll().unwrap();
    let request = nonzero(ticket.request).unwrap();
    handover
        .events
        .send(AudioEvent::CandidateReady(request))
        .unwrap();
    handover
        .events
        .send(AudioEvent::ReserveReady(request))
        .unwrap();
    server.poll_controller_audio().unwrap();
    assert!(matches!(
        handover.commands.try_recv().unwrap(),
        AudioCommand::RetireProducer(value) if value == request
    ));
    assert!(sent_commands(&mut handover.old_peer).is_empty());
    assert_eq!(server.active["B"].stage, Stage::Active);

    handover
        .events
        .send(AudioEvent::ProducerJoined {
            request,
            epoch: nonzero(100).unwrap(),
        })
        .unwrap();
    server.poll_controller_audio().unwrap();
    assert!(matches!(
        handover.commands.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));
    let message = receive(&mut handover.old_peer, 4096).unwrap();
    assert_eq!(message["command"], "withdraw-visual");
    let withdrawal = crate::manager_visual::request(&message["withdrawal"]).unwrap();
    send(
        &mut handover.old_peer,
        &json!({"event":"visual-withdrawn","request":101,"sequence":1,
        "receipt":crate::manager_visual::receipt_value(wlr_platform::VisualWithdrawalReceipt {
            request: withdrawal, binding: binding() })}),
    )
    .unwrap();
    server.poll().unwrap();
    assert!(matches!(
        handover.commands.try_recv().unwrap(),
        AudioCommand::VisualWithdrawn(value) if value == request
    ));
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "activate"
    );
    send(&mut candidate_peer, &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":0})).unwrap();
    server.poll().unwrap();
    assert!(matches!(
        handover.commands.try_recv().unwrap(),
        AudioCommand::VisualWindow { request: value, .. } if value == request
    ));
    assert!(matches!(
        handover.commands.try_recv().unwrap(),
        AudioCommand::FreshSubmit(value) if value == request
    ));
    assert!(sent_commands(&mut handover.old_peer).is_empty());
    assert_eq!(server.active["B"].owned.id(), old_pid);
    assert_eq!(server.active["B"].stage, Stage::Active);
    assert!(server.active["B"].exit.is_none());

    let cut = audio::CutReceipt::parse(
        &json!({"request":ticket.request,"generation":1,"output_frame":97440,
            "epoch":actor_epoch,"origin":93000,"ordinal":204}),
        ticket.request,
    )
    .unwrap();
    handover.events.send(AudioEvent::Cut(cut)).unwrap();
    server.poll_controller_audio().unwrap();
    let message = receive(&mut candidate_peer, 4096).unwrap();
    assert_eq!(message["command"], "audio-cut");
    assert_eq!(message["cut"], cut.value());
    assert_eq!(ledger_audio(server, 101), "Retired(100)");
    assert_eq!(server.audio["B"].phase, Phase::RetiringOld);
    assert_eq!(sent_commands(&mut handover.old_peer), ["stop"]);
    assert!(server.state.outputs["B"].pending.is_some());

    send(
        &mut handover.old_peer,
        &json!({"event":"retired","request":101,"clean":true,"ok":true}),
    )
    .unwrap();
    // Reproduce B exiting between the candidate poll and recovery at the end
    // of a tick. The next candidate poll still needs B's clean receipt and exit.
    let deadline = Instant::now() + Duration::from_secs(2);
    while server.recovery.has_generation(101) {
        server.poll_owned_recovery_saved().unwrap();
        assert!(Instant::now() < deadline, "old B did not retire");
        thread::sleep(Duration::from_millis(1));
    }
    let old = server
        .active
        .get("B")
        .expect("B's retirement must reach its candidate");
    assert_eq!(old.stage, Stage::Retiring);
    assert_eq!(old.clean, Some(true));
    assert!(old.exit.is_some_and(|exit| exit.success()));
    server.poll().unwrap();
    assert_eq!(
        server.candidates.get("B").map(|worker| worker.stage),
        Some(Stage::Confirming),
        "B's candidate failed after the old renderer exited: {:?}",
        server.state.outputs["B"].last_failure
    );
    assert!(!server.active.contains_key("B"));
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "confirm-active"
    );
    send(&mut candidate_peer, &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1,"confirmation":1})).unwrap();
    server.poll().unwrap();
    assert_eq!(
        receive(&mut candidate_peer, 4096).unwrap()["command"],
        "permit-audio"
    );
    assert_eq!(server.active["B"].ticket.request, ticket.request);
    assert_eq!(
        server.state.outputs["B"].confirmed.as_ref(),
        Some(&handover.successor)
    );
    assert!(server.state.outputs["B"].pending.is_none());
    assert_eq!(
        server.audio["B"].test_view(),
        ("Live".into(), ticket.request, ticket.request, false)
    );
    assert_eq!(server.audio["B"].actor_epoch, actor_epoch);
    assert!(matches!(
        handover.commands.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    candidate_peer
}

#[test]
fn disabling_the_owner_stops_its_actor_only_when_no_successor_matches() {
    let mut unmatched = SoundHandoverFixture::new(false);
    let server = &mut unmatched.fixture.server;
    server.stop_outputs(&["A".to_owned()].into()).unwrap();
    assert_eq!(server.audio["A"].phase, Phase::Stopping);
    assert_eq!(ledger_audio(server, 100), "Submitted(100)");
    assert!(!server.audio.contains_key("B"));
    assert!(!server.candidates.contains_key("B"));
    assert!(sent_commands(&mut unmatched.old_peer).is_empty());

    let mut matched = SoundHandoverFixture::new(true);
    let (worker, _peer) = matched.fixture.cpu_worker("B");
    let ticket = matched.disable_owner(worker);
    assert_eq!(matched.fixture.server.candidates["B"].ticket, ticket);
}

#[test]
fn a_failed_handover_candidate_leaves_the_successors_old_worker_showing_silently() {
    let mut handover = SoundHandoverFixture::new(true);
    let old_pid = handover.fixture.server.active["B"].owned.id();
    let (worker, mut candidate_peer) = handover.fixture.cpu_worker("B");
    let ticket = handover.disable_owner(worker);
    let _clock = handover.prepare(ticket);
    let request = nonzero(ticket.request).unwrap();
    handover
        .events
        .send(AudioEvent::CandidateFailed {
            request,
            reason: "continuation refused".into(),
        })
        .unwrap();
    handover
        .events
        .send(AudioEvent::CandidateCancelled {
            request,
            epoch: request,
        })
        .unwrap();
    let server = &mut handover.fixture.server;
    server.poll_controller_audio().unwrap();
    assert_eq!(server.audio["B"].phase, Phase::Stopping);
    assert_eq!(drained(&handover.commands), ["stop"]);
    assert_eq!(sent_commands(&mut candidate_peer), ["stop"]);
    assert!(sent_commands(&mut handover.old_peer).is_empty());
    assert_eq!(server.active["B"].owned.id(), old_pid);
    assert_eq!(server.active["B"].stage, Stage::Active);
    assert!(!server.active["B"].audio_hosted);
    assert!(server.state.outputs["B"].pending.is_none());
    assert!(server.recovery_requirement("B").is_none());
    assert_eq!(server.desired["B"], handover.successor);
    assert_eq!(
        server.state.outputs["B"].confirmed.as_ref(),
        Some(&handover.successor)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_failed_handover_tries_the_next_output_and_stops_after_the_last_refusal() {
    let mut handover = SoundHandoverFixture::new(true);
    let mut third = handover.successor.clone();
    third.output = "C".into();
    let (mut old_c, mut old_c_peer) = handover.fixture.cpu_worker("C");
    old_c.ticket.request = 102;
    old_c.launched.sound = handover.fixture.server.wallpaper_audio_for(&third);
    let (candidate_b, mut candidate_b_peer) = handover.fixture.cpu_worker("B");
    let (candidate_c, mut candidate_c_peer) = handover.fixture.cpu_worker("C");
    seam::hand_in_output_candidate(candidate_c);
    let server = &mut handover.fixture.server;
    server.state = Manager::restore(Config {
        assignments: vec![
            server.desired["A"].clone(),
            handover.successor.clone(),
            third.clone(),
        ],
    });
    server.desired.insert("C".into(), third.clone());
    server.enabled.insert("C".into());
    server.recovery.register(&third, old_c.ticket).unwrap();
    server.recovery.launch_finished(old_c.ticket);
    server.active.insert("C".into(), old_c);
    let b_pid = server.active["B"].owned.id();
    let c_pid = server.active["C"].owned.id();
    let b = handover.disable_owner(candidate_b);
    let _b_clock = handover.prepare(b);
    let request = nonzero(b.request).unwrap();
    handover
        .events
        .send(AudioEvent::CandidateFailed {
            request,
            reason: "B refused continuation".into(),
        })
        .unwrap();
    handover
        .events
        .send(AudioEvent::CandidateCancelled {
            request,
            epoch: request,
        })
        .unwrap();

    let server = &mut handover.fixture.server;
    server.poll_controller_audio().unwrap();
    assert_eq!(sent_commands(&mut candidate_b_peer), ["stop"]);
    assert!(sent_commands(&mut handover.old_peer).is_empty());
    assert_eq!(server.active["B"].owned.id(), b_pid);
    assert_eq!(server.active["B"].stage, Stage::Active);
    assert!(!server.active["B"].audio_hosted);
    assert!(server.state.outputs["B"].pending.is_none());
    assert!(!server.audio.contains_key("B"));
    assert_eq!(ledger_audio(server, 101), "Retired(100)");
    assert_eq!(ledger_audio(server, b.request), "Retired(100)");
    assert_eq!(ledger_audio(server, 102), "Submitted(100)");
    assert_eq!(server.audio["C"].actor_epoch, 100);
    assert_eq!(server.audio["C"].phase, Phase::Live);

    let c = server.candidates["C"].ticket;
    server.recovery.register(&third, c).unwrap();
    server.recovery.launch_finished(c);
    let _clock = server
        .prepare_controller_audio(&third, c, "0123456789abcdef0123456789abcdef")
        .unwrap()
        .unwrap();
    let AudioCommand::Prepare(preparation) = handover.commands.try_recv().unwrap() else {
        panic!("C must prepare in the original actor");
    };
    assert!(preparation.continuation);
    send(
        &mut candidate_b_peer,
        &json!({"event":"retired","request":b.request,"clean":true,"ok":true}),
    )
    .unwrap();
    await_exit(&server.candidates["B"]);
    server.poll().unwrap();
    assert!(!server.candidates.contains_key("B"), "B did not retire");
    let request = nonzero(c.request).unwrap();
    server.candidates.get_mut("C").unwrap().stage = Stage::Prepared;
    handover
        .events
        .send(AudioEvent::CandidateReady(request))
        .unwrap();
    handover
        .events
        .send(AudioEvent::ReserveReady(request))
        .unwrap();
    server.poll_controller_audio().unwrap();
    assert!(matches!(
        handover.commands.try_recv().unwrap(),
        AudioCommand::CancelPreparation(value) if value == request
    ));
    assert_eq!(server.audio["C"].phase, Phase::Cancelling);
    handover
        .events
        .send(AudioEvent::CandidateCancelled {
            request,
            epoch: request,
        })
        .unwrap();
    server.poll_controller_audio().unwrap();
    assert_eq!(server.audio["C"].phase, Phase::Stopping);
    assert!(!server.audio.contains_key("B"), "B was already tried");
    assert_eq!(drained(&handover.commands), ["stop"]);
    assert_eq!(sent_commands(&mut candidate_c_peer), ["stop"]);
    assert!(sent_commands(&mut old_c_peer).is_empty());
    assert_eq!(server.active["C"].owned.id(), c_pid);
    assert!(!server.active["C"].audio_hosted);
}

/// Decision `power/write-bounded-deadline-waiting`: `write_bounded` would deliver a cut past its deadline, so the
/// controller itself must never forward one once the cut budget is recognised
/// as spent. The budget is judged after the queued events (an actor cut is
/// accepted only inside its window), and a failed slot only drains events, so
/// a cut arriving after the failure never reaches the worker or changes
/// controller state.
#[test]
fn cut_past_its_budget_is_never_forwarded_and_changes_nothing_after_failure() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("A");
    candidate.ticket.request = 9;
    candidate.audio_hosted = true;
    candidate.stage = Stage::AudioHandoff;
    fixture.server.candidates.insert("A".into(), candidate);
    let (output, events, commands) = audio::Output::cpu_channel();
    let mut awaiting = slot(output, &assignment, 9);
    awaiting.phase = Phase::AwaitCut;
    // Time injected through the deadline: the budget elapsed before this poll.
    awaiting.critical_deadline = Some(Instant::now() - Duration::from_nanos(1));
    fixture.server.audio.insert("A".into(), awaiting);
    let cut = || {
        audio::CutReceipt::parse(
            &json!({"request":9,"generation":1,"output_frame":97440,
            "epoch":9,"origin":0,"ordinal":204}),
            9,
        )
        .unwrap()
    };

    // No cut queued when the budget is found spent.
    let error = fixture.server.poll_controller_audio().unwrap_err();
    assert!(
        format!("{error:#}").contains("cut budget elapsed"),
        "{error:#}"
    );
    let failed = &fixture.server.audio["A"];
    assert_eq!(failed.phase, Phase::Failed);
    assert!(failed.cut.is_none(), "no cut was accepted");
    assert!(fixture.server.output_requires_recovery("A"));
    let first = sent_commands(&mut candidate_peer);
    assert!(
        !first.iter().any(|command| command == "audio-cut"),
        "{first:?}"
    );
    while commands.try_recv().is_ok() {}
    let output_state = format!("{:?}", fixture.server.state.outputs["A"]);
    let candidate_state = format!("{:?}", fixture.server.candidates["A"].stage);

    // A cut arriving after the failure was admitted: drained, nothing else.
    events.send(AudioEvent::Cut(cut())).unwrap();
    fixture.server.poll_controller_audio().unwrap();
    let after = &fixture.server.audio["A"];
    assert_eq!(after.phase, Phase::Failed);
    assert!(after.cut.is_none());
    assert_eq!(
        format!("{:?}", fixture.server.state.outputs["A"]),
        output_state
    );
    assert_eq!(
        format!("{:?}", fixture.server.candidates["A"].stage),
        candidate_state
    );
    assert!(sent_commands(&mut candidate_peer).is_empty());
    assert!(commands.try_recv().is_err(), "no repeated cut or restart");
}

/// Baseline audit 2026-11-21, item 2 (decision `audio/independent-sound-failure-keeps-picture`): the actor's Fault of a
/// running independent output used to stop its worker, so the picture died
/// with the sound. Now the worker is told to detach the sound, as a Shared
/// group root is (decision `groups/sound-failure-keeps-picture`): it keeps running, the output needs no
/// recovery and status shows `audio.state: disabled`.
#[test]
fn sound_fault_of_a_running_independent_output_detaches_and_keeps_the_worker() {
    use wlr_control::protocol::AudioState;
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.server.set_test_volume(&assignment, 100, false);
    fixture.install(vec![assignment.clone()]);
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    worker.ticket.request = 100;
    worker.audio_hosted = true;
    fixture.server.active.insert("A".into(), worker);
    let (mut output, events, _commands) = audio::Output::cpu_channel();
    events
        .send(AudioEvent::Fault(
            "audio timeout: opening playback stream".into(),
        ))
        .unwrap();
    output.cpu_retirement(Some("audio timeout: opening playback stream".into()));
    let mut live = slot(output, &assignment, 100);
    live.phase = Phase::Live;
    fixture.server.audio.insert("A".into(), live);

    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.server.audio.contains_key("A") {
        fixture
            .server
            .poll_controller_audio()
            .expect("a detached sound fault is not a manager-wide error");
        assert!(
            Instant::now() < deadline,
            "failed audio actor never released"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let worker = fixture.server.active.get_mut("A").expect("worker kept");
    assert_eq!(worker.stage, Stage::Active, "the worker is not stopped");
    assert!(worker.owned.try_wait().unwrap().is_none(), "worker alive");
    assert!(!worker.audio_hosted);
    assert_eq!(
        sent_commands(&mut peer),
        ["audio-detach"],
        "the worker drops the hosted clock and keeps presenting"
    );
    assert!(fixture.server.recovery_requirement("A").is_none());
    let audio = fixture
        .server
        .output_sound_status("A")
        .expect("wallpaper sound status");
    assert_eq!(audio.state, AudioState::Disabled);
    let reason = audio.reason.as_deref().unwrap();
    assert!(
        reason.starts_with("audio-disabled-after-failures: ")
            && reason.contains("opening playback stream"),
        "{reason}"
    );
}

#[test]
fn desktop_mute_send_failure_leaves_the_other_actor_and_manager_available() {
    use crate::manager_runtime::{
        desktop_policy::Mode,
        tests::{changes, run_accepted},
    };
    use wlr_audio::other_audio::Snapshot;
    use wlr_control::protocol::{Reply, ServerFrame};

    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    fixture.server.set_test_volume(&a, 25, false);
    fixture.server.set_test_volume(&b, 25, false);
    fixture.install(vec![a.clone(), b.clone()]);
    let (mut worker_a, mut peer_a) = fixture.cpu_worker("A");
    let (mut worker_b, _peer_b) = fixture.cpu_worker("B");
    worker_a.audio_hosted = true;
    worker_b.audio_hosted = true;
    worker_b.ticket.request = 2;
    let (actor_a, _events_a, commands_a) = audio::Output::cpu_channel();
    let (actor_b, _events_b, commands_b) = audio::Output::cpu_channel();
    let server = &mut fixture.server;
    server.enabled.extend(["A", "B"].map(String::from));
    server.audio.insert(
        "A".into(),
        Slot::test_live(actor_a, &a.project, None, worker_a.ticket.request),
    );
    server.audio.insert(
        "B".into(),
        Slot::test_live(actor_b, &b.project, None, worker_b.ticket.request),
    );
    server.active.insert("A".into(), worker_a);
    server.active.insert("B".into(), worker_b);
    server.configure_desktop(Mode::Auto).unwrap();

    server.poll_controller_audio().unwrap();
    drop(commands_a);
    server.signals.publish_other_audio(Snapshot {
        revision: 1,
        playing: Some(true),
        watch: "connected",
        streams: Vec::new(),
    });
    server.poll_desktop_policy().unwrap();
    assert!(matches!(
        commands_b.try_recv(),
        Ok(AudioCommand::SetMuted(true))
    ));
    assert_eq!(server.audio["A"].phase, Phase::Stopping);
    assert_eq!(server.active["A"].stage, Stage::Active);
    assert!(server.active["A"].audio_detached.is_some());
    assert!(server.recovery_requirement("A").is_none());
    assert!(
        sent_commands(&mut peer_a)
            .iter()
            .any(|command| command == "audio-detach")
    );
    assert!(server.last_error.is_none());

    server.set_test_volume(&b, 0, false);
    let reply = run_accepted(server, changes::choose(std::slice::from_ref(&b))).unwrap();
    assert!(
        matches!(
            reply,
            ServerFrame::Result {
                reply: Reply::Changed { .. },
                ..
            }
        ),
        "{reply:?}"
    );
    assert_eq!(server.wallpaper_audio_for(&b).volume, 0);
    assert!(server.last_error.is_none());
}

/// Playback rate of an independent replacement (decision `audio/independent-rate-at-retirement`):
/// while the replacement prepares, the output's one actor gets no `SetRate`
/// and the running sound keeps its rate under its picture. The rate goes to
/// the actor with the producer retirement, and the handoff bound grows by
/// the reserve depth the faster rate still lacks (`handoff_budget`). The
/// status shows the old rate until the actor reports the new one audible
/// (`RateApplied`), then that one. A report of another request is ignored.
#[test]
fn set_rate_reaches_the_actor_and_rate_applied_sets_the_status() {
    use wlr_control::protocol::PlaybackRate;
    let mut fixture = Fixture::new();
    let mut assignment = fixture.assignment("A");
    fixture.server.set_test_volume(&assignment, 100, false);
    fixture.install(vec![assignment.clone()]);
    let (mut old, _old_peer) = fixture.cpu_worker("A");
    old.ticket.request = 100;
    old.audio_hosted = true;
    old.visual = crate::manager_runtime::VisualRecord::reported(binding(), true);
    let (mut candidate, _candidate_peer) = fixture.cpu_worker("A");
    let now = Instant::now();
    let first = fixture.server.state.begin(assignment.clone(), now).unwrap();
    let ticket = fixture
        .server
        .state
        .observed_connection(
            "A",
            first.request,
            1,
            Some(now + crate::manager::worker_prepare_limit(None)),
        )
        .unwrap();
    candidate.ticket = ticket;
    candidate.audio_hosted = true;
    candidate.stage = Stage::Prepared;
    let (output, events, commands) = audio::Output::cpu_channel();
    let mut live = slot(output, &assignment, 100);
    live.phase = Phase::Live;
    fixture.server.audio.insert("A".into(), live);
    fixture.server.active.insert("A".into(), old);
    fixture.server.candidates.insert("A".into(), candidate);
    let status_rate = |server: &Server| {
        server
            .wire_status(&mut super::control::WireCache::default())
            .outputs
            .into_iter()
            .find(|output| output.name == "A")
            .expect("output A in status")
            .applied_playback_rate
    };
    assert_eq!(status_rate(&fixture.server), Some(PlaybackRate::NORMAL));

    assignment.playback_rate = PlaybackRate::from_hundredths(150);
    fixture
        .server
        .prepare_controller_audio(&assignment, ticket, "0123456789abcdef0123456789abcdef")
        .unwrap();
    assert_eq!(
        drained(&commands),
        ["prepare"],
        "the running sound keeps its rate while the replacement prepares"
    );
    let request = nonzero(ticket.request).unwrap();
    events.send(AudioEvent::CandidateReady(request)).unwrap();
    events.send(AudioEvent::ReserveReady(request)).unwrap();
    let retired_at = Instant::now();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        drained(&commands),
        [
            "set-rate:150".to_owned(),
            format!("retire-producer:{}", ticket.request)
        ],
        "the rate goes with the producer retirement"
    );
    let candidate = &fixture.server.candidates["A"];
    assert_eq!(candidate.stage, Stage::AudioHandoff);
    let budget = audio::handoff_budget(100, 150);
    assert!(budget > Duration::from_secs(3));
    assert!(
        candidate
            .deadline
            .is_some_and(|deadline| deadline >= retired_at + budget),
        "the bound pays for the deeper reserve"
    );
    assert_eq!(
        status_rate(&fixture.server),
        Some(PlaybackRate::NORMAL),
        "the status keeps what is audible until the actor reports"
    );

    events
        .send(AudioEvent::RateApplied {
            request: nonzero(7).unwrap(),
            rate: 300,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        status_rate(&fixture.server),
        Some(PlaybackRate::NORMAL),
        "another request's report is not this slot's"
    );
    events
        .send(AudioEvent::RateApplied {
            request: nonzero(100).unwrap(),
            rate: 150,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        status_rate(&fixture.server),
        PlaybackRate::from_hundredths(150)
    );
    // An off-grid report (a newer actor) is no applied rate, not an error.
    events
        .send(AudioEvent::RateApplied {
            request: nonzero(100).unwrap(),
            rate: 401,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(status_rate(&fixture.server), None);
}

/// An independent replacement refused before its producer retirement never
/// moved the running generation's rate (decision
/// `audio/independent-rate-at-retirement`): the rate waits in the slot for
/// the retirement. Through each refusal before it — the manager's
/// (`cancel_controller_candidate`), the actor's (`CandidateFailed`) and a
/// missing retirement fence of the old visual — the output's one actor gets
/// no `SetRate` and no producer retirement, and sound, slot rate and
/// `applied_playback_rate` stay 1x after the cancellation ACK.
#[test]
fn an_independent_replacement_refused_before_retirement_sends_no_rate() {
    use wlr_control::protocol::PlaybackRate;
    #[derive(Clone, Copy, Debug)]
    enum Refusal {
        Manager,
        Actor,
        NoRetirementFence,
    }
    for refusal in [Refusal::Manager, Refusal::Actor, Refusal::NoRetirementFence] {
        let mut fixture = Fixture::new();
        let mut assignment = fixture.assignment("A");
        fixture.server.set_test_volume(&assignment, 100, false);
        fixture.install(vec![assignment.clone()]);
        let (mut old, _old_peer) = fixture.cpu_worker("A");
        old.ticket.request = 100;
        old.audio_hosted = true;
        old.visual = crate::manager_runtime::VisualRecord::reported(
            binding(),
            !matches!(refusal, Refusal::NoRetirementFence),
        );
        let (mut candidate, _candidate_peer) = fixture.cpu_worker("A");
        let now = Instant::now();
        let first = fixture.server.state.begin(assignment.clone(), now).unwrap();
        let ticket = fixture
            .server
            .state
            .observed_connection(
                "A",
                first.request,
                1,
                Some(now + crate::manager::worker_prepare_limit(None)),
            )
            .unwrap();
        candidate.ticket = ticket;
        candidate.audio_hosted = true;
        candidate.stage = Stage::Prepared;
        let (output, events, commands) = audio::Output::cpu_channel();
        let mut live = slot(output, &assignment, 100);
        live.phase = Phase::Live;
        fixture.server.audio.insert("A".into(), live);
        fixture.server.active.insert("A".into(), old);
        fixture.server.candidates.insert("A".into(), candidate);

        assignment.playback_rate = PlaybackRate::from_hundredths(150);
        fixture
            .server
            .prepare_controller_audio(&assignment, ticket, "0123456789abcdef0123456789abcdef")
            .unwrap();
        assert_eq!(drained(&commands), ["prepare"], "{refusal:?}");
        let request = nonzero(ticket.request).unwrap();
        match refusal {
            Refusal::Manager => fixture.server.cancel_controller_candidate("A"),
            Refusal::Actor => events
                .send(AudioEvent::CandidateFailed {
                    request,
                    reason: "decoder failed".into(),
                })
                .unwrap(),
            Refusal::NoRetirementFence => {
                events.send(AudioEvent::CandidateReady(request)).unwrap();
                events.send(AudioEvent::ReserveReady(request)).unwrap();
            }
        }
        fixture.server.poll_controller_audio().unwrap();
        events
            .send(AudioEvent::CandidateCancelled {
                request,
                epoch: request,
            })
            .unwrap();
        fixture.server.poll_controller_audio().unwrap();

        let sent = drained(&commands);
        assert!(
            !sent
                .iter()
                .any(|command| command.starts_with("set-rate")
                    || command.starts_with("retire-producer")),
            "{refusal:?}: the running generation's rate never moved: {sent:?}"
        );
        let slot = &fixture.server.audio["A"];
        assert_eq!(
            slot.test_view(),
            ("Live".to_owned(), 100, 100, false),
            "{refusal:?}"
        );
        assert_eq!(
            (slot.rate, slot.cut_rate),
            (wlr_audio::tempo::RATE_ONE, None),
            "{refusal:?}: the refused rate is dropped, not kept for later"
        );
        assert_eq!(
            slot.applied_playback_rate(),
            Some(PlaybackRate::NORMAL),
            "{refusal:?}"
        );
    }
}

/// A Shared group's candidate prepares for up to the group's prepare
/// deadline while the running generation plays: its rate waits for the cut
/// (decision `audio/group-rate-at-cut`). The group's one actor gets no
/// `SetRate` while the candidate prepares, so the running sound keeps its
/// rate under its picture and `applied_playback_rate` stays 1x. The rate
/// reaches the actor at `handoff_group_audio`, before the producer
/// retirement, and the status follows once the actor reports it heard.
#[test]
fn a_group_candidate_rate_waits_for_the_cut() {
    use wlr_control::protocol::PlaybackRate;
    let mut fixture = Fixture::new();
    let mut assignment = fixture.assignment("A");
    assignment.output = DESK.into();
    fixture.server.set_test_volume(&assignment, 100, false);
    assignment.playback_rate = PlaybackRate::from_hundredths(150);
    let (output, events, commands) = audio::Output::cpu_channel();
    fixture.server.audio.insert(
        DESK.into(),
        Slot::test_live(output, &assignment.project, None, 100),
    );
    let applied = |server: &Server| server.audio[DESK].applied_playback_rate();
    let candidate = nonzero(200).unwrap();

    fixture
        .server
        .prepare_controller_audio(
            &assignment,
            Ticket {
                request: 200,
                connection: 0,
            },
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
    assert_eq!(
        drained(&commands),
        ["prepare"],
        "the running generation keeps its rate while the candidate prepares"
    );
    events.send(AudioEvent::CandidateReady(candidate)).unwrap();
    events.send(AudioEvent::ReserveReady(candidate)).unwrap();
    for _ in 0..3 {
        fixture.server.poll_controller_audio().unwrap();
    }
    assert!(drained(&commands).is_empty());
    assert_eq!(applied(&fixture.server), Some(PlaybackRate::NORMAL));

    fixture.server.handoff_group_audio(DESK, 100, 200).unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        drained(&commands),
        ["set-rate:150", "retire-producer:200"],
        "the rate moves with the cut, before the producer retires"
    );
    events
        .send(AudioEvent::ProducerJoined {
            request: candidate,
            epoch: nonzero(100).unwrap(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    let cut = audio::CutReceipt::parse(
        &json!({"request":200,"generation":1,"output_frame":97440,
        "epoch":200,"origin":0,"ordinal":204}),
        200,
    )
    .unwrap();
    events.send(AudioEvent::Cut(cut)).unwrap();
    events
        .send(AudioEvent::RateApplied {
            request: candidate,
            rate: 150,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        fixture.server.audio[DESK].test_view(),
        ("Live".to_owned(), 200, 200, false)
    );
    assert_eq!(applied(&fixture.server), PlaybackRate::from_hundredths(150));
}

/// A refused group candidate never moved the running generation's rate: it
/// was held for the cut (decision `audio/group-rate-at-cut`). Sound, hosted
/// picture and `applied_playback_rate` stay 1x through both refusals, the
/// manager's (`release_group_audio`) and the actor's (`CandidateFailed`);
/// the give-back on cancel (`restore_active_rate`) has nothing to send.
#[test]
fn a_refused_group_candidate_keeps_the_running_rate() {
    use wlr_control::protocol::PlaybackRate;
    let mut fixture = Fixture::new();
    let mut assignment = fixture.assignment("A");
    assignment.output = DESK.into();
    fixture.server.set_test_volume(&assignment, 100, false);
    assignment.playback_rate = PlaybackRate::from_hundredths(150);
    let (output, events, commands) = audio::Output::cpu_channel();
    fixture.server.audio.insert(
        DESK.into(),
        Slot::test_live(output, &assignment.project, None, 100),
    );
    let applied = |server: &Server| server.audio[DESK].applied_playback_rate();

    for (candidate, refused_by_actor) in [(200, false), (201, true)] {
        fixture
            .server
            .prepare_controller_audio(
                &assignment,
                Ticket {
                    request: candidate,
                    connection: 0,
                },
                "0123456789abcdef0123456789abcdef",
            )
            .unwrap();
        assert_eq!(drained(&commands), ["prepare"]);

        if refused_by_actor {
            events
                .send(AudioEvent::CandidateFailed {
                    request: nonzero(candidate).unwrap(),
                    reason: "decoder failed".into(),
                })
                .unwrap();
        } else {
            fixture.server.release_group_audio(DESK, candidate);
        }
        events
            .send(AudioEvent::CandidateCancelled {
                request: nonzero(candidate).unwrap(),
                epoch: nonzero(candidate).unwrap(),
            })
            .unwrap();
        fixture.server.poll_controller_audio().unwrap();
        let sent = drained(&commands);
        assert!(
            !sent.iter().any(|command| command.starts_with("set-rate")),
            "the running generation's rate never moved: {sent:?}"
        );
        assert_eq!(
            fixture.server.audio[DESK].test_view(),
            ("Live".to_owned(), 100, 100, false)
        );
        assert_eq!(applied(&fixture.server), Some(PlaybackRate::NORMAL));
    }
}

/// Shared group `desk`'s sound slot: running generation 100 plays, the
/// make-before-break candidate 200 prepares its source in the same actor
/// (decisions `shared/group-make-before-break` and `audio/owner-per-group`).
const DESK: &str = "@shared:desk";

#[test]
fn shared_first_frame_survives_an_actor_that_reported_no_sources_and_ended() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let (mut worker, mut peer) = fixture.cpu_worker(DESK);
    worker.ticket.request = 100;
    worker.stage = Stage::Confirming;
    worker.audio_hosted = true;
    let server = &mut fixture.server;
    server.active.insert(DESK.into(), worker);

    let (output, events, commands) = audio::Output::cpu_channel();
    let mut initial = slot(output, &assignment, 100);
    initial.phase = Phase::Initial;
    initial.initial_presented = false;
    // The first-frame notification sends the changed mute before InitialPresented.
    initial.sent_desktop_muted = !server.desktop.muted();
    server.audio.insert(DESK.into(), initial);
    events
        .send(AudioEvent::NoSources(nonzero(100).unwrap()))
        .unwrap();
    drop(events);
    drop(commands);

    server.group_audio_presented(DESK, 100).unwrap();
    assert!(server.audio[DESK].pending.is_empty());
    assert!(!server.audio[DESK].no_sources);
    assert!(sent_commands(&mut peer).is_empty());

    server.poll_controller_audio().unwrap();
    let initial = server.audio.get_mut(DESK).unwrap();
    assert!(initial.no_sources);
    assert!(initial.failure.is_none());
    assert!(!server.active[DESK].audio_hosted);
    assert_eq!(sent_commands(&mut peer), ["audio-none"]);

    initial.output.cpu_retirement(None);
    let deadline = Instant::now() + Duration::from_secs(1);
    while server.audio.contains_key(DESK) {
        server.poll_controller_audio().unwrap();
        assert!(Instant::now() < deadline, "empty audio actor never retired");
        thread::yield_now();
    }
    assert!(sent_commands(&mut peer).is_empty());
    assert!(server.active[DESK].error.is_none());
    assert!(server.group_audio_ready(DESK));
    assert!(server.group_audio_live(DESK));
}

#[test]
fn shared_first_frame_still_fails_if_the_actor_did_not_end_cleanly_for_its_request() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let request = nonzero(100).unwrap();
    for reports in [
        vec![],
        vec![AudioEvent::Fault("decoder failed".into())],
        vec![AudioEvent::NoSources(nonzero(99).unwrap())],
        vec![
            AudioEvent::NoSources(request),
            AudioEvent::Fault("retirement failed".into()),
        ],
    ] {
        let (output, events, commands) = audio::Output::cpu_channel();
        let mut initial = slot(output, &assignment, request.get());
        initial.phase = Phase::Initial;
        initial.initial_presented = false;
        fixture.server.audio.insert(DESK.into(), initial);
        for report in reports {
            events.send(report).unwrap();
        }
        drop(events);
        drop(commands);

        let fault = fixture
            .server
            .group_audio_presented(DESK, request.get())
            .unwrap_err();
        assert_eq!(fault.to_string(), "owned audio actor ended");
    }
}

fn group_slot(
    fixture: &mut Fixture,
) -> (
    std::sync::mpsc::SyncSender<AudioEvent>,
    std::sync::mpsc::Receiver<AudioCommand>,
) {
    let (output, events, commands) = audio::Output::cpu_channel();
    let project = fixture.root.join("project-A");
    if !project.exists() {
        fixture.assignment("A");
    }
    let mut slot = Slot::test_live(output, &project, None, 100);
    slot.request = 200;
    slot.phase = Phase::Preparing;
    slot.ready = false;
    slot.reserve_ready = false;
    fixture.server.audio.insert(DESK.into(), slot);
    (events, commands)
}

fn drained(commands: &std::sync::mpsc::Receiver<AudioCommand>) -> Vec<String> {
    commands
        .try_iter()
        .map(|command| match command {
            AudioCommand::Stop => "stop".into(),
            AudioCommand::InitialPresented(request) => format!("initial-presented:{request}"),
            AudioCommand::Prepare(_) => "prepare".into(),
            AudioCommand::CancelPreparation(request) => format!("cancel:{request}"),
            AudioCommand::RetireProducer(request) => format!("retire-producer:{request}"),
            AudioCommand::VisualWindow { request, deadline } => {
                assert!(
                    deadline > Instant::now() && deadline <= Instant::now() + VISUAL_CUT_BUDGET,
                    "the cut window is the independent output's"
                );
                format!("window:{request}")
            }
            AudioCommand::VisualWithdrawn(request) => format!("withdrawn:{request}"),
            AudioCommand::FreshSubmit(request) => format!("fresh-submit:{request}"),
            AudioCommand::Pause(paused) => format!("pause:{paused}"),
            AudioCommand::SetGain(_) => "set-gain".into(),
            AudioCommand::SetMuted(muted) => format!("mute:{muted}"),
            AudioCommand::SetRate(rate) => format!("set-rate:{rate}"),
        })
        .collect()
}

/// The candidate's prepared sound stays silent next to the running
/// generation; `handoff_group_audio` at `RetiringOld` cuts it in through the
/// independent output's handoff (producer retirement, cut window, one cut
/// frame), and the group's one analysis capture moves with it at the cut.
#[test]
fn group_candidate_sound_is_silent_until_handoff_then_cuts_once() {
    let mut fixture = Fixture::new();
    let (events, commands) = group_slot(&mut fixture);
    let candidate = nonzero(200).unwrap();
    events.send(AudioEvent::CandidateReady(candidate)).unwrap();
    events.send(AudioEvent::ReserveReady(candidate)).unwrap();
    for _ in 0..3 {
        fixture.server.poll_controller_audio().unwrap();
    }
    assert!(
        drained(&commands).is_empty(),
        "a prepared candidate never retires the running sound by itself"
    );
    let slot = &fixture.server.audio[DESK];
    assert_eq!((slot.phase, slot.active_request), (Phase::Preparing, 100));
    assert!(
        fixture.server.group_audio_ready(DESK),
        "silence holds no Activate"
    );
    fixture.server.group_audio_presented(DESK, 200).unwrap();
    assert!(
        !fixture.server.group_audio_live(DESK),
        "the candidate's first frames do not start its sound"
    );
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(100));

    fixture.server.handoff_group_audio(DESK, 100, 200).unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(drained(&commands), ["retire-producer:200"]);
    assert_eq!(fixture.server.audio[DESK].phase, Phase::RetiringProducer);
    assert_eq!(
        fixture.server.group_analysis_owner(DESK),
        Some(100),
        "the old sound and its capture run until the cut"
    );

    events
        .send(AudioEvent::ProducerJoined {
            request: candidate,
            epoch: nonzero(100).unwrap(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(
        drained(&commands),
        ["withdrawn:200", "window:200", "fresh-submit:200"],
        "members already switched: no visual withdrawal is awaited"
    );
    assert_eq!(fixture.server.audio[DESK].phase, Phase::AwaitCut);
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(100));

    let cut = audio::CutReceipt::parse(
        &json!({"request":200,"generation":1,"output_frame":97440,
        "epoch":200,"origin":0,"ordinal":204}),
        200,
    )
    .unwrap();
    events.send(AudioEvent::Cut(cut)).unwrap();
    fixture.server.poll_controller_audio().unwrap();
    let slot = &fixture.server.audio[DESK];
    assert_eq!(
        (slot.phase, slot.active_request, slot.request),
        (Phase::Live, 200, 200)
    );
    assert!(slot.critical_deadline.is_none() && slot.settled());
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(200));
    assert!(fixture.server.group_audio_live(DESK));
    fixture.server.group_audio_presented(DESK, 200).unwrap();
    // Repeating the handoff after the cut changes nothing.
    fixture.server.handoff_group_audio(DESK, 100, 200).unwrap();
    assert!(drained(&commands).is_empty());
}

/// A refused candidate — its own sound failed, or chunk 2 aborts it —
/// releases only its prepared source; the running generation's sound and
/// capture are never stopped.
#[test]
fn refused_group_candidate_releases_only_its_sound() {
    let mut fixture = Fixture::new();
    let (events, commands) = group_slot(&mut fixture);
    let candidate = nonzero(200).unwrap();
    events
        .send(AudioEvent::CandidateFailed {
            request: candidate,
            reason: "candidate decode failure".into(),
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    assert_eq!(fixture.server.audio[DESK].phase, Phase::Cancelling);
    events
        .send(AudioEvent::CandidateCancelled {
            request: candidate,
            epoch: candidate,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    let slot = &fixture.server.audio[DESK];
    assert_eq!(
        (slot.phase, slot.active_request, slot.request),
        (Phase::Live, 100, 100)
    );
    assert!(slot.failure.is_some(), "the refusal is diagnosed");
    assert!(
        drained(&commands).is_empty(),
        "the actor cancelled it itself"
    );
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(100));

    // Abort by the candidate lifecycle: only its preparation is cancelled.
    let (events, commands) = group_slot(&mut fixture);
    fixture.server.release_group_audio(DESK, 200);
    assert_eq!(drained(&commands), ["cancel:200"]);
    assert_eq!(fixture.server.audio[DESK].phase, Phase::Cancelling);
    events
        .send(AudioEvent::CandidateCancelled {
            request: candidate,
            epoch: candidate,
        })
        .unwrap();
    fixture.server.poll_controller_audio().unwrap();
    let slot = &fixture.server.audio[DESK];
    assert_eq!((slot.phase, slot.active_request), (Phase::Live, 100));
    assert!(slot.settled(), "the running sound was never stopped");
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(100));
    // The running generation's own release stops the group's actor.
    fixture.server.release_group_audio(DESK, 100);
    assert_eq!(fixture.server.audio[DESK].phase, Phase::Stopping);
}

/// One analysis capture per group: exactly one generation owns it at every
/// step, a silent candidate ends the old sound with the old generation, and
/// a handoff from a generation that does not own the sound is refused.
#[test]
fn group_analysis_capture_has_one_owner_through_the_handoff() {
    let mut fixture = Fixture::new();
    let (_events, commands) = group_slot(&mut fixture);
    assert!(fixture.server.handoff_group_audio(DESK, 150, 200).is_err());
    assert!(fixture.server.handoff_group_audio(DESK, 100, 300).is_err());
    assert!(fixture.server.handoff_group_audio("A", 100, 200).is_err());
    assert_eq!(fixture.server.group_analysis_owner(DESK), Some(100));
    assert!(drained(&commands).is_empty());
    // A candidate without sound: the old sound retires with its generation.
    let slot = fixture.server.audio.get_mut(DESK).unwrap();
    slot.request = 100;
    slot.phase = Phase::Live;
    fixture.server.handoff_group_audio(DESK, 100, 200).unwrap();
    assert_eq!(fixture.server.audio[DESK].phase, Phase::Stopping);
    assert_eq!(
        fixture.server.group_analysis_owner(DESK),
        None,
        "the retiring actor owns no capture; the running group owns it"
    );
}

/// Decision `protocol/status-error-codes`: an independent output whose sound
/// was detached after its failures warns in `last_failure` with the code
/// `audio-disabled-after-failures`, as each output of a silenced Shared
/// process does; `audio.state` stays `disabled`.
#[test]
fn status_code_independent_output_without_sound_warns_in_last_failure() {
    use wlr_control::protocol::{AudioState, ProblemCode, Stage as WireStage};
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, _peer) = fixture.cpu_worker("A");
    worker.stage = Stage::Active;
    worker.audio_detached = Some(Detached {
        reason: "audio timeout: opening playback stream".into(),
        since: Instant::now(),
    });
    fixture.server.active.insert("A".into(), worker);
    let status = fixture
        .server
        .wire_status(&mut crate::manager_runtime::control::WireCache::default());
    let a = status.outputs.iter().find(|o| o.name == "A").unwrap();
    assert_ne!(a.stage, WireStage::RecoveryRequired);
    assert_eq!(a.recovery, None, "a warning, not a recovery");
    let warning = a.last_failure.as_ref().expect("the warning shows");
    assert_eq!(warning.code, ProblemCode::AudioDisabledAfterFailures);
    assert!(
        warning
            .message
            .as_deref()
            .is_some_and(|message| message.contains("opening playback stream")),
        "{warning:?}"
    );
    assert_eq!(
        status.wallpapers[0].sound.as_ref().map(|sound| sound.state),
        Some(AudioState::Disabled)
    );
    // Without the detached sound there is no warning.
    fixture.server.active.get_mut("A").unwrap().audio_detached = None;
    let status = fixture
        .server
        .wire_status(&mut crate::manager_runtime::control::WireCache::default());
    let a = status.outputs.iter().find(|o| o.name == "A").unwrap();
    assert_eq!(a.last_failure, None);
}

/// Commands the peer of a worker has received so far, by name.
#[cfg(target_os = "linux")]
fn worker_commands(peer: &mut UnixStream) -> Vec<String> {
    use std::io::Read;
    peer.set_nonblocking(true).unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        match peer.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("reading worker commands: {error}"),
        }
    }
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            serde_json::from_slice::<serde_json::Value>(line).unwrap()["command"]
                .as_str()
                .map(str::to_owned)
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn pause_outputs(server: &mut Server, outputs: &[&str], paused: bool) {
    let names: Vec<String> = outputs.iter().map(|name| (*name).to_owned()).collect();
    server.desktop.manual(&names, paused).unwrap();
    server.poll_desktop_policy().unwrap();
}

/// The sound holder A pauses (fullscreen, manual pause…) while its
/// wallpaper is visible on B: the sound moves to B by the handover
/// (decision `audio/manager-sound-handover`); A's resume leaves it there.
#[test]
#[cfg(target_os = "linux")]
fn a_paused_sound_holder_hands_its_sound_to_a_visible_output() {
    let mut handover = SoundHandoverFixture::new(true);
    let (successor, _peer) = handover.fixture.cpu_worker("B");
    seam::hand_in_output_candidate(successor);
    let server = &mut handover.fixture.server;
    worker_commands(&mut handover.leaving_peer);

    pause_outputs(server, &["A"], true);
    assert_eq!(
        server.audio.keys().map(String::as_str).collect::<Vec<_>>(),
        ["B"],
        "the sound moves to the visible output"
    );
    assert_eq!(server.audio["B"].actor_epoch, 100);
    assert!(!drained(&handover.commands).contains(&"pause:true".to_owned()));
    // A keeps its picture, now on local time without sound.
    let paused = &server.active["A"];
    assert_eq!(paused.ticket.request, 100);
    assert!(!paused.audio_hosted);
    assert!(worker_commands(&mut handover.leaving_peer).contains(&"audio-detach".to_owned()));
    let ticket = server.candidates["B"].ticket;
    let _clock = handover.prepare(ticket);

    // The resume of A takes nothing back.
    let server = &mut handover.fixture.server;
    pause_outputs(server, &["A"], false);
    assert_eq!(
        server.audio.keys().map(String::as_str).collect::<Vec<_>>(),
        ["B"]
    );
    assert_eq!(
        server
            .candidates
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["B"]
    );
    assert!(!server.active["A"].audio_hosted);
}

/// Without a visible output for the wallpaper the paused holder keeps its
/// sound and pauses it in place.
#[test]
#[cfg(target_os = "linux")]
fn a_paused_sound_holder_without_a_visible_output_pauses_in_place() {
    let mut handover = SoundHandoverFixture::new(true);
    let server = &mut handover.fixture.server;
    pause_outputs(server, &["A", "B"], true);
    assert_eq!(
        server.audio.keys().map(String::as_str).collect::<Vec<_>>(),
        ["A"]
    );
    assert!(server.candidates.is_empty());
    assert!(server.active["A"].audio_hosted);
    assert!(drained(&handover.commands).contains(&"pause:true".to_owned()));
}
