//! Status, desktop policy and input of a Shared group while a make-before-break
//! candidate prepares next to its running generation (decision
//! `shared/group-make-before-break`, chunk 5). The running generation is
//! what the user sees until commit: status shows its stages with the
//! `reconfiguring` overlay, the candidate's generation only in diagnostics,
//! and only the running root takes the desktop activity policy.
use super::*;
use wlr_control::protocol::{Stage as WireStage, Transition};

/// Status with the candidate taken out: what the running generation alone
/// shows.
fn without_candidate(fixture: &mut MbbFixture) -> wlr_control::protocol::Status {
    let candidate = fixture.server().group_candidates.remove("desk").unwrap();
    let status = fixture
        .server()
        .wire_status(&mut super::super::super::control::WireCache::default());
    fixture
        .server()
        .group_candidates
        .insert("desk".into(), candidate);
    status
}

#[test]
fn status_shows_the_running_generation_reconfiguring_while_a_candidate_prepares() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    let alone = without_candidate(&mut fixture);
    let status = fixture
        .server()
        .wire_status(&mut super::super::super::control::WireCache::default());

    for name in ["A", "B"] {
        let output = output_of(&status, name);
        let before = output_of(&alone, name);
        assert_eq!(output.stage, before.stage, "{name}");
        assert!(
            !matches!(
                output.stage,
                WireStage::Preparing | WireStage::Stopped | WireStage::RecoveryRequired
            ),
            "{name} shows {:?}",
            output.stage
        );
        assert_eq!(output.generation, Some(running), "{name}");
        assert_eq!(output.recovery, None, "{name}");
        assert_eq!(output.transition, Some(Transition::Reconfiguring), "{name}");
    }

    // The candidate is visible only in the unstable diagnostics.
    let diagnostics = fixture.server().diagnostics().unwrap();
    let desk = diagnostics["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["id"] == "desk")
        .unwrap();
    assert_eq!(desk["generation"], running);
    assert_eq!(desk["candidate"]["generation"], candidate);
    assert_eq!(desk["candidate"]["phase"], "preparing");
}

/// After commit the candidate is the running generation: its stages and
/// generation, no overlay of its own.
#[test]
fn status_after_commit_shows_the_new_generation() {
    let mut fixture = MbbFixture::new();
    let candidate = fixture.candidate;
    fixture.arm();
    fixture.present_all();
    fixture.retire_running();
    fixture.poll_until("the candidate committed", |server| {
        server
            .groups
            .get("desk")
            .map(|group| group.worker.ticket.request)
            == Some(candidate)
            && server.group_candidates.is_empty()
    });
    let server = fixture.server();
    let status = server.wire_status(&mut super::super::super::control::WireCache::default());
    for member in members_of(&status) {
        assert_eq!(member.generation, Some(candidate), "{}", member.name);
        assert_eq!(member.stage, WireStage::Active, "{}", member.name);
        assert_eq!(member.transition, None, "{}", member.name);
    }
    let diagnostics = server.diagnostics().unwrap();
    assert!(diagnostics["groups"][0]["candidate"].is_null());
}

/// Desktop policy (pause, power, cap) reaches only the running root until
/// commit; the candidate gets none and stays held by `Activate`. Group roots
/// take no pointer input at all (passthrough), so no generation steals it.
#[test]
fn desktop_policy_reaches_only_the_running_generation_until_commit() {
    let mut fixture = MbbFixture::new();
    let (running, candidate) = (fixture.running, fixture.candidate);
    fixture
        .server()
        .desktop
        .manual(&["A".into(), "B".into()], true)
        .unwrap();
    fixture.server().poll_desktop_policy().unwrap();

    let message = crate::manager_runtime::receive(&mut fixture.running_peer, 4096).unwrap();
    assert_eq!(message["command"], "desktop-pause");
    assert_eq!(message["policy"]["request"], running);
    let delivered: Vec<u64> = fixture
        .server()
        .desktop_delivery
        .keys()
        .map(|(request, _)| *request)
        .collect();
    assert_eq!(delivered, [running]);
    fixture.runtime.peer.set_nonblocking(true).unwrap();
    let mut byte = [0; 1];
    assert_eq!(
        std::io::Read::read(&mut fixture.runtime.peer, &mut byte)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock,
        "the candidate root got a command"
    );
    assert!(
        !fixture
            .server()
            .desktop_delivery
            .keys()
            .any(|(request, _)| *request == candidate)
    );

    // Commit: the candidate is the running generation and takes the policy
    // under its own ticket.
    let server = fixture.server();
    let running = server.groups.remove("desk").unwrap();
    server.quarantine.push(running.worker);
    let mut next = server.group_candidates.remove("desk").unwrap();
    next.candidate_phase = None;
    server.groups.insert("desk".into(), next);
    server.poll_desktop_policy().unwrap();
    fixture.runtime.peer.set_nonblocking(false).unwrap();
    let message = crate::manager_runtime::receive(&mut fixture.runtime.peer, 4096).unwrap();
    assert_eq!(message["command"], "desktop-pause");
    assert_eq!(message["policy"]["request"], candidate);
}

