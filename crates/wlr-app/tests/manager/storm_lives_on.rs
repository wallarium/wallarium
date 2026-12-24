//! A good wallpaper lives on, in a process of its own or in a shared one: rare
//! failures, a bad restart, changed files or a Store that cannot be written do
//! not stop it, and what holds it back is told.
use super::*;
use wlr_control::protocol::{RestartState, Stage as WireStage, Transition};

const SHARES: [&[&str]; 2] = [&["A"], &["A", "B"]];

impl World {
    /// The process that shows `name`, and one that prepares for it.
    fn pids_of(&mut self, name: &str) -> (Option<u32>, Option<u32>) {
        let server = self.server();
        let has = |group: &GroupWorker| group.has_output(name);
        let root = |group: &GroupWorker| group.worker.owned.id();
        let shared = server.groups.values().find(|group| has(group)).map(root);
        let next = server.group_candidates.values();
        let next = next.filter(|group| has(group)).map(root).next();
        let separate = server.active.get(name).map(|worker| worker.owned.id());
        let candidate = server.candidates.get(name).map(|worker| worker.owned.id());
        (separate.or(shared), candidate.or(next))
    }

    fn kill_shown(&mut self, name: &str) {
        let pid = self.pids_of(name).0.expect("it shows");
        self.end(pid, rustix::process::Signal::KILL);
    }

    fn all_show(&mut self, names: &[&str], wallpaper: &Assignment, what: &str) {
        for name in names {
            assert_eq!(
                self.shows(name),
                Some(wallpaper.project.as_path()),
                "{what}: {name}: {:#}",
                self.fixture.server.status().unwrap()
            );
            assert!(
                !self.server().output_requires_recovery(name),
                "{what}: {name}"
            );
        }
    }
}

/// Twelve crashes, an hour or more between them, are no series: each time the
/// wallpaper comes back by itself.
#[test]
fn a_crash_now_and_then_never_ends_the_restarts() {
    for names in SHARES {
        let mut world = World::new();
        let [first, _] = world.good.clone();
        world.assign(&first, names).unwrap();
        world.settle("shown");
        for crash in 1..=12 {
            // It showed for more than an hour.
            let server = world.server();
            server.observe_running_outputs(Instant::now());
            for name in names {
                let attempts = server.attempts_of(name).unwrap();
                attempts.test_age(Duration::from_secs(4000));
            }
            server.observe_running_outputs(Instant::now());
            world.kill_shown("A");
            let what = format!("{names:?}, crash {crash}");
            world.settle_past_backoff(&what);
            world.all_show(names, &first, &what);
        }
    }
}

/// The wallpaper has shown. Its process crashes, and the next one dies before
/// its first frame: that is one more failure of it and no refusal.
#[test]
fn a_restart_that_dies_early_is_tried_again() {
    for names in SHARES {
        for passes in 1..8 {
            let what = format!("{names:?}, {passes} passes");
            let mut world = World::new();
            let [first, _] = world.good.clone();
            world.assign(&first, names).unwrap();
            world.settle(&what);
            let old = world.pids_of("A").0;
            world.kill_shown("A");
            for _ in 0..40 {
                world.step();
            }
            let later = Instant::now() + Duration::from_secs(2);
            let _ = world.server().poll_owned_recovery_at(later);
            world.note_launches();
            for _ in 0..passes {
                world.step();
            }
            let (shown, next) = world.pids_of("A");
            let new = next.or(shown).filter(|pid| Some(*pid) != old);
            world.end(new.expect("a restart"), rustix::process::Signal::KILL);
            world.settle_past_backoff(&what);
            world.all_show(names, &first, &what);
        }
    }
}

/// How the process that reads the changed files ends before its first frame.
#[derive(Clone, Copy, Debug)]
enum BadEnd {
    Killed,
    Exits,
    Refuses,
}

/// The files of the shown wallpaper changed and it is chosen again, everywhere
/// or on one monitor. What reads them ends before its first frame: the old
/// picture stays, for the neighbours too, nothing asks for `recover`, and
/// another choice tries again.
#[test]
fn changed_files_that_do_not_show_leave_the_picture() {
    for end in [BadEnd::Killed, BadEnd::Exits, BadEnd::Refuses] {
        for (names, chosen) in [
            (SHARES[0], SHARES[0]),
            (SHARES[1], SHARES[0]),
            (SHARES[1], SHARES[1]),
        ] {
            changed_files_do_not_show(end, names, chosen);
        }
    }
}

