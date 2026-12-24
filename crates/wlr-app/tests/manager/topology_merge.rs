//! Transition 1 of decision `shared/auto-topology`: outputs join a Shared
//! process. CPU fixture: independent workers are owned CPU children, group
//! roots and candidates are not launched (`transitions::seam`), the plan is a
//! fixture planner ([`seam::plan_with`]) so these tests do not depend on the
//! planner's body (K1).
use std::collections::BTreeMap;

use serde_json::{Value, json};
use wlr_control::protocol::{Event, RejectedCode, SeparateReason, TransactionPhase};

use super::seam;
use crate::config::Assignment;
use crate::manager::{Connection, Phase};
use crate::manager_runtime::group_edit::GroupEntry;
use crate::manager_runtime::group_runtime::transitions::seam as runtime;
use crate::manager_runtime::group_runtime::{CandidateFit, GroupSwitch, Launch};
use crate::manager_runtime::rejection::Subject;
use crate::manager_runtime::tests::{Fixture, changes, memory_roots, run_accepted, write_memory};
use crate::manager_runtime::topology::{Environment, PlannedProcess, TopologyPlan};
use crate::manager_runtime::{Server, Stage};

/// Fixture planner: with the setting on and the capability, outputs with an
/// equal assignment (but the output name and fps) share one process in name
/// order, keyed by the lower-case name of the first; the rest are separate.
fn same_wallpaper_planner() {
    seam::plan_with(
        |assignments: &BTreeMap<String, Assignment>,
         environment: Environment,
         _refused: &dyn Fn(&Assignment) -> bool| {
            let key = |assignment: &Assignment| {
                let mut assignment = assignment.clone();
                assignment.output.clear();
                assignment.fps = 0;
                assignment
            };
            let mut parts: Vec<(Assignment, Vec<String>)> = Vec::new();
            for (name, assignment) in assignments {
                let recipe = key(assignment);
                match parts.iter_mut().find(|(other, _)| *other == recipe) {
                    Some((_, outputs)) => outputs.push(name.clone()),
                    None => parts.push((recipe, vec![name.clone()])),
                }
            }
            let together = environment.shared_processes && environment.shared_capability;
            let processes: Vec<_> = parts
                .into_iter()
                .flat_map(|(_, outputs)| {
                    if together && outputs.len() > 1 {
                        vec![PlannedProcess::Shared {
                            id: outputs[0].to_lowercase(),
                            outputs,
                        }]
                    } else {
                        outputs
                            .into_iter()
                            .map(|output| PlannedProcess::Separate {
                                output,
                                reason: SeparateReason::Alone,
                            })
                            .collect()
                    }
                })
                .collect();
            TopologyPlan::from_iter(processes)
        },
    );
}

/// The fixture with the Shared capability granted and the fixture planner.
fn fixture() -> Fixture {
    same_wallpaper_planner();
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    fixture.server.recovery.test_capability(&root);
    fixture
}

/// `assignment` on `output` instead.
fn on(assignment: &Assignment, output: &str) -> Assignment {
    let mut assignment = assignment.clone();
    output.clone_into(&mut assignment.output);
    assignment
}

/// `outputs` show their assignments from active independent workers.
fn running(fixture: &mut Fixture, assignments: &[Assignment]) {
    fixture.install(assignments.to_vec());
    for assignment in assignments {
        let name = assignment.output.clone();
        fixture.server.enabled.insert(name.clone());
        let output = fixture.server.state.outputs.get_mut(&name).unwrap();
        output.connection = Connection::Present;
        output.running = true;
        let (worker, peer) = fixture.cpu_worker(&name);
        std::mem::forget(peer); // An open control channel, like a live worker.
        fixture.server.active.insert(name, worker);
    }
}

/// Chooses `assignments`, of them only that of `output` if one is named.
fn apply(
    server: &mut Server,
    output: Option<&str>,
    assignments: &[Assignment],
) -> anyhow::Result<()> {
    apply_with_manager(server, output, assignments, None)
}

/// [`apply`] with settings of the service.
fn apply_with_manager(
    server: &mut Server,
    output: Option<&str>,
    assignments: &[Assignment],
    manager: Option<Value>,
) -> anyhow::Result<()> {
    let chosen = assignments.iter().cloned();
    let chosen: Vec<_> = chosen
        .filter(|assignment| output.is_none_or(|output| assignment.output == output))
        .collect();
    let request = match manager {
        Some(manager) => changes::choose_with(&chosen, &serde_json::from_value(manager).unwrap()),
        None => changes::choose(&chosen),
    };
    run_accepted(server, request).map(drop)
}

fn groups(server: &Server) -> Vec<GroupEntry> {
    server.desired_edit().groups
}

fn group(id: &str, members: &[&str]) -> GroupEntry {
    GroupEntry {
        id: id.into(),
        members: members.iter().map(|name| (*name).to_owned()).collect(),
    }
}

fn shows(server: &Server, name: &str) -> bool {
    server
        .active
        .get(name)
        .is_some_and(|worker| worker.stage == Stage::Active)
}

fn transactions(server: &Server) -> Vec<(String, TransactionPhase, Option<RejectedCode>)> {
    server
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Transaction {
                output,
                phase,
                code,
                ..
            } => Some((output.clone(), *phase, *code)),
            _ => None,
        })
        .collect()
}

