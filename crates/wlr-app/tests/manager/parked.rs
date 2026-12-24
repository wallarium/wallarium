//! Parked display processes: a change parks the process its output showed,
//! a launch of the same assignment shows it again, and the set keeps its
//! policy (limits, activity window, memory, outputs, stop). The processes
//! are owned CPU children; the tests speak the park/show wire on their
//! control sockets, as the display process does. Scopes are stand-in
//! directories (not kernel proof).
#![cfg(target_os = "linux")]

use super::*;
use crate::manager::RenderReceipt;
use crate::manager_runtime::tests::Fixture;

const DEADLINE: Duration = Duration::from_secs(5);

/// A Scene of `output` in its own project directory `tag`.
fn scene(fixture: &Fixture, output: &str, tag: &str) -> Assignment {
    let project = fixture.root.join(format!("project-{output}-{tag}"));
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("project.json"),
        br#"{"type":"scene","file":"scene.json"}"#,
    )
    .unwrap();
    fs::write(
        project.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
    )
    .unwrap();
    assignment_of(output, &project)
}

/// A Web page of `output` in its own project directory `tag`.
fn web(fixture: &Fixture, output: &str, tag: &str) -> Assignment {
    let project = fixture.root.join(format!("project-{output}-{tag}"));
    fs::create_dir(&project).unwrap();
    fs::write(
        project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(project.join("index.html"), b"<html></html>").unwrap();
    assignment_of(output, &project)
}

fn assignment_of(output: &str, project: &Path) -> Assignment {
    Config::parse(
        &serde_json::to_vec(
            &json!({"version":11,"assignments":[{"output":output,"project":project}]}),
        )
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0)
}

fn read(peer: &mut UnixStream) -> Value {
    peer.set_read_timeout(Some(DEADLINE)).unwrap();
    receive(peer, 1 << 20).unwrap()
}

/// Nothing was sent to `peer`.
fn silent(peer: &UnixStream) -> bool {
    peer.set_nonblocking(true).unwrap();
    let mut byte = [0];
    let silent = matches!(
        (&*peer).read(&mut byte),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
    );
    peer.set_nonblocking(false).unwrap();
    silent
}

/// A fixture whose manager holds the (stand-in) delegated scope.
fn fixture() -> Fixture {
    let mut fixture = Fixture::new();
    fixture.server.recovery.test_capability(&fixture.root);
    fixture
}

/// A ticket of `assignment` ready on its output: begun, connected, prepared.
fn ready_ticket(fixture: &mut Fixture, assignment: &Assignment) -> Ticket {
    let server = &mut fixture.server;
    let now = Instant::now();
    let begun = server.state.begin(assignment.clone(), now).unwrap();
    let deadline = Some(now + crate::manager::worker_prepare_limit(None));
    let ticket = server
        .state
        .observed_connection(&assignment.output, begun.request, 1, deadline)
        .unwrap();
    let receipt = RenderReceipt {
        ticket,
        width: 1,
        height: 1,
        rgba_bytes: 4,
    };
    assert!(
        server
            .state
            .ready(&assignment.output, receipt, now)
            .unwrap()
    );
    ticket
}

/// Output `assignment.output` shows `assignment` in a CPU child that holds
/// its own stand-in scope. Returns the child's control peer.
fn showing(fixture: &mut Fixture, assignment: &Assignment) -> UnixStream {
    let name = assignment.output.clone();
    let ticket = ready_ticket(fixture, assignment);
    let (mut worker, peer) = fixture.cpu_worker(&name);
    let server = &mut fixture.server;
    let now = Instant::now();
    server.state.activated(&name, ticket, now).unwrap();
    server.state.retired_old(&name, ticket).unwrap();
    server.state.committed(&name, ticket).unwrap();
    server
        .recovery
        .test_hold_removable_generation(&name, ticket, &fixture.root);
    worker.ticket = ticket;
    server.active.insert(name.clone(), worker);
    server.desired.insert(name.clone(), assignment.clone());
    server.enabled.insert(name);
    peer
}

/// A candidate of `next` reaches its first frame next to what the output
/// shows. Returns its control peer.
fn present(fixture: &mut Fixture, next: &Assignment) -> UnixStream {
    let name = next.output.clone();
    let ticket = ready_ticket(fixture, next);
    let (mut candidate, mut peer) = fixture.cpu_worker(&name);
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_removable_generation(&name, ticket, &fixture.root);
    candidate.ticket = ticket;
    candidate.stage = Stage::Prepared;
    server.candidates.insert(name.clone(), candidate);
    server.desired.insert(name, next.clone());
    send(
        &mut peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1}),
    )
    .unwrap();
    server.poll_workers().unwrap();
    peer
}

