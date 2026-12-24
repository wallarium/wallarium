//! Wallpaper records: one record per wallpaper key, alive after the last
//! assignment until the Store's byte limit evicts it
//! (decisions `audio/sound-belongs-to-wallpaper`,
//! `audio/wallpaper-sound-remembered-after-unassign`).

use std::{
    fs,
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use wlr_control::protocol::{
    Applied, DESIRED_VERSION, ErrorCode, Event, OutputSet, RejectedCode, Reply, Request,
    ServerFrame, TransactionPhase, WallpaperAudioApplied,
};

use super::super::{
    Server, Stage, arguments, control,
    control_tests::recording_engine,
    group_runtime::transitions::seam,
    install, send,
    tests::{Fixture, apply_request, memory_roots, reply_before_poll, run_accepted},
};
use crate::config::{Assignment, WallpaperAudio};

fn sound(volume: u8) -> WallpaperAudio {
    WallpaperAudio {
        volume,
        ..WallpaperAudio::default()
    }
}

/// The same wallpaper as `assignment` on another output.
fn on(assignment: &Assignment, output: &str) -> Assignment {
    let mut other = assignment.clone();
    other.output = output.to_owned();
    other
}

/// The desired document of the last Store write.
fn saved_desired(server: &Server) -> Value {
    let bytes = server.store.read().unwrap().expect("a saved Store");
    serde_json::from_slice::<Value>(&bytes).unwrap()["desired"].clone()
}

fn hand_in_candidate(fixture: &mut Fixture, output: &str) -> UnixStream {
    let (worker, peer) = fixture.cpu_worker(output);
    seam::hand_in_output_candidate(worker);
    peer
}

fn submit_candidate_frame(server: &mut Server, peer: &mut UnixStream, output: &str) {
    let request = server.candidates[output].ticket.request;
    for event in [
        json!({"event":"configuring","request":request,"sequence":1}),
        json!({"event":"prepared","request":request,"sequence":1,"width":1,"height":1,"rgba_bytes":4}),
        json!({"event":"first-present-submitted","request":request,"sequence":1}),
    ] {
        send(peer, &event).unwrap();
    }
    server.poll().unwrap();
}

fn confirm_candidate_frame(server: &mut Server, peer: &mut UnixStream, output: &str) {
    let candidate = &server.candidates[output];
    assert_eq!(
        candidate.stage,
        Stage::Confirming,
        "{output} can confirm its frame"
    );
    send(
        peer,
        &json!({"event":"first-present-submitted","request":candidate.ticket.request,
        "sequence":1,"confirmation":1}),
    )
    .unwrap();
    server.poll().unwrap();
}

fn retire_replaced_wallpaper(server: &mut Server, peer: &mut UnixStream, running: u64) {
    send(
        peer,
        &json!({"event":"retired","request":running,"clean":true,"ok":true}),
    )
    .unwrap();
    poll_until(
        server,
        "replacement can confirm after X retires",
        |server| {
            server
                .candidates
                .get("A")
                .is_some_and(|worker| worker.stage == Stage::Confirming)
        },
    );
}

fn poll_until(server: &mut Server, what: &str, done: impl Fn(&Server) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(server) {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
        server.poll().unwrap();
    }
}

fn accepted_revision(server: &mut Server, request: Request) -> u64 {
    let reply = run_accepted(server, request).expect("accepted assignment or start");
    let ServerFrame::Result {
        reply: Reply::Accepted { revision, .. },
        ..
    } = reply
    else {
        panic!("expected an accepted reply, got {reply:?}");
    };
    revision
}

fn transactions(server: &Server, accepted: u64) -> Vec<&Event> {
    server
        .events
        .iter()
        .filter(
            |event| matches!(event, Event::Transaction { revision, .. } if *revision >= accepted),
        )
        .collect()
}

fn first_frame_commit(output: &str, revision: u64) -> Event {
    Event::Transaction {
        output: output.to_owned(),
        phase: TransactionPhase::Committed,
        revision,
        message: None,
        code: None,
        applied: Some(Applied::FirstFrame),
    }
}

fn start_wallpaper(fixture: &mut Fixture, output: &str) -> UnixStream {
    let mut peer = hand_in_candidate(fixture, output);
    let server = &mut fixture.server;
    let revision = accepted_revision(
        server,
        Request::Start {
            outputs: Some(OutputSet::one(output).unwrap()),
        },
    );
    submit_candidate_frame(server, &mut peer, output);
    confirm_candidate_frame(server, &mut peer, output);
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit(output, revision)]
    );
    peer
}

/// Installs `assignments` and saves `volume` for the wallpaper of `output`.
fn install_with_sound(
    fixture: &mut Fixture,
    assignments: Vec<Assignment>,
    output: &str,
    volume: u8,
) {
    fixture.install(assignments);
    let key = fixture
        .server
        .wallpaper_key_of(output)
        .expect("the installed project resolves")
        .to_owned();
    fixture.server.wallpapers.set(key, sound(volume));
    fixture.server.persist(None, false).unwrap();
}

fn remove(server: &mut Server, outputs: &[&str]) {
    run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: OutputSet::new(outputs.iter().map(|name| (*name).to_owned()).collect())
                .unwrap(),
        },
    )
    .unwrap();
}

#[test]
fn two_outputs_with_one_wallpaper_have_one_record() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = on(&a, "B");
    install_with_sound(&mut fixture, vec![a.clone(), b], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    assert_eq!(fixture.server.wallpaper_key_of("B"), Some(key.as_path()));
    let statuses = fixture.server.wallpaper_statuses();
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].key, key);
    assert_eq!(statuses[0].audio.volume, Some(26));
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"],
        json!({key.to_str().unwrap(): {"audio":{"volume":26}}})
    );
}

#[test]
fn wallpaper_record_kept_after_last_assignment() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a.clone(), on(&a, "B")], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();

    remove(&mut fixture.server, &["A"]);
    assert_eq!(
        fixture.server.wallpapers.audio(&key).volume,
        26,
        "B still shows it"
    );
    assert!(saved_desired(&fixture.server).get("wallpapers").is_some());

    let before = fixture.server.revision;
    remove(&mut fixture.server, &["B"]);
    assert_eq!(fixture.server.revision, before + 1, "one revision");
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 26);
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"],
        json!({key.to_str().unwrap(): {"audio":{"volume":26}}})
    );
    let statuses = fixture.server.wallpaper_statuses();
    assert_eq!(statuses.len(), 1, "{statuses:?}");
    assert_eq!(statuses[0].key, key);
    assert_eq!(statuses[0].audio.volume, Some(26));
    assert!(statuses[0].sound.is_none(), "no monitor plays it");
}

