//! A monitor leaves a shared process for a wallpaper whose process never ends,
//! and is given another one before that. Whatever is done next, every monitor
//! ends with the wallpaper it wants or with a reason.
use super::*;
use crate::manager_runtime::output_registry::server_tests::played::report;

const THEN: [&str; 11] = [
    "recover",
    "recover A",
    "second on A",
    "first on A",
    "third on A",
    "volume of C",
    "second on C",
    "stop C",
    "remove C",
    "stop and start A",
    "the root dies",
];

fn some(names: &[&str]) -> Option<OutputSet> {
    let names = names.iter().map(|name| (*name).to_owned()).collect();
    Some(OutputSet::new(names).unwrap())
}

impl World {
    fn passes(&mut self, count: usize) {
        for _ in 0..count {
            self.step();
        }
        self.server().settle_transactions();
    }

    /// The time goes on by `seconds` for what waits in the manager.
    fn seconds_pass(&mut self, seconds: u64) {
        let later = Instant::now() + Duration::from_secs(seconds);
        if let Err(error) = self.server().poll_owned_recovery_at(later) {
            eprintln!("storm recovery: {error:#}");
        }
        self.note_launches();
    }
}

fn goes_on(world: &mut World, then: &str, [first, second, third]: [&Assignment; 3]) {
    let done = match then {
        "recover" => world.recover(),
        "recover A" => world.command(Request::Recover {
            outputs: some(&["A"]),
        }),
        "second on A" => world.assign(second, &["A"]),
        "first on A" => world.assign(first, &["A"]),
        "third on A" => world.assign(third, &["A"]),
        "volume of C" => world.volume("C", 41),
        "second on C" => world.assign(second, &["C"]),
        "stop C" => world.stop(&["C"]),
        "remove C" => world.remove(&["C"]),
        "stop and start A" => world.stop(&["A"]).and_then(|()| {
            world.passes(30);
            world.start()
        }),
        "the root dies" => {
            let groups = &world.server().groups;
            let root = groups.values().next().map(|group| group.worker.owned.id());
            if let Some(root) = root {
                world.end(root, rustix::process::Signal::KILL);
            }
            Ok(())
        }
        other => panic!("{other}"),
    };
    // A refusal is an answer too: the end below judges it.
    if let Err(error) = done {
        eprintln!("{then}: refused: {error:#}");
    }
}

fn ends_well(mates: &[&str], proven: bool, then: &str) {
    let what = format!("second on {mates:?}, its end proven early: {proven}, then {then}");
    let mut world = World::new();
    let [first, second] = world.good.clone();
    report(
        world.server(),
        wlr_platform::WatchedOutputs::Connected(Vec::new()),
    );
    world.assign(&first, &OUTPUTS).unwrap();
    world.settle(&what);
    let third = world.fixture.scene_assignment("third");
    world.assign(&third, &["A"]).unwrap();
    for _ in 0..200 {
        if world.server().candidates.contains_key("A") {
            break;
        }
        world.step();
    }
    let candidate = &world.server().candidates["A"];
    let (pid, request) = (candidate.owned.id(), candidate.ticket.request);
    let events = world.scopes.join(format!("worker-{request}/cgroup.events"));
    std::fs::write(&events, b"populated 1\n").unwrap();
    // It is killed without a word, and something of it lives on.
    world.processes.get_mut(&pid).unwrap().receipt = true;
    world.assign(&second, mates).unwrap();
    world.end(pid, rustix::process::Signal::KILL);
    world.passes(10);
    world.seconds_pass(60);
    world.passes(150);
    if proven {
        std::fs::write(&events, b"populated 0\n").unwrap();
        world.passes(100);
    }
    goes_on(&mut world, then, [&first, &second, &third]);
    world.passes(150);
    if !proven && events.exists() {
        std::fs::write(&events, b"populated 0\n").unwrap();
        world.passes(150);
    }
    for turn in 1..=4 {
        world.settle(&what);
        world.seconds_pass(20 * turn);
    }
    world.settle(&what);
    world.server().settle_transactions();

    world.nothing_is_silently_empty(&what);
    let server = &world.fixture.server;
    assert!(
        server.launches().is_empty(),
        "{what}: waits for ever: {:?}",
        server.launches()
    );
    for name in OUTPUTS {
        assert!(
            !server.rejections.owes(name),
            "{what}: {name} has no answer"
        );
        let Some(wanted) = server.desired.get(name) else {
            continue;
        };
        if server.enabled.contains(name) && !server.launch_blocked(name) {
            assert_eq!(
                world.shows(name),
                Some(wanted.project.as_path()),
                "{what}: {name}"
            );
        }
    }
}

#[test]
fn a_choice_after_a_process_that_never_ended_is_shown_or_explained() {
    for then in THEN {
        ends_well(&["A"], false, then);
        ends_well(&["A"], true, then);
    }
}

fn with_neighbours(mates: &[&str]) {
    for then in THEN {
        ends_well(mates, false, then);
        ends_well(mates, true, then);
    }
}

#[test]
fn a_choice_with_b_after_a_process_that_never_ended() {
    with_neighbours(&["A", "B"]);
}

#[test]
fn a_choice_with_c_after_a_process_that_never_ended() {
    with_neighbours(&["A", "C"]);
}

#[test]
fn a_choice_with_both_after_a_process_that_never_ended() {
    with_neighbours(&["A", "B", "C"]);
}