/// The old process confirms park request `park` with `gpu_bytes`.
fn confirm_park(old_peer: &mut UnixStream, park: &Value, gpu_bytes: u64) {
    send(
        old_peer,
        &json!({"event":"parked","request":park["request"],"nonce":park["nonce"],
            "report":{"gpu_bytes":gpu_bytes,"sound":"none","position_ns":1_234_000_000}}),
    )
    .unwrap();
}

/// Output A showed `shown` and changes to `next`: the process of `shown`
/// parks and `next` is committed. Returns the parked process's PID and
/// peer, and the peer of `next`'s process.
fn switch(
    fixture: &mut Fixture,
    old_peer: &mut UnixStream,
    next: &Assignment,
) -> (u32, UnixStream) {
    let name = next.output.clone();
    let pid = fixture.server.active[&name].owned.id();
    let mut candidate_peer = present(fixture, next);
    let server = &mut fixture.server;
    assert_eq!(server.candidates[&name].stage, Stage::RetiringOld);
    let park = read(old_peer);
    assert_eq!(park["command"], "park", "{park}");
    confirm_park(old_peer, &park, 64 << 20);
    server.poll_workers().unwrap();
    assert_eq!(read(&mut candidate_peer)["command"], "confirm-active");
    let candidate = &server.candidates[&name];
    let request = candidate.ticket.request;
    send(
        &mut candidate_peer,
        &json!({"event":"first-present-submitted","request":request,"sequence":1,
            "confirmation":1}),
    )
    .unwrap();
    server.poll_workers().unwrap();
    assert_eq!(server.active[&name].ticket.request, request, "committed");
    (pid, candidate_peer)
}

fn parked_pids(recovery: &Recovery) -> Vec<u32> {
    recovery
        .parked
        .parked
        .iter()
        .map(|parked| parked.root.id())
        .collect()
}

/// Polls the parked set until `done` holds.
fn poll_until(fixture: &mut Fixture, mut done: impl FnMut(&Recovery) -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done(&fixture.server.recovery) {
        assert!(Instant::now() < deadline, "the parked set did not settle");
        fixture.server.recovery.poll_parked(Instant::now());
        thread::sleep(Duration::from_millis(5));
    }
}

fn settled(recovery: &Recovery) -> bool {
    !recovery.parked.retiring()
}

fn kill(pid: u32) {
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid as i32).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
}

/// Parks a CPU child showing `assignment` straight into the set.
fn park_direct(fixture: &mut Fixture, assignment: &Assignment, gpu_bytes: u64) -> u32 {
    let (worker, _peer) = fixture.cpu_worker(&assignment.output);
    let server = &mut fixture.server;
    server.recovery.test_park(
        worker,
        assignment,
        gpu_bytes,
        &fixture.root,
        &server.memory_roots,
    )
}

/// A change parks the process the output showed: it gets `park` only after
/// its successor's first frame, its generation ends without the process
/// dying, its scope goes with it, and the successor confirms.
#[test]
fn a_change_parks_the_previous_process() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    assert!(silent(&old_peer), "nothing before the successor's frame");
    let old_ticket = fixture.server.active["A"].ticket;
    let (pid, _peer) = switch(&mut fixture, &mut old_peer, &second);
    let recovery = &fixture.server.recovery;
    assert_eq!(parked_pids(recovery), [pid]);
    assert!(
        !recovery.has_generation(old_ticket.request),
        "generation ended"
    );
    let parked = &recovery.parked.parked[0];
    assert_eq!(parked.key.assignment, first);
    assert_eq!(parked.report.gpu_bytes, 64 << 20);
    assert_eq!(
        parked.scope.group.name(),
        format!("worker-{}", old_ticket.request)
    );
    assert!(recovery.parked_deadline().is_some(), "the window is open");
    assert!(
        fixture
            .server
            .attempts
            .get("A")
            .is_none_or(|attempts| attempts.failures().0 == 0),
        "parking is no failure"
    );
    assert!(!exited(&recovery.parked.parked[0].root), "still alive");
}

