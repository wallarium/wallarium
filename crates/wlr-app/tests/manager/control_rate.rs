//! The playback rate of a wallpaper in a change of the settings: one that a
//! project cannot play does nothing and is named, and it keeps no wallpaper away.

use super::properties::{refused, scene};
use super::tests::run_accepted;
use super::*;
use wlr_control::protocol::PlaybackRate;

fn rate(hundredths: u16) -> Option<PlaybackRate> {
    Some(PlaybackRate::from_hundredths(hundredths).expect("on the grid"))
}

/// An assignment of `output` to a fresh project of `kind`.
fn project(fixture: &Fixture, output: &str, kind: &str, file: &str) -> Assignment {
    let root = fixture.root.join(format!("{kind}-{output}"));
    fs::create_dir(&root).unwrap();
    fs::write(
        root.join("project.json"),
        serde_json::to_vec(&json!({"type":kind,"file":file})).unwrap(),
    )
    .unwrap();
    fs::write(root.join(file), b"").unwrap();
    Config::parse(
        &serde_json::to_vec(
            &json!({"version":11,"assignments":[{"output":output,"project":root}]}),
        )
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0)
}

/// The rate belongs to the wallpaper and may come before another file of it: it is
/// saved, and the reply names it as one that does nothing.
#[test]
fn a_rate_the_project_cannot_play_is_named_and_does_nothing() {
    let mut fixture = Fixture::new();
    let mut web = project(&fixture, "A", "web", "index.html");
    web.playback_rate = rate(150);
    let mut video = project(&fixture, "B", "video", "clip.mp4");
    video.playback_rate = rate(250);
    fixture.server.engine = fake_engine(&fixture.root);
    for assignment in [web, video] {
        let server = &mut fixture.server;
        let reply = run_accepted(server, changes::choose([&assignment])).unwrap();
        let ServerFrame::Result {
            reply: Reply::Changed { without_effect, .. },
            ..
        } = reply
        else {
            panic!("expected an accepted change, got {reply:?}");
        };
        let named: Vec<_> = without_effect.iter().map(|one| one.key.as_str()).collect();
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].ends_with(".speed"), "{named:?}");
        let shown = &server.desired[&assignment.output];
        assert_eq!(shown.project, assignment.project);
        assert_eq!(shown.playback_rate, None);
    }
}

/// Off the 0.01 grid: refused, never rounded.
#[test]
fn a_rate_off_the_grid_is_refused() {
    let mut fixture = Fixture::new();
    let video = project(&fixture, "B", "video", "clip.mp4");
    fixture.install(vec![video.clone()]);
    changes::follow(&mut fixture.server, &[]);
    let revision = fixture.server.revision;
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let mut raw = Raw::hello(&harness.socket);
    raw.send(&json!({"id":3,"request":{"type":"change","wallpapers":[
        {"wallpaper":video.project,"set":{"speed":1.005}}]}}));
    match raw.frame() {
        Some(ServerFrame::Error { id: Some(3), error }) => {
            assert_eq!(error.code, ErrorCode::ChangeRefused, "{error:?}");
        }
        other => panic!("{other:?}"),
    }
    let server = harness.finish();
    assert_eq!(server.revision, revision, "nothing was offered or saved");
    fixture.server = server;
}

#[test]
fn a_wallpaper_keeps_its_rate_while_a_page_is_shown() {
    let mut fixture = Fixture::new();
    let mut kept = scene(&fixture, "A");
    kept.playback_rate = rate(150);
    fixture.install(vec![kept.clone()]);
    fixture.server.engine = fake_engine(&fixture.root);
    let page = project(&fixture, "A", "web", "index.html");
    let server = &mut fixture.server;
    let show = |project: &Path| changes::set(&["A"], json!({"wallpaper": project}));
    run_accepted(server, show(&page.project)).expect("the page is accepted");
    assert_eq!(server.desired["A"].project, page.project);
    assert_eq!(server.desired["A"].playback_rate, None);
    run_accepted(server, show(&kept.project)).expect("the Scene is accepted");
    assert_eq!(server.desired["A"], kept, "with its rate");
}

/// A command for several outputs is one change (decision
/// `protocol/v2-without-groups`): one output that cannot show its wallpaper
/// refuses the whole command before offer, and nothing is saved for the others
/// either.
#[test]
fn one_output_that_cannot_show_its_wallpaper_refuses_the_whole_command() {
    let mut fixture = Fixture::new();
    // Without the workers of an installation there are videos, but no Scenes.
    fixture.server.installation = install::Installation::unconfigured();
    let a = project(&fixture, "A", "video", "clip.mp4");
    let b = scene(&fixture, "B");
    changes::follow(&mut fixture.server, &["A", "B"]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let error = refused(harness.client().request(changes::choose([&a, &b])));
    assert_eq!(error.code, ErrorCode::PreflightFailed, "{error:?}");
    let server = harness.finish();
    assert_eq!(server.revision, 0, "nothing was offered or saved");
    assert!(server.desired.is_empty(), "A is not saved alone");
    fixture.server = server;
}
