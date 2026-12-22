//! Make-before-break of a Shared group end to end over the assembled chunks
//! (decision `shared/group-make-before-break`): the candidate's own held
//! scope next to the running generation's, the takeover at `RetiringOld`,
//! the running root's real retirement and scope proof, the sound handoff
//! through the group's one actor, and the paths that give way without a
//! refusal (resources, a lost output, a service quiesce).
use super::*;
use crate::config::WallpaperAudio;
use crate::manager::Connection;
use crate::manager_runtime::controller_audio::Slot;
use crate::manager_runtime::group_fit::FitMonitor;
use crate::manager_runtime::group_runtime::Launch;
use crate::manager_runtime::group_runtime::transitions::seam;
use std::num::NonZeroU64;
use wlr_control::protocol::{
    Applied, Event, Reply, ServerFrame, TransactionPhase, WallpaperAudioApplied,
};

fn status_code(server: &mut Server) -> Option<RejectedCode> {
    let wire = server.wire_status(&mut super::super::super::control::WireCache::default());
    // A rejection of the Shared process shows on each of its outputs.
    let code = output_of(&wire, "A")
        .last_rejected
        .as_ref()
        .map(|rejected| rejected.code);
    assert_eq!(
        code,
        output_of(&wire, "B")
            .last_rejected
            .as_ref()
            .map(|rejected| rejected.code)
    );
    code
}

fn saved_project(server: &Server) -> std::path::PathBuf {
    server.desired["A"].project.clone()
}

fn change_wallpaper_sound(server: &mut Server) -> u64 {
    set_wallpaper_sound(
        server,
        WallpaperAudio {
            volume: 40,
            ..Default::default()
        },
        WallpaperAudio::default(),
    )
}

fn set_wallpaper_sound(
    server: &mut Server,
    audio: WallpaperAudio,
    expected: WallpaperAudio,
) -> u64 {
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    let audio = audio.wire();
    let reply = run_accepted(
        server,
        Request::SetWallpaperAudio {
            wallpaper: key.clone(),
            audio: audio.clone(),
            expected_audio: Some(expected.wire()),
        },
    )
    .unwrap_or_else(|error| {
        let code = crate::manager_runtime::control::error_code(&error, false);
        panic!("the wallpaper sound command must be accepted, got {code:?}: {error:#}");
    });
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
    assert_eq!(applied, WallpaperAudioApplied::Transaction);
    assert_eq!(outputs, ["A", "B"]);
    assert!(
        status
            .wallpapers
            .iter()
            .any(|wallpaper| wallpaper.key == key && wallpaper.audio == audio)
    );
    revision
}

fn sound_transactions(server: &Server, accepted: u64) -> Vec<Event> {
    transaction_events(server)
        .into_iter()
        .filter(
            |event| matches!(event, Event::Transaction { revision, .. } if *revision >= accepted),
        )
        .collect()
}

/// A running Shared group `desk` (A and B) launched with wallpaper sound,
/// and a replacement root handed in for a relaunch.
/// `in_process` makes the root play its own sound (Video or Web).
fn running_sound_desk(
    in_process: bool,
    volume: u8,
) -> (RuntimeFixture, UnixStream, u64, WallpaperAudio) {
    super::super::transaction_per_output::desk_planner();
    let mut runtime = restart_fixture();
    let scopes = runtime.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let first = runtime.group.as_ref().unwrap();
    let specification = first.specification.clone();
    let server = &mut runtime.base.server;
    for member in &specification.members {
        server.state.cancel(&member.output);
        server
            .state
            .outputs
            .get_mut(&member.output)
            .unwrap()
            .connection = Connection::Present;
    }
    server
        .recovery
        .test_forget_generation(first.worker.ticket.request);
    server.recovery.test_capability(&scopes);
    let initial = WallpaperAudio {
        volume,
        ..Default::default()
    };
    let key = server.wallpaper_key_of("A").unwrap().to_owned();
    server.wallpapers.set(key, initial.clone());
    server.persist(None, true).unwrap();

    let (root, running_peer) = runtime.base.cpu_worker(RESTART_KEY);
    seam::hand_in_group_root(root, scopes.clone());
    let server = &mut runtime.base.server;
    server.spawn_group(specification).unwrap();
    let group = server.groups.get_mut("desk").unwrap();
    assert_eq!(group.worker.launched.sound, initial);
    group.worker.stage = Stage::Active;
    group.worker.audio_audible = in_process;
    group.profile = true;
    group.audio_permitted = true;
    run_members(group);
    let running = group.worker.ticket.request;
    for name in ["A", "B"] {
        assert!(server.group_member_shows(name, &server.desired[name]));
    }

    let (replacement, _replacement_peer) = runtime.base.cpu_worker(RESTART_KEY);
    seam::hand_in_group_root(replacement, scopes);
    (runtime, running_peer, running, initial)
}

/// Every message the peer of a worker has received so far.
fn received_messages(peer: &mut UnixStream) -> Vec<Value> {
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
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect()
}

/// After a sound change: the running generation `running` still runs, no
/// replacement was taken, and A and B each committed `live`.
fn assert_desk_took_the_sound_live(server: &mut Server, running: u64, revision: u64) {
    let unused_root = seam::take_group_root(RESTART_KEY);
    let root_was_unused = unused_root.is_some();
    if let Some(root) = unused_root {
        server.quarantine.push(root.worker);
    }
    assert!(
        server.group_candidates.is_empty(),
        "a live change has no candidate"
    );
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert!(server.group_running(RESTART_KEY));
    assert!(
        root_was_unused,
        "a live change leaves the supplied root unused"
    );
    assert!(server.launches.is_empty());
    let events = sound_transactions(server, revision);
    assert_eq!(events.len(), 2, "{events:?}");
    for name in ["A", "B"] {
        let committed_live = events.iter().any(|event| {
            matches!(
                event,
                Event::Transaction {
                    output,
                    phase: TransactionPhase::Committed,
                    applied: Some(Applied::Live),
                    code: None,
                    ..
                } if output == name
            )
        });
        assert!(
            committed_live,
            "expected a live commit for {name}, got {events:?}"
        );
    }
}

fn assert_shared_wallpaper_sound_is_live(audio: WallpaperAudio) {
    let (mut runtime, _running_peer, running, initial) = running_sound_desk(false, 40);
    let server = &mut runtime.base.server;
    let revision = set_wallpaper_sound(server, audio, initial);
    server.settle_transactions();
    assert_desk_took_the_sound_live(server, running, revision);
}

#[test]
fn live_wallpaper_sound_reaches_a_shared_process_playing_its_own_sound() {
    let (mut runtime, mut running_peer, running, initial) = running_sound_desk(true, 40);
    let server = &mut runtime.base.server;
    received_messages(&mut running_peer);
    let wanted = WallpaperAudio {
        volume: 70,
        mute: true,
        ..Default::default()
    };
    let revision = set_wallpaper_sound(server, wanted.clone(), initial);
    server.settle_transactions();
    let sent: Vec<_> = received_messages(&mut running_peer)
        .into_iter()
        .filter(|message| message["command"] == "wallpaper-sound")
        .collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["sound"], json!({"volume":70,"mute":true}));
    assert_eq!(server.groups["desk"].worker.launched.sound, wanted);
    assert_desk_took_the_sound_live(server, running, revision);
}