/// A launch of the parked assignment adopts the parked process: no exec,
/// `show` instead of a bootstrap, latency origin `parked`.
#[test]
fn showing_a_parked_wallpaper_adopts_its_process() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let (pid, _peer) = switch(&mut fixture, &mut old_peer, &second);

    let server = &mut fixture.server;
    server.latency.clock = latency::Clock::manual();
    let now = server.latency.clock.now();
    server.latency.executing = Some(latency::Trace::new(7, "set-assignment", now, now));
    let ticket = server.state.begin(first.clone(), Instant::now()).unwrap();
    let worker = server.spawn(&first, ticket).unwrap();
    assert_eq!(worker.owned.id(), pid, "the parked process shows it");
    assert_eq!(worker.stage, Stage::Launched);
    assert_eq!(worker.sequence, 0);
    assert!(server.recovery.parked.parked.is_empty());
    assert_eq!(server.recovery.hold(ticket), Hold::Root);
    server.candidates.insert("A".into(), worker);

    let show = read(&mut old_peer);
    assert_eq!(show["command"], "show", "{show}");
    assert_eq!(show["request"], ticket.request);
    assert_eq!(show["connection"], ticket.connection);
    assert_eq!(show["sound"]["controller_audio"], false);
    assert!(show["sound"]["audio"].is_object(), "{show}");
    assert_eq!(show["sound"]["audio_endpoint"], Value::Null);
    assert_eq!(show["desktop"], json!({"muted":false}));
    assert!(show["pointer"].is_boolean(), "{show}");
    assert_eq!(
        show.as_object().unwrap().len(),
        6,
        "exactly six fields: {show}"
    );

    let trace = server.latency.executing.take().unwrap();
    server.latency.clock.advance(Duration::from_secs(61));
    server.latency.finish(trace);
    let [record] = server.latency.emitted.as_slice() else {
        panic!("one trace");
    };
    let [worker] = record.workers.as_slice() else {
        panic!("one worker");
    };
    assert_eq!((worker.pid, worker.origin), (pid, latency::Origin::Parked));
}

/// The next sound of a parked wallpaper starts where its picture stands, its
/// layers as the actor of the last show left them.
#[test]
fn a_parked_wallpaper_remembers_where_its_sound_goes_on() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let old = fixture.server.active.get_mut("A").unwrap();
    old.sound_layers = Some(audio::CarriedLayers::default());
    switch(&mut fixture, &mut old_peer, &second);

    let server = &mut fixture.server;
    let ticket = server.state.begin(first.clone(), Instant::now()).unwrap();
    let wants = server.launch_wants(&first);
    let shown = server
        .recovery
        .adopt_parked(&first, ticket, &wants)
        .unwrap()
        .expect("the parked process serves it");
    assert_eq!(shown.resume.position, Duration::from_millis(1_234));
    assert!(shown.resume.layers.is_some());
    drop(server.recovery.take_adopted_root(ticket));
}

/// A parked process that cannot take its show (its socket closed) is
/// evicted and the launch starts its own process instead: no launch failure
/// of its own. The CPU fixture cannot make the kernel scope that new
/// process needs, so the launch ends there.
#[test]
fn a_show_the_process_never_took_falls_back_to_a_new_process() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let (pid, _peer) = switch(&mut fixture, &mut old_peer, &second);
    drop(old_peer);

    drop(take_journal());
    let server = &mut fixture.server;
    let error = server.start_output_candidate(&first).unwrap_err();
    assert!(
        format!("{error:#}").contains("a scope for the process replacing the parked one"),
        "{error:#}"
    );
    let journal = take_journal();
    assert!(
        journal
            .iter()
            .any(|line| line.contains(&format!("parked pid={pid} did not take its show"))),
        "{journal:?}"
    );
    assert!(server.recovery.parked.parked.is_empty(), "evicted");
    assert!(server.recovery.parked.retiring(), "its end is awaited");
    assert!(
        server
            .quarantine
            .iter()
            .all(|worker| worker.owned.id() != pid),
        "never the launch's worker"
    );
    poll_until(&mut fixture, settled);
}

