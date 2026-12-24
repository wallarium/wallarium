use serde_json::json;

use super::*;

fn desktop(boot: &str, pid: u32) -> DesktopId {
    let saved = json!({"boot":boot,"server":{"pid":pid,"starttime":7}});
    serde_json::from_value(saved).expect("a session")
}

fn names<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
    names.map(str::to_owned).into()
}

/// One more service: it knows only what the last one has written.
fn read_again(guard: &DesktopGuard) -> DesktopGuard {
    let bytes = guard.encode().expect("encode");
    DesktopGuard::decode(serde_json::from_slice(&bytes).expect("JSON")).expect("decode")
}

/// A login on the desktop `pid` that starts what it may and ends within a minute.
fn login(guard: &mut DesktopGuard, pid: u32, end: DesktopEnd) {
    let desktop = desktop("a", pid);
    *guard = read_again(guard);
    guard.arrive(&desktop);
    if !guard.holds("A") {
        guard.launch(&desktop);
    }
    guard.ended(end);
}

#[test]
fn two_crashes_soon_after_the_launch_hold_the_wallpapers() {
    let mut guard = DesktopGuard::default();
    login(&mut guard, 1, DesktopEnd::Crashed);
    assert!(!guard.holds("A"));
    login(&mut guard, 2, DesktopEnd::Crashed);
    assert!(read_again(&guard).holds("A"));
    // Nothing is launched now, so nothing counts.
    login(&mut guard, 3, DesktopEnd::Crashed);
    assert_eq!(guard.score, LIMIT);
}

#[test]
fn a_frozen_machine_counts_as_a_crash() {
    let mut guard = DesktopGuard::default();
    for boot in ["a", "b"] {
        let desktop = desktop(boot, 1);
        guard = read_again(&guard);
        guard.arrive(&desktop);
        assert!(!guard.holds("A"));
        assert!(guard.launch(&desktop), "it is on the disk before the crash");
    }
    guard = read_again(&guard);
    assert!(guard.arrive(&desktop("c", 1)));
    assert!(guard.holds("A"));
}

#[test]
fn ordinary_logouts_never_hold_and_do_not_forgive_a_crash() {
    let mut guard = DesktopGuard::default();
    login(&mut guard, 1, DesktopEnd::Crashed);
    for pid in 2..20 {
        login(&mut guard, pid, DesktopEnd::Whole);
        assert!(!guard.holds("A"));
    }
    login(&mut guard, 20, DesktopEnd::Crashed);
    assert!(guard.holds("A"));
}

#[test]
fn three_unexplained_ends_in_a_row_still_launch() {
    let mut guard = DesktopGuard::default();
    for pid in 1..=3 {
        login(&mut guard, pid, DesktopEnd::Unknown);
        assert!(!guard.holds("A"));
    }
    login(&mut guard, 4, DesktopEnd::Unknown);
    assert!(guard.holds("A"));
}

#[test]
fn a_service_that_crashes_on_a_living_desktop_continues_its_trial() {
    let desktop = desktop("a", 1);
    let mut guard = DesktopGuard::default();
    guard.launch(&desktop);
    for _ in 0..2 {
        guard = read_again(&guard);
        assert!(!guard.arrive(&desktop));
        assert!(!guard.launch(&desktop));
    }
    assert_eq!(guard.score, 0);
    guard.ended(DesktopEnd::Crashed);
    assert_eq!(guard.score, CRASHED);
}

#[test]
fn an_end_the_service_did_not_see_is_unexplained_within_one_boot() {
    let mut guard = DesktopGuard::default();
    guard.launch(&desktop("a", 1));
    assert!(guard.arrive(&desktop("a", 2)));
    assert_eq!(guard.score, UNEXPLAINED);
    // One that is not known is never the same.
    let unknown: DesktopId = serde_json::from_value(json!({"boot":"a"})).expect("a session");
    guard.launch(&unknown);
    assert!(guard.arrive(&unknown));
    assert_eq!(guard.score, 2 * UNEXPLAINED);
}

#[test]
fn a_minute_forgives_everything_but_what_is_held() {
    let mut guard = DesktopGuard::default();
    login(&mut guard, 1, DesktopEnd::Crashed);
    guard.launch(&desktop("a", 2));
    assert!(guard.lasted(&names([]), &names(["A"])));
    assert_eq!(
        guard.encode().unwrap(),
        DesktopGuard::default().encode().unwrap()
    );
    assert!(!guard.ended(DesktopEnd::Crashed), "hours later");
    assert_eq!(guard.score, 0);
}

