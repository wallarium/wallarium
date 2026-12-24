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

/// The kernel refuses to list this one's processes, now and later.
pub(in crate::manager_runtime) fn unreadable_area() -> cgroup::Group {
    let root = tempfile::Builder::new()
        .prefix("wlr-area-")
        .tempdir_in(crate::memory_dir::root())
        .unwrap();
    area_in(root.path(), "threaded")
}

fn area_in(root: &Path, kind: &str) -> cgroup::Group {
    let area = root.join("area");
    fs::create_dir_all(&area).unwrap();
    fs::write(area.join("cgroup.type"), format!("{kind}\n")).unwrap();
    fs::write(area.join("cgroup.procs"), "").unwrap();
    cgroup::Group::fixture(File::open(root).unwrap(), "area").unwrap()
}

fn gone(previous: &mut Previous) -> bool {
    previous.check(Instant::now()) == Known::Gone { proven: true }
}

fn next_service(fixture: &mut Fixture) -> Server {
    crate::manager_runtime::tests::next_service(fixture, None)
}

#[test]
fn only_a_display_process_of_this_store_is_waited_for() {
    let fixture = Fixture::new();
    let directory = &fixture.server.directory;
    let foreign = fixture.root.join("foreign");
    fs::create_dir(&foreign).unwrap();
    let _other_service = Display::of(&foreign);
    assert!(gone(&mut Previous::new(directory, None)));

    let mut first = Display::of(directory);
    let mut previous = Previous::new(directory, None);
    assert!(!gone(&mut previous));
    assert!(
        previous.message().contains(&format!("{} (", first.pid)),
        "{}",
        previous.message()
    );

    // One that was not there at the first look is found by the last one.
    let mut second = Display::of(directory);
    first.end();
    assert!(!gone(&mut previous));
    assert!(previous.message().contains(&second.pid.to_string()));
    second.end();
    assert!(gone(&mut previous));
}

/// Processes that are not display processes hold the start too while they are
/// in the area of the service: what they keep is unknown.
#[test]
fn a_process_left_in_the_area_of_the_service_is_waited_for() {
    let fixture = Fixture::new();
    let elsewhere = fixture.root.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let mut helper = Display::of(&elsewhere);
    let scope = || area_in(&fixture.root, "domain");
    let members = |text: String| {
        fs::write(fixture.root.join("area/cgroup.procs"), text).unwrap();
    };
    let own = std::process::id();
    let directory = &fixture.server.directory;

    let mut previous = Previous::new(directory, Some(scope()));
    members(format!("{own}\n"));
    assert!(gone(&mut previous));
    // However long the list is: one of them lives.
    let mut previous = Previous::new(directory, Some(scope()));
    members(format!("{own}\n").repeat(2000) + &format!("{}\n", helper.pid));
    assert!(!gone(&mut previous));
    assert!(previous.message().contains(&helper.pid.to_string()));
    helper.end();
    members(format!("{own}\n"));
    assert!(gone(&mut previous));
}

/// Not to know is not to know that nobody is there: the search is repeated.
#[test]
fn a_failed_search_holds_the_start_and_is_repeated() {
    let fixture = Fixture::new();
    let directory = &fixture.server.directory;
    let start = Instant::now();
    let mut previous = Previous::new(directory, Some(area_in(&fixture.root, "threaded")));
    assert_eq!(previous.check(start), Known::Waits);
    assert!(
        previous.message().contains("failed and is repeated"),
        "{}",
        previous.message()
    );
    // The area can be read again.
    let again = previous.deadline().expect("a search is due");
    fs::write(fixture.root.join("area/cgroup.type"), "domain\n").unwrap();
    assert_eq!(previous.check(again), Known::Gone { proven: true });

    // An area nobody can ever read does not hold the start for good, and
    // proves nothing. A display process that is known does hold it.
    let mut display = Display::of(directory);
    let mut previous = Previous::new(directory, Some(area_in(&fixture.root, "threaded")));
    let late = start + UNREADABLE_AREA * 2;
    assert_eq!(previous.check(start), Known::Waits);
    assert_eq!(previous.check(late), Known::Waits);
    display.end();
    assert_eq!(previous.check(late), Known::Waits, "the limit starts now");
    assert_eq!(
        previous.check(late + UNREADABLE_AREA),
        Known::Gone { proven: false }
    );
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

    let mut next = next_service(&mut fixture);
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
    next.poll_previous(&stop);
    assert!(next.previous.is_some(), "nothing starts beside the old one");

    // A second one appears before the first has ended.
    let mut second = Display::of(&next.directory.clone());
    display.end();
    next.poll_previous(&stop);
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
    next.poll_previous(&stop);
    assert!(next.previous.is_none());
    assert!(next.recovery_requirement("A").is_none());
    assert_eq!(next.status().unwrap()["waiting_for"], Value::Null);
}