#[test]
fn unassigned_record_kept_while_its_directory_is_gone() {
    // A library on an unmounted disk looks like a deleted one: the sound stays.
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let other = fixture.scene_assignment("B");
    install_with_sound(&mut fixture, vec![a.clone(), other], "A", 40);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    fs::remove_dir_all(&a.project).unwrap();

    remove(&mut fixture.server, &["A"]);
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 40);
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        40
    );
}

#[test]
fn record_kept_while_an_assignment_key_is_unknown() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    install_with_sound(&mut fixture, vec![a.clone(), b.clone()], "A", 40);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    // A restart while A's directory is gone: its key cannot be resolved.
    fs::rename(&a.project, fixture.root.join("moved")).unwrap();
    fixture.server.wallpaper_keys = Default::default();
    remove(&mut fixture.server, &["B"]);
    assert_eq!(
        fixture.server.wallpapers.audio(&key).volume,
        40,
        "the record may be A's"
    );
}

#[test]
fn unassigned_record_is_kept_while_another_output_key_is_unknown() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let c = fixture.scene_assignment("C");
    let z = fixture.scene_assignment("Z");
    install_with_sound(&mut fixture, vec![a, c.clone(), z.clone()], "C", 40);
    let missing = c.project.canonicalize().unwrap();
    let orphan = z.project.canonicalize().unwrap();
    let server = &mut fixture.server;
    server.wallpapers.set(orphan.clone(), sound(26));
    server.persist(None, false).unwrap();

    fs::remove_dir_all(&c.project).unwrap();
    // A manager that cannot resolve C no longer has its cached key.
    server.wallpaper_keys = Default::default();
    remove(server, &["Z"]);
    assert!(server.wallpaper_key_of("A").is_some());
    assert!(server.wallpaper_key_of("C").is_none());

    let saved = saved_desired(server);
    assert_eq!(
        saved["wallpapers"][missing.to_str().unwrap()]["audio"]["volume"],
        40
    );
    assert_eq!(
        saved["wallpapers"][orphan.to_str().unwrap()]["audio"]["volume"],
        26,
        "{saved}"
    );
}

#[test]
fn changing_the_wallpaper_keeps_the_old_record() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 26);
    let next = on(&fixture.scene_assignment("B"), "A");
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    server.desired.insert("A".to_owned(), next.clone());
    server.persist(None, false).unwrap();
    assert_eq!(
        saved_desired(server)["wallpapers"],
        json!({key.to_str().unwrap(): {"audio":{"volume":26}}})
    );
    assert_eq!(server.wallpaper_audio_for(&next), WallpaperAudio::default());
}

#[test]
fn record_for_a_wallpaper_without_assignment_is_invalid_request() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let unassigned = fixture.scene_assignment("B");
    let mut request = apply_request(std::slice::from_ref(&a), None, None);
    let Request::Apply { config, .. } = &mut request else {
        unreachable!("apply_request builds an apply");
    };
    config.wallpapers.insert(
        unassigned.project.canonicalize().unwrap(),
        wlr_control::protocol::WallpaperSettings {
            audio: wlr_control::protocol::WallpaperAudio {
                volume: Some(30),
                ..Default::default()
            },
        },
    );
    let before = fixture.server.revision;
    let error = run_accepted(&mut fixture.server, request).unwrap_err();
    assert_eq!(
        control::error_code(&error, false),
        ErrorCode::InvalidRequest,
        "{error:#}"
    );
    assert_eq!(fixture.server.revision, before, "nothing changes");
    assert!(fixture.server.desired.is_empty());
    assert!(fixture.server.wallpapers.is_empty());
}

#[test]
fn record_key_must_be_the_canonical_base_directory() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    fixture.install(vec![a.clone()]);
    let alias = fixture.root.join("alias");
    std::os::unix::fs::symlink(&a.project, &alias).unwrap();
    let edits = std::collections::BTreeMap::from([(alias, sound(30))]);
    let error = fixture
        .server
        .check_wallpaper_edits(&[], &edits)
        .unwrap_err();
    assert_eq!(
        control::error_code(&error, false),
        ErrorCode::InvalidRequest
    );
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    let edits = std::collections::BTreeMap::from([(key, sound(30))]);
    fixture.server.check_wallpaper_edits(&[], &edits).unwrap();
}

fn restart_from_saved_store(fixture: &mut Fixture) {
    let state = fixture.root.join("state");
    let store = std::mem::replace(
        &mut fixture.server.store,
        crate::config::Store::open(&fixture.root.join("other-state")).unwrap(),
    );
    drop(store);
    fixture.server = Server::restore(
        crate::config::Store::reopen(&state).unwrap(),
        &state,
        crate::desktop_id::DesktopId::for_test(1),
    )
    .unwrap();
    fixture.server.memory_roots = memory_roots(&fixture.root);
    fixture.server.installation = super::super::install::Installation::fixture(&fixture.root);
}

#[test]
fn restart_keeps_records_of_stopped_outputs() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    restart_from_saved_store(&mut fixture);
    let restored = &fixture.server;
    assert_eq!(restored.wallpapers.audio(&key).volume, 26);
    assert_eq!(restored.wallpaper_key_of("A"), Some(key.as_path()));
    assert!(Path::new(&key).is_absolute());
}

