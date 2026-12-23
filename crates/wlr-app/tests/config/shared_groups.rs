//! Pure config/recipe controls: metadata/import descriptors only; no backend,
//! Scene loading, GPU, audio, worker, Store or compositor is opened.
use super::*;
use std::{fs, os::unix::fs::DirBuilderExt};
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = crate::memory_dir::root().join(format!(
            "wlr-shared-config-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        Self { root }
    }
    fn project(&self, name: &str, kind: &str) -> PathBuf {
        let root = self.root.join(name);
        fs::create_dir(&root).unwrap();
        fs::write(root.join("project.json"), serde_json::to_vec(&json!({"type":kind,"file":"scene.json","general":{"properties":{"flag":{"type":"bool","value":false}}}})).unwrap()).unwrap();
        // No scene.json is created: this planner must not prepare/load a Scene.
        root
    }
    fn preset(&self, name: &str, overrides: Value) -> PathBuf {
        let root = self.root.join(name);
        fs::create_dir(&root).unwrap();
        fs::write(
            root.join("project.json"),
            serde_json::to_vec(&json!({"dependency":"base","preset":overrides})).unwrap(),
        )
        .unwrap();
        root
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn member(output: &str, project: &Path) -> Value {
    json!({"output":output,"project":project})
}
fn document(assignments: Vec<Value>, groups: Value) -> Value {
    json!({"version":11,"assignments":assignments,"groups":groups})
}
fn parse(value: &Value) -> Result<SharedConfig> {
    Config::parse_shared_v2(&serde_json::to_vec(value).unwrap())
}
fn pair(project: &Path) -> Value {
    document(
        vec![member("A", project), member("B", project)],
        json!([{"id":"scene.one","members":["A","B"]}]),
    )
}

#[test]
fn shared_config_roundtrips_as_an_internal_plan() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let plan = pair(&scene);
    let restored = parse(&plan).unwrap();
    let bytes = restored.encode().unwrap();
    assert_eq!(
        RuntimeConfig::parse_plan(&bytes).unwrap(),
        RuntimeConfig::Shared(restored)
    );
    assert!(
        Config::parse(&bytes).is_err(),
        "desired documents cannot specify groups"
    );
}

#[test]
fn shared_config_explicit_scene_group_keeps_stable_id_member_fps_and_independents() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let mut a = member("A", &scene);
    a["fps"] = json!(60);
    let mut b = member("B", &scene);
    b["fps"] = json!(24);
    let value = document(
        vec![a, b, member("C", &scene)],
        json!([{"id":"scene.one-1","members":["B","A"]}]),
    );
    let config = parse(&value).unwrap();
    let plan = config.plan().unwrap();
    assert_eq!(plan.groups.len(), 1);
    assert_eq!(
        plan.groups[0].validation,
        SharingValidation::PendingPreparedSourceAndPositiveSharingProfile
    );
    assert_eq!(plan.groups[0].id.as_str(), "scene.one-1");
    assert_eq!(
        plan.groups[0]
            .members
            .iter()
            .map(|member| (member.output.as_str(), member.fps))
            .collect::<Vec<_>>(),
        [("B", 24), ("A", 60)]
    );
    assert_eq!(plan.groups[0].source.project().kind(), ProjectKind::Scene);
    assert_eq!(plan.independent.len(), 1);
    assert_eq!(plan.independent[0].0.output, "C");
    assert_eq!(
        plan.independent[0].1.base_root(),
        scene.canonicalize().unwrap()
    );
}

#[test]
fn shared_config_duplicate_assignment_member_group_and_cross_group_are_refused() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let assignments: Vec<_> = ["A", "B", "C", "D"].map(|name| member(name, &scene)).into();
    for groups in [
        json!([{"id":"one","members":["A","A"]}]),
        json!([{"id":"one","members":["A","B"]},{"id":"one","members":["C","D"]}]),
        json!([{"id":"one","members":["A","B"]},{"id":"two","members":["B","C"]}]),
        json!([{"id":"one","members":["A","missing"]}]),
    ] {
        assert!(parse(&document(assignments.clone(), groups)).is_err());
    }
    let mut duplicate = pair(&scene);
    duplicate["assignments"][1]["output"] = json!("A");
    assert!(parse(&duplicate).is_err());
}

