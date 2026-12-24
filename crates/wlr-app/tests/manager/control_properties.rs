//! Property commands over the real socket: commit in place and through a
//! re-preparation, preview and revert, presets, typed inspect of an output,
//! `property-applied` events and preview coalescing.

use super::*;
use wlr_control::protocol::{
    LiveOutcome, PropertyOutcome, PropertyValue as WireValue, RejectionCode as WireRejection,
    Target, ValueSource,
};

/// Scene whose `tint` binds an image color (in place) and `glow` an effect
/// uniform (re-preparation).
pub(super) fn scene(fixture: &Fixture, output: &str) -> Assignment {
    let assignment = fixture.assignment(output);
    fs::write(
        assignment.project.join("project.json"),
        serde_json::to_vec(
            &json!({"type":"scene","file":"scene.json","general":{"properties":{
                "tint":{"type":"color","value":"1 1 1","text":"Tint","order":1},
                "glow":{"type":"slider","value":1,"min":0,"max":4,"order":2}
            }}}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        assignment.project.join("scene.json"),
        serde_json::to_vec(
            &json!({"general":{"orthogonalprojection":{"width":64,"height":64}},
            "objects":[
                {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"}},
                {"image":"models/b.json","effects":[{"passes":[{"constantshadervalues":
                    {"strength":{"user":"glow","value":1}}}]}]}
            ]}),
        )
        .unwrap(),
    )
    .unwrap();
    assignment
}

/// Shows a value on CPU-1 without saving it.
fn preview(name: &str, value: WireValue) -> Request {
    Request::PreviewProperties {
        outputs: super::one_output("CPU-1"),
        values: BTreeMap::from([(name.to_owned(), value)]),
    }
}

/// Saves values for the wallpaper of `assignment` on CPU-1.
fn save(assignment: &Assignment, values: Value) -> Request {
    let directory = assignment.preset.as_ref().unwrap_or(&assignment.project);
    changes::property_of(directory, &["CPU-1"], &values)
}

/// A preset with `values` over the wallpaper of `base`, which becomes the
/// Workshop item 777 in a folder of the person. Returns the assignment of the
/// preset, and the head of a settings file that names the folder.
fn preset(fixture: &Fixture, base: &Assignment, name: &str, values: Value) -> (Assignment, String) {
    let library = fixture.root.join("library");
    let item = library.join("777");
    if !item.exists() {
        fs::create_dir(&library).unwrap();
        fs::rename(&base.project, &item).unwrap();
    }
    let directory = library.join(name);
    fs::create_dir(&directory).unwrap();
    let project = json!({"dependency": "777", "preset": values});
    let project = serde_json::to_vec(&project).unwrap();
    fs::write(directory.join("project.json"), project).unwrap();
    let assignment = Assignment {
        project: item.clone(),
        preset: Some(directory),
        dependencies: BTreeMap::from([("777".to_owned(), item)]),
        ..base.clone()
    };
    let head = format!("[library]\nfolders = [\"{}\"]\n", library.display());
    (assignment, head)
}

/// The changes a client reads of a refused request.
fn refused_key(error: &wlr_control::protocol::ErrorBody) -> &str {
    assert_eq!(error.code, ErrorCode::ChangeRefused, "{error:?}");
    &error.refused[0].code
}

fn red() -> WireValue {
    WireValue::Color([1.0, 0.0, 0.0])
}

fn assert_tint_command(peer: &mut UnixStream, color: [f32; 3], revision: Option<u64>) {
    let command = receive(peer, 4096).unwrap();
    assert_eq!(command["command"], "set-property");
    assert_eq!(command["property"]["name"], "tint");
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":color})
    );
    if let Some(revision) = revision {
        assert_eq!(command["property"]["revision"], revision);
    }
}

pub(super) fn refused(result: Result<Reply, ClientError>) -> wlr_control::protocol::ErrorBody {
    match result {
        Err(ClientError::Refused(error) | ClientError::FailedAfterAccept(error)) => error,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn saved(server: &Server) -> Value {
    serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap()
}

/// Installs the scene on CPU-1 with an active CPU worker; returns its peer
/// end and the request every worker event carries.
fn with_worker(fixture: &mut Fixture) -> (UnixStream, Value) {
    let assignment = scene(fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    // Production worker streams are non-blocking; the loop polls this one.
    worker.stream.set_nonblocking(true).unwrap();
    let request = json!(worker.ticket.request);
    fixture.server.active.insert("CPU-1".into(), worker);
    fixture.server.enabled.insert("CPU-1".into());
    // As in production, the Store knows the output is owned.
    fixture.server.persist(None, true).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    (peer, request)
}

fn two_separate_tint_workers() -> (Fixture, [UnixStream; 2]) {
    let mut fixture = Fixture::new();
    fixture.install(vec![scene(&fixture, "A"), scene(&fixture, "B")]);
    let peers = ["A", "B"].map(|output| {
        let (mut worker, peer) = fixture.cpu_worker(output);
        worker.stage = Stage::Active;
        fixture.server.active.insert(output.to_owned(), worker);
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer
    });
    (fixture, peers)
}

#[test]
fn commit_in_place_saves_sends_and_reports_the_worker_result_as_an_event() {
    let mut fixture = Fixture::new();
    let (mut peer, request) = with_worker(&mut fixture);
    let shown = fixture.server.desired["CPU-1"].clone();
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let mut events = client.subscribe().unwrap();
    // A missing event must fail the test, not hang it.
    let closer = events.closer().unwrap();
    let watchdog = thread::spawn(move || {
        thread::sleep(Duration::from_secs(10));
        let _ = closer.close();
    });
    assert!(matches!(events.next(), Some(Ok(Event::Snapshot { .. }))));
    // Invalid value: refused before the offer, nothing saved.
    let error = refused(client.request(save(&shown, json!({"glow": 5}))));
    assert_eq!(refused_key(&error), "wrong-property-value");
    let error = refused(client.request(save(&shown, json!({"nope": 1}))));
    assert_eq!(refused_key(&error), "unknown-property");
    let reply = client
        .request(save(&shown, json!({"tint": "#ff0000"})))
        .unwrap();
    assert!(matches!(reply, Reply::Changed { .. }), "{reply:?}");
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["command"], "set-property");
    let revision = command["property"]["revision"].as_u64().unwrap();
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    // The worker's own result reaches subscribers.
    send(
        &mut peer,
        &json!({"event":"property","request":request,"revision":revision,"name":"tint",
            "result":{"outcome":"applied"}}),
    )
    .unwrap();
    let applied = (0..50).find_map(|_| match events.next() {
        Some(Ok(event @ Event::PropertyApplied { .. })) => Some(event),
        Some(Ok(_)) => None,
        other => panic!("{other:?}"),
    });
    assert_eq!(
        applied,
        Some(Event::PropertyApplied {
            target: Target::Output("CPU-1".into()),
            revision,
            name: "tint".into(),
            value: Some(red()),
            preview: false,
            outcome: LiveOutcome::Applied { note: None },
        })
    );
    // inspect of the output: effective values and their sources.
    let Reply::Inspect(inspect) = client
        .request(Request::Inspect {
            project: None,
            output: Some("CPU-1".into()),
            dependencies: Vec::new(),
            assets: None,
        })
        .unwrap()
    else {
        panic!("inspect");
    };
    let names: Vec<_> = inspect.properties.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["tint", "glow"], "authored order");
    assert_eq!(inspect.properties[0].value, Some(red()));
    assert_eq!(inspect.properties[0].source, Some(ValueSource::User));
    assert_eq!(inspect.properties[1].value, Some(WireValue::Number(1.0)));
    assert_eq!(inspect.properties[1].source, Some(ValueSource::Default));
    assert_eq!(inspect.properties[1].max, Some(4.0));
    let error = refused(client.request(Request::Inspect {
        project: None,
        output: Some("GONE".into()),
        dependencies: Vec::new(),
        assets: None,
    }));
    assert_eq!(error.code, ErrorCode::UnknownOutput);
    drop(events);
    drop(watchdog);
    let server = harness.finish();
    let state = saved(&server);
    assert_eq!(
        state["desired"]["assignments"][0]["properties"]["tint"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    fixture.server = server;
}

#[test]
fn preview_sends_without_saving_and_revert_restores_the_saved_value() {
    let mut fixture = Fixture::new();
    let (mut peer, _) = with_worker(&mut fixture);
    let before = saved(&fixture.server);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    // A value that needs re-preparation cannot be previewed.
    let error = refused(client.request(preview("glow", WireValue::Number(2.0))));
    assert_eq!(error.rejection, Some(WireRejection::NotSupported));
    let Reply::Property { outcome, revisions } = client.request(preview("tint", red())).unwrap()
    else {
        panic!("property reply");
    };
    assert_eq!(outcome, PropertyOutcome::Applied);
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["property"]["revision"], revisions["tint"]);
    let Reply::Property { revisions, .. } = client
        .request(Request::RevertPreview {
            outputs: super::one_output("CPU-1"),
        })
        .unwrap()
    else {
        panic!("property reply");
    };
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["property"]["revision"], revisions["tint"]);
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,1.0,1.0]}),
        "revert sends the saved effective value"
    );
    // Nothing previewed any more: revert sends nothing.
    let Reply::Property { revisions, .. } = client
        .request(Request::RevertPreview {
            outputs: super::one_output("CPU-1"),
        })
        .unwrap()
    else {
        panic!("property reply");
    };
    assert!(revisions.is_empty());
    let server = harness.finish();
    assert_eq!(saved(&server), before, "preview and revert save nothing");
    fixture.server = server;
}