#[test]
fn failed_live_wallpaper_sound_rebuilds_the_sound_and_keeps_the_picture() {
    let (mut runtime, running_peer, running, initial) = running_sound_desk(true, 40);
    // The running root's control channel breaks: the live change cannot reach it.
    drop(running_peer);
    let server = &mut runtime.base.server;
    let revision = set_wallpaper_sound(
        server,
        WallpaperAudio {
            volume: 60,
            ..Default::default()
        },
        initial.clone(),
    );
    server.settle_transactions();
    let early = sound_transactions(server, revision);
    assert!(
        early.is_empty(),
        "a failed live change commits nothing live: {early:?}"
    );
    // The running generation keeps showing A and B until its replacement shows.
    assert_eq!(server.groups["desk"].worker.ticket.request, running);
    assert!(server.groups["desk"].worker.sound_rebuild);
    assert_eq!(server.groups["desk"].worker.launched.sound, initial);
    assert!(server.group_running(RESTART_KEY));
    assert_eq!(server.groups["desk"].worker.stage, Stage::Active);
    server.launch_owed(false).unwrap();
    let candidate = server
        .group_candidates
        .get("desk")
        .expect("a new Shared generation rebuilds the sound");
    assert_ne!(candidate.worker.ticket.request, running);
    assert_eq!(
        candidate.worker.launched.sound,
        WallpaperAudio {
            volume: 60,
            ..Default::default()
        }
    );
}

#[test]
fn wallpaper_volume_change_is_live_on_a_running_shared_process() {
    assert_shared_wallpaper_sound_is_live(WallpaperAudio {
        volume: 60,
        ..Default::default()
    });
}

#[test]
fn wallpaper_mute_is_live_on_a_running_shared_process() {
    assert_shared_wallpaper_sound_is_live(WallpaperAudio {
        volume: 40,
        mute: true,
        ..Default::default()
    });
}

#[test]
fn wallpaper_sound_change_relaunches_a_running_shared_process() {
    super::super::transaction_per_output::desk_planner();
    let mut runtime = restart_fixture();
    let (running_peer, running) = running_desk(&mut runtime);
    let server = &mut runtime.base.server;
    let members = ["A", "B"].map(String::from);
    for name in &members {
        server.state.outputs.get_mut(name).unwrap().connection = Connection::Present;
    }
    assert!(
        members
            .iter()
            .all(|name| server.group_member_shows(name, &server.desired[name]))
    );
    server.owe_transactions(&members.into());
    server.test_group_first_frame("desk");
    assert_eq!(sound_transactions(server, server.revision).len(), 2);
    server.events = Default::default();

    let scopes = runtime.base.root.join("scopes");
    let (worker, peer) = runtime.base.cpu_worker(RESTART_KEY);
    runtime.peer = peer;
    seam::hand_in_group_root(worker, scopes);

    let server = &mut runtime.base.server;
    let revision = change_wallpaper_sound(server);
    // If no new root was launched, return the fixture's unused worker for cleanup.
    if let Some(unused) = seam::take_group_root(RESTART_KEY) {
        server.quarantine.push(unused.worker);
    }
    let early = sound_transactions(server, revision);
    assert!(
        early.is_empty(),
        "the old silent generation cannot commit the sound change: {early:?}"
    );
    let candidate = server
        .group_candidates
        .get("desk")
        .expect("a new Shared generation prepares the sound change")
        .worker
        .ticket
        .request;
    assert_ne!(candidate, running);
    assert_eq!(server.groups["desk"].worker.ticket.request, running);

    let mut fixture = MbbFixture {
        runtime,
        running_peer,
        running,
        candidate,
    };
    fixture.present_all();
    fixture.retire_running();
    fixture.poll_until("the sound generation committed", |server| {
        server.group_candidates.is_empty()
    });
    fixture.poll();
    let server = fixture.server();
    assert_eq!(server.groups["desk"].worker.ticket.request, candidate);
    let events = sound_transactions(server, revision);
    let mut outputs: Vec<_> = events
        .iter()
        .map(|event| match event {
            Event::Transaction {
                output,
                phase: TransactionPhase::Committed,
                applied: Some(Applied::FirstFrame),
                code: None,
                ..
            } => output.as_str(),
            other => panic!("expected a first-frame commit, got {other:?}"),
        })
        .collect();
    outputs.sort_unstable();
    assert_eq!(outputs, ["A", "B"], "{events:?}");
}

#[test]
fn wallpaper_sound_shared_candidate_with_old_sound_does_not_commit_new_revision() {
    super::super::transaction_per_output::desk_planner();
    let mut fixture = MbbFixture::new();
    // Y's candidate is already preparing at volume 0, with the same assignments
    // it will still have at volume 40.
    fixture.arm();
    let stale = fixture.candidate;
    let server = fixture.server();
    server.persist(None, true).unwrap();
    server.owe_transactions(&["A", "B"].map(String::from).into());
    server.events = Default::default();
    let revision = change_wallpaper_sound(server);

    // A manager can cancel the stale candidate before any frame reaches it.
    // If it keeps the candidate, let that generation present and finish its handoff.
    if server
        .group_candidates
        .get("desk")
        .is_some_and(|candidate| candidate.worker.ticket.request == stale && !candidate.stopping)
    {
        fixture.present_all();
        fixture.retire_running();
        fixture.poll_until("the old-sound candidate finished its handoff", |server| {
            server
                .group_candidates
                .get("desk")
                .is_none_or(|candidate| candidate.worker.ticket.request != stale)
        });
        fixture.poll();
    }
    let events = sound_transactions(fixture.server(), revision);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::Transaction {
        output, phase: TransactionPhase::Committed, ..
    } if output == "A" || output == "B")),
        "the old-sound generation acknowledged volume 40: {events:?}"
    );
}

#[test]
fn wallpaper_sound_shared_member_requiring_recovery_fails_alone() {
    use wlr_control::protocol::ProblemCode;

    super::super::transaction_per_output::desk_planner();
    let mut runtime = restart_fixture();
    let (_running_peer, _) = running_desk(&mut runtime);
    let server = &mut runtime.base.server;
    server
        .state
        .cleanup_refused(
            "A",
            ProblemCode::CleanupUnconfirmed,
            "explicit recovery needed",
        )
        .unwrap();
    seam::record_separate_starts();
    seam::assume_candidate_starts(true);
    server.events = Default::default();

    let revision = change_wallpaper_sound(server);
    let events = sound_transactions(server, revision);
    assert!(
        matches!(events.as_slice(), [Event::Transaction {
        output, phase: TransactionPhase::Failed, code: Some(RejectedCode::RecoveryRequired), applied: None, ..
    }] if output == "A"),
        "{events:?}"
    );
    assert_eq!(
        server.rejections.owed("B"),
        Some(revision),
        "B can rebuild its sound"
    );
}