#[test]
fn shared_config_group_id_member_and_document_bounds_are_enforced() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let assignments: Vec<_> = ["A", "B", "C", "D", "E"]
        .map(|name| member(name, &scene))
        .into();
    for members in [json!([]), json!(["A", "B", "C", "D", "E"])] {
        assert!(
            parse(&document(
                assignments.clone(),
                json!([{"id":"ok","members":members}])
            ))
            .is_err(),
            "invalid group members {members}"
        );
    }
    for id in [
        "".to_owned(),
        "x".repeat(65),
        "../group".into(),
        "space group".into(),
        "é".into(),
        ".hidden".into(),
    ] {
        assert!(
            parse(&document(
                assignments.clone(),
                json!([{"id":id,"members":["A","B"]}])
            ))
            .is_err()
        );
    }
    let valid = document(
        assignments.clone(),
        json!([{"id":"x".repeat(64),"members":["A","B","C","D"]}]),
    );
    assert!(parse(&valid).unwrap().plan().is_ok());
    let many: Vec<_> = (0..32)
        .map(|index| member(&format!("O{index}"), &scene))
        .collect();
    // A running Shared process can retain one member after another detaches.
    let groups: Vec<_> = (0..32)
        .map(|index| json!({"id":format!("G{index}"),"members":[format!("O{index}")]}))
        .collect();
    let maximum = document(many, Value::Array(groups));
    let config = parse(&maximum).expect("one retained group per output fits");
    let plan = config.plan().expect("singleton groups can be planned");
    assert_eq!(plan.groups.len(), 32);
    assert!(plan.groups.iter().all(|group| group.members.len() == 1));
    let mut bytes = serde_json::to_vec(&maximum).unwrap();
    let mut too_many = maximum;
    too_many["groups"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"extra","members":["O0"]}));
    let error = parse(&too_many).expect_err("33 groups must exceed the document limit");
    assert!(
        error
            .to_string()
            .contains("shared config exceeds 32 groups"),
        "{error:#}"
    );
    bytes.resize(MAX_BYTES, b' ');
    assert!(Config::parse_shared_v2(&bytes).is_ok());
    bytes.push(b' ');
    let error = Config::parse_shared_v2(&bytes).expect_err("document exceeds the byte limit");
    assert!(
        error.to_string().contains("config exceeds 1 MiB"),
        "{error:#}"
    );
}

#[test]
fn shared_config_coincident_project_does_not_implicitly_group_outputs() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let mut value = pair(&scene);
    value["groups"] = json!([]);
    let config = parse(&value).unwrap();
    let plan = config.plan().unwrap();
    assert!(plan.groups.is_empty());
    assert_eq!(plan.independent.len(), 2);
}

/// The machine-readable refusal of a plan (`SharedRefusal::code`).
fn refusal_code(config: &SharedConfig) -> Option<&'static str> {
    let error = config.plan().expect_err("plan must refuse");
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<SharedRefusal>())
        .map(|refusal| refusal.code)
}

/// Scene, Video and Web are planned into groups (decision `shared/web-groups`);
/// other kinds and Web settings on a non-Web assignment are refused before
/// any preparation.
#[test]
fn shared_config_grouped_kind_and_backend_settings_fail_before_preparation() {
    let fixture = Fixture::new();
    let web = fixture.project("web", "web");
    let plan = parse(&pair(&web)).unwrap();
    let plan = plan
        .plan()
        .expect("a pair of equal Web wallpapers is one group");
    assert_eq!(plan.groups.len(), 1);
    assert_eq!(plan.groups[0].members.len(), 2);
    assert!(plan.independent.is_empty());
    // An Application project is refused already by the resolver.
    let application = fixture.project("application", "application");
    assert!(parse(&pair(&application)).unwrap().plan().is_err());
    let scene = fixture.project("scene", "scene");
    let mut web_options = pair(&scene);
    web_options["assignments"][1]["web"] = json!({"timezone":"UTC"});
    assert_eq!(
        refusal_code(&parse(&web_options).unwrap()),
        Some("unsupported-kind")
    );
}

