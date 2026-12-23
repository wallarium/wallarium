//! Typed inspect without GPU: kind, title, verdict, property schemas, capabilities.

use super::*;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    fn new(metadata: serde_json::Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-inspect-json-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("project.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        Self(root)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn inspect_project(project: &Path) -> Result<Inspect> {
    inspect(project, &BTreeMap::new(), None, None, &StopToken::default())
}

#[test]
fn web_project_reports_title_typed_properties_and_pointer_support() {
    let project = Project::new(json!({"type":"web","file":"index.html","title":"Clock",
        "general":{"properties":{"showclock":{"type":"bool","value":true,"text":"Show clock"}}}}));
    let result = inspect_project(&project.0).unwrap();
    assert_eq!(result.kind, ProjectKind::Web);
    assert_eq!(result.title.as_deref(), Some("Clock"));
    assert_eq!(result.verdict, Verdict::Supported {});
    assert_eq!(result.properties.len(), 1);
    let schema = &result.properties[0];
    assert_eq!(schema.name, "showclock");
    assert_eq!(schema.kind, wlr_control::protocol::PropertyKind::Bool);
    assert_eq!(schema.text.as_deref(), Some("Show clock"));
    assert_eq!(
        schema.default,
        Some(wlr_control::protocol::PropertyValue::Bool(true))
    );
    assert_eq!(
        schema.value, None,
        "a project inspect has no effective values"
    );
    assert_eq!(result.preset, None);
    assert_eq!(result.capabilities.pointer, Support::Supported {});
    // Equal Web wallpapers share one browser; the pointer goes to each
    // output's own view, so it keeps no Web wallpaper apart.
    assert_eq!(
        result.capabilities.shared,
        wlr_control::protocol::SharedSupport::Supported {}
    );
    assert!(matches!(
        result.capabilities.playback_rate,
        PlaybackRateSupport::Unsupported { .. }
    ));
    // The offline `inspect --json` object is the result without `type`.
    let printed = serde_json::to_value(&result).unwrap();
    assert!(printed.get("type").is_none());
    assert_eq!(printed["verdict"], json!({"type":"supported"}));
}

#[test]
fn unity_webgl_project_has_a_supported_web_verdict() {
    let project = Project::new(json!({"type":"web","file":"index.html"}));
    std::fs::write(
        project.0.join("index.html"),
        "<script>UnityLoader.instantiate('game', 'build.json');</script>",
    )
    .unwrap();

    let result = inspect_project(&project.0).unwrap();
    assert_eq!(result.kind, ProjectKind::Web);
    assert_eq!(result.verdict, Verdict::Supported {});
}

#[test]
fn video_project_has_no_pointer_input() {
    let project = Project::new(json!({"type":"video","file":"clip.mp4"}));
    let result = inspect_project(&project.0).unwrap();
    assert_eq!(result.kind, ProjectKind::Video);
    assert_eq!(result.title, None);
    assert!(matches!(
        result.capabilities.pointer,
        Support::Unsupported { .. }
    ));
}

#[test]
fn scene_pointer_capability_distinguishes_parallax_plain_and_unreadable_content() {
    use wlr_control::protocol::SharedSupport;

    let scene = Project::new(json!({"type":"scene","file":"scene.json"}));
    let scene_file = scene.0.join("scene.json");
    let inspect_scene = || inspect_project(&scene.0).unwrap().capabilities;

    std::fs::write(
        &scene_file,
        br#"{"general":{"cameraparallax":true},"objects":[]}"#,
    )
    .unwrap();
    let capabilities = inspect_scene();
    assert_eq!(capabilities.pointer, Support::Supported {});
    assert!(matches!(
        capabilities.shared,
        SharedSupport::Unsupported { code, .. } if code == "pointer"
    ));

    std::fs::write(
        &scene_file,
        br#"{"general":{"orthogonalprojection":{"width":8,"height":8}},"objects":[]}"#,
    )
    .unwrap();
    let capabilities = inspect_scene();
    assert_eq!(
        capabilities.pointer,
        Support::Unsupported {
            reason: "the scene does not read pointer input".into(),
        }
    );
    assert_eq!(capabilities.shared, SharedSupport::Supported {});

    // The plan of the manager keeps such a scene separate, and so does this answer.
    std::fs::remove_file(&scene_file).unwrap();
    let capabilities = inspect_scene();
    assert!(matches!(
        capabilities.pointer,
        Support::Unsupported { reason }
            if reason.contains("pointer analysis failed:") && reason.contains("scene.json")
    ));
    assert!(matches!(
        capabilities.shared,
        SharedSupport::Unsupported { code, reason }
            if code == "unsupported-kind" && reason.contains("scene.json")
    ));
}

#[test]
fn a_scene_with_a_hidden_unreadable_layer_can_be_shared() {
    use wlr_control::protocol::SharedSupport;

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
    let capabilities = inspect_project(&root).unwrap().capabilities;
    assert_eq!(
        capabilities.pointer,
        Support::Unsupported {
            reason: "the scene does not read pointer input".into(),
        }
    );
    assert_eq!(capabilities.shared, SharedSupport::Supported {});
}

#[test]
fn scene_with_parented_particle_is_unsupported_content() {
    let scene = Project::new(json!({"type":"scene","file":"scene.json"}));
    std::fs::write(
        scene.0.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":64,"height":64}},
            "objects":[{"id":1,"name":"layer","image":"models/a.json"},
            {"id":2,"name":"sparks","particle":"particles/p.json","parent":1}]}"#,
    )
    .unwrap();

    let result = inspect_project(&scene.0).unwrap();
    let Verdict::Unsupported { code, reason } = result.verdict else {
        panic!("expected unsupported, got {:?}", result.verdict);
    };
    assert_eq!(code, "unsupported-content");
    assert!(reason.contains("parented particle object"), "{reason}");
    assert!(reason.contains("scene.json"), "{reason}");
}