fn changed_files_do_not_show(end: BadEnd, names: &[&str], chosen: &[&str]) {
    let what = format!("{end:?}, {chosen:?} of {names:?}");
    let mut world = World::new();
    let [first, _] = world.good.clone();
    world.assign(&first, names).unwrap();
    world.settle(&what);
    let old = world.pids_of("A").0;
    let project = first.project.join("project.json");
    let mut document: Value = serde_json::from_slice(&std::fs::read(&project).unwrap()).unwrap();
    document["title"] = json!("another");
    std::fs::write(&project, serde_json::to_vec(&document).unwrap()).unwrap();

    world.assign(&first, chosen).unwrap();
    for _ in 0..200 {
        if world.pids_of("A").1.is_some() {
            break;
        }
        world.step();
    }
    let next = world.pids_of("A").1.expect("the files are read again");
    match end {
        BadEnd::Killed => world.end(next, rustix::process::Signal::KILL),
        BadEnd::Exits => world.end(next, rustix::process::Signal::TERM),
        BadEnd::Refuses => {
            let request = world.processes[&next].request;
            let why = Some("the wallpaper cannot be read");
            world.leave(next, request, names.len() > 1, why);
        }
    }
    world.settle_past_backoff(&what);
    world.all_show(names, &first, &what);
    for name in names {
        assert_eq!(
            world.pids_of(name).0,
            old,
            "{what}: {name}, the same process"
        );
        assert!(!world.server().launch_blocked(name), "{what}: {name}");
    }
    for name in chosen {
        let told = world.ends(name).pop();
        assert_eq!(told, Some(TransactionPhase::Failed), "{what}: {name}");
    }
    world.recover().unwrap();

    world.assign(&first, chosen).unwrap();
    world.settle_past_backoff(&what);
    world.all_show(names, &first, &what);
    for name in chosen {
        assert_ne!(
            world.pids_of(name).0,
            old,
            "{what}: {name}, the new files show"
        );
        assert_eq!(world.ends(name).pop(), Some(TransactionPhase::Committed));
    }
}

/// The Store cannot be written when the restart is due. It waits and comes
/// back, and asks for nothing.
#[test]
fn a_restart_waits_until_the_store_can_be_written() {
    use std::os::unix::fs::PermissionsExt;

    for names in SHARES {
        let what = format!("{names:?}");
        let mut world = World::new();
        let [first, _] = world.good.clone();
        world.assign(&first, names).unwrap();
        world.settle(&what);
        world.kill_shown("A");
        for _ in 0..40 {
            world.step();
        }
        let store = world.server().directory.clone();
        let mode = std::fs::metadata(&store).unwrap().permissions();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o500)).unwrap();
        world.settle_past_backoff(&what);
        std::fs::set_permissions(&store, mode).unwrap();
        let server = world.server();
        let wake = server.next_poll(Instant::now());
        assert!(wake.is_some(), "{what}: the write is tried again");
        for name in names {
            assert!(!server.launch_blocked(name), "{what}: {name}");
        }
        world.settle_past_backoff(&what);
        world.all_show(names, &first, &what);
    }
}

/// B waits for the pause after its own failure, and A only for B, to start one
/// process with it. A says so.
#[test]
fn an_output_that_waits_for_its_neighbour_says_what_for() {
    let mut world = World::new();
    let [first, _] = world.good.clone();
    world.assign(&first, &["A", "B"]).unwrap();
    world.settle("both show");
    world.stop(&["A", "B"]).unwrap();
    world.settle("both stopped");
    let server = world.server();
    server.enabled = ["A", "B"].map(String::from).into();
    for name in ["A", "B"] {
        server.state.shown_connection(name, true);
    }
    world.owe_merge(&first);
    let server = world.server();
    server.test_failed("B", Instant::now());
    let status = server.wire_status(&mut Default::default());
    for output in &status.outputs {
        assert_eq!(output.stage, WireStage::Failed, "{}", output.name);
        let restart = server.restart_status(&output.name).unwrap();
        assert_eq!(restart.state, RestartState::Waiting, "{}", output.name);
        assert!(restart.retry_delay_ms.is_some(), "{}", output.name);
        let reason = restart.reason.and_then(|reason| reason.message);
        let names_b = reason.is_some_and(|reason| reason.contains("waits for output B"));
        assert_eq!(names_b, output.name == "A", "{}", output.name);
    }
    let a = status.outputs.iter().find(|output| output.name == "A");
    assert_eq!(a.unwrap().transition, Some(Transition::Reconfiguring));
}

/// A's new wallpaper was refused. Then C takes the wallpaper of A, and the two
/// get one process: that is no new wallpaper of A, and the refusal stays told.
#[test]
fn a_refusal_stays_told_when_a_neighbour_joins() {
    let mut world = World::new();
    let [first, _] = world.good.clone();
    let broken = world.broken.clone();
    world.assign(&first, &["A"]).unwrap();
    world.settle("A shows");
    world.assign(&broken, &["A"]).unwrap();
    world.settle("refused");
    let told = |world: &mut World| {
        let status = world.server().wire_status(&mut Default::default());
        let mut outputs = status.outputs.into_iter();
        let a = outputs.find(|output| output.name == "A").unwrap();
        a.last_rejected.is_some()
    };
    assert!(told(&mut world));
    world.assign(&first, &["C"]).unwrap();
    world.settle("C joins");
    world.all_show(&["A", "C"], &first, "joined");
    assert!(told(&mut world), "A was not chosen anew");
    world.assign(&first, &["A"]).unwrap();
    world.settle("A is chosen again");
    world.assign(&world.good[1].clone(), &["A"]).unwrap();
    world.settle("another one");
    assert!(!told(&mut world));
}

