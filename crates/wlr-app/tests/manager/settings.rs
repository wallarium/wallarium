//! The settings file as the service follows it.

use super::*;

fn desk() -> Arc<Desk> {
    Desk::new(Path::new("/nonexistent/config.toml")).unwrap()
}

/// Neither an editor that moves the file aside, nor a cut save, nor a text with a
/// mistake is a wish for the defaults.
#[test]
fn only_a_text_without_mistakes_replaces_the_acting_one() {
    let desk = desk();
    let good = "[monitor.DP-1]\nwallpaper = \"none\"\n";
    desk.take_text(Ok(good.into()));
    for text in [
        Err(ReadError::Missing),
        Ok(Vec::new()),
        Ok(b"[monitor.DP-1]\nfps = 0\n".to_vec()),
    ] {
        desk.take_text(text);
        assert_eq!(desk.state().text.as_deref(), Some(good));
    }
    let problems = desk.status().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].line, 2);
}

/// Without a file the service starts with the defaults; one that cannot be read
/// says nothing, and a change is refused with the reason.
#[test]
fn an_unreadable_file_at_the_start_is_not_an_empty_one() {
    let desk = desk();
    desk.take_text(Err(ReadError::NotAFile));
    assert_eq!(desk.state().text, None);
    let refused = desk.prepare(&SettingsChange::default()).err().unwrap();
    assert_eq!(refused.code, ErrorCode::ConfigInvalid);

    desk.take_text(Err(ReadError::Missing));
    assert_eq!(desk.state().text.as_deref(), Some(""));
}