#[test]
fn wallpaper_sound_waits_for_recover_when_both_shared_members_require_it() {
    use crate::managed_audio::{Command as AudioCommand, Output};
    use wlr_control::protocol::{OutputSet, ProblemCode, Stage as WireStage};

    let (mut runtime, mut running_peer, running, initial) = running_sound_desk(false, 26);
    let other = runtime.base.scene_assignment("C");
    let (other_worker, _other_peer) = runtime.base.cpu_worker("C");
    seam::hand_in_output_candidate(other_worker);
    let server = &mut runtime.base.server;
    let unused = seam::take_group_root(RESTART_KEY).unwrap();
    server.quarantine.push(unused.worker);

    let (audio, _audio_events, audio_commands) = Output::cpu_channel();
    let group = server.groups.get_mut("desk").unwrap();
    server.audio.insert(
        RESTART_KEY.into(),
        Slot::test_live(
            audio,
            &group.owner.project,
            group.owner.assets.as_deref(),
            running,
        ),
    );
    group.worker.audio_hosted = true;
    group.audio_started = true;
    server.recovery.bind_audio(RESTART_KEY, running, running);
    server.recovery.submit_audio(RESTART_KEY, running, running);
    for name in ["A", "B"] {
        server
            .state
            .cleanup_refused(
                name,
                ProblemCode::CleanupUnconfirmed,
                "explicit recovery needed",
            )
            .unwrap();
    }
    let status = server.wire_status(&mut super::super::super::control::WireCache::default());
    for name in ["A", "B"] {
        assert_eq!(output_of(&status, name).stage, WireStage::RecoveryRequired);
        assert!(server.group_member_shows(name, &server.desired[name]));
    }

    // An unrelated first frame is still owed when the sound request settles.
    run_accepted(server, apply_request(&[other], Some("C"), None)).unwrap();
    assert!(server.rejections.owed("C").is_some());
    received_commands(&mut running_peer);
    let wanted = WallpaperAudio {
        volume: 40,
        ..Default::default()
    };
    let revision = set_wallpaper_sound(server, wanted.clone(), initial.clone());
    let key = server.wallpaper_key_of("A").unwrap();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["wallpapers"][key.to_str().unwrap()]["audio"],
        wanted.value()
    );
    let events = sound_transactions(server, revision);
    assert_eq!(events.len(), 2, "{events:?}");
    for name in ["A", "B"] {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Transaction {
            output, phase: TransactionPhase::Failed, code: Some(RejectedCode::RecoveryRequired),
            applied: None, ..
        } if output == name)),
            "expected a recovery-required failure for {name}: {events:?}"
        );
    }

    assert!(server.group_candidates.is_empty());
    assert!(!server.launches.contains(&Launch::Group("desk".into())));
    let group = &server.groups["desk"];
    assert_eq!(group.worker.ticket.request, running);
    assert!(server.group_running(RESTART_KEY));
    assert!(group.members.iter().all(|member| !member.stop_requested));
    assert!(!group.worker.sound_rebuild);
    assert!(
        !received_commands(&mut running_peer)
            .iter()
            .any(|command| matches!(
                command.as_str(),
                "stop" | "shared-stop-member" | "wallpaper-sound" | "audio-detach"
            ))
    );
    assert!(
        !audio_commands.try_iter().any(|command| matches!(
            command,
            AudioCommand::SetGain(_) | AudioCommand::Prepare(_) | AudioCommand::RetireProducer(_)
        )),
        "the running sound must keep volume 26 until recover"
    );
    assert_eq!(group.worker.launched.sound, initial);

    let reply = run_accepted(
        server,
        Request::Recover {
            outputs: Some(OutputSet::new(vec!["A".into(), "B".into()]).unwrap()),
        },
    )
    .unwrap();
    assert!(matches!(
        reply,
        ServerFrame::Result {
            reply: Reply::Accepted { .. },
            ..
        }
    ));
    for name in ["A", "B"] {
        assert!(server.state.outputs[name].recovery_required.is_none());
    }
    assert!(server.group_running(RESTART_KEY));
    assert_eq!(server.groups["desk"].worker.launched.sound, wanted);
    assert!(
        audio_commands
            .try_iter()
            .any(|command| matches!(command, AudioCommand::SetGain(_)))
    );
}

/// A candidate member's event as its root sends it on the wire.
fn candidate_event(fixture: &mut MbbFixture, index: usize, event: MemberEvent) {
    let candidate = fixture.candidate;
    let address = fixture.server().group_candidates["desk"].members[index]
        .expected
        .address
        .clone();
    let message = Message::Member { address, event };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-member","request":candidate,"message":message}),
    )
    .unwrap();
}

/// The candidate root reports that member `index` lost its output.
fn candidate_output_gone(fixture: &mut MbbFixture, index: usize) {
    let candidate = fixture.candidate;
    let address = fixture.server().group_candidates["desk"].members[index]
        .expected
        .address
        .clone();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-member-unbound","request":candidate,
            "output":address.output,"member_request":address.ticket.request,
            "member_connection":address.ticket.connection}),
    )
    .unwrap();
}

/// The candidate gave way without a refusal: it retires, nothing was
/// rejected, the saved intent is still the new wallpaper and its launch is
/// owed.
fn assert_gave_way(fixture: &mut MbbFixture, wanted: &std::path::Path) {
    let server = fixture.server();
    assert!(server.group_candidates["desk"].stopping);
    assert_eq!(status_code(server), None, "not a refusal");
    assert_eq!(saved_project(server), wanted, "no rollback");
    assert!(server.launches.contains(&Launch::Group("desk".into())));
    assert!(
        server
            .state
            .outputs
            .values()
            .all(|output| output.candidate.is_none())
    );
}

/// The whole switch: the running generation shows until every candidate
/// member presented, the candidate takes the group's scope over, the running
/// root retires for real and its scope is proven and removed, then the
/// candidate commits and gets its sound permit (which opens its analysis
/// capture).
#[test]
fn a_switch_keeps_the_running_generation_until_the_candidate_shows_and_retires_its_scope() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let other = fixture.arm();
    assert_eq!(
        fixture
            .server()
            .recovery
            .group_generations(RESTART_KEY)
            .collect::<Vec<_>>(),
        [running, candidate],
        "two held generations of one group"
    );
    fixture.present_all();
    received_commands(&mut fixture.runtime.peer);
    fixture.retire_running();
    fixture.poll_until("the candidate committed", |server| {
        server.group_candidates.is_empty()
    });
    fixture.poll();
    let server = fixture.server();
    assert_eq!(server.groups["desk"].worker.ticket.request, candidate);
    assert_eq!(
        server
            .recovery
            .group_generations(RESTART_KEY)
            .collect::<Vec<_>>(),
        [candidate],
        "the running generation's scope is gone"
    );
    assert_eq!(
        server.recovery.generation_history(running).unwrap()["kind"],
        "clean-scope-retired",
        "superseded: its own history, not the group's episode"
    );
    let history = server.group_history();
    let retired = history
        .iter()
        .find(|record| record["generation"] == running)
        .expect("the running generation's terminal record");
    assert_eq!(retired["completion"], "clean-retirement");
    assert_eq!(saved_project(server), other);
    assert_eq!(status_code(server), None);
    assert!(server.launches.is_empty());
    assert!(
        received_commands(&mut fixture.runtime.peer).contains(&"permit-audio".to_owned()),
        "the committed generation gets its sound and analysis permit"
    );
}