/// Web settings and the pointer switch are part of a Web recipe: one browser
/// instance has one sandbox profile and one input policy for all its outputs.
/// Absent settings are the default settings. A Scene does not take the
/// pointer per output, so its switch stays out of its recipe.
#[test]
fn shared_config_web_groups_only_equal_web_settings_and_pointer() {
    let fixture = Fixture::new();
    let web = fixture.project("web", "web");
    let differs = |change: &dyn Fn(&mut Value), field: &str| {
        let mut value = pair(&web);
        change(&mut value);
        let error = parse(&value).unwrap().plan().expect_err(field);
        assert!(format!("{error:#}").contains(field), "{error:#}");
        assert_eq!(
            refusal_code(&parse(&value).unwrap()),
            None,
            "a recipe difference is not a refusal of the wallpaper"
        );
    };
    differs(
        &|value| value["assignments"][1]["web"] = json!({"timezone":"UTC"}),
        "web settings differ",
    );
    differs(
        &|value| value["assignments"][1]["web"] = json!({"renderer_policy":"software"}),
        "web settings differ",
    );
    differs(
        &|value| value["assignments"][1]["pointer"] = json!(false),
        "pointer setting differs",
    );
    let mut value = pair(&web);
    value["assignments"][0]["web"] = json!({});
    value["assignments"][1]["web"] = json!({"renderer_policy":"hardware"});
    let plan = parse(&value).unwrap();
    assert_eq!(
        plan.plan()
            .expect("default settings are absent settings")
            .groups
            .len(),
        1
    );
    let scene = fixture.project("scene", "scene");
    let mut value = pair(&scene);
    value["assignments"][1]["pointer"] = json!(false);
    let plan = parse(&value).unwrap();
    assert_eq!(
        plan.plan()
            .expect("a Scene recipe ignores the pointer switch")
            .groups
            .len(),
        1
    );
}

/// Video is planned like Scene: one group, one source, one specification;
/// the manager hosts no Video sound (the group process plays its one stream).
#[test]
fn shared_config_video_group_plans_one_source_without_hosted_audio() {
    let fixture = Fixture::new();
    let video = fixture.project("video", "video");
    let config = parse(&pair(&video)).unwrap();
    let plan = config.plan().expect("a Video group is planned");
    assert_eq!(plan.groups.len(), 1);
    assert!(plan.independent.is_empty());
    assert_eq!(plan.groups[0].members.len(), 2);
    assert_eq!(
        plan.groups[0].source.project().kind(),
        wlr_content::ProjectKind::Video
    );
    // Sound is the wallpaper's, never part of the recipe: the Video group
    // plays its own stream, a Scene group's sound is hosted by the manager.
    let loud = crate::config::WallpaperAudio {
        volume: 40,
        ..Default::default()
    };
    let specification = config.specifications().pop().unwrap();
    assert!(!specification.hosted_audio(&loud).unwrap());
    let scene = fixture.project("scene", "scene");
    let scene = parse(&pair(&scene)).unwrap();
    let specification = scene.specifications().pop().unwrap();
    assert!(specification.hosted_audio(&loud).unwrap());
    assert!(
        !specification
            .hosted_audio(&crate::config::WallpaperAudio::default())
            .unwrap(),
        "a silent wallpaper hosts no sound"
    );
}