/// The choice for B of the wallpaper A shows: one Shared process A+B at
/// once. Two generations fit: a candidate prepares next to A's process,
/// which keeps showing until the candidate's first frames.
#[test]
fn b_on_the_wallpaper_of_running_a_merges_make_before_break() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let old_b = fixture.assignment("B");
    running(&mut fixture, &[a.clone(), old_b]);
    let server = &mut fixture.server;
    apply(server, Some("B"), &[on(&a, "B")]).expect("the merge is accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(server.candidate_fits("a"), CandidateFit::Fits);
    assert_eq!(runtime::starts(), ["a"], "a candidate next to A and B");
    assert!(server.launches().contains(&Launch::Group("a".into())));
    assert!(!server.launches().contains(&Launch::Output("B".into())));
    assert!(shows(server, "A"), "A keeps showing until the first frames");
    assert!(shows(server, "B"), "B's old wallpaper too");
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(server.revision));
    }
    assert!(transactions(server).is_empty());
    // Both outputs moved to the Shared process and settle at its first frames.
    for name in ["A", "B"] {
        let shown = server.desired[name].clone();
        server.shared_member_committed(name, &shown);
    }
    assert_eq!(
        transactions(server),
        [
            ("A".to_owned(), TransactionPhase::Committed, None),
            ("B".to_owned(), TransactionPhase::Committed, None),
        ]
    );
}

/// Two generations do not fit: A and B leave their processes first (A
/// blinks) and the Shared process starts once they are free.
#[test]
fn a_merge_that_does_not_fit_is_break_before_make() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    fixture.low_memory();
    let a = fixture.assignment("A");
    running(&mut fixture, std::slice::from_ref(&a));
    let server = &mut fixture.server;
    apply(server, Some("B"), &[on(&a, "B")]).expect("the merge is accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert!(runtime::starts().is_empty(), "no candidate");
    assert_eq!(server.active["A"].stage, Stage::Retiring, "A goes first");
    assert!(server.launches().contains(&Launch::Group("a".into())));
}

#[test]
fn a_merge_with_memory_below_the_estimate_is_break_before_make_with_the_reason() {
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    running(&mut fixture, std::slice::from_ref(&a));
    let server = &mut fixture.server;
    let pid = server.active["A"].owned.id();
    let worker_proc = fixture.root.join("proc").join(pid.to_string());
    std::fs::create_dir_all(worker_proc.join("fdinfo")).unwrap();
    std::fs::write(worker_proc.join("smaps_rollup"), "Pss: 3145728 kB\n").unwrap();
    let outputs = ["A", "B"].map(String::from);
    let assignments = [("B".into(), on(&a, "B")), ("A".into(), a)].into();
    server.enabled.insert("B".into());
    let next = server.planned(&assignments, &server.enabled);
    server.set_desired(&next).unwrap();
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(
        server.merge_switch("a", &outputs),
        GroupSwitch::MakeBeforeBreak
    );

    // This would fit the 1 GiB fallback, but A's measured 3 GiB would not fit.
    write_memory(&fixture.root, 16 * 1024, 2560);
    let fit = server.candidate_fits("a");
    assert!(
        matches!(&fit, CandidateFit::Exceeds { reason } if reason.contains("MemAvailable 2560 MiB")),
        "unexpected merge fit: {fit:?}"
    );
    assert_eq!(
        server.merge_switch("a", &outputs),
        GroupSwitch::BreakBeforeMake
    );
}

/// One choice of the same wallpaper on two free outputs: one Shared
/// process, no separate launch or retirement on the way.
#[test]
fn one_apply_on_two_outputs_launches_one_process() {
    runtime::assume_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let server = &mut fixture.server;
    apply(server, None, &[a.clone(), on(&a, "B")]).expect("accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(runtime::launches(), ["a"]);
    assert!(server.launches().is_empty(), "nothing else owed");
    assert!(server.active.is_empty() && server.candidates.is_empty());
}

/// The manager's start builds the plan from scratch: two outputs with the
/// same saved wallpaper run in one process at once.
#[test]
fn the_start_runs_two_equal_outputs_in_one_process() {
    runtime::assume_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    fixture.install(vec![a.clone(), on(&a, "B")]);
    let server = &mut fixture.server;
    server.enabled = ["A", "B"].map(String::from).into();
    server.persist(None, false).unwrap();
    server.enabled.clear();
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .expect("restored");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(runtime::launches(), ["a"]);
    assert!(server.launches().is_empty());
}

/// Review K0-1: `shared_processes` false -> true is a transition by
/// command. A and B, both showing the same wallpaper separately, merge;
/// each output whose process changes gets its own terminal event with the
/// accepted revision at the first frame of the Shared process.
#[test]
fn turning_shared_processes_on_merges_with_an_event_per_output() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let c = fixture.assignment("C");
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    running(&mut fixture, &[a.clone(), on(&a, "B"), c]);
    let server = &mut fixture.server;
    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            shared_processes: Some(true),
            ..Default::default()
        }),
    )
    .expect("accepted");
    let accepted = server.revision;
    assert!(server.desktop.manager().shared_processes);
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(runtime::starts(), ["a"]);
    assert!(shows(server, "A") && shows(server, "B") && shows(server, "C"));
    // The Shared process presents: A and B committed, C (no change) nothing.
    for name in ["A", "B"] {
        let shown = server.desired[name].clone();
        server.assignment_committed(name, &shown);
    }
    assert_eq!(
        transactions(server),
        [
            ("A".to_owned(), TransactionPhase::Committed, None),
            ("B".to_owned(), TransactionPhase::Committed, None),
        ]
    );
    assert!(server.events.iter().all(|event| match event {
        Event::Transaction { revision, .. } => *revision == accepted,
        _ => true,
    }));
}