/// A candidate refused before `Activate` closes and retires its own scope;
/// the running generation's scope and episode are untouched.
#[test]
fn a_refused_candidate_retires_only_its_own_scope() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let previous = saved_project(fixture.server());
    fixture.arm();
    fixture.prepare(0);
    candidate_event(
        &mut fixture,
        1,
        MemberEvent::MemberFailed("scene failed to load".into()),
    );
    fixture.poll_until("the refused candidate retired", |server| {
        server.group_candidates.is_empty()
    });
    fixture.assert_running_untouched();
    let server = fixture.server();
    assert_eq!(
        server
            .recovery
            .group_generations(RESTART_KEY)
            .collect::<Vec<_>>(),
        [running]
    );
    assert!(server.recovery.generation_history(candidate).is_some());
    assert_eq!(status_code(server), Some(RejectedCode::ActivationFailed));
    assert_eq!(saved_project(server), previous, "rolled back");
    assert!(server.launches.is_empty());
}

/// Out of memory while the candidate prepares (its root reports it): not a
/// refusal of the wallpaper but the one break-before-make retry.
#[test]
fn an_out_of_memory_candidate_retries_break_before_make() {
    let mut fixture = MbbFixture::new();
    let other = fixture.arm();
    fixture.prepare(0);
    candidate_event(
        &mut fixture,
        1,
        MemberEvent::MemberFailed("render: wgpu Out of Memory while allocating a target".into()),
    );
    fixture.poll_until("the candidate gave way", |server| {
        server.group_candidates["desk"].stopping
    });
    assert_gave_way(&mut fixture, &other);
    assert!(
        fixture.server().groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested),
        "the running generation retires first"
    );
}

/// Memory below the reserve while the candidate prepares (`FitMonitor`):
/// the same break-before-make retry.
#[test]
fn memory_below_the_reserve_while_preparing_retries_break_before_make() {
    let mut fixture = MbbFixture::new();
    let other = fixture.arm();
    let proc = fixture.runtime.base.root.join("proc");
    std::fs::create_dir_all(&proc).unwrap();
    std::fs::write(
        proc.join("meminfo"),
        "MemTotal:       16384000 kB\nMemAvailable:     102400 kB\n",
    )
    .unwrap();
    let sys = fixture.runtime.base.root.join("sys");
    fixture
        .server()
        .group_candidates
        .get_mut("desk")
        .unwrap()
        .fit = Some(FitMonitor::new(wlr_host_env::memory::Roots::at(proc, sys)));
    fixture.poll();
    assert_gave_way(&mut fixture, &other);
    assert!(
        fixture.server().groups["desk"]
            .members
            .iter()
            .all(|member| member.stop_requested)
    );
}

/// Save the new assignments and derive the candidate's topology from them.
fn arm_monitor_switch(fixture: &mut MbbFixture) -> std::path::PathBuf {
    super::super::transaction_per_output::desk_planner();
    let server = fixture.server();
    let previous = server.desired_edit();
    let mut assignments = previous.assignments.clone();
    let specification = &server.group_candidates["desk"].specification;
    let other = specification.members[0].project.clone();
    for member in &specification.members {
        assignments.insert(member.output.clone(), member.clone());
    }
    let enabled = server.enabled.clone();
    let next = server.planned(&assignments, &enabled);
    server.set_desired(&next).unwrap();
    let planned = server.shared_desired.as_ref().unwrap().specifications();
    assert_eq!(
        planned.as_slice(),
        std::slice::from_ref(&server.group_candidates["desk"].specification),
        "the planned process matches the candidate"
    );
    server.arm_rejections(&previous, &enabled, &["A", "B"].map(String::from).into());
    assert!(server.rejections.armed("A"));
    assert!(server.rejections.armed("B"));
    other
}

/// A candidate member's monitor is unplugged while it prepares (decisions
/// `shared/group-candidate-output-lost`, `shared/group-candidate-absent-output`):
/// no 45 s wait, no rollback and no break-before-make; the member waits for
/// its output and the remaining member switches make-before-break.
#[test]
fn a_lost_member_output_waits_while_the_rest_switch() {
    let mut fixture = MbbFixture::new();
    let other = arm_monitor_switch(&mut fixture);
    fixture.prepare(0);
    fixture.prepare(1);
    candidate_output_gone(&mut fixture, 1);
    fixture.poll_until("the remaining member was activated", |server| {
        server.group_candidates["desk"].candidate_phase == Some(CandidatePhase::Activating)
    });
    assert_eq!(
        received_commands(&mut fixture.runtime.peer),
        ["shared-member"],
        "Activate to the member that kept its output"
    );
    let server = fixture.server();
    let candidate = &server.group_candidates["desk"];
    assert!(!candidate.stopping);
    assert_eq!(candidate.members[1].stage, MemberStage::Waiting);
    assert_eq!(status_code(server), None, "not a refusal");
    assert_eq!(saved_project(server), other, "no rollback");
    fixture.assert_running_untouched();
}

/// Every candidate member lost its output: the candidate only retires; the
/// running generation stays and the launch waits for a monitor.
#[test]
fn every_member_output_lost_ends_the_candidate_without_a_refusal() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut fixture = MbbFixture::new();
    let other = arm_monitor_switch(&mut fixture);
    candidate_output_gone(&mut fixture, 0);
    candidate_output_gone(&mut fixture, 1);
    fixture.poll_until("the candidate gave way", |server| {
        server.group_candidates["desk"].stopping
    });
    assert_gave_way(&mut fixture, &other);
    let candidate = fixture.candidate;
    for receipt in [
        json!({"event":"shared-source-retired","request":candidate,"clean":true}),
        json!({"event":"retired","request":candidate,"clean":true,"ok":true,"error":null}),
    ] {
        send(&mut fixture.runtime.peer, &receipt).unwrap();
    }
    fixture.poll_until("the candidate retired", |server| {
        server.group_candidates.is_empty()
    });
    for _ in 0..3 {
        fixture.poll();
    }
    assert!(
        seam::starts().is_empty(),
        "no new candidate start was asked"
    );
    fixture.assert_running_untouched();
    let server = fixture.server();
    assert!(
        server.group_candidates.is_empty(),
        "no new candidate without an output"
    );
    assert!(server.launches.contains(&Launch::Group("desk".into())));
    // The owed switch waits for a monitor as long as it takes: the service
    // stops meanwhile (decision `manager/quiesce-waits-for-output`).
    assert!(server.group_switch_waits_for_outputs("desk"));
}

