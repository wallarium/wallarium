//! Playback rate refusals over the real socket (decision `protocol/playback-rate-refused-before-offer`): a rate
//! a project cannot play is `invalid-request` with the inspect code in the
//! message, before offer, for one output and for any output of a command, and
//! also when only the project changed and the rate was kept.

use super::properties::{refused, scene};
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

#[test]
fn a_rate_the_project_cannot_play_is_refused_before_offer() {
    let mut fixture = Fixture::new();
    let mut web = project(&fixture, "A", "web", "index.html");
    web.playback_rate = rate(150);
    let mut video = project(&fixture, "B", "video", "clip.mp4");
    video.playback_rate = rate(250);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    for (assignment, code) in [(&web, "web-unsupported"), (&video, "out-of-range")] {
        let error = refused(client.request(Request::set_assignment(wire(assignment)).unwrap()));
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
        assert!(error.message.contains(code), "{code}: {error:?}");
    }
    // Off the 0.01 grid: refused by the request shape, never rounded.
    let mut raw = Raw::hello(&harness.socket);
    let mut off_grid = serde_json::to_value(wire(&video)).unwrap();
    off_grid["playback_rate"] = json!(1.005);
    raw.send(&json!({"id":3,"request":{"type":"set-assignment","assignment":off_grid}}));
    match raw.frame() {
        Some(ServerFrame::Error { id, error }) => {
            assert!(id.is_none_or(|id| id == 3));
            assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
        }
        other => panic!("{other:?}"),
    }
    let server = harness.finish();
    assert_eq!(server.revision, 0, "nothing was offered or saved");
    fixture.server = server;
}

#[test]
fn switching_to_a_web_project_keeps_the_rate_and_is_refused_not_reset() {
    let mut fixture = Fixture::new();
    let mut kept = scene(&fixture, "A");
    kept.playback_rate = rate(150);
    fixture.install(vec![kept.clone()]);
    let mut switched = project(&fixture, "A", "web", "index.html");
    switched.playback_rate = kept.playback_rate;
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let error = refused(
        harness
            .client()
            .request(Request::set_assignment(wire(&switched)).unwrap()),
    );
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    assert!(error.message.contains("web-unsupported"), "{error:?}");
    let server = harness.finish();
    assert_eq!(
        server.desired.get("A"),
        Some(&kept),
        "the saved Scene and its rate stay"
    );
    fixture.server = server;
}

/// A command for several outputs is one change (decision
/// `protocol/v2-without-groups`): one output whose project cannot play the
/// rate refuses the whole command before offer, named by its output, and
/// nothing is saved for the others either. This replaces the refusal of a
/// group with such a member: which outputs share a process is the manager's
/// plan, not the client's.
#[test]
fn one_output_that_cannot_play_the_rate_refuses_the_whole_command() {
    use wlr_control::protocol::{DesiredConfig, OutputAssignments};
    let mut fixture = Fixture::new();
    let mut a = scene(&fixture, "A");
    a.playback_rate = rate(150);
    let mut b = project(&fixture, "B", "web", "index.html");
    b.playback_rate = rate(150);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let error = refused(client.request(Request::SetAssignment {
        assignments: OutputAssignments::new(vec![wire(&a), wire(&b)]).unwrap(),
        wallpapers: Default::default(),
        expected_assignment: None,
    }));
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    assert!(error.message.contains("web-unsupported"), "{error:?}");
    assert!(error.message.contains("output B"), "{error:?}");
    let error = refused(client.request(Request::Apply {
        config: DesiredConfig {
            assignments: vec![wire(&a), wire(&b)],
            wallpapers: Default::default(),
            manager: None,
        },
        outputs: None,
    }));
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
    assert!(error.message.contains("output B"), "{error:?}");
    let server = harness.finish();
    assert_eq!(server.revision, 0, "nothing was offered or saved");
    assert!(server.desired.is_empty(), "A is not saved alone");
    fixture.server = server;
}
