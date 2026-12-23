//! A compositor that crashes and starts again on the same display
//! (decision `manager/compositor-loss-is-a-restart`): the outputs whose
//! processes ended with it come back, and nothing is launched before a
//! compositor answers. CPU workers and a watch snapshot fed by hand.

use super::*;
use group_runtime::transitions::seam;
use output_registry::server_tests::played::{
    display_answers, no_display, report as watch, report_later,
};
use wlr_control::protocol::{Event, ProblemCode, Stage as WireStage, TransactionPhase};
use wlr_platform::{OutputsSnapshot, WatchedOutputs};

/// Longer than every backoff between two attempts.
const PAST_BACKOFF: Duration = Duration::from_secs(9);

fn compositor_gone(server: &mut Server) {
    watch(server, WatchedOutputs::CompositorLost);
}

fn compositor_back(server: &mut Server) {
    watch(server, WatchedOutputs::Connected(Vec::new()));
}

fn monitor_a() -> wlr_platform::OutputDescription {
    wlr_platform::OutputDescription {
        name: "A".into(),
        description: None,
        make: None,
        model: None,
        logical: None,
        physical: None,
        scale: 1.0,
        scale_source: wlr_platform::ScaleSource::Integer,
        refresh_mhz: None,
        transform: wlr_platform::OutputTransform::Normal,
    }
}

/// Output `A` assigned and enabled, on a manager that can prove retirement.
fn desk() -> Fixture {
    desk_of(&["A"])
}

/// [`desk`] with `names` assigned and enabled, each with its own wallpaper.
fn desk_of(names: &[&str]) -> Fixture {
    let mut fixture = Fixture::new();
    let assignments = names.iter().map(|name| fixture.scene_assignment(name));
    let assignments = assignments.collect();
    fixture.install(assignments);
    fixture.server.recovery.test_capability(&fixture.root);
    fixture.server.enabled = names.iter().map(|name| (*name).to_owned()).collect();
    compositor_back(&mut fixture.server);
    seam::record_separate_starts();
    fixture
}

/// The process on `A`; it ends when told to, reporting `receipt` first.
fn show(fixture: &mut Fixture) -> UnixStream {
    let (mut worker, peer) = fixture.failing_worker("A");
    let server = &mut fixture.server;
    let assignment = server.desired["A"].clone();
    server.state.recovered("A").unwrap();
    worker.ticket = server.state.begin(assignment, Instant::now()).unwrap();
    server.state.cancel("A");
    server
        .recovery
        .test_hold_removable_generation("A", worker.ticket, &fixture.root);
    server.state.outputs.get_mut("A").unwrap().running = true;
    server.active.insert("A".into(), worker);
    peer
}

/// The process of `A` ends with `cause` and is retired.
fn end(server: &mut Server, peer: &mut UnixStream, cause: Option<&str>) {
    let worker = server.active.get_mut("A").unwrap();
    let request = worker.ticket.request;
    let mut receipt = json!({"event":"retired","request":request,"clean":true,"ok":false,
        "error":"controlled failure"});
    if let Some(cause) = cause {
        receipt["cause"] = json!(cause);
    }
    send(peer, &receipt).unwrap();
    worker.owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.recovery.has_generation(request) {
        assert!(Instant::now() < deadline, "the process was not retired");
        server.poll().unwrap();
        thread::yield_now();
    }
    assert!(server.active.is_empty());
}

fn lose_compositor(server: &mut Server, peer: &mut UnixStream) {
    compositor_gone(server);
    end(server, peer, Some("compositor-lost"));
}

/// Outputs launched by the poll at `now`.
fn starts(server: &mut Server, now: Instant) -> Vec<String> {
    server.poll_owned_recovery_at(now).unwrap();
    seam::separate_starts()
        .into_iter()
        .map(|(output, _)| output)
        .collect()
}

