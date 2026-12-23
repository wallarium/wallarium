use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{Value, json};

use super::*;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new(project: Value) -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-audio-reactivity-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let fixture = Self(root);
        fixture.json("project.json", &project);
        fixture
    }

    fn scene(objects: Value) -> Self {
        let fixture = Self::new(json!({"type":"scene","file":"scene.json",
            "general":{"properties":{"bars":{"type":"bool","value":false}}}}));
        fixture.json(
            "scene.json",
            &json!({"general": {"orthogonalprojection": {"width": 8, "height": 8}},
            "objects": objects}),
        );
        fixture
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn json(&self, name: &str, value: &Value) {
        self.write(name, &serde_json::to_vec(value).unwrap());
    }

    fn analyse(&self) -> AudioReactivity {
        let resolved = crate::resolve_project(&self.0, &BTreeMap::new()).unwrap();
        audio_reactivity(&resolved, None).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn particle(name: &str) -> AudioReactivity {
    AudioReactivity::Reactive(AudioReader::Particle { asset: name.into() })
}

#[test]
fn video_is_never_reactive() {
    let fixture = Fixture::new(json!({"type":"video","file":"v.mp4",
        "general":{"supportsaudioprocessing":true}}));
    assert!(!fixture.analyse().is_reactive());
}

#[test]
fn particle_emission_by_sound_is_reactive_also_in_children_and_by_property() {
    let fixture = Fixture::scene(json!([{"particle":"particles/a.json"}]));
    fixture.json(
        "particles/a.json",
        &json!({"emitter":[{"audioprocessingmode":0}],"children":[{"name":"particles/b.json"}]}),
    );
    fixture.json("particles/b.json", &json!({"emitter":[{"rate":3}]}));
    assert!(!fixture.analyse().is_reactive());
    fixture.json(
        "particles/b.json",
        &json!({"emitter":[{"audioprocessingmode":3}]}),
    );
    assert_eq!(fixture.analyse(), particle("particles/b.json"));
    // Bound to a user property: its value decides; unknown means maybe.
    fixture.json(
        "particles/b.json",
        &json!({"emitter":[{"audioprocessingmode":{"user":"bars","value":1}}]}),
    );
    assert!(!fixture.analyse().is_reactive(), "property bars is false");
    fixture.json(
        "particles/b.json",
        &json!({"emitter":[{"audioprocessingmode":{"user":"missing","value":2}}]}),
    );
    assert_eq!(fixture.analyse(), particle("particles/b.json"));
}

#[test]
fn a_script_calling_register_audio_buffers_is_reactive() {
    let script = "export function update(v){ let a = engine.registerAudioBuffers(16); return v; }";
    let fixture = Fixture::scene(json!([{"origin":{"value":"0 0 0","script":script}}]));
    assert_eq!(
        fixture.analyse(),
        AudioReactivity::Reactive(AudioReader::Script)
    );
    let quiet = Fixture::scene(json!([{"origin":{"value":"0 0 0",
        "script":"export function update(v){ return v; }"}}]));
    assert!(!quiet.analyse().is_reactive());
}

#[test]
fn effect_shader_without_a_gating_combo_is_reactive() {
    let fixture = Fixture::scene(json!([{"image":"models/m.json",
        "effects":[{"file":"effects/bars/effect.json"}]}]));
    fixture.json("models/m.json", &json!({"material":"materials/m.json"}));
    fixture.json(
        "materials/m.json",
        &json!({"passes":[{"shader":"genericimage2"}]}),
    );
    fixture.json(
        "effects/bars/effect.json",
        &json!({"passes":[{"material":"materials/bars.json"}]}),
    );
    fixture.json(
        "materials/bars.json",
        &json!({"passes":[{"shader":"effects/bars"}]}),
    );
    fixture.write(
        "shaders/effects/bars.frag",
        b"uniform float g_Time;\nvoid main(){}",
    );
    assert!(!fixture.analyse().is_reactive());
    fixture.write(
        "shaders/effects/bars.frag",
        b"uniform float g_AudioSpectrum64Left[64];\nvoid main(){}",
    );
    assert_eq!(
        fixture.analyse(),
        AudioReactivity::Reactive(AudioReader::Shader {
            asset: "shaders/effects/bars.frag".into()
        })
    );
}

#[test]
fn web_reacts_by_flag_or_listener_in_page_or_local_script() {
    let flagged = Fixture::new(json!({"type":"web","file":"index.html",
        "general":{"supportsaudioprocessing":true}}));
    flagged.write("index.html", b"<html></html>");
    assert_eq!(
        flagged.analyse(),
        AudioReactivity::Reactive(AudioReader::WebFlag)
    );

    let page = Fixture::new(json!({"type":"web","file":"web/index.html"}));
    page.write(
        "web/index.html",
        b"<script src=\"https://cdn.example/x.js\"></script><SCRIPT type=module src='js/app.js?v=2'></SCRIPT>",
    );
    page.write("web/js/app.js", b"console.log(1)");
    assert!(!page.analyse().is_reactive());
    page.write(
        "web/js/app.js",
        b"window.wallpaperRegisterAudioListener(function(a){});",
    );
    assert_eq!(
        page.analyse(),
        AudioReactivity::Reactive(AudioReader::WebListener {
            asset: "web/js/app.js".into()
        })
    );
    page.write(
        "web/index.html",
        b"<script>wallpaperRegisterAudioListener(draw)</script>",
    );
    assert_eq!(
        page.analyse(),
        AudioReactivity::Reactive(AudioReader::WebListener {
            asset: "web/index.html".into()
        })
    );
}

#[test]
fn script_references_resolve_inside_the_package_only() {
    assert_eq!(
        script_sources("<script src=a.js></script><script>x</script><script src=\"b/c.js\">")
            .collect::<Vec<_>>(),
        ["a.js", "b/c.js"]
    );
    assert_eq!(
        relative_script("web", "../lib/x.js").as_deref(),
        Some("lib/x.js")
    );
    assert_eq!(relative_script("", "../x.js"), None);
    assert_eq!(relative_script("web", "/abs.js"), None);
    assert_eq!(relative_script("web", "http://x/y.js"), None);
}

#[test]
fn combo_default_comes_from_the_shader_declaration() {
    let source = "// [COMBO] {\"material\":\"m\",\"combo\":\"AUDIOPROCESSING\",\"default\":2}\n";
    assert_eq!(combo_default(source), Some(2.));
    assert_eq!(combo_default("// nothing"), None);
    assert_eq!(combo_value(Some(&json!({"AUDIOPROCESSING":"1"}))), Some(1.));
}