/// The sound of a launch starts with the content that took it. A parked
/// process that refused its show took nothing: no sound starts at its position
/// or with its layers, and the process started instead begins anew
/// (`launch_recorded`).
#[test]
fn a_hosted_sound_starts_only_with_the_process_that_took_the_launch() {
    for refused in [true, false] {
        let mut fixture = fixture();
        let first = scene(&fixture, "A", "first");
        let second = scene(&fixture, "A", "second");
        fixture.server.set_test_volume(&first, 50, false);
        let mut old_peer = showing(&mut fixture, &first);
        let sound = fixture.server.wallpaper_audio_for(&first);
        let old = fixture.server.active.get_mut("A").unwrap();
        old.launched.sound = sound;
        old.token = "0123456789abcdef0123456789abcdef".into();
        old.sound_layers = Some(audio::CarriedLayers::test_started(178, 3));
        switch(&mut fixture, &mut old_peer, &second);

        let server = &mut fixture.server;
        let ticket = server.state.begin(first.clone(), Instant::now()).unwrap();
        if refused {
            drop(old_peer);
            let Err(error) = server.spawn(&first, ticket) else {
                panic!("the CPU fixture has no scope for a new process");
            };
            assert!(
                format!("{error:#}").contains("a scope for the process"),
                "the launch goes on to a new process: {error:#}"
            );
            assert!(server.audio.is_empty(), "a sound started for nobody");
            poll_until(&mut fixture, settled);
            continue;
        }
        let worker = server.spawn(&first, ticket).unwrap();
        assert!(worker.audio_hosted);
        server.candidates.insert("A".into(), worker);
        assert_eq!(read(&mut old_peer)["sound"]["controller_audio"], true);
        // Its actor returns what it was given: the source starts at the
        // picture's frame, with the layers of the last show.
        server.stop_all_controller_audio();
        let slot = server.audio.get_mut("A").expect("its sound starts");
        let deadline = Instant::now() + DEADLINE;
        let layers = loop {
            if let Some(layers) = slot.test_returned_layers() {
                break layers;
            }
            assert!(Instant::now() < deadline, "the actor did not end");
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(layers.test_view(), (1_234 * 48, vec![(178, 3)]));
        assert_eq!(server.release_controller_audio(DEADLINE), 0);
    }
}

/// The fallback swaps the generation's scope: the parked process goes with
/// its own, the launch's process gets a new one.
#[test]
fn the_fallback_gives_the_launch_a_scope_of_its_own() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let pid = park_direct(&mut fixture, &first, 0);
    let parked_scope = fixture.server.recovery.parked.parked[0]
        .scope
        .group
        .name()
        .to_owned();
    let ticket = Ticket {
        request: 77,
        connection: 0,
    };
    let wants = fixture.server.launch_wants(&first);
    let recovery = &mut fixture.server.recovery;
    let LaunchSource::Parked(_unparked) = recovery
        .register_launch(&first, ticket, Some(&wants))
        .unwrap()
    else {
        panic!("the parked process is adopted");
    };
    let root = recovery.take_adopted_root(ticket).unwrap();
    assert_eq!(root.id(), pid);
    let parent = fixture.root.clone();
    recovery
        .replace_adopted_root_with(ticket, root, stand_in_create(&parent))
        .unwrap();
    let generation = &recovery.generations[&77];
    assert_eq!(generation.scope.as_ref().unwrap().group.name(), "worker-77");
    assert!(!generation.root_created && generation.partial.is_none());
    assert!(recovery.parked.retiring());
    poll_until(&mut fixture, settled);
    assert!(!fixture.root.join(parked_scope).exists(), "its scope went");
}

/// A show the process took and then failed rolls the change back like any
/// launch; the output keeps showing what it showed.
#[test]
fn an_accepted_show_that_fails_rolls_the_change_back() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let (pid, _peer) = switch(&mut fixture, &mut old_peer, &second);

    let server = &mut fixture.server;
    let shown = server.active["A"].ticket;
    server.start_output_candidate(&first).unwrap();
    assert_eq!(server.candidates["A"].owned.id(), pid);
    assert_eq!(read(&mut old_peer)["command"], "show");
    drop(old_peer);
    let deadline = Instant::now() + DEADLINE;
    while server
        .candidates
        .get("A")
        .is_some_and(|candidate| candidate.owned.id() == pid && candidate.error.is_none())
    {
        assert!(Instant::now() < deadline, "the failed show was not noticed");
        server.poll_workers().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    let output = &server.state.outputs["A"];
    assert!(output.pending.is_none(), "the change rolled back");
    assert_eq!(server.active["A"].ticket, shown, "the picture stays");
    assert!(server.recovery.parked.parked.is_empty());
}