#[test]
fn scene_with_malformed_scene_json_is_invalid_content() {
    let scene = Project::new(json!({"type":"scene","file":"scene.json"}));
    std::fs::write(scene.0.join("scene.json"), br#"{"objects":["#).unwrap();

    let result = inspect_project(&scene.0).unwrap();
    let Verdict::Unsupported { code, reason } = result.verdict else {
        panic!("expected unsupported, got {:?}", result.verdict);
    };
    assert_eq!(code, "invalid-content");
    assert!(reason.contains("scene.json"), "{reason}");
}

#[test]
fn loadable_scene_is_supported() {
    let scene = Project::new(json!({"type":"scene","file":"scene.json"}));
    let assets =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
    std::fs::write(
        scene.0.join("scene.json"),
        br#"{"general":{"orthogonalprojection":{"width":8,"height":8}},
            "objects":[{"image":"models/blue.json","origin":"4 4 0","size":"8 8"}]}"#,
    )
    .unwrap();

    let dependencies = BTreeMap::new();
    let stop = StopToken::default();
    let result = inspect(&scene.0, &dependencies, Some(&assets), None, &stop).unwrap();
    assert_eq!(result.verdict, Verdict::Supported {});
    let verdict = verdict(&scene.0, &dependencies, Some(&assets), None, &stop).unwrap();
    assert_eq!(verdict, result.verdict);
    assert_eq!(
        serde_json::to_string(&verdict).unwrap(),
        r#"{"type":"supported"}"#
    );
}

#[test]
fn application_project_is_an_unsupported_verdict_not_an_error() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let result = inspect_project(&root).unwrap();
    assert_eq!(result.kind, ProjectKind::Application);
    match result.verdict {
        Verdict::Unsupported { code, reason } => {
            assert_eq!(code, "application");
            assert!(reason.contains("application wallpapers execute external programs"));
        }
        other => panic!("expected unsupported, got {other:?}"),
    }
}

#[test]
fn verdict_of_application_project_matches_json_inspect() {
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let verdict = verdict(&root, &BTreeMap::new(), None, None, &StopToken::default()).unwrap();
    assert_eq!(verdict, inspect_project(&root).unwrap().verdict);
    assert!(matches!(verdict, Verdict::Unsupported { code, .. } if code == "application"));
}

#[test]
fn video_verdict_ignores_shader_worker_path() {
    let project = Project::new(json!({"type":"video","file":"clip.mp4"}));
    let verdict = verdict(
        &project.0,
        &BTreeMap::new(),
        None,
        Some(Path::new("relative-worker")),
        &StopToken::default(),
    )
    .unwrap();
    assert_eq!(verdict, Verdict::Supported {});
}