fn start(server: &mut Server, name: &str) -> Result<()> {
    let request = Request::Start {
        outputs: outputs(Some(name)),
    };
    run_accepted(server, request).map(drop)
}

/// Output and message of every `failed` event so far.
fn failures(server: &Server) -> Vec<(String, String)> {
    let failed = server.events.iter().filter_map(|event| match event {
        Event::Transaction {
            output,
            phase: TransactionPhase::Failed,
            message,
            ..
        } => Some((output.clone(), message.clone().unwrap_or_default())),
        _ => None,
    });
    failed.collect()
}

#[test]
fn output_returns_once_the_compositor_is_back() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    let assignment = server.desired["A"].clone();
    lose_compositor(server, &mut peer);
    let due = Instant::now() + PAST_BACKOFF;
    assert!(
        starts(server, due).is_empty(),
        "nothing is launched on a dead display"
    );
    // Nothing to do until the watch reports: no timer runs meanwhile.
    assert_eq!(server.restart_deadline(due), None);
    assert!(server.state.outputs["A"].recovery_required.is_none());

    compositor_back(server);
    assert_eq!(starts(server, due), ["A"]);
    assert_eq!(server.desired["A"], assignment);
}

#[test]
fn output_waits_out_the_backoff_after_a_quick_restart() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    compositor_back(server);
    let now = Instant::now();
    assert!(starts(server, now).is_empty());
    assert!(server.restart_deadline(now).is_some());
    assert_eq!(starts(server, now + PAST_BACKOFF), ["A"]);
}

#[test]
fn output_the_user_stopped_stays_stopped() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    lose_compositor(&mut fixture.server, &mut peer);
    fixture.stop_request(Some("A")).unwrap();
    let server = &mut fixture.server;
    compositor_back(server);
    assert!(starts(server, Instant::now() + PAST_BACKOFF).is_empty());
    assert!(!server.enabled.contains("A"));
}

#[test]
fn start_while_the_compositor_is_away_waits_for_it() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    lose_compositor(&mut fixture.server, &mut peer);
    fixture.stop_request(Some("A")).unwrap();
    let server = &mut fixture.server;
    run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some("A")),
        },
    )
    .unwrap();
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    compositor_back(server);
    assert_eq!(starts(server, due), ["A"]);
}

/// Queues `request` as a client does and runs a few passes of the manager loop.
fn run_loop(server: &mut Server, request: Request) {
    let (queue, requests) = std::sync::mpsc::sync_channel(1);
    let receiver = ControlReceiver {
        receiver: requests,
        max_wait: ControlQueue::MANAGER.max_wait,
        waker: server.waker.clone(),
        clock: server.latency.clock.clone(),
    };
    let (stream, peer) = UnixStream::pair().unwrap();
    let client = thread::spawn(move || {
        let mut reader = FrameReader::new(peer);
        while let Some(frame) = reader.read::<ServerFrame>().unwrap() {
            if let ServerFrame::Offer { id, offer } = frame {
                let token = offer.token;
                write_frame(reader.get_mut(), &ClientFrame::Accept { id, token }).unwrap();
            }
        }
    });
    let incoming = control::Incoming::Request {
        contract: wlr_control::protocol::Contract::PROTOCOL,
        id: 1,
        request,
        real_since: Instant::now(),
    };
    let since = server.latency.clock.now();
    let queued = Queued {
        stream,
        since,
        incoming,
    };
    assert!(queue.send(queued).is_ok());
    let mut inputs = event_loop::LoopInputs {
        receiver: &receiver,
        signals: None,
        accept: None,
        endpoint: None,
    };
    let hub = std::sync::Arc::new(control::Hub::new(control::initial_snapshot(server)));
    let mut publisher = control::Publisher::new(hub);
    let stop = wlr_platform::StopToken::default();
    let passes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let (counted, ended) = (std::sync::Arc::clone(&passes), stop.clone());
    let waker = server.waker.clone();
    let watchdog = thread::spawn(move || {
        while counted.load(std::sync::atomic::Ordering::Relaxed) < 4 {
            waker.wake();
            thread::sleep(Duration::from_millis(2));
        }
        ended.stop();
        waker.wake();
    });
    event_loop::run(server, &mut inputs, &mut publisher, &stop, &passes).unwrap();
    watchdog.join().unwrap();
    client.join().unwrap();
}