/// The group's sound moves to the candidate at `RetiringOld` through the
/// one actor: the old sound plays and the old generation stays until the
/// cut; after it the old generation leaves, the candidate commits and gets
/// its permit only once its sound is live.
#[test]
fn the_sound_moves_at_retiring_old_and_the_old_generation_waits_for_the_cut() {
    use crate::managed_audio::{Command as AudioCommand, CutReceipt, Event as AudioEvent};
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    fixture.arm();
    let (output, events, commands) = crate::managed_audio::Output::cpu_channel();
    let project = saved_project(fixture.server());
    {
        let server = fixture.server();
        server.audio.insert(
            RESTART_KEY.into(),
            Slot::test_group_candidate(output, &project, running, candidate),
        );
        server.groups.get_mut("desk").unwrap().audio_started = true;
        server
            .group_candidates
            .get_mut("desk")
            .unwrap()
            .audio_started = true;
    }
    let nonzero = |request| NonZeroU64::new(request).unwrap();
    events
        .send(AudioEvent::CandidateReady(nonzero(candidate)))
        .unwrap();
    events
        .send(AudioEvent::ReserveReady(nonzero(candidate)))
        .unwrap();
    fixture.present_all();
    let view = fixture.server().audio[RESTART_KEY].test_view();
    assert_eq!(
        (view.1, view.2, view.3),
        (running, candidate, true),
        "handed over at RetiringOld, the old sound still plays"
    );
    fixture.poll();
    assert!(
        commands
            .try_iter()
            .any(|command| matches!(command, AudioCommand::RetireProducer(request) if request.get() == candidate))
    );
    fixture.withdraw_running();
    for _ in 0..5 {
        fixture.poll();
    }
    assert_eq!(
        fixture.server().groups["desk"].worker.ticket.request,
        running,
        "the old generation keeps the sound until the cut"
    );
    assert_eq!(fixture.server().audio[RESTART_KEY].test_view().1, running);

    events
        .send(AudioEvent::ProducerJoined {
            request: nonzero(candidate),
            epoch: nonzero(running),
        })
        .unwrap();
    fixture.poll();
    let cut = CutReceipt::parse(
        &json!({"request":candidate,"generation":1,"output_frame":97440,
            "epoch":candidate,"origin":0,"ordinal":204}),
        candidate,
    )
    .unwrap();
    events.send(AudioEvent::Cut(cut)).unwrap();
    fixture.poll_until("the old generation left after the cut", |server| {
        server
            .groups
            .get("desk")
            .is_none_or(|group| group.worker.ticket.request != running)
    });
    let view = fixture.server().audio[RESTART_KEY].test_view();
    assert_eq!(
        (view.0.as_str(), view.1, view.3),
        ("Live", candidate, false)
    );
    fixture.poll_until("the candidate committed", |server| {
        server.group_candidates.is_empty()
    });
    fixture.poll();
    let sent = received_commands(&mut fixture.runtime.peer);
    assert!(sent.contains(&"audio-cut".to_owned()), "{sent:?}");
    assert!(sent.contains(&"permit-audio".to_owned()), "{sent:?}");
    assert!(fixture.server().groups["desk"].audio_permitted);
}

#[test]
fn a_silent_replacement_commits_both_members_and_stops_the_running_sound() {
    use crate::managed_audio::{Command as AudioCommand, Event as AudioEvent, Output};

    #[derive(Debug, PartialEq, Eq)]
    enum Timing {
        AckBeforeHandoff,
        PendingAck,
        LateNoSources,
    }

    for timing in [
        Timing::AckBeforeHandoff,
        Timing::PendingAck,
        Timing::LateNoSources,
    ] {
        let mut fixture = MbbFixture::new();
        let (running, candidate) = (fixture.running, fixture.candidate);
        let project = saved_project(fixture.server());
        let wanted = fixture.arm();
        let (output, events, commands) = Output::cpu_channel();
        let tickets: Vec<_> = {
            let server = fixture.server();
            let mut slot = Slot::test_group_candidate(output, &project, running, candidate);
            slot.test_hold_cut_rate(150);
            server.audio.insert(RESTART_KEY.into(), slot);
            for request in [running, candidate] {
                server.recovery.bind_audio(RESTART_KEY, request, running);
                server.recovery.submit_audio(RESTART_KEY, request, running);
            }
            server.groups.get_mut("desk").unwrap().audio_started = true;
            let group = server.group_candidates.get_mut("desk").unwrap();
            group.audio_started = true;
            group.worker.audio_hosted = true;
            group
                .members
                .iter()
                .map(|member| member.expected.address.ticket)
                .collect()
        };
        let request = NonZeroU64::new(candidate).unwrap();
        let acknowledge_cancel = || {
            events
                .send(AudioEvent::CandidateCancelled {
                    request,
                    epoch: request,
                })
                .unwrap();
        };

        let after_handoff = timing == Timing::LateNoSources;
        if after_handoff {
            fixture.present_all();
            assert_eq!(
                fixture.server().audio[RESTART_KEY].test_view(),
                ("Preparing".to_owned(), running, candidate, true)
            );
        }
        events.send(AudioEvent::NoSources(request)).unwrap();
        fixture.poll();
        let notices = received_commands(&mut fixture.runtime.peer);
        assert_eq!(
            notices
                .iter()
                .filter(|command| command.as_str() == "audio-none")
                .count(),
            1
        );
        {
            let server = fixture.server();
            let group = &server.group_candidates["desk"];
            assert!(!group.stopping && group.error.is_none(), "{timing:?}");
            assert!(!group.worker.audio_hosted && !group.audio_started);
            assert_eq!(status_code(server), None);
            assert_eq!(saved_project(server), wanted);
            assert!(server.launches.is_empty());
            let status = server.audio[RESTART_KEY].status();
            assert_eq!(status["no_sources"], false);
            assert!(status["failure"].is_null());
        }

        if !after_handoff {
            assert_eq!(
                fixture.server().audio[RESTART_KEY].test_view(),
                ("Cancelling".to_owned(), running, candidate, false)
            );
            assert_eq!(
                fixture.server().group_audio_owner(RESTART_KEY),
                Some(running)
            );
            if timing == Timing::AckBeforeHandoff {
                acknowledge_cancel();
                fixture.poll();
                assert_eq!(
                    fixture.server().audio[RESTART_KEY].test_view(),
                    ("Live".to_owned(), running, running, false)
                );
            }
            fixture.present_all();
        }
        assert_eq!(
            fixture.server().audio[RESTART_KEY].test_view().0,
            "Stopping"
        );
        if timing != Timing::AckBeforeHandoff {
            acknowledge_cancel();
            fixture.poll();
        }
        {
            let server = fixture.server();
            let group = &server.group_candidates["desk"];
            for member in &group.members {
                let address = &member.expected.address;
                let output = &server.state.outputs[&address.output];
                assert_eq!(output.candidate.as_ref().unwrap().ticket, address.ticket);
                assert!(!member.committed);
            }
            server
                .audio
                .get_mut(RESTART_KEY)
                .unwrap()
                .test_actor_retired();
        }
        fixture.retire_running();
        fixture.poll_until("both silent members committed", |server| {
            server.group_candidates.is_empty() && server.groups["desk"].audio_permitted
        });
        fixture.poll();

        let notices = received_commands(&mut fixture.runtime.peer);
        assert!(notices.iter().any(|command| command == "permit-audio"));
        // A late empty recipe can meet the candidate's rate already sent to
        // the old tail at the handoff (decision `audio/group-rate-at-cut`);
        // that tail stops at once.
        let sent: Vec<_> = commands.try_iter().collect();
        assert!(!sent.iter().any(|command| matches!(
            command,
            AudioCommand::RetireProducer(_) | AudioCommand::CancelPreparation(_)
        )));
        if !after_handoff {
            assert!(
                !sent
                    .iter()
                    .any(|command| matches!(command, AudioCommand::SetRate(_))),
                "{timing:?}: the old sound never takes the silent candidate's rate"
            );
        }
        let server = fixture.server();
        assert!(!server.audio.contains_key(RESTART_KEY));
        let old = server
            .group_history()
            .into_iter()
            .find(|record| record["generation"] == running)
            .unwrap();
        assert_eq!(old["audio_terminal"]["request"], running);
        let group = &server.groups["desk"];
        assert_eq!(group.worker.ticket.request, candidate);
        for ((name, ticket), member) in ["A", "B"].into_iter().zip(tickets).zip(&group.members) {
            let output = &server.state.outputs[name];
            assert_eq!(member.expected.address.output, name);
            assert_eq!(member.expected.address.ticket, ticket);
            assert!(member.committed && output.running);
            assert!(output.candidate.is_none() && output.pending.is_none());
            assert_eq!(output.confirmed.as_ref().unwrap().project, wanted);
        }
        assert_eq!(status_code(server), None);
        assert_eq!(saved_project(server), wanted);
        assert!(server.launches.is_empty());
    }
}