/// The merge from the setting fails before its first frame: the setting
/// goes back, A and B stay separate and showing, one `failed` each.
#[test]
fn a_failed_merge_from_the_setting_restores_it() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    running(&mut fixture, &[a.clone(), on(&a, "B")]);
    let server = &mut fixture.server;
    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            shared_processes: Some(true),
            ..Default::default()
        }),
    )
    .expect("accepted");
    let rolled = server
        .reject_assignment(
            &Subject::Group("a".into()),
            RejectedCode::ActivationFailed,
            "test: the candidate failed",
        )
        .unwrap();
    assert!(rolled);
    assert!(
        !server.desktop.manager().shared_processes,
        "setting restored"
    );
    assert!(groups(server).is_empty());
    assert!(shows(server, "A") && shows(server, "B"));
    let failed: Vec<_> = transactions(server)
        .into_iter()
        .map(|(output, phase, _)| (output, phase))
        .collect();
    assert_eq!(
        failed,
        [
            ("A".to_owned(), TransactionPhase::Failed),
            ("B".to_owned(), TransactionPhase::Failed),
        ]
    );
}

/// The armed fallback of a merge (decision `manager/rollback-before-first-frame`):
/// the Shared process A+B fails before its first frame. B's previous
/// assignment is saved again, A is independent and shows, nothing requires
/// recovery, and each output of the failed merge gets one `failed`.
#[test]
fn a_merge_failing_before_its_first_frame_leaves_a_showing() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let old_b = fixture.assignment("B");
    running(&mut fixture, &[a.clone(), old_b.clone()]);
    let server = &mut fixture.server;
    apply(server, Some("B"), &[on(&a, "B")]).expect("accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    let rolled = server
        .reject_assignment(
            &Subject::Group("a".into()),
            RejectedCode::ActivationFailed,
            "test: the candidate failed",
        )
        .unwrap();
    assert!(rolled, "the merge rolls back");
    assert!(groups(server).is_empty(), "A and B are separate again");
    assert_eq!(server.desired["B"], old_b);
    assert_eq!(server.desired["A"], a);
    assert!(shows(server, "A") && shows(server, "B"));
    for name in ["A", "B"] {
        assert!(server.recovery_requirement(name).is_none());
    }
    assert_eq!(
        transactions(server),
        [
            (
                "B".to_owned(),
                TransactionPhase::Failed,
                Some(RejectedCode::ActivationFailed),
            ),
            (
                "A".to_owned(),
                TransactionPhase::Failed,
                Some(RejectedCode::ActivationFailed),
            ),
        ]
    );
    assert!(server.launches().is_empty(), "both kept their processes");
}

/// A plain apply assigns A's wallpaper to the absent B (review F5b).
/// B waits for its monitor in a separate process while A keeps showing.
#[test]
fn an_absent_output_is_not_merged() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    running(&mut fixture, std::slice::from_ref(&a));
    let (worker, _peer) = fixture.cpu_worker("B");
    runtime::hand_in_output_candidate(worker);
    let server = &mut fixture.server;
    assert!(server.desktop.manager().shared_processes);
    server
        .state
        .outputs
        .entry("B".into())
        .or_default()
        .connection = Connection::Absent;
    apply(server, Some("B"), &[on(&a, "B")]).expect("accepted");
    assert!(groups(server).is_empty(), "B is not merged");
    assert!(!server.launches().contains(&Launch::Group("a".into())));
    assert!(runtime::starts().is_empty(), "no candidate next to A");
    let candidate = &server.candidates["B"];
    let pending = server.state.outputs["B"].pending.as_ref().unwrap();
    assert_eq!(candidate.ticket, pending.ticket);
    assert_eq!(candidate.stage, Stage::Launched);
    assert_eq!(pending.phase, Phase::WaitingForOutput);
    assert!(shows(server, "A"));
}

/// The monitor of a running separate process goes away and B gets A's
/// wallpaper: B is absent for the plan like any other gone output. It used to
/// stay `Present`, and the merge waited for its frame until the timeout.
#[test]
fn an_output_unplugged_under_its_own_process_is_not_merged() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let other = fixture.assignment("B");
    running(&mut fixture, &[a.clone(), other]);
    let (worker, mut peer) = fixture.cpu_worker("B");
    let (request, sequence) = (worker.ticket.request, worker.sequence + 1);
    fixture.server.active.insert("B".into(), worker);
    let (next, _next_peer) = fixture.cpu_worker("B");
    runtime::hand_in_output_candidate(next);
    let server = &mut fixture.server;
    let mut report = |server: &mut Server, event: Value| {
        crate::manager_runtime::send(&mut peer, &event).unwrap();
        server.poll().unwrap();
    };
    let waiting =
        json!({"event":"waiting-for-output","request":request,"preflight":"output went away"});
    report(server, waiting.clone());
    assert!(server.output_absent("B"));
    report(
        server,
        json!({"event":"configuring","request":request,"sequence":sequence}),
    );
    assert!(!server.output_absent("B"), "the monitor is back");
    report(server, waiting);

    apply(server, Some("B"), &[on(&a, "B")]).expect("accepted");
    assert!(groups(server).is_empty(), "B is not merged");
    assert!(runtime::starts().is_empty(), "no candidate next to A");
    assert!(shows(server, "A"));
}

