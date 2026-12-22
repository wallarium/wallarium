//! A compositor that crashes and starts again on the same display
//! (decision `manager/compositor-loss-is-a-restart`): the outputs whose
//! processes ended with it come back, and nothing is launched before a
//! compositor answers. CPU workers and a watch snapshot fed by hand.

use super::*;
use group_runtime::transitions::seam;
use wlr_control::protocol::{ProblemCode, Stage as WireStage};
use wlr_platform::{OutputsSnapshot, WatchedOutputs};

/// Longer than every backoff between two attempts.
const PAST_BACKOFF: Duration = Duration::from_secs(9);

fn watch(server: &mut Server, outputs: WatchedOutputs) {
    server.output_source.watch_snapshot = Some(OutputsSnapshot {
        revision: server.output_source.watch_revision + 1,
        outputs,
    });
    server.poll_outputs().unwrap();
}

fn compositor_gone(server: &mut Server) {
    watch(server, WatchedOutputs::CompositorLost);
}

fn compositor_back(server: &mut Server) {
    watch(server, WatchedOutputs::Connected(Vec::new()));
}

/// Output `A` assigned and enabled, on a manager that can prove retirement.
fn desk() -> Fixture {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.recovery.test_capability(&fixture.root);
    fixture.server.enabled.insert("A".into());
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

/// The service outlived its session: nothing returns by itself, but a command
/// is tried, since the next session often takes the same display name.
#[test]
fn after_the_session_only_the_user_starts_a_wallpaper() {
    let mut fixture = desk();
    let mut peer = show(&mut fixture);
    let server = &mut fixture.server;
    lose_compositor(server, &mut peer);
    watch(server, WatchedOutputs::SessionOver);
    let due = Instant::now() + PAST_BACKOFF;
    assert!(starts(server, due).is_empty());
    assert_eq!(server.restart_deadline(due), None);

    fixture.stop_request(Some("A")).unwrap();
    let server = &mut fixture.server;
    run_accepted(
        server,
        Request::Start {
            outputs: outputs(Some("A")),
        },
    )
    .unwrap();
    assert_eq!(starts(server, due), ["A"]);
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
