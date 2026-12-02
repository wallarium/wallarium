//! Phase B decisions that need no process: how a running member takes its
//! next assignment (decision `groups/live-applied-settings`).
use super::*;

fn assignment(output: &str) -> Assignment {
    let document =
        json!({"version":11,"assignments":[{"output":output,"project":"/p/a","fps":60}]});
    Config::parse(&serde_json::to_vec(&document).unwrap())
        .unwrap()
        .assignments
        .remove(0)
}

#[test]
fn fit_keeps_power_properties_and_lower_cap_fps_live() {
    let launched = assignment("A");
    assert_eq!(fit(&launched, &launched, &launched), Fit::Same);
    let mut next = launched.clone();
    next.power.occluded = crate::config::power::Action::Pause;
    assert_eq!(fit(&launched, &launched, &next), Fit::Live);
    let mut next = launched.clone();
    next.fps = 30;
    assert_eq!(fit(&launched, &launched, &next), Fit::Live, "lower cap fps");
    let mut back = launched.clone();
    back.fps = 60;
    assert_eq!(
        fit(&launched, &next, &back),
        Fit::Live,
        "back to the launched fps"
    );
    let mut higher = launched.clone();
    higher.fps = 120;
    assert_eq!(fit(&launched, &launched, &higher), Fit::Relaunch);
    let mut mode = next.clone();
    mode.fps_mode = wlr_platform::FpsMode::RefreshDivisor(
        wlr_platform::RefreshDivisor::new(2).expect("2 is a valid divisor"),
    );
    assert_eq!(fit(&launched, &launched, &mode), Fit::Relaunch);
    let mut project = launched.clone();
    project.project = "/p/b".into();
    assert_eq!(fit(&launched, &launched, &project), Fit::Relaunch);
    let mut properties = launched.clone();
    properties
        .properties
        .insert("glow".into(), wlr_content::PropertyValue::Number(2.0));
    assert_eq!(fit(&launched, &launched, &properties), Fit::Live);
}

/// не запускался: решение «без сборок» 2026-11-23
#[test]
fn forgetting_a_waiting_shared_member_keeps_its_state_until_release() {
    use crate::manager::Connection;
    use crate::manager_runtime::{group_edit::GroupEntry, tests::Fixture};
    use wlr_control::protocol::{Event, OutputSet, RejectedCode, Request, TransactionPhase};

    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let mut b = a.clone();
    b.output = "B".into();
    fixture.install(vec![a.clone(), b.clone()]);
    let id = "desk";
    let key = "@shared:desk";
    let (mut worker, mut peer) = fixture.cpu_worker(key);
    let server = &mut fixture.server;
    let mut desired = server.desired_edit();
    desired.groups.push(GroupEntry {
        id: id.into(),
        members: vec!["A".into(), "B".into()],
    });
    server.set_desired(&desired).unwrap();
    server.enabled = ["A", "B"].map(String::from).into();

    let root = server.state.reserve_group_root().unwrap();
    worker.ticket = root;
    worker.stage = Stage::Active;
    let generation = GroupGeneration::new(root.request).unwrap();
    let members: Vec<_> = [(&a, MemberStage::Active), (&b, MemberStage::Waiting)]
        .into_iter()
        .map(|(assignment, stage)| {
            let ticket = server
                .state
                .begin(assignment.clone(), Instant::now())
                .unwrap();
            GroupMember {
                expected: ExpectedMember {
                    address: MemberAddress {
                        group: generation,
                        output: assignment.output.clone(),
                        ticket,
                    },
                    assignment: assignment.clone(),
                    current: None,
                    current_lane: None,
                    sent: None,
                    withdrawal: None,
                },
                stage,
                committed: stage == MemberStage::Active,
                stop_requested: false,
                stop_nonce: None,
                historical_presents: 0,
                actual_confirmed: false,
                visual_receipt: None,
                contexts: Default::default(),
                deadline: None,
                applied_interval: None,
                frame_stats: None,
            }
        })
        .collect();
    server.state.cancel("A");
    server.state.outputs.get_mut("A").unwrap().connection = Connection::Present;
    server.state.outputs.get_mut("B").unwrap().connection = Connection::Absent;
    let member_ticket = members[1].expected.address.ticket;
    let mut owner = a.clone();
    owner.output = key.into();
    server.groups.insert(
        id.into(),
        GroupWorker {
            specification: GroupSpecification {
                id: id.into(),
                members: vec![a, b],
            },
            owner,
            worker,
            members,
            profile: false,
            clock: None,
            endpoint: "synthetic".into(),
            audio_started: false,
            audio_permitted: true,
            source_clean: None,
            stopping: false,
            stop_command_pending: false,
            successor_deadline: None,
            error: None,
            crashed: false,
            dirty: false,
            terminal: TerminalObservations::default(),
            candidate_phase: None,
            replaces: None,
            fit: None,
        },
    );
    let owed_output = Launch::Output("B".into());
    let owed_group = Launch::Group(id.into());
    server
        .launches
        .extend([owed_output.clone(), owed_group.clone()]);
    let previous = server.revision;
    server.owe_transactions(&[String::from("B")].into());

    server
        .handle_request(
            &mut control::ControlConn::internal(),
            Request::ForgetOutput {
                outputs: OutputSet::one("B").unwrap(),
            },
            &wlr_platform::StopToken::default(),
        )
        .unwrap();
    let accepted = server.revision;
    assert!(
        server.state.outputs.contains_key("B"),
        "keep state until the member acknowledges Release"
    );
    assert_eq!(server.groups[id].members[1].stage, MemberStage::Detaching);
    assert!(!server.desired.contains_key("B") && !server.enabled.contains("B"));
    assert!(!server.launches.contains(&owed_output));
    assert!(
        server.launches.contains(&owed_group),
        "A still wants its process"
    );
    let status = server.wire_status(&mut control::WireCache::default());
    assert_eq!(status.outputs.len(), 1);
    assert_eq!(status.outputs[0].name, "A");
    assert!(status.outputs[0].process.as_ref().unwrap().peers.is_empty());
    let release = receive(&mut peer, MAX_BYTES).unwrap();
    assert_eq!(release["command"], "shared-stop-member");
    assert_eq!(release["output"], "B");
    send(&mut peer, &json!({"event":"shared-member-unbound-cancelled","request":root.request,
        "output":"B","member_request":member_ticket.request,"member_connection":member_ticket.connection})).unwrap();
    server.poll_groups().unwrap();
    server.settle_forgotten().unwrap();
    assert!(!server.state.outputs.contains_key("B"));
    assert_eq!(server.groups[id].worker.ticket, root);
    assert_eq!(server.groups[id].members[0].stage, MemberStage::Active);
    assert_eq!(server.desired_edit().group(id).unwrap().members, ["A"]);
    assert!(server.rejections.owed("B").is_none());
    let transactions: Vec<_> = server
        .events
        .iter()
        .filter(|event| matches!(event, Event::Transaction { .. }))
        .cloned()
        .collect();
    assert_eq!(
        transactions,
        [Event::Transaction {
            output: "B".into(),
            phase: TransactionPhase::Failed,
            revision: previous,
            message: Some(format!(
                "superseded by a newer change (revision {accepted})"
            )),
            code: Some(RejectedCode::Superseded),
            applied: None,
        }]
    );
}