/// An output a merge candidate joins from another process counts as
/// connected even before any root bound it (`Unknown` since the start):
/// the candidate does not give way for it (decision
/// `shared/group-candidate-unknown-output-absent` in the full model).
#[test]
fn an_unknown_output_shown_by_its_process_is_present_for_the_merge() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    running(&mut fixture, &[a.clone(), on(&a, "B")]);
    let server = &mut fixture.server;
    server.state.outputs.get_mut("B").unwrap().connection = Connection::Unknown;
    assert!(server.group_output_present("a", "B"));
    server.active.get_mut("B").unwrap().stage = Stage::Retiring;
    assert!(!server.group_output_present("a", "B"), "nothing shows it");
}

/// Start-up with one wallpaper gone (an unsubscribed project): that output
/// alone fails with its reason and keeps its enabled intent; the others start,
/// separate or in a Shared process (decision `manager/restore-per-output`).
#[test]
fn restore_starts_the_outputs_next_to_a_missing_wallpaper() {
    use wlr_control::protocol::ProblemCode;

    for (shared, preset) in [(false, false), (false, true), (true, false), (true, true)] {
        runtime::assume_group_launches(true);
        let mut fixture = fixture();
        let a = fixture.scene_assignment("A");
        let mut gone = fixture.scene_assignment("C");
        let removed = if preset {
            // The wallpaper is there; the preset over it was unsubscribed.
            let directory = fixture.root.join("preset");
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(
                directory.join("project.json"),
                br#"{"dependency":"base","preset":{}}"#,
            )
            .unwrap();
            gone.preset = Some(directory.clone());
            directory
        } else {
            gone.project.clone()
        };
        let mut assignments = vec![a.clone(), gone.clone()];
        if shared {
            assignments.push(on(&a, "B"));
        }
        fixture.install(assignments.clone());
        let server = &mut fixture.server;
        server.enabled = assignments
            .iter()
            .map(|assignment| assignment.output.clone())
            .collect();
        let enabled = server.enabled.clone();
        server.persist(None, false).unwrap();
        std::fs::remove_dir_all(&removed).unwrap();
        if !shared {
            let (worker, peer) = fixture.cpu_worker("A");
            std::mem::forget(peer);
            runtime::hand_in_output_candidate(worker);
        }
        let server = &mut fixture.server;
        server
            .restore_intent(&wlr_platform::StopToken::default())
            .expect("the missing wallpaper is its output's failure");
        server.run_accepted_work();

        let failure = server.state.outputs["C"].last_failure.as_ref().unwrap();
        assert_eq!(failure.code, ProblemCode::RestoreFailed);
        let message = failure.message.as_deref().unwrap();
        assert_eq!(message.matches("No such file").count(), 1, "{message}");
        let path = removed.display().to_string();
        assert!(message.contains(&path), "{message}");
        assert!(server.recovery_requirement("C").is_none());
        assert!(!server.candidates.contains_key("C"));
        assert!(server.last_error.is_none());
        if shared {
            assert_eq!(groups(server), [group("a", &["A", "B"])]);
            assert!(
                runtime::launches().contains(&"a".to_owned())
                    || server.launches().contains(&Launch::Group("a".into()))
            );
        } else {
            assert!(server.candidates.contains_key("A"));
        }
        assert_eq!(server.enabled, enabled);
        assert_eq!(server.desired["C"], gone);
        let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["enabled"], json!(enabled));
        assert_eq!(saved["failures"]["C"]["code"], "restore-failed");
    }
}

/// Two Shared groups, one of which lost its wallpaper: the other one starts,
/// and each member of the lost group has its own failure.
#[test]
fn restore_starts_the_group_next_to_a_group_without_its_wallpaper() {
    use wlr_control::protocol::ProblemCode;

    runtime::assume_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.scene_assignment("A");
    let c = fixture.scene_assignment("C");
    fixture.install(vec![a.clone(), on(&a, "B"), c.clone(), on(&c, "D")]);
    let server = &mut fixture.server;
    server.enabled = ["A", "B", "C", "D"].map(String::from).into();
    let enabled = server.enabled.clone();
    server.persist(None, false).unwrap();
    std::fs::remove_dir_all(&c.project).unwrap();
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .expect("the lost wallpaper is the failure of its own group");
    server.run_accepted_work();

    assert!(
        runtime::launches().contains(&"a".to_owned())
            || server.launches().contains(&Launch::Group("a".into()))
    );
    assert!(!runtime::launches().contains(&"c".to_owned()));
    assert!(!server.launches().contains(&Launch::Group("c".into())));
    for name in ["C", "D"] {
        let failure = server.state.outputs[name].last_failure.as_ref().unwrap();
        assert_eq!(failure.code, ProblemCode::RestoreFailed, "{name}");
    }
    for name in ["A", "B"] {
        assert!(server.state.outputs[name].last_failure.is_none(), "{name}");
    }
    assert!(server.last_error.is_none());
    assert_eq!(server.enabled, enabled);
}