#[test]
fn desktop_mute_reaches_both_group_roots_during_preparation() {
    use crate::manager_runtime::desktop_policy::{Global, Mode, Signal, SignalUpdate};
    use wlr_control::protocol::AudioMuteReason;

    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    server.groups.get_mut("desk").unwrap().worker.audio_audible = true;
    for name in ["A", "B"] {
        let assignment = server.desired[name].clone();
        server.set_test_volume(&assignment, 25, false);
        server.enabled.insert(name.into());
    }
    server.configure_desktop(Mode::Auto).unwrap();
    for muted in [true, false] {
        let server = fixture.server();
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
        server.poll_desktop_policy().unwrap();
        let status = server.wire_status(&mut Default::default());
        for member in members_of(&status) {
            assert_eq!(
                server
                    .output_sound_status(&member.name)
                    .and_then(|sound| sound.mute_reason),
                muted.then_some(AudioMuteReason::MutedByOtherApp),
                "{}",
                member.name,
            );
        }
        for (peer, request) in [
            (&mut fixture.running_peer, fixture.running),
            (&mut fixture.runtime.peer, fixture.candidate),
        ] {
            let deadline = Instant::now() + Duration::from_secs(2);
            let message =
                crate::manager_runtime::receive_until(peer, 4096, deadline, None).unwrap();
            assert_eq!(message["command"], "desktop-pause");
            let policy = &message["policy"];
            assert_eq!(policy["request"], request);
            assert_eq!(policy["muted"], muted);
            for member in ["A", "B"] {
                assert_eq!(
                    policy["members"][member],
                    json!({"paused":false,"cap":null})
                );
            }
        }
    }
    assert!(fixture.server().desktop_delivery.is_empty());
}

#[test]
fn other_audio_keeps_a_shared_root_muted_during_silent_replacement() {
    use crate::manager_runtime::desktop_policy::Mode;
    use wlr_audio::other_audio::Snapshot;
    use wlr_control::protocol::AudioMuteReason;

    let mut fixture = MbbFixture::new();
    let server = fixture.server();
    // The running peer stands in for a Video root with in-process playback.
    server.groups.get_mut("desk").unwrap().worker.audio_audible = true;
    let desired = server.desired_edit();
    for name in ["A", "B"] {
        server.set_test_volume(&desired.assignments[name], 25, false);
        server.enabled.insert(name.into());
    }
    server.set_desired(&desired).unwrap();
    server.configure_desktop(Mode::Auto).unwrap();
    server.signals.publish_other_audio(Snapshot {
        revision: 1,
        playing: Some(true),
        watch: "connected",
        streams: Vec::new(),
    });
    server.poll_desktop_policy().unwrap();
    for peer in [&mut fixture.running_peer, &mut fixture.runtime.peer] {
        let deadline = Instant::now() + Duration::from_secs(2);
        let message = crate::manager_runtime::receive_until(peer, 4096, deadline, None).unwrap();
        assert_eq!(message["command"], "desktop-pause");
        assert_eq!(message["policy"]["muted"], true);
    }

    fixture.arm();
    let server = fixture.server();
    let desired = server.desired_edit();
    for name in ["A", "B"] {
        server.set_test_volume(&desired.assignments[name], 0, false);
    }
    server.set_desired(&desired).unwrap();
    server.poll_desktop_policy().unwrap();
    assert!(server.signals.running().4);
    assert!(server.desktop.muted());
    let assert_member_reasons = |server: &Server, reason| {
        for name in ["A", "B"] {
            assert_eq!(
                server
                    .output_sound_status(name)
                    .and_then(|sound| sound.mute_reason),
                reason,
                "{name}"
            );
        }
    };
    assert_member_reasons(server, Some(AudioMuteReason::MutedByOtherApp));
    assert!(received_commands(&mut fixture.running_peer).is_empty());

    fixture.present_all();
    fixture.retire_running();
    let server = fixture.server();
    assert!(server.desktop.muted());
    assert_member_reasons(server, None);
    server.poll_desktop_policy().unwrap();
    assert!(!server.signals.running().4);
    assert_eq!(server.desktop.status()["global"]["other_audio"], "unknown");
    assert!(!server.desktop.muted());
    let last_revision = server.desktop_wire_revision;
    server.poll_desktop_policy().unwrap();
    assert!(server.desktop_delivery.is_empty());
    assert_eq!(server.desktop_wire_revision, last_revision);
}

#[test]
fn shared_video_without_an_audio_track_releases_other_audio_and_keeps_members_active() {
    use crate::manager_runtime::desktop_policy::Mode;
    use wlr_audio::other_audio::Snapshot;

    let mut fixture = MbbFixture::new();
    let running = fixture.running;
    let server = fixture.server();
    let owner = server.groups["desk"].owner.clone();
    server.set_test_volume(&owner, 25, false);
    let group = server.groups.get_mut("desk").unwrap();
    group.worker.audio_audible = true;
    for (index, member) in group.members.iter_mut().enumerate() {
        member.expected.current = Some(FrameContext {
            binding: binding(index as u64 + 1),
            sequence: 1,
            confirmation: 1,
        });
    }
    server.configure_desktop(Mode::Auto).unwrap();
    server.signals.publish_other_audio(Snapshot {
        revision: 1,
        playing: Some(true),
        watch: "connected",
        streams: Vec::new(),
    });
    server.poll_desktop_policy().unwrap();
    assert!(server.signals.running().4);
    assert!(server.desktop.muted());

    send(
        &mut fixture.running_peer,
        &json!({"event":"status","request":running,"connection":0,"video_has_audio":false}),
    )
    .unwrap();
    let server = fixture.server();
    let mut group = server.groups.remove("desk").unwrap();
    server.group_events(&mut group).unwrap();
    server.groups.insert("desk".into(), group);
    server.poll_desktop_policy().unwrap();
    assert!(!server.signals.running().4);
    assert!(!server.desktop.muted());
    let status = server.wire_status(&mut Default::default());
    for name in ["A", "B"] {
        let output = output_of(&status, name);
        assert_eq!(output.generation, Some(running), "{name}");
        assert_eq!(output.stage, WireStage::Active, "{name}");
    }
}
