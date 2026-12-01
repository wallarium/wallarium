//! Manager property entry points over a real Store; no GPU or wallpaper process.
use super::super::tests::Fixture;
use super::*;
use wlr_content::ComboValue;

/// Returns the plan or rejection for one value, committing it only in place.
fn set_one(
    server: &mut Server,
    output: &str,
    name: &str,
    value: PropertyValue,
) -> Result<std::result::Result<PropertyPlan, PropertyRejection>> {
    let values = BTreeMap::from([(name.to_owned(), value)]);
    let plan = server.plan_properties(output, &values)?;
    if matches!(plan, Ok(PropertyPlan::InPlace)) {
        server.commit_in_place(output, values)?;
    }
    Ok(plan)
}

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
fn invalid_values_are_rejected_and_change_nothing() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let before = saved(&fixture);
    for (name, value, code) in [
        (
            "nope",
            PropertyValue::Bool(true),
            RejectionCode::UnknownProperty,
        ),
        (
            "tint",
            PropertyValue::Bool(true),
            RejectionCode::TypeMismatch,
        ),
        (
            "glow",
            PropertyValue::Number(5.0),
            RejectionCode::OutOfRange,
        ),
        (
            "mode",
            PropertyValue::Combo(ComboValue::Text("c".into())),
            RejectionCode::NoSuchOption,
        ),
    ] {
        let plan = set_one(&mut fixture.server, "CPU-1", name, value).unwrap();
        let Err(reason) = plan else {
            panic!("{name}: expected rejection, got {plan:?}");
        };
        assert_eq!(reason.code, code, "{name}");
    }
    assert_eq!(saved(&fixture), before, "no Store write on rejection");
    assert!(
        set_one(
            &mut fixture.server,
            "CPU-9",
            "tint",
            PropertyValue::Bool(true)
        )
        .is_err()
    );
}

#[test]
fn in_place_change_is_stored_as_v3_and_sent_to_the_active_worker() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let (mut worker, mut peer) = fixture.cpu_worker("CPU-1");
    worker.stage = Stage::Active;
    fixture.server.active.insert("CPU-1".into(), worker);
    let red = PropertyValue::Color([1.0, 0.0, 0.0]);
    assert!(matches!(
        set_one(&mut fixture.server, "CPU-1", "tint", red.clone()).unwrap(),
        Ok(PropertyPlan::InPlace)
    ));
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
fn consumers_outside_image_objects_need_reprepare_and_store_nothing() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    fixture.install(vec![assignment]);
    let before = saved(&fixture);
    let plan = set_one(
        &mut fixture.server,
        "CPU-1",
        "glow",
        PropertyValue::Number(2.0),
    )
    .unwrap();
    // The caller applies this assignment through the ordinary transaction.
    let Ok(PropertyPlan::Reprepare { assignment, .. }) = plan else {
        panic!("expected a reprepare plan for glow, got {plan:?}");
    };
    assert_eq!(saved(&fixture), before);
    assert_eq!(assignment.properties["glow"], PropertyValue::Number(2.0));
    let values = BTreeMap::from([("glow".to_owned(), PropertyValue::Number(9.0))]);
    let rejection = fixture
        .server
        .plan_properties("CPU-1", &values)
        .unwrap()
        .unwrap_err();
    assert_eq!(rejection.code, RejectionCode::OutOfRange);
}

#[test]
fn preset_selection_resolves_or_reports_unknown_preset() {
    let mut fixture = Fixture::new();
    let assignment = scene_assignment(&mut fixture, "CPU-1");
    let base = assignment.project.clone();
    fixture.install(vec![assignment]);
    let preset = fixture.root.join("preset");
    fs::create_dir(&preset).unwrap();
    fs::write(
        preset.join("project.json"),
        br#"{"dependency":"base","preset":{"glow":3}}"#,
    )
    .unwrap();
    let selected = fixture
        .server
        .select_preset("CPU-1", Some(preset.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(selected.preset.as_deref(), Some(preset.as_path()));
    let resolved = crate::project_selection::resolve_assignment(&selected).unwrap();
    assert_eq!(
        resolved.value_source("glow"),
        Some(wlr_content::ValueSource::Preset)
    );
    assert_eq!(resolved.base_root(), base.canonicalize().unwrap());
    assert_eq!(
        fixture
            .server
            .select_preset("CPU-1", Some(base))
            .unwrap()
            .unwrap_err()
            .code,
        RejectionCode::UnknownPreset
    );
}

#[test]
fn video_values_are_stored_in_place() {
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
    assert!(matches!(
        set_one(&mut fixture.server, "CPU-1", "schemecolor", value.clone()).unwrap(),
        Ok(PropertyPlan::InPlace)
    ));
    assert_eq!(
        fixture.server.desired["CPU-1"].properties["schemecolor"],
        value
    );
    assert_eq!(
        saved(&fixture)["desired"]["assignments"][0]["properties"]["schemecolor"],
        json!({"type":"color","value":[0.0,0.0,1.0]})
    );
    assert!(
        set_one(
            &mut fixture.server,
            "CPU-1",
            "schemecolor",
            PropertyValue::Bool(true)
        )
        .unwrap()
        .is_err()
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