/// A command that starts one Shared process does not check another group,
/// whose wallpaper is gone.
#[test]
fn a_join_is_accepted_next_to_a_group_without_its_wallpaper() {
    runtime::assume_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.scene_assignment("A");
    let c = fixture.scene_assignment("C");
    fixture.install(vec![a.clone(), c.clone()]);
    let server = &mut fixture.server;
    let all = [a.clone(), on(&a, "B"), c.clone(), on(&c, "D")];
    apply(server, None, &all).expect("accepted");
    let two = [group("a", &["A", "B"]), group("c", &["C", "D"])];
    assert_eq!(groups(server), two);
    std::fs::remove_dir_all(&c.project).unwrap();

    apply(server, Some("E"), &[on(&a, "E")]).expect("E joins A and B without C's wallpaper");
    let three = [group("a", &["A", "B", "E"]), group("c", &["C", "D"])];
    assert_eq!(groups(server), three);
    // C's wallpaper is gone: the file may name it, but F shows nothing.
    apply(server, Some("F"), &[on(&c, "F")]).expect("accepted");
    assert!(!server.desired.contains_key("F"));
    assert_eq!(groups(server), three);
}

/// A command does not touch outputs with another assignment.
#[test]
fn a_merge_leaves_other_outputs_alone() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let c = fixture.assignment("C");
    running(&mut fixture, &[a.clone(), c]);
    let server = &mut fixture.server;
    let before = server.active["C"].ticket;
    apply(server, Some("B"), &[on(&a, "B")]).expect("accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert!(shows(server, "C"));
    assert_eq!(server.active["C"].ticket, before);
    assert!(!server.launches().contains(&Launch::Output("C".into())));
}

/// A Shared process refused its content after preparing it (the
/// refusal is cached), the manager restarts, and the plan keeps the outputs
/// separate.
#[test]
fn no_second_merge_after_a_restart() {
    use crate::manager_runtime::topology_refusals::refusal_key;
    runtime::assume_group_launches(true);
    // The fixture planner, but a refused recipe stays separate.
    seam::plan_with(|assignments, environment, refused| {
        let mut processes = Vec::new();
        let mut together: Vec<String> = Vec::new();
        for (name, assignment) in assignments {
            if refused(assignment) || !environment.shared_processes {
                processes.push(PlannedProcess::Separate {
                    output: name.clone(),
                    reason: SeparateReason::RefusedAfterPrepare,
                });
            } else {
                together.push(name.clone());
            }
        }
        if together.len() > 1 {
            processes.push(PlannedProcess::Shared {
                id: together[0].to_lowercase(),
                outputs: together,
            });
        }
        TopologyPlan::from_iter(processes)
    });
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    let a = fixture.assignment("A");
    let state = root.join("restart-state");
    let assignments = [a.clone(), on(&a, "B")];
    {
        let store = crate::config::Store::open(&state).unwrap();
        let mut server =
            Server::restore(store, &state, crate::desktop_id::DesktopId::for_test(1)).unwrap();
        server.memory_roots = memory_roots(&root);
        server.recovery.test_capability(&root);
        server.desired = assignments
            .into_iter()
            .map(|assignment| (assignment.output.clone(), assignment))
            .collect();
        server.enabled = ["A", "B"].map(String::from).into();
        server.persist(None, false).unwrap();
        assert_eq!(
            server.planned(&server.desired, &server.enabled).groups,
            [group("a", &["A", "B"])]
        );
        let before_refusal = server.topology_inputs();
        server
            .refusals
            .record(&server.store, refusal_key(&a))
            .unwrap();
        assert_ne!(server.topology_inputs(), before_refusal);
    }
    // The manager restarts: the cache is read before anything is planned.
    let store = crate::config::Store::reopen(&state).unwrap();
    fixture.server =
        Server::restore(store, &state, crate::desktop_id::DesktopId::for_test(1)).unwrap();
    fixture.server.memory_roots = memory_roots(&root);
    fixture.server.installation = crate::manager_runtime::install::Installation::fixture(&root);
    fixture.server.recovery.test_capability(&root);
    let server = &mut fixture.server;
    // Model previous owners whose scopes still hold the outputs. Restore
    // owes their independent launches without spawning native workers.
    for name in ["A", "B"] {
        let ticket = server.state.reserve_group_root().unwrap();
        server.recovery.test_hold_generation(name, ticket, &root);
    }
    server
        .restore_intent(&wlr_platform::StopToken::default())
        .expect("restored");
    assert!(groups(server).is_empty(), "no second merge");
    assert!(runtime::launches().is_empty());
    assert_eq!(
        server.launches(),
        ["A", "B"]
            .map(|name| Launch::Output(name.to_owned()))
            .into()
    );
    assert!(server.candidates.is_empty());
    assert!(
        transactions(server).is_empty(),
        "both changes still owe an event"
    );
    assert_eq!(
        server.separate_reasons(),
        ["A", "B"]
            .map(|name| (name.to_owned(), SeparateReason::RefusedAfterPrepare))
            .into()
    );
}