#[test]
fn restart_keeps_wallpaper_sound_through_a_dangling_project_alias() {
    let mut fixture = Fixture::new();
    let mut a = fixture.scene_assignment("A");
    let real = a.project.canonicalize().unwrap();
    let alias = fixture.root.join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    a.project = alias.clone();
    install_with_sound(&mut fixture, vec![a], "A", 26);
    assert_eq!(fixture.server.wallpaper_key_of("A"), Some(real.as_path()));

    let moved = fixture.root.join("moved");
    fs::rename(&real, &moved).unwrap();
    restart_from_saved_store(&mut fixture);
    let server = &fixture.server;
    assert_eq!(server.desired["A"].project, alias);
    assert!(crate::config::wallpaper_key(&server.desired["A"]).is_err());
    assert_eq!(server.wallpapers.audio(&real), sound(26));

    let b = fixture.scene_assignment("B");
    let _b_peer = hand_in_candidate(&mut fixture, "B");
    let server = &mut fixture.server;
    let before = server.revision;
    let revision = apply_wire(server, &b, Some(OutputSet::one("B").unwrap()), None);
    assert!(revision > before);
    assert_eq!(server.desired["A"].project, alias);
    let saved = saved_desired(server);
    assert_eq!(
        saved["wallpapers"][real.to_str().unwrap()]["audio"],
        sound(26).value(),
        "the Store must keep the sound while A still refers to the project: {saved}"
    );
    let status = server.wire_status(&mut control::WireCache::default());
    assert!(
        status
            .wallpapers
            .iter()
            .any(|wallpaper| { wallpaper.key == real && wallpaper.audio == wire_volume(26) })
    );

    fs::rename(&moved, &real).unwrap();
    let _a_peer = start_wallpaper(&mut fixture, "A");
    assert_eq!(fixture.server.wallpaper_key_of("A"), Some(real.as_path()));
    assert_eq!(fixture.server.active["A"].launched.sound, sound(26));
}

#[test]
fn expands_relative_symlink_chain_to_missing_target_and_rejects_cycles() {
    use std::os::unix::fs::symlink;

    let fixture = Fixture::new();
    let root = &fixture.root;
    let links = root.join("links");
    fs::create_dir(&links).unwrap();
    symlink("links/second", root.join("first")).unwrap();
    symlink("./../missing", links.join("second")).unwrap();
    assert_eq!(
        super::expand_symlinks(&root.join("first/child")),
        Some(root.canonicalize().unwrap().join("missing/child"))
    );

    symlink("cycle-b", root.join("cycle-a")).unwrap();
    symlink("cycle-a", root.join("cycle-b")).unwrap();
    assert_eq!(super::expand_symlinks(&root.join("cycle-a")), None);
}

#[test]
fn one_wallpaper_on_two_outputs_shares_one_process_at_any_volume() {
    use std::collections::{BTreeMap, BTreeSet};
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = on(&a, "B");
    let server = &mut fixture.server;
    server.test_shared_planning = true;
    let assignments = BTreeMap::from([("A".to_owned(), a.clone()), ("B".to_owned(), b)]);
    let enabled = BTreeSet::from(["A".to_owned(), "B".to_owned()]);
    // Sound is not part of the Shared recipe: the same wallpaper is one
    // process whatever its volume (decision `audio/sound-belongs-to-wallpaper`).
    for volume in [0, 26, 100] {
        server.set_test_volume(&a, volume, false);
        let planned = server.planned(&assignments, &enabled);
        assert_eq!(
            planned.group_of("A").map(|group| group.members.clone()),
            Some(vec!["A".to_owned(), "B".to_owned()]),
            "volume {volume}"
        );
    }
}

#[test]
fn a_preset_and_its_base_are_one_wallpaper_with_one_sound() {
    let mut fixture = Fixture::new();
    let base = fixture.scene_assignment("A");
    let preset_dir = fixture.root.join("preset");
    fs::create_dir(&preset_dir).unwrap();
    fs::write(
        preset_dir.join("project.json"),
        br#"{"dependency":"base","preset":{}}"#,
    )
    .unwrap();
    let mut preset = on(&base, "B");
    preset.project = preset_dir;
    preset
        .dependencies
        .insert("base".into(), base.project.clone());
    fixture.install(vec![base.clone(), preset.clone()]);
    assert_eq!(
        fixture.server.wallpaper_key_of("A"),
        fixture.server.wallpaper_key_of("B")
    );
    fixture.server.set_test_volume(&preset, 26, false);
    assert_eq!(fixture.server.wallpaper_audio_for(&base).volume, 26);
    assert_eq!(fixture.server.wallpaper_statuses().len(), 1);
}

#[test]
fn different_wallpapers_keep_different_sounds() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    fixture.install(vec![a.clone(), b.clone()]);
    fixture.server.set_test_volume(&a, 10, false);
    fixture.server.set_test_volume(&b, 20, true);
    assert_eq!(fixture.server.wallpaper_audio_for(&a).volume, 10);
    let other = fixture.server.wallpaper_audio_for(&b);
    assert_eq!((other.volume, other.mute), (20, true));
    let statuses = fixture.server.wallpaper_statuses();
    assert_eq!(statuses.len(), 2);
    assert_ne!(statuses[0].audio, statuses[1].audio);
}

#[test]
fn worker_bootstrap_carries_the_wallpaper_sound() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    fixture.install(vec![a.clone()]);
    fixture.server.set_test_volume(&a, 26, true);
    let sound = fixture.server.wallpaper_audio_for(&a);
    let args = super::super::arguments(&a, &sound, &Default::default(), true).unwrap();
    let volume = args.iter().position(|arg| arg == "--audio-volume").unwrap();
    assert_eq!(args[volume + 1], "26");
    assert!(args.iter().any(|arg| arg == "--mute"));
    assert!(!args.iter().any(|arg| arg == "--audio-group"));
}

fn wire_volume(volume: u8) -> wlr_control::protocol::WallpaperAudio {
    wlr_control::protocol::WallpaperAudio {
        volume: Some(volume),
        ..Default::default()
    }
}

fn set_audio(
    server: &mut Server,
    key: &Path,
    volume: u8,
    expected: Option<wlr_control::protocol::WallpaperAudio>,
) -> anyhow::Result<wlr_control::protocol::ServerFrame> {
    run_accepted(
        server,
        Request::SetWallpaperAudio {
            wallpaper: key.to_owned(),
            audio: wire_volume(volume),
            expected_audio: expected,
        },
    )
}

fn change_independent_wallpaper_volume(server: &mut Server, volume: u8) -> u64 {
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let reply = set_audio(server, &key, volume, Some(wire_volume(40))).unwrap();
    let ServerFrame::Result {
        reply:
            Reply::WallpaperAudio {
                revision,
                applied,
                outputs,
                ..
            },
        ..
    } = reply
    else {
        panic!("expected a wallpaper-audio reply, got {reply:?}");
    };
    assert_eq!(applied, WallpaperAudioApplied::Transaction);
    assert_eq!(outputs, ["A"]);
    revision
}

