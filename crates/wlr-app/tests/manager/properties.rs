//! Manager property entry points over a real Store; no GPU or wallpaper process.
use super::super::{
    control::error_body,
    tests::{Fixture, changes, run_accepted},
};
use super::*;
use wlr_control::protocol::ErrorCode;

/// Scene whose `tint`/`show` bind an image object and `glow` an effect uniform.
fn scene_assignment(fixture: &mut Fixture, output: &str) -> Assignment {
    let assignment = fixture.assignment(output);
    fs::write(
        assignment.project.join("project.json"),
        serde_json::to_vec(
            &json!({"type":"scene","file":"scene.json","general":{"properties":{
                "tint":{"type":"color","value":"1 1 1"},
                "show":{"type":"bool","value":true},
                "glow":{"type":"slider","value":1,"min":0,"max":4},
                "mode":{"type":"combo","value":"a","options":[{"value":"a"},{"value":"b"}]}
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
                {"image":"models/a.json","color":{"user":"tint","value":"1 1 1"},
                 "visible":{"user":"show","value":true}},
                {"image":"models/b.json","effects":[{"passes":[{"constantshadervalues":
                    {"strength":{"user":"glow","value":1}}}]}]}
            ]}),
        )
        .unwrap(),
    )
    .unwrap();
    assignment
}

fn saved(fixture: &Fixture) -> Value {
    serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap()
}

#[test]
fn invalid_values_are_refused_and_change_nothing() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let before = saved(&fixture);
    let server = &mut fixture.server;
    for (name, value, code) in [
        ("nope", json!(true), "unknown-property"),
        ("tint", json!(true), "wrong-property-value"),
        ("glow", json!(5), "wrong-property-value"),
        ("mode", json!("c"), "wrong-property-value"),
    ] {
        let request = changes::property(server, &["CPU-1"], &json!({name: value}));
        let error = run_accepted(server, request).unwrap_err();
        let error = error_body(&error, false);
        assert_eq!(error.code, ErrorCode::ChangeRefused, "{name}");
        assert!(error.message.contains(code), "{name}: {}", error.message);
    }
    assert_eq!(saved(&fixture), before, "no Store write on a refusal");
}

#[test]
fn in_place_change_is_stored_as_v3_and_sent_to_the_active_worker() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    fixture.server.active.insert("CPU-1".into(), worker);
    fixture.server.enabled.insert("CPU-1".into());
    let red = PropertyValue::Color([1.0, 0.0, 0.0]);
    let request = changes::property(&fixture.server, &["CPU-1"], &json!({"tint": "#ff0000"}));
    run_accepted(&mut fixture.server, request).unwrap();
    // Desired and confirmed carry the user value in the current schema.
    let state = saved(&fixture);
    for key in ["desired", "confirmed"] {
        assert_eq!(
            state[key]["version"],
            crate::config::document_version(),
            "{key}"
        );
        assert_eq!(
            state[key]["assignments"][0]["properties"]["tint"],
            json!({"type":"color","value":[1.0,0.0,0.0]}),
            "{key}"
        );
    }
    assert_eq!(fixture.server.desired["CPU-1"].properties["tint"], red);
    // The running worker gets one bounded command naming the change.
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["command"], "set-property");
    assert_eq!(command["property"]["name"], "tint");
    assert_eq!(
        command["property"]["value"],
        json!({"type":"color","value":[1.0,0.0,0.0]})
    );
    // The worker's inbox accepts exactly this payload.
    let mut inbox = crate::live_properties::PropertyInbox::default();
    inbox.push(&command["property"]).unwrap();
    assert_eq!(inbox.take()[0].value, red);
    // A restart reproduces the stored value through worker arguments.
    let args = arguments(
        &fixture.server.desired["CPU-1"],
        &Default::default(),
        &Default::default(),
        true,
    )
    .unwrap();
    assert!(args.windows(2).any(|pair| pair == ["--set", "tint=1 0 0"]));
}

#[test]
fn video_values_go_to_the_running_process() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("CPU-1");
    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"video","file":"clip.mp4","general":{"properties":{
            "schemecolor":{"type":"color","value":"1 1 1"}}}}"#,
    )
    .unwrap();
    fixture.install(vec![assignment]);
    let value = PropertyValue::Color([0.0, 0.0, 1.0]);
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    fixture.server.active.insert("CPU-1".into(), worker);
    fixture.server.enabled.insert("CPU-1".into());
    let blue = json!({"schemecolor": "#0000ff"});
    let request = changes::property(&fixture.server, &["CPU-1"], &blue);
    run_accepted(&mut fixture.server, request).unwrap();
    let command = receive(&mut peer, 4096).unwrap();
    assert_eq!(command["property"]["name"], "schemecolor");
    assert!(fixture.server.candidates.is_empty());
    assert_eq!(
        fixture.server.desired["CPU-1"].properties["schemecolor"],
        value
    );
    assert_eq!(
        saved(&fixture)["desired"]["assignments"][0]["properties"]["schemecolor"],
        json!({"type":"color","value":[0.0,0.0,1.0]})
    );
}

#[test]
fn worker_property_results_parse_into_the_single_handler() {
    let mut fixture = Fixture::new();
    let event = json!({"event":"property","revision":7,"name":"tint",
        "result":{"outcome":"needs_reprepare"},"request":1,"connection":1});
    let result = WorkerPropertyResult::parse(&event).unwrap();
    assert_eq!(
        result,
        WorkerPropertyResult {
            revision: 7,
            name: "tint".into(),
            outcome: ApplyOutcome::NeedsReprepare,
        }
    );
    fixture.server.on_worker_property_result("CPU-1", result);
    assert!(WorkerPropertyResult::parse(&json!({"event":"property","revision":7})).is_err());
}