#[test]
fn returning_a_separate_output_to_its_saved_color_clears_the_preview() {
    let mut fixture = Fixture::new();
    let (mut peer, _) = with_worker(&mut fixture);
    let shown = fixture.server.desired["CPU-1"].clone();
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let white = [1.0, 1.0, 1.0];
    // Reset first: tint currently comes from the default, with no override to remove.
    for request in [
        save(&shown, json!({"tint": null})),
        preview("tint", WireValue::Color(white)),
        save(&shown, json!({"tint": "#ffffff"})),
        save(&shown, json!({"tint": "#ffffff"})),
        save(&shown, json!({"tint": null})),
    ] {
        client.request(preview("tint", red())).unwrap();
        assert_tint_command(&mut peer, [1.0, 0.0, 0.0], None);

        client.request(request).unwrap();
        assert_tint_command(&mut peer, white, None);

        let Reply::Property { revisions, .. } = client
            .request(Request::RevertPreview {
                outputs: super::one_output("CPU-1"),
            })
            .unwrap()
        else {
            panic!("expected a property reply");
        };
        assert!(revisions.is_empty(), "tint is no longer previewed");
    }
    restore(&mut fixture, harness);
}

#[test]
fn resetting_a_set_restores_previewed_defaults() {
    use crate::manager_runtime::tests::run_accepted;
    use wlr_control::protocol::OutputSet;

    let (mut fixture, mut peers) = two_separate_tint_workers();
    let server = &mut fixture.server;
    let revision = server.revision;
    let outputs = OutputSet::new(vec!["A".into(), "B".into()]).unwrap();
    run_accepted(
        server,
        Request::PreviewProperties {
            outputs: outputs.clone(),
            values: BTreeMap::from([("tint".into(), red())]),
        },
    )
    .unwrap();
    for peer in &mut peers {
        assert_tint_command(peer, [1.0, 0.0, 0.0], None);
    }
    let request = changes::property(server, &["A", "B"], &json!({"tint": null}));
    run_accepted(server, request).unwrap();
    for peer in &mut peers {
        let command = receive(peer, 4096).unwrap();
        assert_eq!(command["property"]["name"], "tint");
        assert_eq!(
            command["property"]["value"],
            json!({"type":"color","value":[1.0,1.0,1.0]})
        );
    }
    assert_eq!(server.revision, revision, "the reset saved no override");
    assert!(matches!(
        run_accepted(server, Request::RevertPreview { outputs }).unwrap(),
        ServerFrame::Result {
            reply: Reply::Property { revisions, .. }, ..
        } if revisions.is_empty()
    ));
}