fn assert_independent_wallpaper_commit(server: &Server, revision: u64, expected: Applied) {
    let events = transactions(server, revision);
    assert!(
        matches!(events.as_slice(), [Event::Transaction {
            output, phase: TransactionPhase::Committed, applied: Some(applied), code: None, ..
        }] if output == "A" && *applied == expected),
        "expected one {expected:?} commit for A, got {events:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn independent_wallpaper_volume_change_is_live() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 40);
    let _running_peer = start_wallpaper(&mut fixture, "A");
    seam::record_separate_starts();
    let server = &mut fixture.server;
    let worker = &server.active["A"];
    assert_eq!(worker.launched.sound, sound(40));
    let running = worker.ticket.request;
    let launch_revision = worker
        .transaction_revision
        .expect("initial launch revision");

    let revision = change_independent_wallpaper_volume(server, 70);
    server.settle_transactions();

    let starts = seam::separate_starts();
    assert!(starts.is_empty(), "a live change started {starts:?}");
    assert!(server.candidates.is_empty());
    assert!(!server.launch_owed_for("A"));
    let worker = &server.active["A"];
    assert_eq!(worker.stage, Stage::Active);
    assert_eq!(worker.ticket.request, running);
    assert_eq!(worker.transaction_revision, Some(launch_revision));
    assert_independent_wallpaper_commit(server, revision, Applied::Live);
}

#[test]
fn independent_wallpaper_volume_to_zero_rebuilds() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 40);
    let mut running_peer = start_wallpaper(&mut fixture, "A");
    let mut replacement_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let worker = &server.active["A"];
    assert_eq!(worker.launched.sound, sound(40));
    let running = worker.ticket.request;

    let revision = change_independent_wallpaper_volume(server, 0);
    let replacement = &server.candidates["A"];
    assert_eq!(replacement.launched.sound, sound(0));
    let replacement_request = replacement.ticket.request;
    assert_ne!(replacement_request, running);
    assert_eq!(server.active["A"].ticket.request, running);
    assert!(transactions(server, revision).is_empty());

    submit_candidate_frame(server, &mut replacement_peer, "A");
    send(
        &mut running_peer,
        &json!({"event":"retired","request":running,"clean":true,"ok":true}),
    )
    .unwrap();
    poll_until(
        server,
        "the replacement can confirm after retirement",
        |server| {
            server
                .candidates
                .get("A")
                .is_some_and(|worker| worker.stage == Stage::Confirming)
        },
    );
    assert!(transactions(server, revision).is_empty());
    confirm_candidate_frame(server, &mut replacement_peer, "A");
    server.settle_transactions();
    assert_eq!(server.active["A"].ticket.request, replacement_request);
    assert_independent_wallpaper_commit(server, revision, Applied::FirstFrame);
}

#[cfg(target_os = "linux")]
fn finish_independent_wallpaper_replacement(
    server: &mut Server,
    running_peer: &mut UnixStream,
    running: u64,
    replacement_peer: &mut UnixStream,
    revision: u64,
) {
    submit_candidate_frame(server, replacement_peer, "A");
    send(
        running_peer,
        &json!({"event":"retired","request":running,"clean":true,"ok":true}),
    )
    .unwrap();
    poll_until(
        server,
        "the replacement can confirm after retirement",
        |server| server.candidates["A"].stage == Stage::Confirming,
    );
    assert!(transactions(server, revision).is_empty());
    confirm_candidate_frame(server, replacement_peer, "A");
    server.settle_transactions();
}

#[cfg(target_os = "linux")]
#[test]
fn wallpaper_volume_change_during_independent_mbb_reaches_the_candidate() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 0);
    let mut running_peer = start_wallpaper(&mut fixture, "A");
    let mut replacement_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let running = server.active["A"].ticket.request;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();

    set_audio(server, &key, 40, Some(wire_volume(0))).unwrap();
    let first_revision = server.revision;
    assert_eq!(server.rejections.owed("A"), Some(first_revision));
    let replacement = &server.candidates["A"];
    assert_eq!(replacement.launched.sound, sound(40));
    let replacement_request = replacement.ticket.request;
    assert_ne!(replacement_request, running);
    seam::record_separate_starts();

    let revision = change_independent_wallpaper_volume(server, 60);
    server.settle_transactions();
    let replacement = &server.candidates["A"];
    assert_eq!(replacement.ticket.request, replacement_request);
    assert_eq!(replacement.launched.sound, sound(60));
    assert_eq!(server.active["A"].ticket.request, running);
    let superseded = transactions(server, first_revision);
    assert!(
        matches!(
            superseded.as_slice(),
            [Event::Transaction {
                output,
                revision,
                phase: TransactionPhase::Failed,
                code: Some(RejectedCode::Superseded),
                applied: None,
                ..
            }] if output == "A" && *revision == first_revision
        ),
        "{superseded:?}"
    );

    // The same again joins the process on its way.
    set_audio(server, &key, 60, Some(wire_volume(60))).unwrap();
    assert!(transactions(server, revision).len() == 1, "superseded");
    let revision = server.revision;
    assert_eq!(
        server.candidates["A"].ticket.request, replacement_request,
        "nothing starts anew"
    );

    finish_independent_wallpaper_replacement(
        server,
        &mut running_peer,
        running,
        &mut replacement_peer,
        revision,
    );
    assert!(seam::separate_starts().is_empty());
    assert_eq!(server.active["A"].ticket.request, replacement_request);
    assert_eq!(server.active["A"].launched.sound, sound(60));
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit("A", revision)]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn setting_unchanged_wallpaper_audio_replaces_a_detached_independent_worker() {
    use super::super::controller_audio::Slot;
    use crate::managed_audio::{Event as AudioEvent, Output};

    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 40);
    let mut running_peer = start_wallpaper(&mut fixture, "A");
    let mut replacement_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let worker = server.active.get_mut("A").unwrap();
    let running = worker.ticket.request;
    worker.audio_hosted = true;
    let (audio, events, _commands) = Output::cpu_channel();
    let slot = Slot::test_live(audio, &server.desired["A"].project, None, running);
    server.audio.insert("A".into(), slot);
    events
        .send(AudioEvent::Fault("audio retries exhausted".into()))
        .unwrap();
    server.poll().unwrap();
    assert!(server.active["A"].audio_detached.is_some());

    let revision = change_independent_wallpaper_volume(server, 40);
    assert!(server.launch_owed_for("A"));
    assert!(!server.candidates.contains_key("A"));
    assert!(transactions(server, revision).is_empty());

    server.audio.get_mut("A").unwrap().test_actor_retired();
    poll_until(server, "the old audio actor retired", |server| {
        !server.audio.contains_key("A")
    });
    let replacement = &server.candidates["A"];
    let replacement_request = replacement.ticket.request;
    assert_ne!(replacement_request, running);
    assert_eq!(replacement.launched.sound, sound(40));
    assert_eq!(server.active["A"].ticket.request, running);
    assert!(transactions(server, revision).is_empty());

    finish_independent_wallpaper_replacement(
        server,
        &mut running_peer,
        running,
        &mut replacement_peer,
        revision,
    );
    let worker = &server.active["A"];
    assert_eq!(worker.ticket.request, replacement_request);
    assert_eq!(worker.launched.sound, sound(40));
    assert!(worker.audio_detached.is_none());
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit("A", revision)]
    );
}