/// A successor that fails after the old process was asked to park leaves
/// nothing parked in the active slot: the old process stops.
#[test]
fn a_failed_successor_stops_the_parking_process() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let candidate_peer = present(&mut fixture, &second);
    assert_eq!(read(&mut old_peer)["command"], "park");
    drop(candidate_peer);
    let server = &mut fixture.server;
    let WorkerStop::Parking { deadline, .. } = &mut server.active.get_mut("A").unwrap().stop else {
        panic!("asked to park");
    };
    // Only the failure may stop the process now, not an overdue receipt.
    *deadline += Duration::from_secs(60);
    // The candidate's control is closed already: one poll sees that, the next
    // one stops the process, and may find it gone at once.
    for _ in 0..2 {
        server.poll_workers().unwrap();
    }
    assert!(
        server
            .active
            .get("A")
            .is_none_or(|old| !old.leaves_parked()),
        "the parking process kept parking"
    );
    assert_eq!(read(&mut old_peer)["command"], "stop");
    assert!(server.recovery.parked.parked.is_empty());
}

/// Between `park` and its receipt the leaving process gets no desktop
/// policy; its successor does.
#[test]
fn a_desktop_policy_change_skips_the_parking_process() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let mut candidate_peer = present(&mut fixture, &second);
    assert_eq!(read(&mut old_peer)["command"], "park");
    let server = &mut fixture.server;
    // A delivered state to keep: the policy pass goes through every worker.
    server.desktop_delivery.insert((0, 0), json!({}));
    server.poll_desktop_policy().unwrap();
    assert_eq!(read(&mut candidate_peer)["command"], "desktop-pause");
    assert!(
        silent(&old_peer),
        "nothing but stop or status while parking"
    );
    let old = server.active.get_mut("A").unwrap();
    let error = old
        .command_value("desktop-pause", "policy", json!({}), Instant::now())
        .unwrap_err();
    assert!(format!("{error:#}").contains("a parking process takes no desktop-pause"));
}

/// Web is never parked: it stops as before.
#[test]
fn web_is_not_parked() {
    let mut fixture = fixture();
    let first = web(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    let _peer = present(&mut fixture, &second);
    assert_eq!(read(&mut old_peer)["command"], "stop");
    assert!(fixture.server.recovery.parked.parked.is_empty());
}

/// Without memory for one more parked process the previous one stops.
#[test]
fn low_memory_parks_nothing() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let mut old_peer = showing(&mut fixture, &first);
    fixture.low_memory();
    let _peer = present(&mut fixture, &second);
    assert_eq!(read(&mut old_peer)["command"], "stop");
}

/// A refused park, one without a receipt in time, and a receipt of a
/// process that still holds its playback stop the process.
#[test]
fn a_refused_or_overdue_park_stops_the_process() {
    for case in ["refused", "overdue", "held"] {
        let mut fixture = fixture();
        let first = scene(&fixture, "A", "first");
        let second = scene(&fixture, "A", "second");
        let mut old_peer = showing(&mut fixture, &first);
        let _peer = present(&mut fixture, &second);
        let WorkerStop::Parking { deadline, .. } = fixture.server.active["A"].stop else {
            panic!("asked to park");
        };
        let park = read(&mut old_peer);
        assert_eq!(park["command"], "park");
        let receipt = match case {
            "refused" => Some(json!({"event":"park-refused","request":park["request"],
                "nonce":park["nonce"],"reason":"test"})),
            "held" => Some(json!({"event":"parked","request":park["request"],
                "nonce":park["nonce"],"report":{"gpu_bytes":0,"sound":"held","position_ns":0}})),
            _ => None,
        };
        if let Some(receipt) = receipt {
            send(&mut old_peer, &receipt).unwrap();
        }
        // A refusal or a receipt with the playback still held stops it on
        // the next poll; without a receipt it stops
        // once `PARK_LIMIT` has passed.
        let asked = Instant::now();
        while fixture.server.active["A"].leaves_parked() {
            assert!(asked.elapsed() < PARK_LIMIT + DEADLINE, "still parking");
            fixture.server.poll_workers().unwrap();
            thread::sleep(Duration::from_millis(5));
        }
        if case == "overdue" {
            assert!(Instant::now() >= deadline, "not before its limit");
        }
        assert_eq!(read(&mut old_peer)["command"], "stop");
        assert_eq!(fixture.server.active["A"].stage, Stage::Retiring);
        // A late receipt changes nothing.
        confirm_park(&mut old_peer, &park, 0);
        fixture.server.poll_workers().unwrap();
        assert!(fixture.server.recovery.parked.parked.is_empty());
    }
}