#[test]
fn a_late_change_opens_a_trial_of_its_own() {
    let mut guard = DesktopGuard::default();
    guard.launch(&desktop("a", 1));
    guard.lasted(&names([]), &names(["A"]));
    assert!(guard.launch(&desktop("a", 1)));
    assert!(guard.ended(DesktopEnd::Crashed));
    assert_eq!(guard.score, CRASHED);
    assert!(!guard.ended(DesktopEnd::Whole), "nothing to write");
}

#[test]
fn a_minute_is_written_only_when_it_changes_something() {
    let mut guard = DesktopGuard::default();
    assert!(!guard.lasted(&names(["A"]), &names(["A"])));
    let mut guard = held();
    guard.score = 0;
    assert!(guard.lasted(&names(["A"]), &names(["A", "B"])));
    assert!(!guard.lasted(&names(["A"]), &names(["A", "B"])));
}

fn held() -> DesktopGuard {
    DesktopGuard {
        trial: None,
        score: LIMIT,
        held: Some(BTreeSet::new()),
    }
}

#[test]
fn a_monitor_is_let_go_by_a_minute_and_not_by_the_command() {
    let mut guard = held();
    guard.launch(&desktop("a", 1));
    assert!(guard.holds("A"), "the command alone lets nothing go");
    guard.lasted(&names(["A"]), &names(["A", "B"]));
    guard = read_again(&guard);
    assert!(!guard.holds("A"));
    assert!(guard.holds("B") && guard.holds("new"));
    guard.launch(&desktop("a", 1));
    guard.lasted(&names(["A", "B"]), &names(["A", "B"]));
    assert_eq!(
        guard.encode().unwrap(),
        DesktopGuard::default().encode().unwrap()
    );
}

#[test]
fn another_wallpaper_that_crashes_too_leaves_everything_held() {
    let mut guard = held();
    guard.launch(&desktop("a", 1));
    guard.ended(DesktopEnd::Crashed);
    assert!(read_again(&guard).holds("A"));
}

#[test]
fn two_crashes_after_one_monitor_was_let_go_hold_it_again() {
    let mut guard = held();
    guard.launch(&desktop("a", 1));
    guard.lasted(&names(["A"]), &names(["A", "B"]));
    login(&mut guard, 2, DesktopEnd::Crashed);
    assert!(!guard.holds("A"), "B may have been the cause");
    login(&mut guard, 3, DesktopEnd::Crashed);
    assert!(guard.holds("A"));
}

#[test]
fn a_malformed_document_is_an_error_and_the_score_does_not_wrap() {
    for document in [
        json!({"version":1}),
        json!({"version":1,"score":300}),
        json!({"version":1,"score":0,"held_except":["\u{7}"]}),
        json!({"version":1,"score":0,"extra":1}),
    ] {
        assert!(DesktopGuard::decode(document).is_err());
    }
    let mut guard = held();
    guard.score = u8::MAX;
    guard.ended(DesktopEnd::Crashed);
    assert_eq!(guard.score, u8::MAX);
}

/// The guard in a service whose processes are only registered. With real
/// plans and refusals: `held_desktop` in `storm_stories.rs`.
#[cfg(target_os = "linux")]
mod in_the_service {
    use super::super::super::{memory, tests::Fixture};
    use super::*;

    /// A monitor with a wallpaper, turned on, on a desktop with `guard`.
    fn service(guard: DesktopGuard) -> Fixture {
        let mut fixture = Fixture::new();
        let assignment = fixture.scene_assignment("A");
        fixture.install(vec![assignment]);
        let server = &mut fixture.server;
        server.enabled = names(["A"]);
        server.memory = Some(memory::Memory::open(&fixture.root.join("memory")).unwrap());
        let (keeper, _) = DesktopKeeper::new(guard, DesktopId::for_test(9), Instant::now());
        server.desktop_keeper = Some(keeper);
        fixture
    }

    fn keeper(fixture: &mut Fixture) -> &mut DesktopKeeper {
        fixture.server.desktop_keeper.as_mut().unwrap()
    }

    fn saved(fixture: &mut Fixture) -> DesktopGuard {
        let memory = fixture.server.memory.take().unwrap();
        memory.close(
            Instant::now() + Duration::from_secs(10),
            &wlr_platform::StopToken::default(),
        );
        memory::Memory::open(&fixture.root.join("memory"))
            .unwrap()
            .take_desktop()
    }