#[test]
fn set_wallpaper_audio_without_enabled_outputs_is_only_stored() {
    use wlr_control::protocol::{Reply, ServerFrame, WallpaperAudioApplied};
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    fixture.install(vec![a]);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    let before = fixture.server.revision;
    let reply = set_audio(&mut fixture.server, &key, 40, Some(Default::default())).unwrap();
    let ServerFrame::Result {
        reply:
            Reply::WallpaperAudio {
                revision,
                applied,
                outputs,
                status,
            },
        ..
    } = reply
    else {
        panic!("expected a wallpaper-audio reply, got {reply:?}");
    };
    assert_eq!(applied, WallpaperAudioApplied::Stored);
    assert!(outputs.is_empty());
    assert_eq!(revision, before + 1);
    assert_eq!(fixture.server.revision, revision);
    assert_eq!(status.wallpapers[0].audio, wire_volume(40));
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 40);
    assert_eq!(
        fixture.server.rejections.owed("A"),
        None,
        "no transaction is owed"
    );
}

#[test]
fn stale_expected_audio_is_a_conflict_carrying_the_current_sound() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    let before = fixture.server.revision;
    let error = set_audio(&mut fixture.server, &key, 40, Some(wire_volume(30))).unwrap_err();
    assert_eq!(control::error_code(&error, false), ErrorCode::Conflict);
    assert_eq!(
        control::error_body(&error, false).audio,
        Some(Box::new(wire_volume(26)))
    );
    assert_eq!(fixture.server.revision, before, "nothing changes");
    // The default written out equals the omitted one.
    set_audio(&mut fixture.server, &key, 40, Some(wire_volume(26))).unwrap();
    let mut explicit = wire_volume(40);
    explicit.mute = Some(false);
    set_audio(&mut fixture.server, &key, 41, Some(explicit)).unwrap();
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 41);
}

#[test]
fn set_wallpaper_audio_of_an_unassigned_wallpaper_is_invalid_request() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    fixture.install(vec![a]);
    let other = fixture.root.join("unassigned");
    fs::create_dir(&other).unwrap();
    let error = set_audio(&mut fixture.server, &other, 40, None).unwrap_err();
    assert_eq!(
        control::error_code(&error, false),
        ErrorCode::InvalidRequest
    );
    assert!(fixture.server.wallpapers.is_empty());
}

#[test]
fn set_wallpaper_audio_of_a_remembered_unassigned_wallpaper_is_stored() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    install_with_sound(&mut fixture, vec![a, b], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    remove(&mut fixture.server, &["A"]);
    assert!(!fixture.server.wallpaper_assigned(&key));

    let before = fixture.server.revision;
    let reply = set_audio(&mut fixture.server, &key, 40, Some(wire_volume(26))).unwrap();
    let ServerFrame::Result {
        reply:
            Reply::WallpaperAudio {
                revision,
                applied,
                outputs,
                status,
            },
        ..
    } = reply
    else {
        panic!("expected a wallpaper-audio reply, got {reply:?}");
    };
    assert_eq!(applied, WallpaperAudioApplied::Stored);
    assert!(outputs.is_empty());
    assert_eq!(revision, before + 1);
    assert!(
        status
            .wallpapers
            .iter()
            .any(|wallpaper| wallpaper.key == key && wallpaper.audio == wire_volume(40))
    );
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 40);
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        40
    );
}

#[test]
fn set_wallpaper_audio_of_a_remembered_wallpaper_without_its_directory_is_stored() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = fixture.scene_assignment("B");
    install_with_sound(&mut fixture, vec![a.clone(), b], "A", 26);
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    remove(&mut fixture.server, &["A"]);
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 26);
    fs::remove_dir_all(&key).unwrap();

    let before = fixture.server.revision;
    set_audio(&mut fixture.server, &key, 40, None).unwrap();
    assert_eq!(fixture.server.revision, before + 1);
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 40);
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        40
    );
}

#[test]
fn set_wallpaper_audio_owes_a_transaction_on_every_enabled_output_of_the_wallpaper() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = on(&a, "B");
    let stopped = on(&a, "C");
    let other = fixture.scene_assignment("D");
    fixture.install(vec![a, b, stopped, other]);
    fixture
        .server
        .enabled
        .extend(["A", "B", "D"].map(String::from));
    let mut a_peer = hand_in_candidate(&mut fixture, "A");
    let mut b_peer = hand_in_candidate(&mut fixture, "B");
    let key = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    let reply = reply_before_poll(
        &mut fixture.server,
        Request::SetWallpaperAudio {
            wallpaper: key.clone(),
            audio: wire_volume(26),
            expected_audio: None,
        },
    )
    .unwrap();
    let ServerFrame::Result {
        reply:
            Reply::WallpaperAudio {
                revision,
                applied,
                outputs,
                ..
            },
        ..
    } = reply
    else {
        panic!("expected a wallpaper-audio reply, got {reply:?}");
    };
    assert_eq!(applied, WallpaperAudioApplied::Transaction);
    assert_eq!(
        outputs,
        ["A", "B"],
        "the stopped C and the other wallpaper's D are not listed"
    );
    let server = &mut fixture.server;
    assert!(server.candidates.is_empty());
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(revision));
    }
    assert!(transactions(server, revision).is_empty());
    server.poll().unwrap();
    for (name, peer) in [("A", &mut a_peer), ("B", &mut b_peer)] {
        submit_candidate_frame(server, peer, name);
        confirm_candidate_frame(server, peer, name);
    }
    server.settle_transactions();
    assert_eq!(
        transactions(server, revision),
        [
            &first_frame_commit("A", revision),
            &first_frame_commit("B", revision),
        ]
    );
    assert_eq!(server.wallpapers.audio(&key).volume, 26);
}