/// The session ended and the next one answers, but the manager has not read
/// the end when the command comes: the command belongs to the next session.
#[test]
fn a_command_does_not_overtake_the_end_of_the_session() {
    let mut fixture = desk_of(&["A", "B"]);
    let server = &mut fixture.server;
    report_later(server, WatchedOutputs::SessionOver);
    display_answers(server, OutputsSnapshot::default());
    let request = Request::Start {
        outputs: outputs(Some("A")),
    };
    run_loop(server, request);
    assert_eq!(failures(server), []);
    assert!(server.rejections.owes("A"));
    assert!(!server.launches_wait_for_display());
    let started = seam::separate_starts().into_iter().map(|(name, _)| name);
    assert_eq!(started.collect::<Vec<_>>(), ["A"]);
}

/// The service outlived its session: nothing returns by itself. A command of
/// the user connects to the next session, which often takes the same display
/// name, and from then on everything works as after a start of the manager.
#[test]
fn a_command_in_the_next_session_brings_the_wallpapers_back() {
    let mut fixture = desk_of(&["A", "B"]);
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    let old_watch = 7;
    for _ in 1..old_watch {
        watch(server, WatchedOutputs::CompositorLost);
    }
    watch(server, WatchedOutputs::SessionOver);
    // The next session is there, but nobody has asked for a wallpaper.
    display_answers(server, OutputsSnapshot::default());
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    assert_eq!(server.restart_deadline(due), None);

    start(server, "B").unwrap();
    assert_eq!(starts(server, due), ["B", "A"], "A was enabled all along");

    // The new watch counts its snapshots anew: its loss is seen, and a
    // failure restarts as in any session.
    server.state.cancel("A");
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    let due = Instant::now() + PAST_BACKOFF;
    assert_eq!(starts(server, due).len(), 2);
    compositor_back(server);
    assert_eq!(starts(server, due), ["B", "A", "A"]);
}

/// The new watch can reach the revision at which the old one ended.
#[test]
fn the_first_snapshot_of_the_next_session_is_not_taken_for_the_last_one() {
    let mut fixture = desk();
    let server = &mut fixture.server;
    watch(server, WatchedOutputs::SessionOver);
    display_answers(
        server,
        OutputsSnapshot {
            // `desk` and the end of the session were one snapshot each.
            revision: 2,
            outputs: WatchedOutputs::Connected(vec![monitor_a()]),
        },
    );
    start(server, "A").unwrap();
    server.poll_outputs().unwrap();
    assert_eq!(server.seen_outputs.connected("A"), Some(true));
}

/// Accepted within the pause of a restart, right after the session ended.
#[test]
fn a_start_during_the_backoff_of_an_ended_session_is_carried_out() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    watch(server, WatchedOutputs::SessionOver);
    display_answers(server, OutputsSnapshot::default());
    start(server, "A").unwrap();
    let now = Instant::now();
    assert!(starts(server, now).is_empty(), "the pause still counts");
    assert!(server.restart_deadline(now).is_some());
    assert_eq!(starts(server, now + PAST_BACKOFF), ["A"]);
    assert!(server.rejections.owes("A"));
}