    /// The first buffer can be the one that brings the display server down:
    /// nobody confirms a picture then.
    #[test]
    fn a_crash_before_the_first_picture_counts() {
        let started = || {
            let mut fixture = service(DesktopGuard::default());
            fixture.server.desktop_is_tried();
            assert!(matches!(keeper(&mut fixture).trial, Trial::Launched(_)));
            fixture
        };
        let mut fixture = started();
        assert!(keeper(&mut fixture).judge(|| DesktopEnd::Crashed));
        assert_eq!(keeper(&mut fixture).guard.score, CRASHED);

        // The display server is there again before the loop has seen a picture.
        let mut fixture = started();
        keeper(&mut fixture).lost = true;
        fixture.server.observe_the_desktop(Instant::now());
        assert_eq!(saved(&mut fixture).score, CRASHED);

        let mut fixture = started();
        assert!(keeper(&mut fixture).judge(|| DesktopEnd::Whole));
        assert_eq!(saved(&mut fixture).score, 0);
    }

    #[test]
    fn an_unexplained_end_without_a_picture_says_nothing() {
        let mut fixture = service(DesktopGuard::default());
        fixture.server.desktop_is_tried();
        fixture.server.judge_the_desktop(None, Instant::now());
        let guard = saved(&mut fixture);
        assert!(guard.trial.is_none() && guard.score == 0);

        // Nor does the trial wait for a picture for ever, or forgive without one.
        let mut fixture = service(DesktopGuard {
            score: CRASHED,
            ..DesktopGuard::default()
        });
        fixture.server.desktop_is_tried();
        let end = keeper(&mut fixture).deadline().expect("a limit");
        fixture
            .server
            .observe_the_desktop(end - Duration::from_millis(1));
        assert_ne!(keeper(&mut fixture).trial, Trial::Over);
        fixture.server.observe_the_desktop(end);
        assert_eq!(keeper(&mut fixture).trial, Trial::Over);
        let guard = saved(&mut fixture);
        assert!(guard.trial.is_none() && guard.score == CRASHED);
    }

    #[test]
    fn an_end_with_a_picture_is_judged_and_saved() {
        let mut fixture = service(DesktopGuard::default());
        fixture.server.desktop_is_tried();
        keeper(&mut fixture).trial = Trial::Shows(Instant::now());
        fixture.server.judge_the_desktop(None, Instant::now());
        assert_eq!(saved(&mut fixture).score, UNEXPLAINED, "nothing answered");

        // The service was started again within the minute: the one before may
        // have shown something.
        let mut guard = DesktopGuard::default();
        guard.launch(&DesktopId::for_test(9));
        let mut fixture = service(guard);
        fixture.server.judge_the_desktop(None, Instant::now());
        assert_eq!(saved(&mut fixture).score, UNEXPLAINED);
    }

    #[test]
    fn a_launch_within_the_minute_does_not_prolong_it() {
        let mut fixture = service(DesktopGuard::default());
        let shows = Trial::Shows(Instant::now());
        fixture.server.desktop_is_tried();
        keeper(&mut fixture).trial = shows;
        fixture.server.desktop_is_tried();
        assert_eq!(keeper(&mut fixture).trial, shows);
        // What is held is let go by a minute of its own.
        keeper(&mut fixture).guard = held();
        fixture.server.desktop_is_tried();
        assert!(matches!(keeper(&mut fixture).trial, Trial::Launched(_)));
    }

    /// The wrapper of KWin starts a crashed one again, and the service lives on.
    #[test]
    fn a_display_server_that_came_back_had_crashed() {
        let mut fixture = service(DesktopGuard::default());
        for score in [CRASHED, 2 * CRASHED] {
            assert!(fixture.server.held_by_the_desktop("A").is_none());
            fixture.server.ask_the_keeper(vec!["A".into()]);
            fixture.server.desktop_is_tried();
            keeper(&mut fixture).trial = Trial::Shows(Instant::now());
            keeper(&mut fixture).lost = true;
            fixture.server.observe_the_desktop(Instant::now());
            assert_eq!(keeper(&mut fixture).guard.score, score);
        }
        assert!(
            fixture.server.held_by_the_desktop("A").is_some(),
            "what was asked for before the crash may be the cause"
        );
        assert!(saved(&mut fixture).holds("A"));
    }

    #[test]
    fn a_damaged_record_starts_the_wallpapers() {
        let root = tempfile::Builder::new()
            .prefix("wlr-desk-")
            .tempdir_in(crate::memory_dir::root())
            .unwrap();
        let directory = root.path().join("memory");
        drop(memory::Memory::open(&directory).unwrap());
        let path = directory.join(crate::config::DESKTOP_FILE);
        for bytes in ["", "{", r#"{"version":1,"score":"x"}"#, r#"{"version":7}"#] {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let mut memory = memory::Memory::open(&directory).unwrap();
            assert!(!memory.take_desktop().holds("A"), "{bytes:?}");
        }
    }
}