/// A service quiesce while the candidate prepares does not refuse: the
/// candidate is aborted without a rejection or rollback (the saved intent is
/// the new wallpaper, the next start launches it), the running generation
/// quiesces as usual and the candidate's retirement is still proven.
#[test]
fn quiesce_aborts_a_preparing_candidate_without_rollback() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let other = fixture.arm();
    fixture.prepare(0);
    fixture
        .server()
        .launches
        .insert(Launch::Group("desk".into()));
    let server = fixture.server();
    assert!(
        server.recovery.unfinished(),
        "a group switch is in progress"
    );
    let aborting = server.quiesce_abortable_candidates();
    assert_eq!(aborting, [("desk".to_owned(), candidate)]);
    assert!(
        !server.recovery.unfinished_besides(&[candidate]),
        "only the candidate keeps the quiesce from settling"
    );
    assert!(!server.group_candidate_committing());

    server.abort_candidates_for_quiesce();
    assert!(server.group_candidates["desk"].stopping);
    assert!(
        server.launches.is_empty(),
        "nothing launches during quiesce"
    );
    assert_eq!(status_code(server), None, "not a refusal");
    assert_eq!(
        saved_project(server),
        other,
        "the new wallpaper stays desired"
    );
    fixture.assert_running_untouched();
    // The candidate root retires cleanly after its stop, as the real one.
    for receipt in [
        json!({"event":"shared-source-retired","request":candidate,"clean":true}),
        json!({"event":"retired","request":candidate,"clean":true,"ok":true,"error":null}),
    ] {
        send(&mut fixture.runtime.peer, &receipt).unwrap();
    }
    let server = fixture.server();
    let (stream, _requester) = UnixStream::pair().unwrap();
    server.quiesce = Some(Quiesce {
        id: 1,
        stream,
        saved: None,
        from_revision: server.revision,
    });
    fixture.poll_until("the aborted candidate retired", |server| {
        server.group_candidates.is_empty()
    });
    let server = fixture.server();
    assert!(!server.recovery.shutdown_unclean());
    assert_eq!(
        server
            .recovery
            .group_generations(RESTART_KEY)
            .collect::<Vec<_>>(),
        [running]
    );
    server.quiesce = None;
}

/// Past `RetiringOld` the running generation is already leaving: a quiesce
/// does not abort the candidate but waits for its commit.
#[test]
fn quiesce_waits_for_a_candidate_past_retiring_old() {
    let mut fixture = MbbFixture::new();
    fixture.arm();
    fixture.present_all();
    let server = fixture.server();
    assert!(server.group_candidate_committing());
    assert!(server.quiesce_abortable_candidates().is_empty());
}

#[test]
fn a_member_failure_past_retiring_old_rolls_back_the_assignment() {
    super::super::transaction_per_output::desk_planner();
    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    let previous: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    let previous_members = ["A", "B"].map(|name| server.desired[name].clone());
    let next = fixture.arm();
    fixture.present_all();
    assert!(!received_commands(&mut fixture.runtime.peer).contains(&"permit-audio".to_owned()));
    let server = fixture.server();
    let before: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_ne!(before["desired"], previous["desired"]);
    assert_eq!(saved_project(server), next);

    candidate_event(
        &mut fixture,
        1,
        MemberEvent::MemberFailed("device lost".into()),
    );
    let server = fixture.server();
    server.poll_groups().unwrap();

    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"], previous["desired"],
        "the Store was rolled back"
    );
    assert!(saved["revision"].as_u64().unwrap() > before["revision"].as_u64().unwrap());
    assert_eq!(status_code(server), Some(RejectedCode::ActivationFailed));
    let restored = server.shared_desired.as_ref().unwrap().specifications();
    assert!(server.launches.contains(&Launch::Group("desk".into())));
    assert_eq!(restored[0].id, "desk");
    assert_eq!(restored[0].members, previous_members);
}

#[test]
fn an_old_member_cleanup_timeout_keeps_the_candidate_showing_both_outputs() {
    use wlr_control::protocol::Stage as WireStage;

    super::super::transaction_per_output::desk_planner();
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let next = fixture.arm();
    let server = fixture.server();
    server.persist(None, true).unwrap();
    let revision = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    fixture.present_all();

    // B acknowledges its stop. A sends no retirement receipt, so let its
    // real detachment deadline expire while the candidate owns its picture.
    let group = fixture.server().groups.get_mut("desk").unwrap();
    assert_eq!(group.members[0].expected.address.output, "A");
    assert_eq!(group.members[0].stage, MemberStage::Detaching);
    assert!(group.members[0].deadline.is_some());
    group.members[0].deadline = Some(Instant::now());
    let b = group.members[1].expected.address.clone();
    assert_eq!(b.output, "B");
    send(
        &mut fixture.running_peer,
        &json!({"event":"shared-member-unbound-cancelled","request":running,
            "output":b.output,"member_request":b.ticket.request,
            "member_connection":b.ticket.connection}),
    )
    .unwrap();
    let server = fixture.server();
    server.poll_groups().unwrap();
    let old = &server.groups["desk"];
    assert_eq!(old.worker.ticket.request, running);
    assert_eq!(old.members[0].stage, MemberStage::DetachUnconfirmed);
    assert_eq!(old.members[1].stage, MemberStage::CancelledUnbound);
    assert!(old.stopping);
    assert!(server.state.outputs["A"].recovery_required.is_none());
    assert!(sound_transactions(server, revision).is_empty());

    // The root and its scope still have to retire before either output commits.
    for receipt in [
        json!({"event":"shared-source-retired","request":running,"clean":true}),
        json!({"event":"retired","request":running,"clean":true,"ok":true,"error":null}),
    ] {
        send(&mut fixture.running_peer, &receipt).unwrap();
    }
    fixture.poll_until("the candidate became the running generation", |server| {
        server.group_candidates.is_empty()
    });

    let server = fixture.server();
    assert_eq!(server.groups["desk"].worker.ticket.request, candidate);
    assert!(server.group_running(RESTART_KEY));
    assert!(server.recovery.generation_history(running).is_some());
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    let status = server.wire_status(&mut super::super::super::control::WireCache::default());
    let events = sound_transactions(server, revision);
    assert_eq!(events.len(), 2, "{events:?}");
    for name in ["A", "B"] {
        assert_eq!(server.desired[name].project, next);
        assert!(server.group_member_shows(name, &server.desired[name]));
        assert_eq!(output_of(&status, name).stage, WireStage::Active);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Transaction {
            output, phase: TransactionPhase::Committed, applied: Some(Applied::FirstFrame),
            code: None, ..
        } if output == name)),
            "expected a first-frame commit for {name}: {events:?}"
        );
        for document in ["desired", "confirmed"] {
            assert!(
                saved[document]["assignments"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|assignment| assignment["output"] == name
                        && assignment["project"] == json!(next)),
                "{document} did not record the new assignment for {name}: {saved}"
            );
        }
    }
    assert!(!received_commands(&mut fixture.runtime.peer).contains(&"stop".to_owned()));
}