/// A and B share a process, B is unplugged, and shared processes are switched
/// off. Each of the two gets a process of its own, one after the other's leave.
#[test]
fn sharing_ends_while_one_monitor_is_away() {
    use wlr_control::protocol::ManagerSettings;

    for returns in [false, true] {
        let mut world = World::new();
        let [first, _] = world.good.clone();
        world.assign(&first, &["A", "B"]).unwrap();
        world.settle("both show");
        world.unplug("B");
        for _ in 0..5 {
            world.step();
        }
        let manager = ManagerSettings {
            shared_processes: Some(false),
            ..ManagerSettings::default()
        };
        world.command(Request::SetSettings { manager }).unwrap();
        world.settle_past_backoff("sharing is off");
        world.all_show(&["A"], &first, "A alone");
        if returns {
            world.plug("B");
            world.server().state.shown_connection("B", true);
            world.settle_past_backoff("B is back");
            world.all_show(&["A", "B"], &first, "both alone");
            assert_ne!(world.pids_of("A").0, world.pids_of("B").0);
        }
    }
}

/// What a person does while a change is on its way.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
    Start,
    Recover,
    SameAgain,
    Another,
    FrameRate,
}

/// The second wallpaper is on its way in place of the first, at any step of it,
/// also when the first dies at that moment. No command is refused because of
/// that: it joins what is on its way or replaces it, and ends when the wallpaper
/// shows.
#[test]
fn a_command_during_a_change_is_accepted_and_ends_with_the_picture() {
    commands_during_a_change(SHARES[0]);
}

#[test]
fn a_command_during_a_change_of_a_shared_process_ends_with_the_picture() {
    commands_during_a_change(SHARES[1]);
}

fn commands_during_a_change(names: &[&str]) {
    use Meanwhile::{Another, FrameRate, Recover, SameAgain, Start};

    for dies in [false, true] {
        for command in [Start, Recover, SameAgain, Another, FrameRate] {
            for passes in 0..14 {
                command_during_a_change(names, dies, command, passes);
            }
        }
    }
}

fn command_during_a_change(names: &[&str], dies: bool, command: Meanwhile, passes: usize) {
    let what = format!("{command:?} on {names:?} after {passes} passes, the first dies: {dies}");
    let mut world = World::new();
    let [first, second] = world.good.clone();
    let third = world.fixture.scene_assignment("third");
    world.assign(&first, names).unwrap();
    world.settle(&what);
    let old = world.pids_of("A").0.expect("it shows");
    let before = world.launches;
    world.assign(&second, names).unwrap();
    for _ in 0..passes {
        world.step();
    }
    if dies && !world.processes[&old].ended {
        world.end(old, rustix::process::Signal::KILL);
    }
    let named = names.iter().map(|name| (*name).to_owned()).collect();
    let outputs = Some(OutputSet::new(named).unwrap());
    let accepted = match command {
        Meanwhile::Start => world.command(Request::Start { outputs }),
        Meanwhile::Recover => world.command(Request::Recover { outputs }),
        Meanwhile::SameAgain => world.assign(&second, names),
        Meanwhile::Another => world.assign(&third, names),
        Meanwhile::FrameRate => world.edit(names, |assignment| assignment.fps /= 2),
    };
    accepted.unwrap_or_else(|error| panic!("{what}: {error:#}"));
    world.settle_past_backoff(&what);
    let wanted = match command {
        Meanwhile::Another => &third,
        _ => &second,
    };
    world.all_show(names, wanted, &what);
    for name in names {
        let end = world.ends(name).pop();
        assert_eq!(end, Some(TransactionPhase::Committed), "{what}: {name}");
        assert!(world.server().rejections.owed(name).is_none(), "{what}");
    }
    if !dies && !matches!(command, Meanwhile::Another | Meanwhile::FrameRate) {
        assert_eq!(world.launches - before, 1, "{what}: it joins the change");
    }
}

/// A process of the service before this one may still show. Whoever asks for the
/// owed launches, none starts beside it; they start once it is gone.
#[test]
fn nothing_starts_beside_a_process_of_the_earlier_service() {
    use crate::manager_runtime::previous::Previous;

    for names in SHARES {
        let mut world = World::new();
        let [first, _] = world.good.clone();
        world.assign(&first, names).unwrap();
        world.settle("shown");
        world.kill_shown("A");
        let directory = world.fixture.root.clone();
        let waits = Previous::for_test(&directory, "test: it still runs");
        world.server().previous = Some(waits);
        let before = world.launches;
        world.settle_past_backoff("the earlier process runs");
        for name in names {
            assert!(world.server().launch_owed_for(name), "{names:?}: {name}");
        }
        world.server().launch_owed(false).unwrap();
        world.note_launches();
        assert_eq!(world.launches, before, "{names:?}");

        world.server().previous = None;
        world.settle_past_backoff("it is gone");
        world.all_show(names, &first, "it is gone");
    }
}
