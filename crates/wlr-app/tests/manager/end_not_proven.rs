//! A process that died is given a while to be proven gone. Until then its output
//! waits for the restart; afterwards it needs the user.
use super::*;
use crate::manager_runtime::doubt::FORCED_RETIREMENT;

/// `outputs` lose the one process that shows them, and something it started
/// lives on in its scope.
fn crashed_with_a_leftover(outputs: &[&str]) -> (World, std::path::PathBuf) {
    let mut world = World::new();
    let [first, _] = world.good.clone();
    world.assign(&first, outputs).unwrap();
    world.settle("shows");
    let server = world.server();
    let worker = server
        .active
        .get("A")
        .or_else(|| server.groups.values().next().map(|group| &group.worker))
        .unwrap();
    let (pid, request) = (worker.owned.id(), worker.ticket.request);
    let scope = world.scopes.join(format!("worker-{request}/cgroup.events"));
    std::fs::write(&scope, "populated 1\n").unwrap();
    world.end(pid, rustix::process::Signal::KILL);
    for _ in 0..20 {
        world.step();
    }
    (world, scope)
}

fn asks_only_after_the_deadline(outputs: &[&str]) {
    let (mut world, scope) = crashed_with_a_leftover(outputs);
    let server = world.server();
    for name in outputs {
        assert!(server.standing_doubt(name).is_none(), "{name}: too early");
    }
    let late = Instant::now() + FORCED_RETIREMENT + Duration::from_secs(1);
    server.poll_owned_recovery_at(late).unwrap();
    for name in outputs {
        let doubt = server.standing_doubt(name).expect("past the deadline");
        assert_eq!(
            doubt.problem.code,
            ProblemCode::CleanupUnconfirmed,
            "{name}"
        );
    }

    world.recover().unwrap();
    std::fs::write(&scope, "populated 0\n").unwrap();
    world.settle_past_backoff("recovered");
    let wanted = world.good[0].project.clone();
    for name in outputs {
        assert_eq!(world.shows(name), Some(wanted.as_path()), "{name}");
    }
}

#[test]
fn a_separate_process_not_proven_gone_asks_only_after_the_deadline() {
    asks_only_after_the_deadline(&["A"]);
}

#[test]
fn a_shared_process_not_proven_gone_asks_only_after_the_deadline() {
    asks_only_after_the_deadline(&["A", "B"]);
}
