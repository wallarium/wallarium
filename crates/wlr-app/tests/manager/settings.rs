//! The settings file as the service follows it.

use super::*;
use wlr_config::OneMonitor;

#[path = "settings_fixture.rs"]
pub(in crate::manager_runtime) mod fixture;

const GOOD: &str = "[monitor.DP-1]\nwallpaper = \"none\" # mine\n";

struct Fixture {
    desk: Arc<Desk>,
    directory: PathBuf,
}

impl Fixture {
    /// Two monitors and the text [`GOOD`], without the thread of the file.
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("wlr-settings-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, GOOD).unwrap();
        let desk = Desk::new(&path, None, None).unwrap();
        desk.set_monitors(both(Some(true)));
        desk.take_text(Ok(GOOD.into()));
        Self { desk, directory }
    }

    /// `fps` for `outputs`, accepted at `revision` and awaited on them.
    fn accept(&self, fps: u32, outputs: &[&str], revision: u64) {
        let change = json!({"monitors": [{"outputs": outputs, "set": {"fps": fps}}]});
        let change = serde_json::from_value(change).unwrap();
        let prepared = self.desk.prepare(&change).ok().unwrap();
        let outputs = outputs.iter().map(|&output| output.to_owned());
        let outputs = outputs.collect();
        self.desk.adopted(prepared, revision, &outputs, &outputs);
    }

    fn text(&self) -> String {
        self.desk.state().text().unwrap()
    }

    /// What is on its way into the file.
    fn settled(&self) -> String {
        let state = self.desk.state();
        edited(state.settled.as_ref().unwrap(), &changes(state.shown()))
    }

    fn shown(&self, output: &str, revision: u64) {
        let phase = TransactionPhase::Committed;
        self.desk.ended(output, revision, phase, None, None);
    }

    fn failed(&self, output: &str, revision: u64, code: RejectedCode) {
        let phase = TransactionPhase::Failed;
        self.desk.ended(output, revision, phase, None, Some(code));
        // The service has gone back and has nothing on its way.
        self.desk.judge(|_| Stand {
            owed: None,
            wanted: None,
            progress: Progress::Shows,
        });
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn both(second: Option<bool>) -> Vec<(Monitor, Option<bool>)> {
    [("DP-1", Some(true)), ("DP-2", second)]
        .map(|(name, connected)| {
            let name = OneMonitor::parse(name).unwrap();
            (Monitor::new(name, None), connected)
        })
        .into()
}

/// Neither an editor that moves the file aside, nor a cut save, nor a text with a
/// mistake is a wish for the defaults.
#[test]
fn only_a_text_without_mistakes_replaces_the_acting_one() {
    let fixture = Fixture::new("mistakes");
    for text in [
        Err(ReadError::Missing),
        Ok(Vec::new()),
        Ok(b"[monitor.DP-1]\nfps = 0\n".to_vec()),
    ] {
        fixture.desk.take_text(text);
        assert_eq!(fixture.text(), GOOD);
    }
    let status = fixture.desk.status();
    let because = status.earlier_text.map(|earlier| earlier.because);
    assert_eq!(because, Some(EarlierTextCause::Mistakes));
    let problems = status.problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].line, 2);
}

/// Without a file the service starts with the defaults; one that cannot be read
/// says nothing, and a change is refused with the reason.
#[test]
fn an_unreadable_file_at_the_start_is_not_an_empty_one() {
    let fixture = Fixture::new("unreadable");
    let directory = fixture.directory.join("folder.toml");
    std::fs::create_dir(&directory).unwrap();
    let desk = Desk::new(&directory, None, None).unwrap();
    desk.read_file();
    assert_eq!(desk.state().text(), None);
    let refused = desk.prepare(&SettingsChange::default()).err().unwrap();
    assert_eq!(refused.code, ErrorCode::ConfigInvalid);

    std::fs::remove_dir(&directory).unwrap();
    desk.read_file();
    assert_eq!(desk.state().text().as_deref(), Some(""));
}