#[test]
fn shared_config_equivalent_distinct_presets_use_existing_effective_property_resolver() {
    let fixture = Fixture::new();
    let base = fixture.project("base", "scene");
    let a = fixture.preset("preset-a", json!({"flag":true}));
    let b = fixture.preset("preset-b", json!({"flag":true}));
    let mut first = member("A", &a);
    first["dependencies"] = json!([["base", base]]);
    let mut second = member("B", &b);
    second["dependencies"] = first["dependencies"].clone();
    second["fps"] = json!(15);
    let config = parse(&document(
        vec![first, second],
        json!([{"id":"presets","members":["A","B"]}]),
    ))
    .unwrap();
    let plan = config.plan().unwrap();
    assert_eq!(
        plan.groups[0].source.properties().definitions()["flag"].value(),
        Some(&json!(true))
    );
    assert!(plan.groups[0].source.value_import_origin("flag").is_some());
    assert_ne!(
        plan.groups[0].members[0].project,
        plan.groups[0].members[1].project
    );
    assert_eq!(plan.groups[0].members[1].fps, 15);
    assert_eq!(
        plan.groups[0].source.base_root(),
        base.canonicalize().unwrap()
    );
}

#[test]
fn shared_config_same_paths_do_not_hide_changed_effective_property_snapshots() {
    let fixture = Fixture::new();
    let base = fixture.project("base", "scene");
    let preset = fixture.preset("preset", json!({"flag":true}));
    let mut value = pair(&preset);
    for member in value["assignments"].as_array_mut().unwrap() {
        member["dependencies"] = json!([["base", base]]);
    }
    let config = parse(&value).unwrap();
    let first = &config.assignments.assignments[0];
    let other = &config.assignments.assignments[1];
    let old = crate::project_selection::resolve(&first.project, &first.dependencies).unwrap();
    grouped_imports(first, &old).unwrap();
    fs::write(
        preset.join("project.json"),
        br#"{"dependency":"base","preset":{"flag":false}}"#,
    )
    .unwrap();
    let changed = crate::project_selection::resolve(&other.project, &other.dependencies).unwrap();
    assert_eq!(old.base_root(), changed.base_root());
    assert_eq!(first.project, other.project);
    assert!(compatible_recipe(first, &old, other, &changed).is_err());
}

#[test]
fn shared_config_available_source_and_presentation_contract_mismatches_refuse() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    for (key, value) in [
        ("assets", json!("/different/assets")),
        (
            "dependencies",
            json!([["unused", "/explicit/allowed-root"]]),
        ),
        ("presentation_mode", json!("fixed")),
    ] {
        let mut value2 = pair(&scene);
        value2["assignments"][1][key] = value;
        assert!(parse(&value2).unwrap().plan().is_err(), "mismatch {key}");
    }
    let different_base = fixture.project("other", "scene");
    let mut value = pair(&scene);
    value["assignments"][1]["project"] = json!(different_base);
    assert!(parse(&value).unwrap().plan().is_err());
}

/// One process and one media clock show a group: members share one rate.
#[test]
fn shared_config_members_must_share_one_playback_rate() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let mut value = pair(&scene);
    value["assignments"][0]["playback_rate"] = json!(2);
    value["assignments"][1]["playback_rate"] = json!(2);
    assert!(parse(&value).unwrap().plan().is_ok(), "equal rates");
    value["assignments"][1]["playback_rate"] = json!(1.5);
    let error = parse(&value).unwrap().plan().expect_err("different rates");
    assert!(
        format!("{error:#}").contains("playback rate differs"),
        "{error:#}"
    );
    // Normal speed written as 1 and an absent key are the same rate.
    value["assignments"][0]["playback_rate"] = json!(1);
    value["assignments"][1]
        .as_object_mut()
        .unwrap()
        .remove("playback_rate");
    assert!(parse(&value).unwrap().plan().is_ok(), "1 and absent");
}