/// Review K0-1: a change that turns `shared_processes` on and changes an
/// assignment is one step planned with the NEW setting. B gets A's
/// wallpaper: A and B merge at once (make-before-break), each output whose
/// process changes owes its event, and both show until the first frames.
fn apply_turning_shared_processes_on(fixture: &mut Fixture) -> (Assignment, Assignment) {
    runtime::assume_candidate_starts(true);
    let a = fixture.assignment("A");
    let old_b = fixture.assignment("B");
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    running(fixture, &[a.clone(), old_b.clone()]);
    let server = &mut fixture.server;
    let revision = server.revision;
    apply_with_manager(
        server,
        Some("B"),
        &[on(&a, "B")],
        Some(json!({"shared_processes": true})),
    )
    .expect("accepted");
    assert_eq!(server.revision, revision + 1, "one accepted revision");
    assert!(server.desktop.manager().shared_processes, "the new setting");
    assert_eq!(groups(server), [group("a", &["A", "B"])], "planned with it");
    assert_eq!(runtime::starts(), ["a"], "a candidate next to A and B");
    assert!(shows(server, "A") && shows(server, "B"));
    for name in ["A", "B"] {
        assert_eq!(server.rejections.owed(name), Some(server.revision));
    }
    (a, old_b)
}

#[test]
fn an_apply_turning_shared_processes_on_plans_with_the_new_setting() {
    let mut fixture = fixture();
    apply_turning_shared_processes_on(&mut fixture);
    let server = &mut fixture.server;
    let accepted = server.revision;
    for name in ["A", "B"] {
        let shown = server.desired[name].clone();
        server.assignment_committed(name, &shown);
    }
    assert_eq!(
        transactions(server),
        [
            ("A".to_owned(), TransactionPhase::Committed, None),
            ("B".to_owned(), TransactionPhase::Committed, None),
        ],
        "an event per output whose process changed"
    );
    assert!(server.events.iter().all(|event| match event {
        Event::Transaction { revision, .. } => *revision == accepted,
        _ => true,
    }));
}

/// The same merge fails before its first frame: the previous setting and
/// the previous assignments come back, A and B show from their own
/// processes, nothing requires recovery, one `failed` per output.
#[test]
fn an_apply_turning_shared_processes_on_rolls_back_to_the_previous_setting() {
    let mut fixture = fixture();
    let (a, old_b) = apply_turning_shared_processes_on(&mut fixture);
    let server = &mut fixture.server;
    let rolled = server
        .reject_assignment(
            &Subject::Group("a".into()),
            RejectedCode::ActivationFailed,
            "test: the candidate failed",
        )
        .unwrap();
    assert!(rolled);
    assert!(
        !server.desktop.manager().shared_processes,
        "previous setting"
    );
    assert!(groups(server).is_empty(), "previous processes");
    assert_eq!(server.desired["A"], a);
    assert_eq!(server.desired["B"], old_b);
    assert!(shows(server, "A") && shows(server, "B"));
    for name in ["A", "B"] {
        assert!(server.recovery_requirement(name).is_none());
    }
    let failed: Vec<_> = transactions(server)
        .into_iter()
        .map(|(output, phase, _)| (output, phase))
        .collect();
    assert_eq!(
        failed,
        [
            ("A".to_owned(), TransactionPhase::Failed),
            ("B".to_owned(), TransactionPhase::Failed),
        ]
    );
    // Saved: a restart plans with the previous setting.
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["desired"]["manager"]["shared_processes"],
        json!(false)
    );
}

/// Review F3 (a): a change that only turns `shared_processes` on, with
/// the assignments A and B already show, merges them by the new setting.
#[test]
fn an_apply_turning_shared_processes_on_alone_merges() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    running(&mut fixture, &[a.clone(), on(&a, "B")]);
    let server = &mut fixture.server;
    apply_with_manager(
        server,
        None,
        &[a.clone(), on(&a, "B")],
        Some(json!({"shared_processes": true})),
    )
    .expect("accepted");
    assert!(server.desktop.manager().shared_processes);
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(runtime::starts(), ["a"]);
    assert!(shows(server, "A") && shows(server, "B"));
}

/// Review F3 (2): `shared_processes` true -> false by a change detaches the
/// outputs of a Shared process; each owes its event, and its fallback
/// carries the previous setting (a failure before the first frame of its own
/// process turns the setting back on and the plan merges it again).
#[test]
fn an_apply_turning_shared_processes_off_arms_the_previous_setting() {
    runtime::assume_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let b = on(&a, "B");
    let assignments = [a, b];
    let _peers = ["A", "B"].map(|name| {
        let (worker, peer) = fixture.cpu_worker(name);
        runtime::hand_in_output_candidate(worker);
        peer
    });
    let server = &mut fixture.server;
    apply(server, None, &assignments).expect("shared intent accepted");
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    assert_eq!(runtime::launches(), ["a"]);
    // Simulate the Shared launch's receipts before testing the next change.
    for name in ["A", "B"] {
        let shown = server.desired[name].clone();
        server.assignment_committed(name, &shown);
    }
    server.events = Default::default();
    apply_with_manager(
        server,
        None,
        &assignments,
        Some(json!({"shared_processes": false})),
    )
    .expect("accepted");
    assert!(!server.desktop.manager().shared_processes);
    assert!(groups(server).is_empty(), "planned with the new setting");
    assert_eq!(
        server.rejections.settings_armed(),
        Some((true, ["A", "B"].map(String::from).into()))
    );
    let accepted = server.revision;
    for name in ["A", "B"] {
        assert_eq!(server.candidates[name].stage, Stage::Launched);
        assert_eq!(server.rejections.owed(name), Some(accepted));
    }
    assert!(transactions(server).is_empty());
    let rolled = server
        .reject_assignment(
            &Subject::Output("A".into()),
            RejectedCode::ActivationFailed,
            "test: A's own process failed",
        )
        .unwrap();
    assert!(rolled);
    assert!(server.desktop.manager().shared_processes, "setting back on");
    assert_eq!(groups(server), [group("a", &["A", "B"])], "merged again");
    assert_eq!(
        transactions(server),
        [(
            "A".to_owned(),
            TransactionPhase::Failed,
            Some(RejectedCode::ActivationFailed)
        )]
    );
    assert_eq!(server.rejections.owed("B"), Some(accepted));
}