/// Past `RetiringOld` a failure of the candidate is a failure of the group:
/// its rollback is saved by `persist`. When that save fails (durability
/// uncertain), the candidate's root is still stopped and the candidate stays
/// in its map, supervised until its scope proves the retirement; its own
/// generation is closed.
#[test]
fn a_candidate_failing_past_retiring_old_stays_supervised_when_its_rollback_is_not_saved() {
    use wlr_control::protocol::{Event, TransactionPhase};

    let mut fixture = MbbFixture::new();
    let candidate = fixture.candidate;
    fixture.arm();
    fixture.present_all();
    received_commands(&mut fixture.runtime.peer);
    let server = fixture.server();
    let accepted = server.revision;
    server.owe_transactions(&["A", "B"].map(String::from).into());
    candidate_event(
        &mut fixture,
        1,
        MemberEvent::MemberFailed("device lost".into()),
    );
    let server = fixture.server();
    server.uncertain = true;
    let error = server
        .poll_groups()
        .expect_err("the rollback could not be saved");
    assert!(format!("{error:#}").contains("durability"), "{error:#}");
    let failed = server.events.iter().filter_map(|event| match event {
        Event::Transaction {
            output,
            revision,
            phase: TransactionPhase::Failed,
            code: Some(RejectedCode::ActivationFailed),
            ..
        } => Some((output.as_str(), *revision)),
        _ => None,
    });
    assert_eq!(
        failed.collect::<Vec<_>>(),
        [("A", accepted), ("B", accepted)]
    );
    assert!(server.launches.is_empty());
    let group = server
        .group_candidates
        .get("desk")
        .expect("the failed candidate stays supervised");
    assert_eq!(group.worker.ticket.request, candidate);
    assert!(group.stopping && group.crashed);
    assert_eq!(group.worker.stage, Stage::Retiring);
    assert!(
        server.recovery.closed(group.worker.ticket),
        "its generation is closed"
    );
    assert!(
        received_commands(&mut fixture.runtime.peer).contains(&"stop".to_owned()),
        "the candidate root is stopped"
    );
}

/// The running generation's member `index` waits for an output that is not
/// connected (its root never bound it); `connection` is what the manager
/// knows of that output. The other members' outputs are connected.
fn running_member_without_output(
    fixture: &mut MbbFixture,
    index: usize,
    connection: crate::manager::Connection,
) {
    let server = fixture.server();
    let group = server.groups.get_mut("desk").unwrap();
    for (position, member) in group.members.iter_mut().enumerate() {
        let output = server
            .state
            .outputs
            .get_mut(&member.expected.address.output)
            .unwrap();
        if position == index {
            member.stage = MemberStage::Waiting;
            member.committed = false;
            member.actual_confirmed = false;
            member.historical_presents = 0;
            output.connection = connection;
        } else {
            output.connection = crate::manager::Connection::Present;
        }
    }
}

/// Member `index` of the committed generation as its root reports it on the
/// wire: the generation that was the candidate is the group's now.
fn committed_member_event(fixture: &mut MbbFixture, index: usize, event: MemberEvent) {
    let candidate = fixture.candidate;
    let address = fixture.server().groups["desk"].members[index]
        .expected
        .address
        .clone();
    let message = Message::Member { address, event };
    let message: Value = serde_json::from_slice(&message.encode().unwrap()).unwrap();
    send(
        &mut fixture.runtime.peer,
        &json!({"event":"shared-member","request":candidate,"message":message}),
    )
    .unwrap();
}

/// A switch of a group with one monitor disconnected (live: `desk` on eDP-1
/// and HDMI-A-1, HDMI-A-1 unplugged since the manager started, so its
/// connection is still unknown): the candidate prepares on the connected
/// output only, `Activate` waits for that member alone, the absent member
/// waits for its output as in the running generation, and it catches up
/// when its monitor comes back. Before, the candidate waited for the absent
/// member until `activation-timeout`.
#[test]
fn a_switch_with_a_disconnected_member_output_shows_on_the_connected_ones() {
    for connection in [
        crate::manager::Connection::Unknown,
        crate::manager::Connection::Absent,
    ] {
        let mut fixture = MbbFixture::new();
        let candidate = fixture.candidate;
        let other = arm_monitor_switch(&mut fixture);
        // B is part of the planned switch. Its absence is observed before
        // the candidate prepares, so the candidate has to carry its ticket.
        running_member_without_output(&mut fixture, 1, connection);

        fixture.prepare(0);
        fixture.poll();
        assert_eq!(
            fixture.phase(),
            Some(CandidatePhase::Activating),
            "{connection:?}: Activate waits only for the connected member"
        );
        assert_eq!(
            received_commands(&mut fixture.runtime.peer),
            ["shared-member"],
            "{connection:?}: Activate to the connected member alone"
        );
        assert_eq!(
            fixture.server().group_candidates["desk"].members[1].stage,
            MemberStage::Waiting
        );
        fixture.present(0, 0);
        fixture.present(0, 1);
        fixture.poll();
        assert_eq!(fixture.phase(), Some(CandidatePhase::RetiringOld));
        received_commands(&mut fixture.runtime.peer);
        fixture.retire_running();
        fixture.poll_until("the candidate committed", |server| {
            server.group_candidates.is_empty()
        });
        fixture.poll();
        {
            let server = fixture.server();
            assert_eq!(status_code(server), None, "{connection:?}: not a refusal");
            assert_eq!(saved_project(server), other);
            assert!(server.launches.is_empty());
            let group = &server.groups["desk"];
            assert_eq!(group.worker.ticket.request, candidate);
            assert!(group.audio_permitted);
            assert_eq!(group.members[0].stage, MemberStage::Active);
            assert_eq!(group.members[1].stage, MemberStage::Waiting);
            let shown = &server.state.outputs["A"];
            assert_eq!(shown.confirmed.as_ref().unwrap().project, other);
            let waiting = &server.state.outputs["B"];
            let pending = waiting.pending.as_ref().expect("B waits with its ticket");
            assert!(pending.awaits_output());
            assert_eq!(pending.assignment.project, other);
        }
        received_commands(&mut fixture.runtime.peer);

        // The monitor comes back: the member binds, prepares and shows as
        // in any running group.
        let binding = binding(12);
        committed_member_event(
            &mut fixture,
            1,
            MemberEvent::VisualState {
                binding,
                sequence: 1,
            },
        );
        let ticket = fixture.server().groups["desk"].members[1]
            .expected
            .address
            .ticket;
        let physical = binding.size.physical;
        committed_member_event(
            &mut fixture,
            1,
            MemberEvent::Prepared {
                binding,
                sequence: 1,
                receipt: RenderReceipt {
                    ticket,
                    width: physical.width,
                    height: physical.height,
                    rgba_bytes: physical.width as usize * physical.height as usize * 4,
                },
            },
        );
        fixture.poll_until("the returned member was activated", |server| {
            server.groups["desk"].members[1].stage == MemberStage::Submitted
        });
        for confirmation in [0, 1] {
            let mut context = fixture.server().groups["desk"].members[1]
                .expected
                .current
                .unwrap();
            context.confirmation = confirmation;
            committed_member_event(
                &mut fixture,
                1,
                MemberEvent::FirstPresent(SentFrame {
                    context,
                    lane: LaneSample {
                        lifetime: 12,
                        generation: 1,
                        demand: 0,
                        publication: [1, confirmation + 1],
                    },
                }),
            );
            fixture.poll();
        }
        fixture.poll_until("the returned member shows the new wallpaper", |server| {
            server.groups["desk"].members[1].stage == MemberStage::Active
        });
        let server = fixture.server();
        assert!(server.groups["desk"].members[1].committed);
        assert_eq!(
            server.state.outputs["B"]
                .confirmed
                .as_ref()
                .unwrap()
                .project,
            other
        );
    }
}

