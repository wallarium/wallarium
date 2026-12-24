//! Outputs that share one Shared process over the real socket (decisions
//! `shared/auto-topology`, `protocol/v2-without-groups`). The process is the
//! manager's topology plan (an internal group), never a protocol address:
//! commands name outputs, status reports each output's process. Until the
//! planner merges outputs (K1/K2) the fixture installs the plan's group
//! directly. The CPU fixture has no delegated-v1 scope, so a start of a
//! Shared process stops at that check.

use super::properties::{refused, scene};
use super::*;
use wlr_control::protocol::{OutputSet, ProcessKind};

/// The plan's Shared config: `assignments`, and the first two of them in
/// group `id`.
fn shared(assignments: &[&Assignment], id: &str) -> crate::config::shared::SharedConfig {
    let members: Vec<_> = assignments
        .iter()
        .take(2)
        .map(|a| a.output.as_str())
        .collect();
    let document = json!({"version":11,
        "assignments":assignments.iter().map(|a| a.value().unwrap()).collect::<Vec<_>>(),
        "groups":[{"id":id,"members":members}]});
    Config::parse_shared_v2(&serde_json::to_vec(&document).unwrap()).unwrap()
}

/// A stopped, saved pair A and B with one common Scene that the topology
/// plan keeps in one Shared process (internal group `desk`).
pub(super) fn install_group(fixture: &mut Fixture) -> (Assignment, Assignment) {
    let a = scene(fixture, "A");
    let mut b = a.clone();
    b.output = "B".into();
    fixture.install(vec![a.clone(), b.clone()]);
    fixture.server.shared_desired = Some(shared(&[&a, &b], "desk"));
    fixture.server.persist(None, false).unwrap();
    (a, b)
}

#[cfg(target_os = "linux")]
#[test]
fn starting_or_recovering_a_member_keeps_its_stopped_peer_disabled() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let a = OutputSet::one("A").unwrap();
    for request in [
        Request::Recover {
            outputs: Some(a.clone()),
        },
        Request::Start { outputs: Some(a) },
    ] {
        let mut fixture = Fixture::new();
        let (a, b) = install_group(&mut fixture);
        // The property fixture references model files it does not need to load.
        // The topology planner scans those files, so give it a complete scene.
        fs::write(
            a.project.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},"objects":[]}"#,
        )
        .unwrap();
        let server = &mut fixture.server;
        server.enabled = ["A", "B"].map(String::from).into();
        server.recovery.test_capability(&fixture.root);
        assert_eq!(
            server
                .planned(&server.desired, &server.enabled)
                .group("desk")
                .expect("both outputs are eligible for the same Shared process")
                .members,
            ["A", "B"]
        );
        let mut conn = control::ControlConn::internal();
        let stop = wlr_platform::StopToken::default();
        server
            .handle_request(
                &mut conn,
                Request::Stop {
                    outputs: Some(OutputSet::one("B").unwrap()),
                },
                &stop,
            )
            .unwrap();
        assert!(!server.enabled.contains("B"));
        assert_eq!(server.desired_group_of("B").as_deref(), Some("desk"));
        assert!(
            server
                .events
                .iter()
                .all(|event| !matches!(event, Event::Transaction { .. })),
            "stopping B succeeds without a transaction event"
        );

        seam::assume_group_launches(true);
        seam::record_separate_starts();
        let launches = seam::launches().len();
        server.handle_request(&mut conn, request, &stop).unwrap();
        assert_eq!(server.enabled, [String::from("A")].into());
        assert_eq!(server.desired.get("B"), Some(&b));
        assert_eq!(server.rejections.owed("A"), Some(server.revision));
        assert!(server.rejections.owed("B").is_none());
        assert_eq!(server.desired_edit().group("desk").unwrap().members, ["A"]);
        assert_eq!(&seam::launches()[launches..], ["desk"]);
        assert!(seam::separate_starts().is_empty());
        let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(saved["enabled"], json!(["A"]));
    }
}

fn status(client: &Client) -> Status {
    let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
        panic!("status");
    };
    status
}