#[cfg(target_os = "linux")]
#[test]
fn wallpaper_sound_change_fails_only_the_output_that_requires_recovery() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let b = on(&a, "B");
    fixture.install(vec![a, b]);
    let _running_b = start_wallpaper(&mut fixture, "B");
    seam::record_separate_starts();
    let server = &mut fixture.server;
    server.enabled.insert("A".to_owned());
    server
        .test_stop(
            "A",
            ProblemCode::CleanupUnconfirmed,
            "explicit recovery needed",
        )
        .unwrap();
    let key = server.wallpaper_key_of("A").unwrap().to_owned();

    let reply = set_audio(server, &key, 40, None).unwrap_or_else(|error| {
        panic!(
            "A's recovery must not refuse the sound change for B: {:?}, {error:#}",
            control::error_code(&error, false)
        );
    });
    let ServerFrame::Result {
        reply:
            Reply::WallpaperAudio {
                revision,
                applied,
                outputs,
                ..
            },
        ..
    } = reply
    else {
        panic!("expected a wallpaper-audio reply, got {reply:?}");
    };
    assert_eq!(applied, WallpaperAudioApplied::Transaction);
    assert_eq!(outputs, ["A", "B"]);
    assert_eq!(
        saved_desired(server)["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        40
    );

    let events = transactions(server, revision);
    assert!(
        matches!(events.as_slice(), [
        Event::Transaction { output, phase: TransactionPhase::Failed,
            code: Some(RejectedCode::RecoveryRequired), applied: None, .. }
    ] if output == "A"),
        "{events:?}"
    );
    assert_eq!(server.rejections.owed("B"), Some(revision));
    let started = seam::separate_starts();
    assert!(
        started.iter().all(|(output, _)| output == "B")
            && (!started.is_empty() || server.launch_owed_for("B")),
        "{started:?}"
    );
}

#[test]
fn wallpaper_sound_of_the_previous_wallpaper_survives_a_rollback_before_first_frame() {
    let mut fixture = Fixture::new();
    let previous = fixture.scene_assignment("A");
    let next = on(&fixture.scene_assignment("next"), "A");
    install_with_sound(&mut fixture, vec![previous.clone()], "A", 40);
    let _running_peer = start_wallpaper(&mut fixture, "A");
    let mut failing_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let running_pid = server.active["A"].owned.id();
    let revision = accepted_revision(server, Request::set_assignment(next.to_wire()).unwrap());

    let request = server.candidates["A"].ticket.request;
    send(
        &mut failing_peer,
        &json!({"event":"configuring","request":request,"sequence":1}),
    )
    .unwrap();
    server.poll().unwrap();
    let candidate = server.candidates.get_mut("A").expect("Y is preparing");
    assert_eq!(candidate.stage, Stage::Preparing);
    candidate.deadline = Some(Instant::now() - Duration::from_secs(1));
    server.poll().unwrap();
    if let Some(candidate) = server.candidates.get_mut("A") {
        candidate.clean = Some(true);
    }
    poll_until(server, "failed candidate retired", |server| {
        server.candidates.is_empty()
    });

    let saved = saved_desired(server);
    assert_eq!(saved["assignments"][0]["project"], json!(previous.project));
    assert_eq!(
        server.active["A"].owned.id(),
        running_pid,
        "X stayed on screen"
    );
    let events = transactions(server, revision);
    assert!(
        matches!(events.as_slice(), [Event::Transaction { output, phase: TransactionPhase::Failed,
        code: Some(RejectedCode::ActivationFailed), .. }] if output == "A"),
        "{events:?}"
    );
    assert_eq!(
        saved["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        40,
        "X's sound survives the rollback"
    );
    let restored = server.wallpaper_audio_for(&previous);
    assert_eq!(restored.volume, 40);
    let argv = arguments(&previous, &restored, &Default::default(), true).unwrap();
    assert!(
        argv.windows(2).any(|pair| pair == ["--audio-volume", "40"]),
        "{argv:?}"
    );
}

#[test]
fn wallpaper_sound_record_of_the_replaced_wallpaper_stays_after_commit() {
    let mut fixture = Fixture::new();
    let previous = fixture.scene_assignment("A");
    let next = on(&fixture.scene_assignment("next"), "A");
    install_with_sound(&mut fixture, vec![previous], "A", 40);
    let mut running_peer = start_wallpaper(&mut fixture, "A");
    let mut next_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let key_text = key.to_str().unwrap();
    let running = server.active["A"].ticket.request;
    let revision = accepted_revision(server, Request::set_assignment(next.to_wire()).unwrap());

    assert!(transactions(server, revision).is_empty());
    assert_eq!(
        saved_desired(server)["wallpapers"][key_text]["audio"]["volume"],
        40,
        "X's sound is kept until Y commits"
    );

    submit_candidate_frame(server, &mut next_peer, "A");
    retire_replaced_wallpaper(server, &mut running_peer, running);
    assert_eq!(
        saved_desired(server)["wallpapers"][key_text]["audio"]["volume"],
        40,
        "the submitted frame still needs confirmation"
    );
    confirm_candidate_frame(server, &mut next_peer, "A");
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit("A", revision)]
    );
    let saved = saved_desired(server);
    assert_eq!(saved["assignments"][0]["project"], json!(next.project));
    assert_eq!(
        saved["wallpapers"][key_text]["audio"]["volume"], 40,
        "{saved}"
    );
    assert!(
        server
            .wallpaper_statuses()
            .iter()
            .any(|wallpaper| wallpaper.key == key && wallpaper.audio == wire_volume(40))
    );
}