/// A broken or empty file at the start: the copy of the last good text acts, and
/// the status says so.
#[test]
fn the_copy_acts_when_the_file_gives_no_text_at_the_start() {
    let fixture = Fixture::new("copy");
    let copy = fixture.directory.join("last-good.toml");
    let path = fixture.directory.join("config.toml");
    let start = || Desk::new(&path, Some(copy.clone()), None).unwrap();
    let desk = start();
    desk.read_file();
    desk.copy(GOOD);
    assert_eq!(desk.status().earlier_text, None);
    // Long ago, so that it is not the time of this test.
    let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let kept = std::fs::File::options().write(true).open(&copy).unwrap();
    kept.set_modified(at).unwrap();
    let saved = Some(1_700_000_000);
    let check = |because| {
        let desk = start();
        desk.read_file();
        assert_eq!(desk.state().text().as_deref(), Some(GOOD), "{because:?}");
        let status = desk.status();
        let earlier = status.earlier_text.expect("the status says so");
        assert_eq!((earlier.because, earlier.saved_at), (because, saved));
        assert_eq!(earlier.reason, None);
        let mistakes = because == EarlierTextCause::Mistakes;
        assert_eq!(status.problems.len(), usize::from(mistakes));
        desk
    };
    std::fs::write(&path, "").unwrap();
    check(EarlierTextCause::Empty);
    std::fs::write(&path, "[monitor.DP-1]\nfps = 0\n").unwrap();
    check(EarlierTextCause::Mistakes);
    std::fs::remove_file(&path).unwrap();
    let desk = check(EarlierTextCause::Missing);

    // The file is good again: its own text acts.
    std::fs::write(&path, GOOD).unwrap();
    desk.read_file();
    assert_eq!(desk.status().earlier_text, None);
}

/// The person changes the same after the choice of a client: the later one counts,
/// also over a change that was shown and could not be written.
#[test]
fn a_later_edit_of_the_person_drops_a_change_of_the_same() {
    for waits in [true, false] {
        let fixture = Fixture::new(if waits { "later-waits" } else { "later-shown" });
        fixture.accept(25, &["DP-1"], 4);
        if !waits {
            fixture.shown("DP-1", 4);
        }
        fixture.desk.state().stale = false;
        let later = "[monitor.DP-1]\nwallpaper = \"none\"\nfps = 40\n";
        fixture.desk.take_text(Ok(later.into()));
        assert_eq!(fixture.text(), later);
        assert!(fixture.desk.state().stale);
    }
}

/// A change acts at once and is written when the last monitor has shown it.
#[test]
fn a_change_goes_into_the_file_as_a_whole_once_all_have_shown_it() {
    let fixture = Fixture::new("whole");
    fixture.accept(25, &["DP-1", "DP-2"], 4);
    assert!(fixture.text().contains("fps = 25"));
    assert_eq!(fixture.desk.status().state, ConfigState::Waiting {});
    // An older change of the monitor says nothing about this one.
    fixture.shown("DP-1", 3);
    fixture.shown("DP-2", 4);
    assert_eq!(fixture.settled(), GOOD);
    fixture.shown("DP-1", 4);
    assert!(fixture.settled().contains("fps = 25"));
    assert_eq!(fixture.desk.state().shown().len(), 1);
}

/// One monitor that does not show it undoes it on all, and what was accepted after
/// it stays.
#[test]
fn a_change_that_fails_on_one_monitor_is_undone_on_all() {
    let fixture = Fixture::new("undone");
    fixture.accept(25, &["DP-1", "DP-2"], 4);
    fixture.accept(26, &["DP-1"], 5);
    fixture.shown("DP-1", 4);
    fixture.desk.state().stale = false;
    fixture.failed("DP-2", 6, RejectedCode::ActivationFailed);
    let text = fixture.text();
    assert!(text.contains("fps = 26") && !text.contains("25"), "{text}");
    assert!(fixture.desk.state().stale, "the other monitor goes back");
    assert_eq!(fixture.settled(), GOOD);
}

/// Two quick changes: the second fails and is undone alone. The first is wanted again,
/// and is written only once it was seen.
#[test]
fn a_failed_change_leaves_the_one_before_it() {
    let fixture = Fixture::new("replaced");
    fixture.accept(25, &["DP-1"], 4);
    fixture.failed("DP-1", 4, RejectedCode::Superseded);
    assert_eq!(fixture.settled(), GOOD, "not shown, not written");
    fixture.accept(26, &["DP-1"], 5);
    fixture.failed("DP-1", 6, RejectedCode::ActivationFailed);
    assert!(fixture.text().contains("fps = 25"), "{}", fixture.text());
    assert_eq!(fixture.settled(), GOOD);
}