/// No session answers: the change ends at once instead of starting a process
/// on a dead display, and the next command that finds one shows it.
#[test]
fn a_command_without_a_display_ends_failed_and_starts_nothing() {
    let mut fixture = desk_of(&["A", "B"]);
    let server = &mut fixture.server;
    server.enabled.clear();
    watch(server, WatchedOutputs::SessionOver);
    no_display(server);
    start(server, "A").unwrap();
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    let failed = failures(server);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].0, "A");
    assert!(failed[0].1.contains("no Wayland display"), "{failed:?}");
    let shown = server.state.outputs["A"].last_failure.as_ref().unwrap();
    assert_eq!(shown.code, ProblemCode::LaunchFailed);
    assert_eq!(shown.message.as_deref(), Some(failed[0].1.as_str()));
    assert!(!server.rejections.owes("A"));
    assert!(server.enabled.contains("A"));

    display_answers(server, OutputsSnapshot::default());
    start(server, "B").unwrap();
    let mut started = starts(server, due);
    started.sort();
    assert_eq!(started, ["A", "B"]);
    assert_eq!(failures(server).len(), 1);
}

/// A command that shows nothing leaves an ended session alone.
#[test]
fn stop_after_the_session_does_not_look_for_a_display() {
    let mut fixture = desk_of(&["A", "B"]);
    let mut peer = show(&mut fixture);
    lose_compositor(&mut fixture.server, &mut peer);
    watch(&mut fixture.server, WatchedOutputs::SessionOver);
    display_answers(&mut fixture.server, OutputsSnapshot::default());
    fixture.stop_request(Some("B")).unwrap();
    assert!(starts(&mut fixture.server, Instant::now() + PAST_BACKOFF).is_empty());
}

/// Accepted while the compositor was away, then the session ended: the change
/// gets its event, and its launch does not run on the dead display.
#[test]
fn a_launch_that_waited_for_the_compositor_ends_with_the_session() {
    let mut fixture = desk();
    let server = &mut fixture.server;
    compositor_gone(server);
    start(server, "A").unwrap();
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    assert!(server.rejections.owes("A"));
    assert!(failures(server).is_empty());

    watch(server, WatchedOutputs::SessionOver);
    assert!(starts(server, due).is_empty(), "the display is dead");
    let failed = failures(server);
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert!(failed[0].1.contains("session ended"), "{failed:?}");
    assert!(server.enabled.contains("A"), "the intent stays");
}

/// The idle source followed the ended session: the command that finds the
/// next one starts it anew, once.
#[test]
fn the_idle_source_follows_the_next_session() {
    use crate::config::power::{Action, ManagerPower};
    use desktop_signals::IdleEndpoint;
    use wlr_platform::desktop::IdleSource;

    let mut fixture = desk();
    let bus = fixture.root.join("bus");
    let listener = std::os::unix::net::UnixListener::bind(&bus).unwrap();
    listener.set_nonblocking(true).unwrap();
    let connection = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok((stream, _)) = listener.accept() {
                return stream;
            }
            assert!(Instant::now() < deadline, "no idle source connected");
            thread::sleep(Duration::from_millis(5));
        }
    };
    let server = &mut fixture.server;
    server.signals.environment_mut().idle = Some(IdleEndpoint::Desktop(IdleSource::Mutter(bus)));
    let idle = ManagerPower {
        idle: Action::Pause,
        ..ManagerPower::default()
    };
    server.desktop.set_manager(idle).unwrap();
    server
        .configure_desktop(desktop_policy::Mode::Auto)
        .unwrap();
    let first = connection();
    watch(server, WatchedOutputs::SessionOver);
    display_answers(server, OutputsSnapshot::default());

    start(server, "A").unwrap();
    let second = connection();
    start(server, "A").unwrap();
    assert!(listener.accept().is_err(), "the display was already found");
    drop((first, second));
}

/// A process that crashed on its own just before the compositor did.
#[test]
fn ordinary_restart_waits_for_the_compositor_too() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    end(server, &mut peer, None);
    compositor_gone(server);
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    compositor_back(server);
    assert_eq!(starts(server, due), ["A"]);
}