#[test]
fn cli_rejects_multiple_modes_or_shader_workers() {
    for (args, reason) in [
        (
            &["--json", "project", "--verdict"][..],
            "exactly one of --json or --verdict",
        ),
        (
            &[
                "--verdict",
                "project",
                "--shader-worker",
                "/worker",
                "--shader-worker",
                "/worker",
            ],
            "--shader-worker supplied more than once",
        ),
    ] {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let error = cli(&args).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn unreadable_project_is_an_error() {
    let error = inspect_project(Path::new("/nonexistent-wlr-inspect-json")).unwrap_err();
    assert!(format!("{error:#}").contains("wallpaper /nonexistent-wlr-inspect-json"));
    let project = Project::new(json!({"type":"scene"}));
    assert!(inspect_project(&project.0).is_err());
}

#[test]
fn every_schema_kind_converts_to_the_wire_schema() {
    use wlr_control::protocol::{ComboValue, PropertyKind};
    let project = Project::new(
        json!({"type":"web","file":"index.html","general":{"properties":{
            "mode":{"type":"combo","value":1,"order":1,
                "options":[{"label":"One","value":1},{"label":"Two","value":"2"}]},
            "name":{"type":"textinput","value":"x","order":2},
            "file":{"type":"file","order":3},
            "about":{"type":"text","text":"About","order":4},
            "section":{"type":"group","order":5},
            "label":{"text":"No type","order":6},
            "fancy":{"type":"Fancy","value":[1,2],"order":7}
        }}}),
    );
    let result = inspect_project(&project.0).unwrap();
    let kinds: Vec<_> = result.properties.iter().map(|p| p.kind.clone()).collect();
    assert_eq!(
        kinds,
        [
            PropertyKind::Combo,
            PropertyKind::TextInput,
            PropertyKind::File,
            PropertyKind::Text,
            PropertyKind::Group,
            PropertyKind::Untyped,
            PropertyKind::Unknown("Fancy".into()),
        ]
    );
    let mode = &result.properties[0];
    assert_eq!(mode.options.len(), 2);
    assert_eq!(mode.options[0].label.as_deref(), Some("One"));
    assert_eq!(mode.options[1].value, ComboValue::Text("2".into()));
    assert_eq!(result.properties[6].raw_default, Some(json!([1, 2])));
}

/// Decision `protocol/inspect-property-schema`: what project.json says about
/// a file, a directory and a slider reaches the wire schema, and a property
/// of an unknown type keeps its whole definition.
#[test]
fn property_schema_carries_file_type_directory_mode_editable_and_unknown_definition() {
    let fancy =
        json!({"type":"usershortcut","text":"Open","value":"ctrl+o","order":4,"extra":[1,2]});
    let project = Project::new(
        json!({"type":"web","file":"index.html","general":{"properties":{
            "clip":{"type":"file","fileType":"video","text":"Clip","order":1},
            "photos":{"type":"directory","mode":"fetchall","text":"Photos","order":2},
            "speed":{"type":"slider","min":0,"max":10,"value":3,"editable":true,
                "condition":"clip.value != ''","order":3},
            "open":fancy
        }}}),
    );
    let result = inspect_project(&project.0).unwrap();
    let by_name = |name: &str| {
        result
            .properties
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("{name}"))
    };
    let clip = by_name("clip");
    assert_eq!(clip.file_type.as_deref(), Some("video"));
    assert_eq!(clip.authored, None, "a known kind is typed");
    assert_eq!(by_name("photos").mode.as_deref(), Some("fetchall"));
    let speed = by_name("speed");
    assert_eq!(speed.editable, Some(true));
    assert_eq!((speed.min, speed.max), (Some(0.0), Some(10.0)));
    assert_eq!(speed.condition.as_deref(), Some("clip.value != ''"));
    assert_eq!(speed.order, Some(3));
    let open = by_name("open");
    assert_eq!(
        open.kind,
        wlr_control::protocol::PropertyKind::Unknown("usershortcut".into())
    );
    assert_eq!(open.authored.as_ref(), Some(&fancy));
}

#[test]
fn shared_capability_comes_from_the_group_content_check() {
    use wlr_control::protocol::SharedSupport;
    for (kind, file) in [
        ("scene", "scene.json"),
        ("video", "clip.mp4"),
        ("web", "index.html"),
    ] {
        let project = Project::new(json!({"type":kind,"file":file}));
        std::fs::write(
            project.0.join("scene.json"),
            br#"{"general":{"orthogonalprojection":{"width":8,"height":8}},"objects":[]}"#,
        )
        .unwrap();
        let result = inspect_project(&project.0).unwrap();
        assert_eq!(
            result.capabilities.shared,
            SharedSupport::Supported {},
            "{kind}"
        );
    }

    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let result = inspect_project(&root).unwrap();
    assert!(matches!(
        result.capabilities.shared,
        SharedSupport::Unsupported { ref code, .. } if code == "unsupported-wallpaper"
    ));
    let printed = serde_json::to_value(&result).unwrap();
    assert_eq!(printed["capabilities"]["shared"]["type"], "unsupported");
}

/// Decision `audio/reactivity-static-file-check`: `audio_reactive` is the static analysis the manager uses.
#[test]
fn audio_reactive_capability_follows_the_static_analysis() {
    let reactive = |project: &Project| {
        serde_json::to_value(
            inspect_project(&project.0)
                .unwrap()
                .capabilities
                .audio_reactive,
        )
        .unwrap()
    };
    let video = Project::new(json!({"type":"video","file":"clip.mp4"}));
    assert_eq!(
        reactive(&video),
        json!({"type":"unsupported","reason":"a video does not read the sound spectrum"})
    );
    let web = Project::new(json!({"type":"web","file":"index.html"}));
    std::fs::write(web.0.join("index.html"), "<script>draw()</script>").unwrap();
    assert_eq!(reactive(&web)["type"], "unsupported");
    std::fs::write(
        web.0.join("index.html"),
        "<script>window.wallpaperRegisterAudioListener(draw)</script>",
    )
    .unwrap();
    assert_eq!(reactive(&web), json!({"type":"supported"}));
    let scene = Project::new(json!({"type":"scene","file":"scene.json"}));
    std::fs::write(
        scene.0.join("scene.json"),
        r#"{"general":{"orthogonalprojection":{"width":8,"height":8}},
            "objects":[{"name":"t","origin":{"value":"0 0 0",
            "script":"export function update(v){engine.registerAudioBuffers(16);return v;}"}}]}"#,
    )
    .unwrap();
    assert_eq!(reactive(&scene), json!({"type":"supported"}));
    std::fs::write(
        scene.0.join("scene.json"),
        r#"{"general":{"orthogonalprojection":{"width":8,"height":8}},"objects":[]}"#,
    )
    .unwrap();
    assert_eq!(
        reactive(&scene),
        json!({"type":"unsupported","reason":"the scene reads no sound spectrum"})
    );
}