/// The absent member's monitor comes back after `Activate`: the member
/// prepares and gets its own `Activate`, and the running generation retires
/// once it presented too, so that output also switches make-before-break.
#[test]
fn a_member_output_back_after_activate_catches_up_before_the_old_retires() {
    let mut fixture = MbbFixture::new();
    arm_monitor_switch(&mut fixture);
    running_member_without_output(&mut fixture, 1, crate::manager::Connection::Unknown);
    fixture.prepare(0);
    fixture.poll();
    assert_eq!(fixture.phase(), Some(CandidatePhase::Activating));
    assert_eq!(
        received_commands(&mut fixture.runtime.peer),
        ["shared-member"]
    );
    fixture.prepare(1);
    fixture.poll();
    assert_eq!(
        received_commands(&mut fixture.runtime.peer),
        ["shared-member"],
        "Activate to the member that prepared late"
    );
    assert_eq!(
        fixture.server().group_candidates["desk"].members[1].stage,
        MemberStage::Submitted
    );
    fixture.present(0, 0);
    fixture.present(0, 1);
    fixture.poll();
    assert_eq!(
        fixture.phase(),
        Some(CandidatePhase::Activating),
        "the activated late member has not presented yet"
    );
    assert!(
        received_commands(&mut fixture.running_peer).is_empty(),
        "no running member is stopped yet"
    );
    fixture.present(1, 0);
    fixture.present(1, 1);
    fixture.poll();
    assert_eq!(fixture.phase(), Some(CandidatePhase::RetiringOld));
}

/// Decision `shared/web-groups`: the root of a Web group fixes its pointer
/// policy at launch, so turning pointer input off relaunches the group make
/// before break: a candidate generation with its own browser scope prepares
/// next to the running one, which keeps showing.
#[test]
fn web_group_relaunches_when_its_pointer_policy_changes() {
    use crate::manager_runtime::control::ControlConn;
    super::super::transaction_per_output::desk_planner();
    let mut runtime = restart_fixture_with(RuntimeFixture::web());
    let scopes = runtime.base.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let first = runtime.group.as_ref().unwrap();
    let specification = first.specification.clone();
    let server = &mut runtime.base.server;
    for member in &specification.members {
        server.state.cancel(&member.output);
        server
            .state
            .outputs
            .get_mut(&member.output)
            .unwrap()
            .connection = Connection::Present;
    }
    server
        .recovery
        .test_forget_generation(first.worker.ticket.request);
    server.recovery.test_capability(&scopes);
    server.persist(None, true).unwrap();

    let (root, _running_peer) = runtime.base.cpu_worker(RESTART_KEY);
    seam::hand_in_group_root(root, scopes.clone());
    let server = &mut runtime.base.server;
    server.spawn_group(specification).unwrap();
    let group = server.groups.get_mut("desk").unwrap();
    group.worker.stage = Stage::Active;
    group.profile = true;
    group.audio_permitted = true;
    // The policy `launch_worker` fixed for a Web root while input was on.
    group.worker.launched.takes_pointer = true;
    group.worker.launched.pointer_enabled = true;
    run_members(group);
    let running = group.worker.ticket;
    assert!(!server.recovery.fenced(running));
    assert!(scopes.join(format!("web-{}", running.request)).is_dir());

    let (replacement, _replacement_peer) = runtime.base.cpu_worker(RESTART_KEY);
    seam::hand_in_group_root(replacement, scopes.clone());
    let server = &mut runtime.base.server;
    server
        .commit_settings(
            &mut ControlConn::internal(),
            &json!({"manager":{"pointer":false}}),
        )
        .expect("accepted");
    if let Some(unused) = seam::take_group_root(RESTART_KEY) {
        server.quarantine.push(unused.worker);
    }
    assert!(!server.desktop.manager().pointer);
    let candidate = server
        .group_candidates
        .get("desk")
        .expect("a new Web generation takes the changed pointer policy")
        .worker
        .ticket;
    assert_ne!(candidate, running);
    assert_eq!(server.groups["desk"].worker.ticket, running);
    assert!(scopes.join(format!("web-{}", candidate.request)).is_dir());
    assert!(!server.recovery.fenced(candidate));
}

/// A Shared candidate preparing next to its running generation evicts every
/// parked process: its fit counted their memory as available.
#[test]
fn a_shared_candidate_evicts_parked_processes() {
    let mut fixture = MbbFixture::new();
    let base = &mut fixture.runtime.base;
    let parked = base.scene_assignment("P");
    let (worker, _peer) = base.cpu_worker("P");
    let root = base.root.clone();
    let server = &mut base.server;
    server
        .recovery
        .test_park(worker, &parked, 0, &root, &server.memory_roots);
    assert!(!server.recovery.parked_outputs().is_empty());
    assert!(!server.group_candidates.is_empty());
    drop(take_journal());
    server.keep_parked();
    assert!(server.recovery.parked_outputs().is_empty());
    assert!(
        take_journal()
            .iter()
            .any(|line| line.contains("evicted: a Shared candidate needs its memory"))
    );
}