/// A process that crashed and is started again by the manager: other programs
/// see a change on its way, not a failure somebody has to deal with.
#[test]
fn a_crash_with_a_restart_ahead_is_no_failure_over_the_core() {
    use wlr_control::protocol::core::{CoreStage, CoreState};
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    watch(server, WatchedOutputs::Connected(vec![monitor_a()]));
    server.active.get_mut("A").unwrap().stage = Stage::Active;
    let stage = |server: &Server| {
        let status = server.wire_status(&mut control::WireCache::default());
        assert_ne!(status.outputs[0].stage, WireStage::RecoveryRequired);
        CoreState::from(&status).outputs[0].stage
    };
    assert_eq!(stage(server), CoreStage::Active);
    end(server, &mut peer, None);
    assert!(server.recovery.retry_pending("A"));
    assert_eq!(stage(server), CoreStage::Pending);
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, Instant::now()).is_empty(), "in the backoff");
    assert_eq!(stage(server), CoreStage::Pending);
    assert_eq!(starts(server, due), ["A"]);
    assert_eq!(stage(server), CoreStage::Pending);
}

#[test]
fn compositor_that_keeps_crashing_ends_the_restarts() {
    let mut fixture = desk();
    for loss in 1..=5 {
        let mut peer = show(&mut fixture);
        let server = &mut fixture.server;
        lose_compositor(server, &mut peer);
        compositor_back(server);
        let due = Instant::now() + PAST_BACKOFF;
        assert_eq!(
            starts(server, due).len(),
            if loss < 5 { loss } else { 4 },
            "loss {loss}"
        );
        server.state.cancel("A");
    }
    let server = &mut fixture.server;
    let status = server.wire_status(&mut control::WireCache::default());
    let output = &status.outputs[0];
    assert_eq!(output.stage, WireStage::RecoveryRequired);
    let recovery = output.recovery.as_ref().unwrap();
    assert_eq!(recovery.code, ProblemCode::RestartExhausted);
    let message = recovery.message.as_deref().unwrap();
    assert!(message.contains("compositor"), "{message}");
    assert!(message.contains("5 failures in a row"), "{message}");

    // `recover` begins anew.
    run_accepted(
        server,
        Request::Recover {
            outputs: outputs(Some("A")),
        },
    )
    .unwrap();
    assert_eq!(starts(server, Instant::now() + PAST_BACKOFF).len(), 5);
}

/// The end of a session: the service stops while the compositor is away.
#[test]
fn service_stops_cleanly_without_a_compositor() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    assert!(server.quiesce_ready(false).unwrap().is_some());
    server
        .terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    let saved = recovery_state(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(saved["runtime_active"], false);
    assert_eq!(saved["enabled"], json!(["A"]));
    assert!(saved["failures"]["A"].get("recovery_required").is_none());
}

/// The process of an accepted change was lost before its first frame.
#[test]
fn change_in_progress_is_shown_by_the_next_compositor() {
    let mut fixture = desk();
    let (mut worker, mut peer) = fixture.failing_worker("A");
    let server = &mut fixture.server;
    let assignment = server.desired["A"].clone();
    server.owe_transactions(&["A".to_owned()].into());
    worker.ticket = server.state.begin(assignment, Instant::now()).unwrap();
    worker.stage = Stage::Launched;
    let request = worker.ticket.request;
    server
        .recovery
        .test_hold_removable_generation("A", worker.ticket, &fixture.root);
    server.candidates.insert("A".into(), worker);
    compositor_gone(server);
    send(
        &mut peer,
        &json!({"event":"retired","request":request,"clean":true,"ok":false,
            "error":"controlled failure","cause":"compositor-lost"}),
    )
    .unwrap();
    server
        .candidates
        .get_mut("A")
        .unwrap()
        .owned
        .request_stop()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.recovery.has_generation(request) {
        assert!(Instant::now() < deadline, "the process was not retired");
        server.poll().unwrap();
        thread::yield_now();
    }
    assert!(server.rejections.owes("A"), "the change is still owed");
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    compositor_back(server);
    assert_eq!(starts(server, due), ["A"]);
}