fn apply_wire(
    server: &mut Server,
    assignment: &Assignment,
    outputs: Option<OutputSet>,
    wallpapers: Option<Value>,
) -> u64 {
    let mut document = json!({"version":DESIRED_VERSION, "assignments":[assignment.to_wire()]});
    if let Some(wallpapers) = wallpapers {
        document["wallpapers"] = wallpapers;
    }
    let config: wlr_control::protocol::DesiredConfig = serde_json::from_value(document).unwrap();
    accepted_revision(server, Request::Apply { config, outputs })
}

#[test]
fn apply_with_a_default_wallpaper_record_resets_the_saved_sound() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a.clone()], "A", 40);
    let _peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let key_text = key.to_str().unwrap();
    apply_wire(
        server,
        &a,
        None,
        Some(json!({key_text: {"audio":{"volume":0}}})),
    );

    let saved = saved_desired(server);
    assert!(saved["wallpapers"].get(key_text).is_none(), "{saved}");
    assert_eq!(server.wallpaper_audio_for(&a).volume, 0);
}

#[test]
fn apply_without_a_record_for_an_applied_wallpaper_removes_it() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a.clone()], "A", 40);
    let _peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    apply_wire(server, &a, None, None);

    let saved = saved_desired(server);
    assert!(
        saved["wallpapers"].get(key.to_str().unwrap()).is_none(),
        "{saved}"
    );
    assert_eq!(server.wallpaper_audio_for(&a).volume, 0);
}

#[cfg(target_os = "linux")]
#[test]
fn apply_to_one_output_rebuilds_every_enabled_output_of_the_wallpaper() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    fixture.install(vec![a.clone(), on(&a, "B")]);
    let _running_a = start_wallpaper(&mut fixture, "A");
    let _running_b = start_wallpaper(&mut fixture, "B");
    seam::record_separate_starts();
    let server = &mut fixture.server;
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let key_text = key.to_str().unwrap();
    let revision = apply_wire(
        server,
        &a,
        Some(OutputSet::one("A").unwrap()),
        Some(json!({key_text: {"audio":{"volume":40}}})),
    );

    assert_eq!(
        saved_desired(server)["wallpapers"][key_text]["audio"]["volume"],
        40
    );
    assert_eq!(server.rejections.owed("A"), Some(revision));
    assert_eq!(
        server.rejections.owed("B"),
        Some(revision),
        "B shares the changed sound"
    );
    assert!(
        seam::separate_starts()
            .iter()
            .any(|(output, _)| output == "B")
            || server.launch_owed_for("B")
    );
}

#[test]
fn set_assignment_saves_new_wallpapers_with_their_sound_in_one_revision() {
    use super::super::group_runtime::transitions::seam;
    use wlr_control::protocol::{OutputAssignments, WallpaperSettings};
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    let (worker, _peer) = fixture.cpu_worker("A");
    seam::hand_in_output_candidate(worker);
    let key = crate::config::wallpaper_key(&a).unwrap();
    let before = fixture.server.revision;
    run_accepted(
        &mut fixture.server,
        Request::SetAssignment {
            assignments: OutputAssignments::new(vec![a.to_wire()]).unwrap(),
            wallpapers: std::collections::BTreeMap::from([(
                key.clone(),
                WallpaperSettings {
                    audio: wire_volume(30),
                },
            )]),
            expected_assignment: None,
        },
    )
    .unwrap();
    assert!(fixture.server.revision > before);
    assert_eq!(fixture.server.wallpapers.audio(&key).volume, 30);
    assert_eq!(
        saved_desired(&fixture.server)["wallpapers"],
        json!({key.to_str().unwrap(): {"audio":{"volume":30}}})
    );
}

#[test]
fn volume_survives_switching_to_another_wallpaper_and_back() {
    use wlr_control::protocol::{OutputAssignments, WallpaperSettings};

    let mut fixture = Fixture::new();
    let first = fixture.scene_assignment("A");
    let second = on(&fixture.scene_assignment("B"), "A");
    let key = crate::config::wallpaper_key(&first).unwrap();
    let mut first_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let revision = accepted_revision(
        server,
        Request::SetAssignment {
            assignments: OutputAssignments::new(vec![first.to_wire()]).unwrap(),
            wallpapers: std::collections::BTreeMap::from([(
                key.clone(),
                WallpaperSettings {
                    audio: wire_volume(30),
                },
            )]),
            expected_assignment: None,
        },
    );
    submit_candidate_frame(server, &mut first_peer, "A");
    confirm_candidate_frame(server, &mut first_peer, "A");
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit("A", revision)]
    );

    let mut second_peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    let running = server.active["A"].ticket.request;
    let revision = accepted_revision(server, Request::set_assignment(second.to_wire()).unwrap());
    submit_candidate_frame(server, &mut second_peer, "A");
    retire_replaced_wallpaper(server, &mut first_peer, running);
    confirm_candidate_frame(server, &mut second_peer, "A");
    assert_eq!(
        transactions(server, revision),
        [&first_frame_commit("A", revision)]
    );
    assert_eq!(server.desired["A"], second);
    assert_eq!(
        saved_desired(server)["wallpapers"][key.to_str().unwrap()]["audio"]["volume"],
        30,
        "A is remembered after B replaces it"
    );
    let remembered = server.wire_status(&mut control::WireCache::default());
    let status = remembered
        .wallpapers
        .iter()
        .find(|wallpaper| wallpaper.key == key)
        .unwrap();
    assert_eq!(status.audio.volume, Some(30));
    assert!(status.sound.is_none());

    server.engine = recording_engine(&fixture.root);
    accepted_revision(server, Request::set_assignment(first.to_wire()).unwrap());
    let status = server.wire_status(&mut control::WireCache::default());
    let status = status
        .wallpapers
        .iter()
        .find(|wallpaper| wallpaper.key == key)
        .unwrap();
    assert_eq!(status.audio.volume, Some(30));
    let pid = server.candidates["A"].owned.id();
    let path = fixture.root.join(format!("bootstrap-{pid}.json"));
    poll_until(server, "worker receives its bootstrap", |_| path.is_file());
    let message: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let config =
        crate::config::Config::parse(&serde_json::to_vec(&message["config"]).unwrap()).unwrap();
    assert_eq!(config.assignments, [first]);
    let sound = WallpaperAudio::parse(&message["audio"]).unwrap();
    let paths = install::WorkerPaths::from_bootstrap(&message["installation"]).unwrap();
    let argv = arguments(
        &config.assignments[0],
        &sound,
        &paths,
        message["pointer"].as_bool().unwrap(),
    )
    .unwrap();
    assert!(
        argv.windows(2).any(|pair| pair == ["--audio-volume", "30"]),
        "{argv:?}"
    );
}