#[test]
fn a_preview_without_a_running_wallpaper_is_refused() {
    let mut fixture = Fixture::new();
    let assignment = scene(&fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let error = refused(client.request(preview("tint", red())));
    assert_eq!(error.code, ErrorCode::PropertyRejected);
    assert_eq!(error.rejection, Some(WireRejection::NotSupported));
    let error = refused(client.request(Request::PreviewProperties {
        outputs: super::one_output("GONE"),
        values: BTreeMap::from([("tint".to_owned(), red())]),
    }));
    assert_eq!(error.code, ErrorCode::UnknownOutput);
    restore(&mut fixture, harness);
}

/// A preset is a wallpaper of its own: what is set for one says nothing about
/// another one over the same project.
#[test]
fn a_preset_brings_its_own_pointer_setting() {
    use crate::manager_runtime::tests::run_accepted;

    let mut fixture = Fixture::new();
    let base = scene(&fixture, "CPU-1");
    let (mut first, head) = preset(&fixture, &base, "first", json!({"glow": 3}));
    let (second, _) = preset(&fixture, &base, "second", json!({"glow": 3}));
    first.pointer = false;
    let mut same = first.clone();
    same.output = "CPU-2".into();
    fixture.install(vec![first.clone(), same]);
    fixture.server.engine = fake_engine(&fixture.root);
    let server = &mut fixture.server;
    changes::follow_with(server, &[], &head);

    for (output, preset) in [("CPU-1", &second.preset), ("CPU-2", &first.preset)] {
        let request = changes::set(&[output], json!({"wallpaper": preset}));
        run_accepted(server, request).expect("the preset is accepted");
        assert_eq!(server.desired[output].preset, *preset);
    }
    assert_eq!(
        ["CPU-1", "CPU-2"].map(|output| server.desired[output].pointer),
        [true, false],
    );
}

#[test]
fn a_value_that_needs_preparation_and_a_preset_are_transactions() {
    use wlr_control::protocol::{RejectedCode, TransactionPhase};

    let mut fixture = Fixture::new();
    let first = scene(&fixture, "CPU-1");
    let (over, head) = preset(&fixture, &first, "preset", json!({"glow": 3}));
    let first = Assignment {
        project: over.project.clone(),
        ..first
    };
    let second = scene(&fixture, "CPU-2");
    fixture.install(vec![first.clone(), second]);
    fixture.server.engine = fake_engine(&fixture.root);
    changes::follow_with(&mut fixture.server, &[], &head);
    let preset = over.preset.unwrap();
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    let mut events = Raw::hello(&harness.socket);
    events.send(&ClientFrame::Request {
        id: 1,
        request: Request::Subscribe { pictures: false },
    });
    assert!(matches!(
        events.frame(),
        Some(ServerFrame::Event(Event::Snapshot { .. }))
    ));
    let reprepare = |request| {
        let Exchange::Offered(offer) = client.begin(request).unwrap() else {
            panic!("re-preparation must offer a revision");
        };
        let revision = offer.offer().token;
        let reply = offer.accept().unwrap();
        assert!(
            matches!(&reply, Reply::Changed { revision: accepted, .. } if *accepted == revision),
            "{reply:?}"
        );
        revision
    };
    let select_preset = |output| changes::set(&[output], json!({"wallpaper": preset}));
    let mut glowing = first.clone();
    let glow = wlr_content::PropertyValue::Number(2.0);
    glowing.properties.insert("glow".into(), glow);
    let glow_revision = reprepare(changes::choose([&glowing]));
    let cpu2_preset_revision = reprepare(select_preset("CPU-2"));
    let cpu1_preset_revision = reprepare(select_preset("CPU-1"));
    assert!(glow_revision < cpu2_preset_revision && cpu2_preset_revision < cpu1_preset_revision);

    // Only the newer command for CPU-1 ends its pending transaction.
    let ended = loop {
        match events.frame() {
            Some(ServerFrame::Event(event @ Event::Transaction { .. })) => break event,
            Some(ServerFrame::Event(Event::StatusChanged { .. })) => {}
            other => panic!("expected a transaction or status change, got {other:?}"),
        }
    };
    assert_eq!(
        ended,
        Event::Transaction {
            output: "CPU-1".into(),
            phase: TransactionPhase::Failed,
            revision: glow_revision,
            message: Some(format!(
                "superseded by a newer change (revision {cpu1_preset_revision})"
            )),
            code: Some(RejectedCode::Superseded),
            applied: None,
        }
    );
    // The fake engine cannot acknowledge the cleanup of the superseded CPU-1
    // candidate, so CPU-1 requires recovery and its queued launch fails.
    let blocked = loop {
        match events.frame() {
            Some(ServerFrame::Event(event @ Event::Transaction { .. })) => break event,
            Some(ServerFrame::Event(Event::StatusChanged { .. })) => {}
            other => panic!("expected a transaction or status change, got {other:?}"),
        }
    };
    assert_eq!(
        blocked,
        Event::Transaction {
            output: "CPU-1".into(),
            phase: TransactionPhase::Failed,
            revision: cpu1_preset_revision,
            message: Some(crate::manager::OutputRecoveryRequired::MESSAGE.into()),
            code: Some(RejectedCode::RecoveryRequired),
            applied: None,
        }
    );
    restore(&mut fixture, harness);
    let server = &fixture.server;
    assert_eq!(server.rejections.owed("CPU-1"), None);
    assert_eq!(server.rejections.owed("CPU-2"), Some(cpu2_preset_revision));
    assert!(server.rejections.wire("CPU-1").is_none());
    let state = saved(server);
    let desired = |output: &str| {
        state["desired"]["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|assignment| assignment["output"] == output)
            .unwrap()
            .clone()
    };
    // The value stays with the wallpaper it was set for.
    assert_eq!(desired("CPU-1")["properties"]["glow"], Value::Null);
    assert!(changes::text(server).contains("glow = 2"));
    assert_eq!(desired("CPU-1")["preset"], json!(preset));
    assert_eq!(desired("CPU-2")["preset"], json!(preset));
    assert_eq!(desired("CPU-2")["properties"]["glow"], Value::Null);
}

/// The status of CPU-1 once the published snapshot reaches `revision`
/// (snapshots are published after the loop iteration that answered).
fn status_at(client: &Client, revision: u64) -> wlr_control::protocol::OutputStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let Reply::Status(status) = client.request(Request::Status {}).unwrap() else {
            panic!("status reply");
        };
        if status.revision >= revision {
            return status
                .outputs
                .into_iter()
                .find(|output| output.name == "CPU-1")
                .unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "revision {revision} not published"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// `inspect` of CPU-1: (value, source) of `name`.
fn effective(client: &Client, name: &str) -> (Option<WireValue>, Option<ValueSource>) {
    let Reply::Inspect(inspect) = client
        .request(Request::Inspect {
            project: None,
            output: Some("CPU-1".into()),
            dependencies: Vec::new(),
            assets: None,
        })
        .unwrap()
    else {
        panic!("inspect");
    };
    let property = inspect
        .properties
        .into_iter()
        .find(|property| property.name == name)
        .unwrap();
    (property.value, property.source)
}

fn user_value<'a>(
    assignment: Option<&'a wlr_control::protocol::Assignment>,
    name: &str,
) -> Option<&'a WireValue> {
    assignment.unwrap().properties.get(name)
}

#[test]
fn a_value_taken_back_leaves_that_of_the_preset() {
    let mut fixture = Fixture::new();
    let base = scene(&fixture, "CPU-1");
    let (assignment, head) = preset(&fixture, &base, "preset", json!({"tint": "0 0 1"}));
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled = ["CPU-1".to_owned()].into();
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    worker.stream.set_nonblocking(true).unwrap();
    fixture.server.active.insert("CPU-1".into(), worker);
    peer.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    // Otherwise the first poll writes the runtime marker and takes a revision.
    fixture.server.persist(None, true).unwrap();
    let base = fixture.server.revision;
    changes::follow_with(&mut fixture.server, &[], &head);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    client
        .request(save(&assignment, json!({"tint": "#ff0000"})))
        .unwrap();
    receive(&mut peer, 4096).unwrap();
    let status = status_at(&client, base + 1);
    assert_eq!(user_value(status.desired.as_ref(), "tint"), Some(&red()));
    assert_eq!(
        effective(&client, "tint"),
        (Some(red()), Some(ValueSource::User))
    );
    let take_back = || save(&assignment, json!({"tint": null}));
    client.request(take_back()).unwrap();
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["command"], "set-property");
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[0.0,0.0,1.0]}),
        "the running wallpaper takes the preset value"
    );
    let status = status_at(&client, base + 2);
    assert_eq!(user_value(status.desired.as_ref(), "tint"), None);
    assert_eq!(user_value(status.confirmed.as_ref(), "tint"), None);
    assert_eq!(
        effective(&client, "tint"),
        (
            Some(WireValue::Color([0.0, 0.0, 1.0])),
            Some(ValueSource::Preset)
        )
    );
    // Nothing left to take back: nothing offered, saved or sent.
    client.request(take_back()).unwrap();
    let server = harness.finish();
    assert_eq!(server.revision, base + 2, "a no-op reset commits nothing");
    let state = saved(&server);
    let assignment = &state["desired"]["assignments"][0];
    assert!(
        assignment
            .get("properties")
            .is_none_or(|properties| properties.get("tint").is_none()),
        "{assignment}"
    );
    fixture.server = server;
}