/// Whatever the previous manager did or did not write, its processes are gone.
#[test]
fn an_unclean_store_without_living_processes_starts_at_once() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    fixture.server.persist(None, true).unwrap();
    let next = next_service(&mut fixture);
    assert!(next.previous.is_none());
    assert!(next.recovery_requirement("A").is_none());
    assert!(next.enabled.contains("A"));
}

/// The user turns a wallpaper off while the service waits: it stays off when
/// the wait is over.
#[test]
fn a_stop_and_a_pause_are_taken_while_waiting() {
    let mut fixture = Fixture::new();
    let assignments = vec![fixture.scene_assignment("A"), fixture.scene_assignment("B")];
    fixture.install(assignments);
    fixture.server.enabled = ["A", "B"].map(String::from).into();
    fixture.server.persist(None, true).unwrap();
    let mut display = Display::of(&fixture.server.directory.clone());
    let mut next = next_service(&mut fixture);
    let stop = wlr_platform::StopToken::default();
    let only = |name: &str| Some(BTreeSet::from([name.to_owned()]));
    let ask = |next: &mut Server, command| {
        next.request_with(&mut control::ControlConn::internal(), command, &stop)
    };
    ask(&mut next, ManagerCommand::Start { outputs: only("A") }).unwrap_err();
    ask(&mut next, ManagerCommand::Pause { outputs: only("B") }).unwrap();
    ask(&mut next, ManagerCommand::Stop { outputs: only("A") }).unwrap();
    ask(&mut next, ManagerCommand::Stop { outputs: only("B") }).unwrap();
    assert!(next.previous.is_some() && next.enabled.is_empty());
    assert!(next.owns_nothing());

    display.end();
    next.poll_previous(&stop);
    assert!(next.previous.is_none() && next.enabled.is_empty());
    assert!(next.owns_nothing(), "nothing appears by itself");
}

/// The wait does not touch what the Store says about the outputs.
#[test]
fn a_stop_while_waiting_keeps_the_saved_doubts() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    fixture.server.previous_doubts.insert(
        "A".into(),
        doubt::Doubt::new(ProblemCode::CleanupUnconfirmed, "before").needed_by("A"),
    );
    fixture.server.persist(None, true).unwrap();
    let _display = Display::of(&fixture.server.directory.clone());
    let mut next = next_service(&mut fixture);
    assert_eq!(
        next.recovery_requirement("A").unwrap().code,
        ProblemCode::PreviousManagerUnconfirmed
    );
    next.persist(None, true).unwrap();
    let saved: Value = serde_json::from_slice(&next.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["failures"]["A"]["cleanup_unconfirmed"]["code"],
        "cleanup-unconfirmed"
    );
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
    let mut next = next_service(&mut fixture);
    assert!(next.previous.is_some());
    assert!(next.quiesce_state().is_ok());
    next.terminate(None, &wlr_platform::StopToken::default())
        .unwrap();
    assert!(next.enabled.contains("A"));
}

/// Whoever asks for the owed launches: an output that owes a change its end is
/// not started beside the old process.
#[test]
fn an_owed_launch_waits_for_the_previous_manager() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    fixture.server.persist(None, true).unwrap();
    let _display = Display::of(&fixture.server.directory.clone());
    let mut next = next_service(&mut fixture);
    next.owe_transactions(&BTreeSet::from(["A".to_owned()]));
    assert!(!next.launches().is_empty(), "the launch is owed");
    next.launch_owed(false).unwrap();
    assert!(next.rejections.owes("A") && next.owns_nothing());
}