/// Review F1: a rollback moves the topology like a command. A and C share
/// "a"; C gets D's wallpaper and merges with D into "c"; "c" fails before
/// its first frame. C's previous assignment puts it back into "a", and "a"
/// owes the launch that shows C again: C is not left dark.
#[test]
fn a_merge_rollback_returns_the_output_to_its_previous_group() {
    runtime::assume_candidate_starts(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let d = fixture.assignment("D");
    running(&mut fixture, &[a.clone(), on(&a, "C"), d.clone()]);
    let server = &mut fixture.server;
    apply(server, None, &[a.clone(), on(&a, "C")]).expect("A and C merge");
    assert_eq!(groups(server), [group("a", &["A", "C"])]);
    // "a" runs (its launch is no longer owed).
    apply(server, Some("C"), &[on(&d, "C")]).expect("C joins D");
    assert_eq!(groups(server), [group("c", &["C", "D"])]);
    let rolled = server
        .reject_assignment(
            &Subject::Group("c".into()),
            RejectedCode::ActivationFailed,
            "test: c failed before its first frame",
        )
        .unwrap();
    assert!(rolled);
    assert_eq!(groups(server), [group("a", &["A", "C"])]);
    assert!(
        server.launches().contains(&Launch::Group("a".into())),
        "the process of C is owed: {:?}",
        server.launches()
    );
    assert!(
        !server.launches().contains(&Launch::Output("D".into())),
        "D kept its process"
    );
}

/// Review F4: a change of the service that fails after its Store write (here the
/// launch of the merged process) keeps the accepted setting in memory, as
/// on disk and in the plan; each output it touched ends `failed` once.
#[test]
fn a_settings_commit_failing_after_the_write_keeps_the_setting() {
    runtime::fail_group_launches(true);
    let mut fixture = fixture();
    let a = fixture.assignment("A");
    let mut settings = fixture.server.desktop.manager();
    settings.shared_processes = false;
    fixture.server.desktop.set_manager(settings).unwrap();
    fixture.install(vec![a.clone(), on(&a, "B")]);
    let server = &mut fixture.server;
    server.enabled = ["A", "B"].map(String::from).into();
    let revision = server.revision;
    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            shared_processes: Some(true),
            ..Default::default()
        }),
    )
    .expect("the command is accepted even though the launch fails");
    assert_eq!(server.revision, revision + 1, "the change was written");
    assert!(
        server.desktop.manager().shared_processes,
        "the accepted setting stays"
    );
    assert_eq!(groups(server), [group("a", &["A", "B"])]);
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert!(
        saved["desired"]["manager"]["shared_processes"].is_null(),
        "true, the default, is saved as absent"
    );
    let failed: Vec<_> = transactions(server)
        .into_iter()
        .map(|(output, phase, _)| (output, phase))
        .collect();
    assert_eq!(
        failed,
        [
            ("A".to_owned(), TransactionPhase::Failed),
            ("B".to_owned(), TransactionPhase::Failed),
        ]
    );
}

#[test]
fn pointer_toggle_assignment_merge_owes_one_terminal_per_output() {
    runtime::assume_candidate_starts(true);
    let mut fixture = Fixture::new();
    fixture.server.recovery.test_capability(&fixture.root);
    let a = fixture.scene_assignment("A");
    std::fs::write(
        a.project.join("scene.json"),
        br#"{"general":{"cameraparallax":true},"objects":[]}"#,
    )
    .unwrap();
    let b = on(&a, "B");
    running(&mut fixture, &[a.clone(), b]);
    let server = &mut fixture.server;
    assert!(
        server
            .planned(&server.desired, &server.enabled)
            .groups
            .is_empty()
    );

    let mut still = a.clone();
    still.pointer = false;
    let request = changes::edit([(&a, &still)]);
    let revision = server.revision + 1;
    run_accepted(server, request).expect("the change is accepted");
    assert_eq!(server.revision, revision);
    let groups = groups(server);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].members, ["A", "B"]);
    assert_eq!(runtime::starts(), [groups[0].id.as_str()]);
    assert!(transactions(server).is_empty());

    // Report the Shared replacement's first frames through the runtime hook.
    for name in ["A", "B"] {
        let shown = server.desired[name].clone();
        server.shared_member_committed(name, &shown);
    }
    assert_eq!(
        transactions(server),
        [
            ("A".to_owned(), TransactionPhase::Committed, None),
            ("B".to_owned(), TransactionPhase::Committed, None),
        ]
    );
    assert!(server.events.iter().all(|event| match event {
        Event::Transaction {
            revision: settled, ..
        } => *settled == revision,
        _ => true,
    }));
}

