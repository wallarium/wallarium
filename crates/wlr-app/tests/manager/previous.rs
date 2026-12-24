//! Which processes a start waits for, and that the wait ends by itself.
use super::*;
use crate::manager_runtime::tests::Fixture;
use std::{
    io::{BufRead, BufReader, PipeWriter},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// A process that is not this one's child, with the command line of a display
/// process whose control socket is in `directory`. It ends with this value.
struct Display {
    pid: u32,
    lifeline: Option<PipeWriter>,
}

impl Display {
    fn of(directory: &Path) -> Self {
        let (input, lifeline) = std::io::pipe().unwrap();
        let mut parent = Command::new("sh")
            .args([
                "-c",
                r#"exec 3<&0; sh -c 'read -r line' manager worker --connect "$1" <&3 >/dev/null & echo $!"#,
                "sh",
            ])
            .arg(directory.join("w-0011.sock"))
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert!(parent.wait().unwrap().success());
        let display = Self {
            pid: line.trim().parse().unwrap(),
            lifeline: Some(lifeline),
        };
        // Until it has executed its program it shows the line of its parent.
        until("the process shows its command line", || {
            fs::read(format!("/proc/{}/cmdline", display.pid))
                .is_ok_and(|line| control_socket(&line).is_some())
        });
        display
    }

    fn end(&mut self) {
        self.lifeline = None;
        until("the process ended", || process(self.pid).unwrap().is_none());
    }
}

fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !holds() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn only_a_display_process_of_this_store_is_waited_for() {
    let fixture = Fixture::new();
    let directory = &fixture.server.directory;
    let foreign = fixture.root.join("foreign");
    fs::create_dir(&foreign).unwrap();
    let _other_service = Display::of(&foreign);
    assert!(Previous::find(directory, None).unwrap().is_none());

    let mut first = Display::of(directory);
    let mut previous = Previous::find(directory, None).unwrap().expect("it runs");
    assert!(
        previous.message().contains(&format!("{} (", first.pid)),
        "{}",
        previous.message()
    );
    assert!(!previous.ended().unwrap());

    // One that was not there at the first look is found by the last one.
    let mut second = Display::of(directory);
    first.end();
    assert!(!previous.ended().unwrap());
    assert!(previous.message().contains(&second.pid.to_string()));
    second.end();
    assert!(previous.ended().unwrap());
    assert!(Previous::find(directory, None).unwrap().is_none());
}

/// Processes that are not display processes hold the start too while they are
/// in the area of the service: what they keep is unknown.
#[test]
fn a_process_left_in_the_area_of_the_service_is_waited_for() {
    let fixture = Fixture::new();
    let elsewhere = fixture.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let mut helper = Display::of(&elsewhere);
    let area = fixture.root.join("area");
    fs::create_dir(&area).unwrap();
    let members = |pids: &[u32]| {
        let text: String = pids.iter().map(|pid| format!("{pid}\n")).collect();
        fs::write(area.join("cgroup.procs"), text).unwrap();
    };
    fs::write(area.join("cgroup.type"), "domain\n").unwrap();
    let scope = || cgroup::Group::fixture(File::open(&fixture.root).unwrap(), "area").unwrap();
    let own = std::process::id();
    let directory = &fixture.server.directory;

    members(&[own]);
    assert!(Previous::find(directory, Some(scope())).unwrap().is_none());
    members(&[own, helper.pid]);
    let mut previous = Previous::find(directory, Some(scope()))
        .unwrap()
        .expect("it runs");
    assert!(!previous.ended().unwrap());
    helper.end();
    members(&[own]);
    assert!(previous.ended().unwrap());
}

#[test]
fn a_living_process_of_the_previous_manager_holds_the_start_until_it_ends() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    // The previous manager was killed while it owned processes.
    fixture.server.persist(None, true).unwrap();
    let mut display = Display::of(&fixture.server.directory.clone());

    let mut next = crate::manager_runtime::tests::next_service(&mut fixture, true);
    assert_eq!(
        next.recovery_requirement("A")
            .map(|problem| problem.code.clone()),
        Some(ProblemCode::PreviousManagerUnconfirmed)
    );
    let status = next.status().unwrap();
    assert_eq!(status["unconfirmed_previous_owner"], true);
    assert!(
        status["waiting_for"]
            .as_str()
            .unwrap()
            .contains(&display.pid.to_string()),
        "{status}"
    );
    let stop = wlr_platform::StopToken::default();
    next.poll_previous(&stop).unwrap();
    assert!(!next.intent_restored, "nothing starts beside the old one");

    // A second one appears before the first has ended.
    let mut second = Display::of(&next.directory.clone());
    display.end();
    next.poll_previous(&stop).unwrap();
    let recovery = next.recovery_requirement("A").unwrap();
    assert!(
        recovery
            .message
            .as_ref()
            .unwrap()
            .contains(&second.pid.to_string()),
        "{recovery:?}"
    );
    second.end();
    next.poll_previous(&stop).unwrap();
    assert!(next.intent_restored);
    assert!(next.recovery_requirement("A").is_none());
    assert_eq!(next.status().unwrap()["waiting_for"], Value::Null);
}

/// Whatever the previous manager did or did not write, its processes are gone.
#[test]
fn an_unclean_store_without_living_processes_starts_at_once() {
    for attested in [true, false] {
        let mut fixture = Fixture::new();
        let assignment = fixture.scene_assignment("A");
        fixture.install(vec![assignment]);
        fixture.server.enabled.insert("A".into());
        fixture.server.persist(None, true).unwrap();
        let next = crate::manager_runtime::tests::next_service(&mut fixture, attested);
        assert!(next.previous.is_none(), "attested: {attested}");
        assert!(next.recovery_requirement("A").is_none());
        assert!(next.enabled.contains("A"));
    }
}

/// A manager that only waits owns nothing: the end of the session is a clean
/// stop, not a failure that systemd answers with another start.
#[test]
fn a_stop_while_waiting_is_clean() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    fixture.server.persist(None, true).unwrap();
    let _display = Display::of(&fixture.server.directory.clone());
    let mut next = crate::manager_runtime::tests::next_service(&mut fixture, true);
    assert!(next.previous.is_some());
    next.terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(next.enabled.contains("A"));
}