/// The same with the settings file: the stop counts more than the wallpapers the file
/// names, when the wait is over and in the next session.
#[test]
fn a_stop_while_waiting_counts_beside_the_settings() {
    use crate::manager_runtime::settings::Desk;

    let mut fixture = Fixture::new();
    let assignments = vec![fixture.scene_assignment("A"), fixture.scene_assignment("B")];
    let wallpaper = assignments[0].project.clone();
    fixture.install(assignments);
    fixture.server.enabled = ["A", "B"].map(String::from).into();
    fixture.server.persist(None, true).unwrap();
    let mut display = Display::of(&fixture.server.directory.clone());
    let file = fixture.root.join("config.toml");
    let text = format!("[monitor.any]\nwallpaper = {wallpaper:?}\n");
    fs::write(&file, text).unwrap();
    let saved = fixture.root.join("memory");
    let mut next = next_service(&mut fixture);
    next.memory = Some(memory::Memory::open(&saved).unwrap());
    next.load_output_registry().unwrap();
    next.follow_settings(Desk::new(&file, None, None).unwrap())
        .unwrap();
    let stop = wlr_platform::StopToken::default();
    next.poll_settings(&stop).unwrap();
    let command = ManagerCommand::Stop {
        outputs: Some(BTreeSet::from(["A".to_owned()])),
    };
    next.request_with(&mut control::ControlConn::internal(), command, &stop)
        .unwrap();
    assert!(next.previous.is_some() && next.owns_nothing());

    display.end();
    next.poll_previous(&stop);
    assert!(next.previous.is_none());
    assert!(!next.enabled.contains("A") && next.enabled.contains("B"));
    assert!(next.seen_outputs.stopped.contains("A"));
    drop(next);
    let bytes = fs::read(saved.join("outputs.json")).unwrap();
    let registry: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(registry["stopped"], json!({"outputs": ["A"]}));
}

/// A client that changes the settings meanwhile is told at once what the service
/// waits for, and nothing of the change stays. Later the same change is taken.
#[test]
fn a_change_while_waiting_is_refused_with_the_reason() {
    use crate::manager_runtime::settings::Desk;

    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    let wallpaper = assignment.project.clone();
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    fixture.server.persist(None, true).unwrap();
    let mut display = Display::of(&fixture.server.directory.clone());
    let file = fixture.root.join("config.toml");
    // The file asks for something new, so its own offer waits as well.
    let text = format!("[monitor.A]\nwallpaper = {wallpaper:?}\nfps = 44\n");
    fs::write(&file, &text).unwrap();
    let mut next = next_service(&mut fixture);
    next.installation = install::Installation::fixture(&fixture.root);
    let monitor = json!({"name":"A","scale":1.0,"transform":"normal"});
    let monitor = serde_json::from_value(monitor).unwrap();
    next.seen_outputs.observe(&[monitor], true);
    let desk = Desk::new(&file, None, None).unwrap();
    next.follow_settings(std::sync::Arc::clone(&desk)).unwrap();
    let stop = wlr_platform::StopToken::default();
    next.begin_with_settings(&stop).unwrap();

    let change = json!({"monitors": [{"outputs": ["A"], "set": {"fps": 50}}]});
    let change = serde_json::from_value(change).unwrap();
    let ask = |next: &mut Server| {
        let prepared = desk.prepare(&change).map_err(|error| {
            control::Refusal::new(error.code, format!("before the loop: {}", error.message))
        })?;
        next.adopt(&mut control::ControlConn::internal(), prepared, &stop)
    };
    let asked = Instant::now();
    let error = ask(&mut next).unwrap_err();
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}: {error:#}",
        asked.elapsed()
    );
    assert_eq!(
        control::error_code(&error, false),
        ErrorCode::RecoveryRequired,
        "{error:#}"
    );
    let message = format!("{error:#}");
    let waits_for = next.previous.as_ref().unwrap().message();
    assert!(message.contains(waits_for), "{message}");
    assert!(message.contains("try again"), "{message}");
    assert_eq!(fs::read_to_string(&file).unwrap(), text);

    display.end();
    next.poll_previous(&stop);
    assert!(next.previous.is_none());
    ask(&mut next).unwrap();
    assert_eq!(next.desired["A"].fps, 50);
}

/// An old process ends like the manager's own: by itself, or by force after as
/// long. Its age proves whose it is.
#[test]
fn a_hung_process_of_the_previous_manager_is_killed_after_its_time() {
    let fixture = Fixture::new();
    let directory = &fixture.server.directory;
    let mut display = Display::of(directory);
    let start = Instant::now();
    let mut previous = Previous::new(directory, None);
    assert_eq!(previous.check(start), Known::Waits);
    let force = start + LEAVE;
    let runs = |display: &Display| process(display.pid).unwrap().is_some();

    // This test runs longer than the process: nothing proves that it is an old one.
    assert!(!previous.running[0].left_behind && previous.deadline().is_none());
    previous.check(force);
    assert!(runs(&display) && !previous.running[0].killed);

    previous.running[0].left_behind = true;
    assert_eq!(previous.deadline(), Some(force), "its time is limited");
    assert!(previous.message().contains(&display.pid.to_string()));
    previous.check(force - Duration::from_millis(1));
    assert!(runs(&display) && !previous.running[0].killed);
    previous.check(force);
    assert!(previous.running[0].killed && previous.deadline().is_none());
    until("the kill ends it", || !runs(&display));
    assert_eq!(previous.check(force), Known::Gone { proven: true });
    display.lifeline = None;
}