#[test]
fn sixty_fifth_wallpaper_remembers_the_volume_of_the_first() {
    let mut fixture = Fixture::new();
    let wallpapers: Vec<Assignment> = (0..65)
        .map(|index| on(&fixture.scene_assignment(&format!("W{index}")), "A"))
        .collect();
    fixture.install(vec![wallpapers[0].clone()]);
    for (index, wallpaper) in (1u8..).zip(&wallpapers) {
        let server = &mut fixture.server;
        server.desired.insert("A".to_owned(), wallpaper.clone());
        let key = crate::config::wallpaper_key(wallpaper).unwrap();
        server.wallpapers.set(key, sound(index));
        server.persist(None, false).unwrap();
    }
    let server = &mut fixture.server;
    let first = crate::config::wallpaper_key(&wallpapers[0]).unwrap();
    assert_eq!(
        saved_desired(server)["wallpapers"]
            .as_object()
            .map(serde_json::Map::len),
        Some(65)
    );
    server.desired.insert("A".to_owned(), wallpapers[0].clone());
    server.persist(None, false).unwrap();
    assert_eq!(server.wallpaper_audio_for(&wallpapers[0]), sound(1));
    assert_eq!(server.wallpapers.audio(&first), sound(1));
}

/// The saved Store document and its byte length.
fn saved_store(server: &Server) -> (Value, usize) {
    let bytes = server.store.read().unwrap().expect("a saved Store");
    (serde_json::from_slice(&bytes).unwrap(), bytes.len())
}

#[test]
fn unassigned_records_over_the_size_limit_evict_the_least_recently_used() {
    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 26);
    let assigned = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    let remembered = fixture.fill_store_with_remembered_sound();
    let added = remembered.len();
    let remembered = |index: usize| remembered[index].clone();

    let (saved, bytes) = saved_store(&fixture.server);
    assert!(bytes <= crate::config::MAX_BYTES, "{bytes}");
    let records = saved["desired"]["wallpapers"].as_object().unwrap();
    assert_eq!(
        records[assigned.to_str().unwrap()]["audio"]["volume"],
        26,
        "an assigned wallpaper keeps its record"
    );
    let kept: Vec<usize> = (0..added)
        .filter(|index| records.contains_key(remembered(*index).to_str().unwrap()))
        .collect();
    let evicted = added - kept.len();
    assert_eq!(
        kept,
        (evicted..added).collect::<Vec<_>>(),
        "the least recently used records go first"
    );
    let recency = saved["wallpaper_recency"].clone();
    assert_eq!(
        recency.as_array().unwrap().last(),
        Some(&json!(assigned)),
        "the assignment is the most recent use"
    );

    restart_from_saved_store(&mut fixture);
    let order: Vec<Value> = fixture
        .server
        .wallpapers
        .oldest_first()
        .map(|key| json!(key))
        .collect();
    assert_eq!(Value::Array(order), recency);
    let newest = remembered(0).with_file_name(format!("newest{}", "w".repeat(200)));
    fs::create_dir(&newest).unwrap();
    fixture.server.wallpapers.set(newest.clone(), sound(30));
    fixture.server.persist(None, false).unwrap();
    let (saved, bytes) = saved_store(&fixture.server);
    assert!(bytes <= crate::config::MAX_BYTES, "{bytes}");
    let records = saved["desired"]["wallpapers"].as_object().unwrap();
    assert!(
        !records.contains_key(remembered(evicted).to_str().unwrap()),
        "the order survives a restart: the next oldest record goes"
    );
    assert!(records.contains_key(newest.to_str().unwrap()));
    assert!(records.contains_key(assigned.to_str().unwrap()));
}

/// The manager's start applies the saved Store through the ordinary command
/// path: an assignment next to more remembered records than a request may
/// carry starts its output and keeps every record in its order of use.
#[test]
fn start_restores_an_assignment_next_to_many_remembered_records() {
    use wlr_control::protocol::{MAX_OUTPUTS, ProblemCode};

    let mut fixture = Fixture::new();
    let a = fixture.scene_assignment("A");
    install_with_sound(&mut fixture, vec![a], "A", 26);
    let assigned = fixture.server.wallpaper_key_of("A").unwrap().to_owned();
    fixture.server.enabled.insert("A".to_owned());
    fixture.fill_store_with_remembered_sound();
    let (saved, _) = saved_store(&fixture.server);
    let records = saved["desired"]["wallpapers"].clone();
    let recency = saved["wallpaper_recency"].clone();
    assert!(
        records.as_object().unwrap().len() > MAX_OUTPUTS + 1,
        "more remembered records than a request may carry"
    );
    assert_eq!(saved["enabled"], json!(["A"]));

    restart_from_saved_store(&mut fixture);
    let mut peer = hand_in_candidate(&mut fixture, "A");
    let server = &mut fixture.server;
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .expect("the start-up restore is accepted");
    assert!(
        server
            .last_error
            .as_ref()
            .is_none_or(|problem| problem.code != ProblemCode::RestoreFailed),
        "{:?}",
        server.last_error
    );
    submit_candidate_frame(server, &mut peer, "A");
    confirm_candidate_frame(server, &mut peer, "A");
    assert!(server.active.contains_key("A"), "the output runs");
    assert!(server.enabled.contains("A"));
    assert_eq!(server.wallpaper_audio_for(&server.desired["A"]), sound(26));

    let order: Vec<Value> = server
        .wallpapers
        .oldest_first()
        .map(|key| json!(key))
        .collect();
    assert_eq!(Value::Array(order), recency, "the order of use is kept");
    let (saved, _) = saved_store(server);
    assert_eq!(
        saved["desired"]["wallpapers"], records,
        "every record is kept"
    );
    assert_eq!(saved["wallpaper_recency"], recency);
    assert_eq!(records[assigned.to_str().unwrap()]["audio"]["volume"], 26);
}