/// A scene with live SceneScript may share a process: the Shared process
/// runs one script worker for its source (decision
/// `shared/live-scenescript-in-shared`), and `inspect` says so.
#[test]
fn inspect_offers_shared_for_a_scene_with_live_scenescript() {
    let mut fixture = Fixture::new();
    let scripted = super::install_flow::scripted_scene(&fixture, "scripted");
    let models = scripted.project.join("models");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(models.join("sq.json"), b"{}").unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let Reply::Inspect(inspect) = harness
        .client()
        .request(Request::Inspect {
            project: Some(scripted.project.clone()),
            output: None,
            dependencies: Vec::new(),
            assets: None,
        })
        .unwrap()
    else {
        panic!("inspect");
    };
    assert!(
        matches!(
            &inspect.capabilities.shared,
            wlr_control::protocol::SharedSupport::Supported {}
        ),
        "{inspect:?}"
    );
    fixture.server = harness.finish();
}

/// Status names the process of each output: the same opaque id and each
/// other as peers for the outputs of one Shared process, a separate process
/// with its reason for an output next to it. `inspect` of a member output
/// shows its own wallpaper.
#[test]
fn status_reports_the_shared_process_of_each_member() {
    let mut fixture = Fixture::new();
    let a = scene(&fixture, "A");
    let mut b = a.clone();
    b.output = "B".into();
    let c = scene(&fixture, "C");
    fixture.install(vec![a.clone(), b.clone(), c.clone()]);
    fixture.server.shared_desired = Some(shared(&[&a, &b, &c], "desk"));
    let revision = fixture.server.revision;
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let status = status(&client);
    let process = |name: &str| {
        status
            .outputs
            .iter()
            .find(|o| o.name == name)
            .and_then(|o| o.process.clone())
            .unwrap_or_else(|| panic!("process of {name}: {:?}", status.outputs))
    };
    let (a, b, c) = (process("A"), process("B"), process("C"));
    assert_eq!(a.kind, ProcessKind::Shared);
    assert_eq!(a.id, b.id, "one process");
    assert_eq!(a.id.0, "shared:desk");
    assert_eq!(a.peers, ["B"]);
    assert_eq!(b.peers, ["A"]);
    assert_eq!(a.reason, None);
    assert_eq!(c.kind, ProcessKind::Separate);
    assert_ne!(c.id, a.id);
    assert!(c.peers.is_empty() && c.reason.is_some(), "{c:?}");
    let Reply::Inspect(inspect) = client
        .request(Request::Inspect {
            project: None,
            output: Some("A".into()),
            dependencies: Vec::new(),
            assets: None,
        })
        .unwrap()
    else {
        panic!("inspect");
    };
    assert_eq!(inspect.kind, wlr_control::protocol::ProjectKind::Scene);
    assert!(inspect.properties.iter().any(|p| p.name == "tint"));
    let server = harness.finish();
    assert_eq!(server.revision, revision, "nothing was saved");
    fixture.server = server;
}

/// Live matrix 2026-11-19: an unknown property, an invalid value and an
/// unknown output are reported as such for an output in a Shared process,
/// before any rule of the process (control.md: values are checked against
/// the schema first).
#[test]
fn member_targets_report_unknown_and_invalid_before_process_rules() {
    let mut fixture = Fixture::new();
    let (shown, _) = install_group(&mut fixture);
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    for output in ["A", "B"] {
        for (values, code) in [
            (json!({"glow": 5}), "wrong-property-value"),
            (json!({"nope": 1}), "unknown-property"),
        ] {
            let request = changes::property_of(&shown.project, &[output], &values);
            let error = refused(client.request(request));
            assert_eq!(error.code, ErrorCode::ChangeRefused, "{error:?}");
            assert_eq!(error.refused[0].code, code, "{error:?}");
        }
    }
    let error = refused(client.request(changes::show_nothing(&["DP-9"])));
    assert_eq!(error.code, ErrorCode::ChangeRefused, "{error:?}");
    assert_eq!(error.refused[0].code, "unknown-monitor", "{error:?}");
    let server = harness.finish();
    assert_eq!(server.revision, 2, "nothing was offered or saved");
    fixture.server = server;
}

/// An error of the manager is only shown: it refuses no command about a member
/// of a Shared process.
#[test]
fn a_member_command_is_accepted_beside_an_error_of_the_manager() {
    let mut fixture = Fixture::new();
    let (a, _) = install_group(&mut fixture);
    let (root, _peer) = fixture.cpu_worker("@shared:desk");
    fixture.server.quarantine.push(root);
    fixture.server.persist(None, true).unwrap();
    fixture.server.last_error = Some(wlr_control::protocol::Problem::new(
        wlr_control::protocol::ProblemCode::InternalError,
        "desktop policy group @shared:desk request 1: Broken pipe",
    ));
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    harness
        .client()
        .begin(changes::choose([&a]))
        .expect("an offer");
}