/// The set keeps as many as the setting says on all outputs together, one
/// output alone included, evicting the process shown longest ago; its root
/// ends and its scope goes.
#[test]
fn the_set_evicts_the_oldest_beyond_its_limit() {
    let keep = Recent::default().keep as usize;
    let mut fixture = fixture();
    let mut pids = Vec::new();
    for index in 0..keep {
        let assignment = scene(&fixture, "A", &format!("a{index}"));
        pids.push(park_direct(&mut fixture, &assignment, 0));
    }
    assert_eq!(parked_pids(&fixture.server.recovery), pids, "all of A");
    drop(take_journal());
    let other = scene(&fixture, "B", "other");
    pids.push(park_direct(&mut fixture, &other, 0));
    assert_eq!(
        parked_pids(&fixture.server.recovery),
        pids[1..],
        "the oldest went first"
    );
    assert!(
        take_journal()
            .iter()
            .any(|line| line.contains("evicted: the parked set is full")),
    );
    poll_until(&mut fixture, settled);
    assert!(!fixture.root.join("worker-1000").exists(), "scope removed");
}

/// The GPU budgets and the RAM of parked processes stay within their bounds.
#[test]
fn memory_bounds_the_set() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let second = scene(&fixture, "A", "second");
    let oldest = park_direct(&mut fixture, &first, 2 << 30);
    let newest = park_direct(&mut fixture, &second, 2 << 30);
    assert_eq!(
        parked_pids(&fixture.server.recovery),
        [newest],
        "3 GiB of GPU"
    );
    let _ = oldest;

    // The fixture's MemTotal is 64 GiB: a quarter is 16 GiB.
    let request = fixture.server.recovery.parked.parked[0]
        .scope
        .group
        .name()
        .to_owned();
    fs::write(
        fixture.root.join(&request).join("memory.current"),
        format!("{}\n", 17u64 << 30),
    )
    .unwrap();
    let third = scene(&fixture, "A", "third");
    let last = park_direct(&mut fixture, &third, 0);
    assert_eq!(parked_pids(&fixture.server.recovery), [last], "RAM share");
    assert_eq!(
        fixture.server.recovery.parked_memory(),
        17 << 30,
        "an evicted scope holds its memory until it goes"
    );
    poll_until(&mut fixture, settled);
}

/// No change within the activity window evicts every parked process; each
/// change extends it.
#[test]
fn the_activity_window_evicts_all() {
    let mut fixture = fixture();
    let now = Instant::now();
    let first = scene(&fixture, "A", "first");
    park_direct(&mut fixture, &first, 0);
    let window = Duration::from_secs(Recent::default().for_s.into());
    let later = now + window / 2;
    fixture.server.recovery.output_switched(later);
    assert_eq!(
        fixture.server.recovery.parked_deadline(),
        Some(later + window)
    );
    fixture
        .server
        .recovery
        .poll_parked(later + window - Duration::from_millis(1));
    assert_eq!(fixture.server.recovery.parked.parked.len(), 1);
    fixture.server.recovery.poll_parked(later + window);
    assert!(fixture.server.recovery.parked.parked.is_empty());
    assert_eq!(fixture.server.recovery.parked_deadline(), None);
    poll_until(&mut fixture, settled);
}