/// `capabilities.fit`: Scene and Video take every mode, Web and Application
/// only the default, with the code the manager refuses with.
#[test]
fn fit_capability_by_kind() {
    use wlr_control::protocol::{Fit, FitSupport};
    for (kind, file) in [("scene", "scene.json"), ("video", "clip.mp4")] {
        let project = Project::new(json!({"type":kind,"file":file}));
        let result = inspect_project(&project.0).unwrap();
        assert_eq!(
            result.capabilities.fit,
            FitSupport::Supported {
                modes: vec![Fit::Cover, Fit::Contain, Fit::Stretch]
            },
            "{kind}"
        );
    }
    let web = Project::new(json!({"type":"web","file":"index.html"}));
    let result = inspect_project(&web.0).unwrap();
    assert!(matches!(
        &result.capabilities.fit,
        FitSupport::Unsupported { code, .. } if code == "web-unsupported"
    ));
    let printed = serde_json::to_value(&result).unwrap();
    assert_eq!(printed["capabilities"]["fit"]["type"], "unsupported");
    assert_eq!(printed["capabilities"]["fit"]["code"], "web-unsupported");
    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let result = inspect_project(&root).unwrap();
    assert!(matches!(
        result.capabilities.fit,
        FitSupport::Unsupported { ref code, .. } if code == "unsupported-wallpaper"
    ));
}

#[test]
fn playback_rate_capability_carries_the_range_or_the_refusal_code() {
    let cases = [
        (
            json!({"type":"scene","file":"scene.json"}),
            json!({"type":"supported","min":0.25,"max":4.0,"step":0.01}),
        ),
        (
            json!({"type":"video","file":"clip.mp4"}),
            json!({"type":"supported","min":0.25,"max":2.0,"step":0.01}),
        ),
    ];
    for (metadata, expected) in cases {
        let project = Project::new(metadata.clone());
        let result = inspect_project(&project.0).unwrap();
        let printed = serde_json::to_value(&result).unwrap();
        assert_eq!(
            printed["capabilities"]["playback_rate"], expected,
            "{metadata}"
        );
    }
    let web = Project::new(json!({"type":"web","file":"index.html"}));
    let printed = serde_json::to_value(inspect_project(&web.0).unwrap()).unwrap();
    let rate = &printed["capabilities"]["playback_rate"];
    assert_eq!(rate["type"], "unsupported");
    assert_eq!(rate["code"], "web-unsupported");
    assert!(
        rate["reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty())
    );

    let root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application/poison-package");
    let printed = serde_json::to_value(inspect_project(&root).unwrap()).unwrap();
    assert_eq!(
        printed["capabilities"]["playback_rate"]["code"],
        "kind-unsupported"
    );
}