#[test]
fn shared_config_import_namespace_is_compared_even_for_equal_texture_values() {
    let fixture = Fixture::new();
    let base = fixture.project("base", "scene");
    fs::write(base.join("project.json"),br#"{"type":"scene","file":"scene.json","general":{"properties":{"picture":{"type":"scenetexture","value":""}}}}"#).unwrap();
    let a = fixture.preset("a", json!({"picture":"files/same.png"}));
    let b = fixture.preset("b", json!({"picture":"files/same.png"}));
    for (root, bytes) in [(&a, b"one".as_slice()), (&b, b"different".as_slice())] {
        fs::create_dir(root.join("files")).unwrap();
        fs::write(root.join("files/same.png"), bytes).unwrap();
    }
    let mut first = member("A", &a);
    first["dependencies"] = json!([["base", base]]);
    let mut second = member("B", &a);
    second["dependencies"] = first["dependencies"].clone();
    let value = document(
        vec![first, second],
        json!([{"id":"imports","members":["A","B"]}]),
    );
    assert!(
        parse(&value).unwrap().plan().is_ok(),
        "same winning import namespace is a compatible recipe, not immutable bytes proof"
    );
    let mut different = value.clone();
    different["assignments"][1]["project"] = json!(b);
    let error = parse(&different).unwrap().plan().unwrap_err();
    assert!(format!("{error:#}").contains("import closure differs"));
    fs::remove_file(a.join("files/same.png")).unwrap();
    assert!(
        parse(&value).unwrap().plan().is_err(),
        "unknown/missing closure must refuse"
    );
}

#[test]
fn shared_config_unknown_or_auto_policy_is_not_invented_or_ignored() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    for key in ["clock", "seed", "quality", "backend", "group"] {
        let mut value = pair(&scene);
        value["assignments"][0][key] = json!("unknown");
        assert!(parse(&value).is_err());
    }
    for key in ["strategy", "mode", "clock", "seed"] {
        let mut value = pair(&scene);
        value["groups"][0][key] = json!("auto");
        assert!(parse(&value).is_err());
    }
}

#[test]
fn shared_config_members_may_choose_fps_mode_independently() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let mut a = member("A", &scene);
    a["fps_mode"] = json!("refresh-divisor");
    a["divisor"] = json!(2);
    let value = document(
        vec![a, member("B", &scene)],
        json!([{"id":"scene.one","members":["A","B"]}]),
    );
    let config = parse(&value).unwrap();
    let modes: Vec<_> = config
        .assignments()
        .iter()
        .map(|assignment| (assignment.output.as_str(), assignment.fps_mode))
        .collect();
    assert_eq!(
        modes,
        [
            (
                "A",
                wlr_platform::FpsMode::RefreshDivisor(
                    wlr_platform::RefreshDivisor::new(2).unwrap()
                )
            ),
            ("B", wlr_platform::FpsMode::Cap)
        ]
    );
    assert_eq!(
        config.plan().unwrap().groups.len(),
        1,
        "mode is per output, not a recipe"
    );
    let mut bad = value.clone();
    bad["assignments"][0]["fps_mode"] = json!("adaptive");
    assert!(parse(&bad).is_err());
    let bytes = config.encode().unwrap();
    let saved: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        saved["version"],
        crate::config::document_version(),
        "the plan uses the current version"
    );
    assert_eq!(parse(&saved).unwrap(), config);
}

/// One process renders a group's canvas: `fit` and `position` are one value
/// for the whole group, compared in `compatible_recipe`.
#[test]
fn shared_config_members_with_different_fit_or_position_refuse() {
    let fixture = Fixture::new();
    let scene = fixture.project("base", "scene");
    let mut same = pair(&scene);
    for member in [0, 1] {
        same["assignments"][member]["fit"] = json!("contain");
    }
    assert_eq!(parse(&same).unwrap().plan().unwrap().groups.len(), 1);
    for (key, value) in [("fit", json!("stretch")), ("position", json!([0, 0]))] {
        let mut different = pair(&scene);
        different["assignments"][1][key] = value;
        let error = parse(&different).unwrap().plan().unwrap_err();
        assert!(
            format!("{error:#}").contains("fit/position differs"),
            "{key}: {error:#}"
        );
    }
}