/// A stop, a monitor that is unplugged and the end of the session leave a choice
/// without a picture. It is no failure: the choice is kept.
#[test]
fn a_choice_that_cannot_be_shown_now_is_written() {
    let fixture = Fixture::new("stop");
    fixture.accept(25, &["DP-2"], 4);
    fixture.failed("DP-2", 4, RejectedCode::Superseded);
    fixture.desk.state().stale = false;
    fixture.desk.follow_taken_over(|_| Stand {
        owed: None,
        wanted: None,
        progress: Progress::Rests,
    });
    assert!(fixture.settled().contains("fps = 25"));

    let fixture = Fixture::new("recover");
    fixture.accept(25, &["DP-2"], 4);
    fixture.failed("DP-2", 4, RejectedCode::RecoveryRequired);
    assert!(fixture.settled().contains("fps = 25"));

    let fixture = Fixture::new("unplugged");
    fixture.accept(25, &["DP-2"], 4);
    fixture.desk.set_monitors(both(None));
    assert_eq!(fixture.settled(), GOOD, "nobody knows whether it is gone");
    fixture.desk.set_monitors(both(Some(false)));
    assert!(fixture.settled().contains("fps = 25"));

    let fixture = Fixture::new("session");
    fixture.accept(25, &["DP-2"], 4);
    fixture.desk.wait_no_more();
    assert!(fixture.settled().contains("fps = 25"));
}

/// What the person saves acts at once, under a change that still waits.
#[test]
fn the_person_saves_while_a_change_waits() {
    let fixture = Fixture::new("saves");
    fixture.accept(25, &["DP-2"], 4);
    let saved = format!("# new\n{GOOD}");
    fixture.desk.take_text(Ok(saved.clone().into()));
    assert!(fixture.text().starts_with("# new\n"));
    assert!(fixture.text().contains("fps = 25"));
    assert_eq!(fixture.settled(), saved);
}

/// A wallpaper the person writes while a change of another monitor is on its way stays
/// their choice.
#[test]
fn a_wallpaper_written_during_a_change_is_still_chosen() {
    let fixture = Fixture::new("hand");
    let change = json!({"monitors": [{"outputs": ["DP-2"], "set": {"fps": 50}}]});
    let change = serde_json::from_value(change).unwrap();
    let prepared = fixture.desk.prepare(&change).ok().unwrap();
    let text = "[monitor.DP-1]\nwallpaper = \"/w/other\"\n";
    fixture.desk.take_text(Ok(text.into()));
    let outputs = BTreeSet::from(["DP-2".to_owned()]);
    fixture.desk.adopted(prepared, 7, &outputs, &outputs);
    assert!(fixture.desk.state().by_hand.contains("DP-1"));
}

/// The loop has not taken yet what the file asks for (it waits for the processes of
/// the previous manager, say): a client is not told that another change is on its way.
#[test]
fn what_the_file_offers_does_not_hold_up_a_client() {
    let fixture = Fixture::new("offered");
    let desk = &fixture.desk;
    desk.offer_current(desk.turn().unwrap(), false);
    assert!(desk.state().offer.is_some());
    desk.state().stale = false;
    let since = Instant::now();
    let change = json!({"monitors": [{"outputs": ["DP-2"], "set": {"fps": 50}}]});
    let change = serde_json::from_value(change).unwrap();
    let prepared = desk.prepare(&change).ok().unwrap();
    assert!(since.elapsed() < TURN_WAIT);
    assert_eq!(prepared.resolved.monitors.len(), 2);
    assert!(desk.state().stale, "offered again if this one is refused");
}

/// A client reads the file in the moment between the write of the service and its note
/// of it: what it finds there is not the person's hand.
#[test]
fn a_write_seen_by_another_reader_is_the_services_own() {
    let fixture = Fixture::new("own");
    let desk = &fixture.desk;
    let change = json!({"monitors": [{"outputs": ["DP-1"], "set": {"wallpaper": "/w/one"}}]});
    let change = serde_json::from_value(change).unwrap();
    let prepared = desk.prepare(&change).ok().unwrap();
    desk.adopted(prepared, 4, &BTreeSet::new(), &BTreeSet::new());
    let written = fixture.settled();
    let number = desk.state().pending[0].number;
    desk.state().writing = BTreeSet::from([number]);
    desk.take_text(Ok(format!("# mine\n{written}").into()));
    let state = desk.state();
    assert!(state.pending.is_empty() && state.by_hand.is_empty());
    assert_eq!(
        state.settled.as_deref(),
        Some(&*format!("# mine\n{written}"))
    );
}