#[test]
fn a_value_taken_back_that_needs_preparation_is_a_transaction() {
    let mut fixture = Fixture::new();
    // `glow` binds an effect uniform: its value changes only by preparation.
    let mut assignment = scene(&fixture, "CPU-1");
    assignment.properties.insert(
        "glow".into(),
        serde_json::from_value(json!({"type":"number","value":2.0})).unwrap(),
    );
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled = ["CPU-1".to_owned()].into();
    fixture.server.engine = fake_engine(&fixture.root);
    let base = fixture.server.revision;
    changes::follow(&mut fixture.server, &[]);
    let harness = serve(&mut fixture, ControlQueue::MANAGER, no_outputs());
    let client = harness.client();
    assert_eq!(
        effective(&client, "glow"),
        (Some(WireValue::Number(2.0)), Some(ValueSource::User))
    );
    let reply = client
        .request(save(&assignment, json!({"glow": null})))
        .unwrap();
    assert!(
        matches!(&reply, Reply::Changed { outputs, .. } if *outputs == ["CPU-1"]),
        "{reply:?}"
    );
    let status = status_at(&client, base + 1);
    assert_eq!(user_value(status.desired.as_ref(), "glow"), None);
    assert_eq!(
        effective(&client, "glow"),
        (Some(WireValue::Number(1.0)), Some(ValueSource::Default))
    );
    client.request(Request::Stop { outputs: None }).unwrap();
    let server = harness.finish();
    let state = saved(&server);
    let assignment = &state["desired"]["assignments"][0];
    assert!(
        assignment
            .get("properties")
            .is_none_or(|properties| properties.get("glow").is_none()),
        "{assignment}"
    );
    fixture.server = server;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline
        && (!fixture.server.candidates.is_empty() || !fixture.server.active.is_empty())
    {
        let _ = fixture.server.poll();
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn previews_of_one_output_coalesce_until_another_command_seals_them() {
    use super::control::property_control::Previews;
    let previews = Arc::new(Previews::default());
    let (sender, receiver) = mpsc::sync_channel(4);
    let queue = ControlSender {
        sender,
        waker: crate::wake::Waker::new().unwrap(),
    };
    let (first, mut first_peer) = UnixStream::pair().unwrap();
    let (second, _second_peer) = UnixStream::pair().unwrap();
    first_peer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    previews.coalesce(
        first,
        1,
        super::one_output("A"),
        BTreeMap::from([("speed".to_owned(), WireValue::Number(1.0))]),
        &queue,
    );
    previews.coalesce(
        second,
        2,
        super::one_output("A"),
        BTreeMap::from([
            ("speed".to_owned(), WireValue::Number(2.0)),
            ("show".to_owned(), WireValue::Bool(false)),
        ]),
        &queue,
    );
    // The replaced request is answered `superseded`; one queue entry.
    let reply = receive(&mut first_peer, 4096).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["outcome"], "superseded");
    let Ok(Queued {
        incoming: control::Incoming::Preview { ticket, .. },
        ..
    }) = receiver.try_recv()
    else {
        panic!("one preview marker");
    };
    assert!(receiver.try_recv().is_err(), "merged, not queued again");
    let pending = previews.take(ticket).unwrap();
    assert_eq!(pending.id, 2);
    assert_eq!(
        pending.values,
        BTreeMap::from([
            ("show".to_owned(), WireValue::Bool(false)),
            ("speed".to_owned(), WireValue::Number(2.0)),
        ]),
        "last value per name wins"
    );
    // A new preview after the take queues again. An ordinary command seals it.
    let (third, _third_peer) = UnixStream::pair().unwrap();
    let (fourth, _fourth_peer) = UnixStream::pair().unwrap();
    let (ordinary, _ordinary_peer) = UnixStream::pair().unwrap();
    previews.coalesce(third, 3, super::one_output("A"), BTreeMap::new(), &queue);
    assert!(
        previews
            .enqueue(
                &queue,
                Queued {
                    stream: ordinary,
                    since: Instant::now(),
                    incoming: control::Incoming::Request {
                        contract: wlr_control::protocol::Contract::PROTOCOL,
                        id: 5,
                        real_since: Instant::now(),
                        request: Request::RevertPreview {
                            outputs: super::one_output("A"),
                        },
                    },
                }
            )
            .is_none()
    );
    previews.coalesce(fourth, 4, super::one_output("A"), BTreeMap::new(), &queue);
    let queued: Vec<_> = receiver.try_iter().map(|queued| queued.incoming).collect();
    assert!(matches!(
        queued.as_slice(),
        [
            control::Incoming::Preview { .. },
            control::Incoming::Request { .. },
            control::Incoming::Preview { .. },
        ]
    ));
}

#[test]
fn overlapping_preview_sets_execute_in_queue_order() {
    use super::control::property_control::Previews;

    let (mut fixture, [mut a, mut b]) = two_separate_tint_workers();
    let previews = Arc::new(Previews::default());
    let (sender, receiver) = mpsc::sync_channel(4);
    let queue = ControlSender {
        sender,
        waker: crate::wake::Waker::new().unwrap(),
    };
    let red = [1.0, 0.0, 0.0];
    let green = [0.0, 1.0, 0.0];
    let blue = [0.0, 0.0, 1.0];
    let mut clients = Vec::new();
    for (id, outputs, color) in [
        (1, vec!["A".into()], red),
        (2, vec!["A".into(), "B".into()], green),
        (3, vec!["A".into()], blue),
    ] {
        let (stream, peer) = UnixStream::pair().unwrap();
        clients.push(peer);
        previews.coalesce(
            stream,
            id,
            wlr_control::protocol::OutputSet::new(outputs).unwrap(),
            BTreeMap::from([("tint".to_owned(), WireValue::Color(color))]),
            &queue,
        );
    }
    let stop = wlr_platform::StopToken::default();
    for Queued {
        stream,
        incoming,
        since,
    } in receiver.try_iter()
    {
        fixture.server.dispatch(
            control::Dispatch {
                stream,
                incoming,
                since,
                dequeued: Instant::now(),
            },
            &stop,
        );
    }
    for color in [red, green, blue] {
        assert_tint_command(&mut a, color, None);
    }
    assert_tint_command(&mut b, green, None);
}

#[test]
fn previews_of_a_set_coalesce_like_one_output() {
    let fixture = Fixture::new();
    let hub = Arc::new(Hub::new(
        fixture.server.wire_status(&mut WireCache::default()),
    ));
    let front = Arc::new(Front::new(
        hub,
        no_outputs(),
        crate::scene_admission::Launcher::absent(),
        wlr_platform::StopToken::default(),
        fixture.server.latency.clock.clone(),
        None,
    ));
    let (sender, receiver) = mpsc::sync_channel(4);
    let queue = ControlSender {
        sender,
        waker: crate::wake::Waker::new().unwrap(),
    };
    let preview = |id, outputs: &[&str], values| {
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut raw = Raw {
            reader: BufReader::new(peer.try_clone().unwrap()),
            stream: peer,
        };
        front.admit(stream, &queue);
        raw.send(&ClientFrame::Hello(ClientHello::new("preview-test")));
        assert!(matches!(raw.frame(), Some(ServerFrame::Hello(_))));
        raw.send(&ClientFrame::Request {
            id,
            request: Request::PreviewProperties {
                outputs: wlr_control::protocol::OutputSet::new(
                    outputs.iter().map(|output| (*output).to_owned()).collect(),
                )
                .unwrap(),
                values,
            },
        });
        raw
    };
    let next_marker = || {
        let queued = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        let control::Incoming::Preview { previews, ticket } = queued.incoming else {
            panic!("expected a coalesced preview marker");
        };
        (previews, ticket)
    };
    let assert_superseded = |peer: &mut Raw, expected_id| {
        assert!(matches!(peer.frame(), Some(ServerFrame::Result {
            id, reply: Reply::Property { outcome: PropertyOutcome::Superseded, revisions },
        }) if id == expected_id && revisions.is_empty()));
    };

    let mut first = preview(
        1,
        &["A", "B"],
        BTreeMap::from([("speed".into(), WireValue::Number(1.0))]),
    );
    // Observe the marker but leave its pending entry open, as before dispatch.
    let (previews, ticket) = next_marker();
    let mut second = preview(
        2,
        &["A", "B"],
        BTreeMap::from([("show".into(), WireValue::Bool(false))]),
    );
    assert_superseded(&mut first, 1);
    let _third = preview(
        3,
        &["B", "A"],
        BTreeMap::from([("speed".into(), WireValue::Number(3.0))]),
    );
    assert_superseded(&mut second, 2);
    assert!(
        receiver.try_recv().is_err(),
        "one marker for both orders of the set"
    );

    let _single = preview(
        4,
        &["A"],
        BTreeMap::from([("speed".into(), WireValue::Number(4.0))]),
    );
    let (single_previews, single_ticket) = next_marker();
    let single = single_previews.take(single_ticket).unwrap();
    assert_eq!(single.id, 4);
    assert_eq!(single.outputs.as_slice(), ["A"]);
    assert!(receiver.try_recv().is_err());

    let pending = previews.take(ticket).unwrap();
    assert_eq!(pending.id, 3);
    assert_eq!(pending.outputs.as_slice(), ["A", "B"]);
    assert_eq!(
        pending.values,
        BTreeMap::from([
            ("show".to_owned(), WireValue::Bool(false)),
            ("speed".to_owned(), WireValue::Number(3.0)),
        ])
    );
}

/// A property in a `change` goes to the running wallpaper, as it did with a command
/// of its own: no new process.
#[test]
fn a_property_in_a_change_reaches_the_running_wallpaper() {
    let mut fixture = Fixture::new();
    let project = scene(&fixture, "CPU-1").project;
    let path = fixture.root.join("config.toml");
    let text = format!("[monitor.CPU-1]\nwallpaper = \"{}\"\n", project.display());
    fs::write(&path, text).unwrap();
    let (desk, shown) = settings::Desk::acting(&path, &["CPU-1"]);
    fixture.install(shown);
    fixture.server.enabled.insert("CPU-1".into());
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    fixture.server.active.insert("CPU-1".into(), worker);
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    fixture.server.settings = Some(Arc::clone(&desk));

    let stop = wlr_platform::StopToken::default();
    let adopt = |server: &mut Server, value: Value| {
        let tint = json!({"wallpapers": [{"wallpaper": project, "properties": {"tint": value}}]});
        let prepared = desk.prepare(&serde_json::from_value(tint).unwrap());
        let conn = &mut control::ControlConn::internal();
        server.adopt(conn, prepared.ok().unwrap(), &stop).unwrap();
        assert!(server.candidates.is_empty());
        assert!(!server.rejections.owes("CPU-1"));
    };
    let server = &mut fixture.server;
    adopt(server, json!("#ff0000"));
    assert_tint_command(&mut peer, [1.0, 0.0, 0.0], None);
    let saved = &server.desired["CPU-1"].properties["tint"];
    assert_eq!(*saved, wlr_content::PropertyValue::Color([1.0, 0.0, 0.0]));

    // Shown while dragging, then let go where it was: the saved value comes back.
    let shown = BTreeMap::from([(
        "tint".to_owned(),
        wlr_content::PropertyValue::Color([0.0, 1.0, 0.0]),
    )]);
    let preview = server.plan_separate_preview("CPU-1", &shown).unwrap();
    let revisions = &mut BTreeMap::new();
    server
        .send_previews("CPU-1", preview.unwrap(), revisions)
        .unwrap();
    assert_tint_command(&mut peer, [0.0, 1.0, 0.0], None);
    adopt(server, json!("#ff0000"));
    assert_tint_command(&mut peer, [1.0, 0.0, 0.0], None);

    // The default comes back without a new process too.
    adopt(server, Value::Null);
    assert_tint_command(&mut peer, [1.0, 1.0, 1.0], None);
    assert!(server.desired["CPU-1"].properties.is_empty());
}