/// Review K6-2a: one truth for "the same recipe". On a corpus of pairs that
/// both pass the Shared admission, `compatible_recipe` accepts a pair exactly
/// when their `recipe_identity` (the refusal cache key) is equal, so a new
/// condition in one cannot silently part them.
#[test]
fn compatible_recipe_accepts_exactly_the_pairs_with_one_recipe_identity() {
    let fixture = Fixture::new();
    let base = fixture.project("base", "scene");
    fs::write(
        base.join("project.json"),
        serde_json::to_vec(
            &json!({"type":"scene","file":"scene.json","general":{"properties":{
            "flag":{"type":"bool","value":false},
            "picture":{"type":"scenetexture","value":""}}}}),
        )
        .unwrap(),
    )
    .unwrap();
    let on = fixture.preset("on", json!({"flag":true}));
    let alias = fixture.preset("alias", json!({"flag":true}));
    let off = fixture.preset("off", json!({"flag":false}));
    let one = fixture.preset("one", json!({"picture":"files/same.png"}));
    let other = fixture.preset("other", json!({"picture":"files/same.png"}));
    for (root, bytes) in [(&one, b"one".as_slice()), (&other, b"two".as_slice())] {
        fs::create_dir(root.join("files")).unwrap();
        fs::write(root.join("files/same.png"), bytes).unwrap();
    }
    let extra = fixture.project("extra", "scene");
    let assets = fixture.root.join("assets");
    fs::create_dir(&assets).unwrap();
    let assignment = |output: &str, project: &Path| {
        let mut value = member(output, project);
        value["dependencies"] = json!([["base", base]]);
        Config::parse(&serde_json::to_vec(&json!({"version":11,"assignments":[value]})).unwrap())
            .unwrap()
            .assignments
            .remove(0)
    };
    let changed = |change: &dyn Fn(&mut Assignment)| {
        let mut changed = assignment("B", &on);
        change(&mut changed);
        changed
    };
    let web = fixture.project("web", "web");
    let web_assignment = |change: &dyn Fn(&mut Assignment)| {
        let mut changed = assignment("B", &web);
        changed.dependencies.clear();
        change(&mut changed);
        changed
    };
    let corpus = vec![
        assignment("A", &on),
        changed(&|a| a.fps = 15),
        changed(&|a| a.video_color = crate::video::VideoColor::Cpu),
        assignment("B", &alias),
        assignment("B", &off),
        assignment("B", &one),
        assignment("C", &one),
        assignment("B", &other),
        changed(&|a| a.fit = wlr_control::protocol::Fit::Contain),
        changed(&|a| a.position = wlr_control::protocol::Position::new(0.2, 0.3).unwrap()),
        changed(&|a| {
            a.playback_rate = wlr_control::protocol::PlaybackRate::from_hundredths(150);
        }),
        changed(&|a| a.presentation_mode = crate::presentation::Mode::Fixed),
        changed(&|a| a.assets = Some(assets.clone())),
        changed(&|a| {
            a.dependencies.insert("extra".into(), extra.clone());
        }),
        // A Scene ignores the pointer switch in its recipe.
        changed(&|a| a.pointer = false),
        web_assignment(&|_| {}),
        web_assignment(&|a| a.web = Some(crate::config::WebSettings::default())),
        web_assignment(&|a| {
            a.web = Some(crate::config::WebSettings {
                timezone: Some("UTC".into()),
                ..Default::default()
            });
        }),
        web_assignment(&|a| {
            a.web = Some(crate::config::WebSettings {
                renderer_policy: crate::config::WebRendererPolicy::Software,
                ..Default::default()
            });
        }),
        web_assignment(&|a| a.pointer = false),
    ];
    let resolved: Vec<_> = corpus
        .iter()
        .map(|a| crate::project_selection::resolve_assignment(a).unwrap())
        .collect();
    let mut accepted = 0;
    for (i, (first, source)) in corpus.iter().zip(&resolved).enumerate() {
        for (j, (other, candidate)) in corpus.iter().zip(&resolved).enumerate() {
            if grouped_imports(first, source).is_err() || grouped_imports(other, candidate).is_err()
            {
                continue;
            }
            let compatible = compatible_recipe(first, source, other, candidate).is_ok();
            let same = recipe_identity(first, source) == recipe_identity(other, candidate);
            assert_eq!(compatible, same, "pair {i}/{j}: {first:?} / {other:?}");
            accepted += usize::from(compatible);
        }
    }
    // The corpus has both kinds: equal recipes (alias, fps, output, Scene
    // pointer, default Web settings) and differing ones.
    assert!(accepted > corpus.len() && accepted < corpus.len() * corpus.len());
}
