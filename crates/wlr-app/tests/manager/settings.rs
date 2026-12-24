//! The settings file as the service follows it.

use super::*;
use wlr_config::OneMonitor;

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
        let desk = Desk::new(&path).unwrap();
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
        self.desk.adopted(prepared, revision, outputs.collect());
    }

    fn text(&self) -> String {
        self.desk.state().text().unwrap()
    }

    /// What is on its way into the file.
    fn settled(&self) -> String {
        self.desk.state().settled.clone().unwrap()
    }

    fn shown(&self, output: &str, revision: u64) {
        let phase = TransactionPhase::Committed;
        self.desk.ended(output, revision, phase, None);
    }

    fn failed(&self, output: &str, revision: u64, code: RejectedCode) {
        let phase = TransactionPhase::Failed;
        self.desk.ended(output, revision, phase, Some(code));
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
    let problems = fixture.desk.status().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].line, 2);
}

/// Without a file the service starts with the defaults; one that cannot be read
/// says nothing, and a change is refused with the reason.
#[test]
fn an_unreadable_file_at_the_start_is_not_an_empty_one() {
    let desk = Desk::new(Path::new("/nonexistent/config.toml")).unwrap();
    desk.take_text(Err(ReadError::NotAFile));
    assert_eq!(desk.state().text(), None);
    let refused = desk.prepare(&SettingsChange::default()).err().unwrap();
    assert_eq!(refused.code, ErrorCode::ConfigInvalid);

    desk.take_text(Err(ReadError::Missing));
    assert_eq!(desk.state().text().as_deref(), Some(""));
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
    assert!(!fixture.desk.state().unwritten.is_empty());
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

/// Two quick choices: the first was never seen, so a failure of the second leads
/// back to what the file says.
#[test]
fn a_choice_nobody_has_seen_goes_with_the_one_that_replaces_it() {
    let fixture = Fixture::new("replaced");
    fixture.accept(25, &["DP-1"], 4);
    fixture.failed("DP-1", 4, RejectedCode::Superseded);
    assert_eq!(fixture.settled(), GOOD, "not shown, not written");
    fixture.accept(26, &["DP-1"], 5);
    assert_eq!(fixture.desk.state().waiting.len(), 1);
    fixture.failed("DP-1", 6, RejectedCode::ActivationFailed);
    assert_eq!(fixture.text(), GOOD);
}

/// A stop, a monitor that is unplugged and the end of the session leave a choice
/// without a picture. It is no failure: the choice is kept.
#[test]
fn a_choice_that_cannot_be_shown_now_is_written() {
    let fixture = Fixture::new("stop");
    fixture.accept(25, &["DP-2"], 4);
    fixture.failed("DP-2", 4, RejectedCode::Superseded);
    fixture.desk.let_superseded_go();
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