/// A parked process that dies leaves the set: no failure, no episode.
#[test]
fn a_parked_process_that_dies_leaves_without_an_episode() {
    let mut fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let pid = park_direct(&mut fixture, &first, 0);
    assert_eq!(fixture.server.recovery.parked_fds().count(), 1);
    kill(pid);
    poll_until(&mut fixture, |recovery| {
        recovery.parked.parked.is_empty() && settled(recovery)
    });
    let recovery = &fixture.server.recovery;
    assert!(
        fixture
            .server
            .attempts
            .get("A")
            .is_none_or(|attempts| attempts.failures().0 == 0)
    );
    assert!(!recovery.shutdown_unclean());
    assert!(recovery.generations.is_empty());
}

/// A disconnected output and one that shows no wallpaper any more evict
/// their parked processes; others stay.
#[test]
fn output_removal_and_stop_evict_their_processes() {
    let mut fixture = fixture();
    for output in ["A", "B", "C"] {
        let shown = scene(&fixture, output, "shown");
        fixture.server.desired.insert(output.into(), shown);
        fixture.server.enabled.insert(output.into());
        let parked = scene(&fixture, output, "parked");
        park_direct(&mut fixture, &parked, 0);
    }
    let info = |name: &str| -> wlr_control::protocol::OutputInfo {
        serde_json::from_value(json!({"name":name,"scale":1.0,"transform":"normal"})).unwrap()
    };
    fixture
        .server
        .seen_outputs
        .observe(&[info("A"), info("C")], true);
    fixture.server.enabled.remove("C");
    drop(take_journal());
    fixture.server.keep_parked();
    assert_eq!(
        fixture.server.recovery.parked_outputs(),
        BTreeSet::from(["A".to_owned()])
    );
    let journal = take_journal();
    assert!(
        journal
            .iter()
            .any(|line| line.contains("of B evicted: its output was disconnected")),
        "{journal:?}"
    );
    assert!(
        journal
            .iter()
            .any(|line| line.contains("of C evicted: its output shows no wallpaper")),
        "{journal:?}"
    );
    poll_until(&mut fixture, settled);
}

/// Stop and quiesce evict every parked process and wait for its end.
#[test]
fn stop_and_quiesce_evict_before_extinction() {
    for mode in [Shutdown::Signal, Shutdown::Quiesce] {
        let mut fixture = fixture();
        let first = scene(&fixture, "A", "first");
        park_direct(&mut fixture, &first, 0);
        let recovery = &mut fixture.server.recovery;
        recovery.stop_all(mode);
        assert!(recovery.parked.parked.is_empty());
        assert!(recovery.has_owners());
        assert!(!recovery.processes_extinct().unwrap());
        assert!(
            recovery
                .can_park(Ticket {
                    request: 1,
                    connection: 0
                })
                .is_err()
        );
        poll_until(&mut fixture, settled);
        let recovery = &fixture.server.recovery;
        assert!(!recovery.has_owners());
        assert!(recovery.processes_extinct().unwrap());
        assert!(!recovery.shutdown_unclean(), "an evicted process is clean");
    }
}

/// A key serves only the same assignment on the same output with the same
/// sound route and pointer policy.
#[test]
fn a_key_serves_what_the_process_fixed_at_launch() {
    let fixture = fixture();
    let first = scene(&fixture, "A", "first");
    let wants = fixture.server.launch_wants(&first);
    let files = wants.files.clone();
    let key = ParkKey {
        assignment: first.clone(),
        launched: Launched {
            files: Some(files.clone()),
            ..Launched::default()
        },
    };
    assert!(key.serves(&first, &wants));
    let mut other_output = first.clone();
    other_output.output = "B".into();
    assert!(!key.serves(&other_output, &wants));
    let louder = Wants {
        files: files.clone(),
        sound: crate::config::WallpaperAudio {
            volume: 0,
            mute: true,
            ..crate::config::WallpaperAudio::default()
        },
        pointer: wants.pointer,
    };
    assert!(key.serves(&first, &louder), "mute changes live");
    let rerouted = Wants {
        files: files.clone(),
        sound: crate::config::WallpaperAudio {
            sink: Some("other".into()),
            ..crate::config::WallpaperAudio::default()
        },
        pointer: wants.pointer,
    };
    assert!(
        !key.serves(&first, &rerouted),
        "another sink is another route"
    );
    let taking = ParkKey {
        assignment: first.clone(),
        launched: Launched {
            takes_pointer: true,
            pointer_enabled: true,
            ..Launched::default()
        },
    };
    let off = Wants {
        files: files.clone(),
        sound: Default::default(),
        pointer: false,
    };
    assert!(!taking.serves(&first, &off), "pointer policy changed");
    fs::write(
        first.project.join("project.json"),
        br#"{"type":"scene","file":"scene.json","title":"another"}"#,
    )
    .unwrap();
    let reread = fixture.server.launch_wants(&first);
    assert!(!key.serves(&first, &reread), "it read other files");
}