#[test]
fn growing_a_shared_group_replaces_the_process_for_existing_members() {
    use crate::manager_runtime::rejection::process_changes;

    let fixture = Fixture::new();
    let a = fixture.assignment("A");
    let previous = crate::manager_runtime::group_edit::Desired {
        assignments: [a.clone(), on(&a, "B"), on(&a, "C")]
            .into_iter()
            .map(|assignment| (assignment.output.clone(), assignment))
            .collect(),
        groups: vec![group("a", &["A", "B"])],
    };
    let enabled = previous.assignments.keys().cloned().collect();
    let mut next = previous.clone();
    next.groups[0].members.push("C".into());
    assert_eq!(process_changes(&previous, &next, &enabled), enabled);

    assert_eq!(
        process_changes(&next, &previous, &enabled),
        ["C".to_owned()].into(),
        "detaching C leaves the existing A/B process running"
    );
}

#[test]
fn pointer_toggle_settings_replace_only_active_pointer_consumers() {
    let mut fixture = Fixture::new();
    let reading = fixture.scene_assignment("READING");
    std::fs::write(
        reading.project.join("scene.json"),
        br#"{"general":{"cameraparallax":true},"objects":[]}"#,
    )
    .unwrap();
    let unreadable = fixture.assignment("UNREADABLE");
    let calm = fixture.scene_assignment("CALM");
    let video = fixture.assignment("VIDEO");
    std::fs::write(
        video.project.join("project.json"),
        br#"{"type":"video","file":"clip.mp4"}"#,
    )
    .unwrap();
    let web = fixture.web_assignment("WEB");
    let mut opted_out = fixture.scene_assignment("OPTED-OUT");
    opted_out.pointer = false;
    std::fs::copy(
        reading.project.join("scene.json"),
        opted_out.project.join("scene.json"),
    )
    .unwrap();
    running(
        &mut fixture,
        &[reading, unreadable, calm, video, web, opted_out],
    );
    for name in ["READING", "UNREADABLE", "WEB", "OPTED-OUT"] {
        let worker = fixture.server.active.get_mut(name).unwrap();
        worker.launched.takes_pointer = true;
        worker.launched.pointer_enabled = name != "OPTED-OUT";
    }
    let peers: Vec<_> = ["READING", "UNREADABLE", "WEB"]
        .into_iter()
        .map(|name| {
            let (worker, peer) = fixture.cpu_worker(name);
            runtime::hand_in_output_candidate(worker);
            peer
        })
        .collect();

    let server = &mut fixture.server;
    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            pointer: Some(false),
            ..Default::default()
        }),
    )
    .expect("accepted");
    assert!(!server.desktop.manager().pointer);
    assert_eq!(
        server
            .candidates
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["READING", "UNREADABLE", "WEB"]
    );
    for name in ["READING", "UNREADABLE", "WEB"] {
        assert!(server.candidates[name].launched.takes_pointer);
        assert!(!server.candidates[name].launched.pointer_enabled);
        assert_eq!(server.rejections.owed(name), Some(server.revision));
    }
    for name in ["CALM", "VIDEO", "OPTED-OUT"] {
        assert!(server.active.contains_key(name));
        assert_eq!(server.rejections.owed(name), None);
    }

    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            pointer: Some(true),
            ..Default::default()
        }),
    )
    .expect("accepted");
    for name in ["READING", "UNREADABLE", "WEB"] {
        assert!(
            server.active[name].launched.pointer_enabled,
            "the old picture still serves {name}"
        );
        assert_eq!(server.candidates[name].stage, Stage::Retiring);
    }
    drop(peers);
}

#[test]
fn pointer_toggle_rollback_reconciles_a_consumer_that_already_committed() {
    let mut fixture = Fixture::new();
    let web = fixture.web_assignment("A");
    running(&mut fixture, &[web.clone(), on(&web, "B")]);
    for worker in fixture.server.active.values_mut() {
        worker.launched.takes_pointer = true;
        worker.launched.pointer_enabled = true;
    }
    runtime::record_separate_starts();

    let server = &mut fixture.server;
    run_accepted(
        server,
        changes::service(&wlr_control::protocol::ManagerSettings {
            pointer: Some(false),
            ..Default::default()
        }),
    )
    .expect("accepted");
    assert!(!server.desktop.manager().pointer);
    assert_eq!(runtime::separate_starts().len(), 2);

    // A has switched to passthrough. B fails before its first frame.
    server.active.get_mut("A").unwrap().launched.pointer_enabled = false;
    let shown = server.desired["A"].clone();
    server.assignment_committed("A", &shown);
    assert_eq!(server.rejections.owed("A"), None);
    assert!(server.rejections.owed("B").is_some());
    // Both recorded starts are over.
    runtime::record_separate_starts();
    assert!(
        server
            .reject_assignment(
                &Subject::Output("B".into()),
                RejectedCode::ActivationFailed,
                "test: B was refused",
            )
            .unwrap()
    );
    assert!(server.desktop.manager().pointer);
    assert!(server.launches().contains(&Launch::Output("A".into())));
}