/// Changed settings keep the parked processes that still fit: a smaller
/// number evicts the ones shown longest ago, 0 all and parks no more.
#[test]
fn settings_keep_the_parked_processes_that_fit() {
    use wlr_control::protocol::{ManagerSettings, RecentWallpapers, Request};
    let mut fixture = fixture();
    let mut pids = Vec::new();
    for output in ["A", "B", "C"] {
        let shown = scene(&fixture, output, "shown");
        fixture.server.desired.insert(output.into(), shown);
        fixture.server.enabled.insert(output.into());
        let recent = scene(&fixture, output, "recent");
        pids.push(park_direct(&mut fixture, &recent, 0));
    }
    let mut set = |keep: Option<u32>, for_s: Option<u32>| {
        crate::manager_runtime::tests::run_accepted(
            &mut fixture.server,
            Request::SetSettings {
                manager: ManagerSettings {
                    pointer: Some(false),
                    recent: Some(RecentWallpapers { keep, for_s }),
                    ..ManagerSettings::default()
                },
            },
        )
        .unwrap();
        fixture.server.keep_parked();
        parked_pids(&fixture.server.recovery)
    };
    assert_eq!(set(None, None), pids, "another setting changed");
    assert_eq!(set(Some(2), None), pids[1..]);
    assert_eq!(set(Some(32), Some(3600)), pids[1..]);
    let switched = fixture.server.recovery.parked.switched.unwrap();
    assert_eq!(
        fixture.server.recovery.parked_deadline(),
        Some(switched + Duration::from_secs(3600))
    );
    drop(take_journal());
    // The failed launches of this fixture took the capability.
    let scopes = fixture.root.clone();
    fixture.server.recovery.test_capability(&scopes);
    let mut set = |keep| {
        fixture.server.recovery.keep_recent(Recent {
            keep,
            ..Recent::default()
        });
        fixture.server.recovery.parking_open()
    };
    assert!(!set(0));
    assert!(set(1));
    assert!(fixture.server.recovery.parked.parked.is_empty());
    assert!(
        take_journal()
            .iter()
            .any(|line| line.contains("evicted: the setting keeps fewer"))
    );
    poll_until(&mut fixture, settled);
}

/// The status names the parked wallpapers on the output they showed on,
/// most recently parked first, and drops them once they are evicted.
#[test]
fn status_lists_the_parked_wallpapers_of_each_output() {
    use wlr_control::protocol::ParkedWallpaper;
    let mut fixture = fixture();
    for output in ["A", "B"] {
        let shown = scene(&fixture, output, "shown");
        fixture.server.desired.insert(output.into(), shown);
        fixture.server.enabled.insert(output.into());
    }
    let parked_of = |fixture: &Fixture| -> BTreeMap<String, Vec<ParkedWallpaper>> {
        fixture
            .server
            .wire_status(&mut control::WireCache::default())
            .outputs
            .into_iter()
            .map(|output| (output.name, output.parked))
            .collect()
    };
    let first = scene(&fixture, "A", "first");
    let mut second = scene(&fixture, "A", "second");
    second.preset = Some(fixture.root.join("night"));
    park_direct(&mut fixture, &first, 64 << 20);
    park_direct(&mut fixture, &second, 32 << 20);
    let status = parked_of(&fixture);
    assert_eq!(
        status["A"],
        [
            ParkedWallpaper {
                project: second.project.clone(),
                preset: second.preset.clone(),
                gpu_bytes: 32 << 20,
            },
            ParkedWallpaper {
                project: first.project.clone(),
                preset: None,
                gpu_bytes: 64 << 20,
            },
        ]
    );
    assert!(status["B"].is_empty());

    fixture.server.recovery.evict_parked(EvictReason::Settings);
    assert!(parked_of(&fixture)["A"].is_empty(), "evicted");
    poll_until(&mut fixture, settled);
}
