use super::tests::{
    EPOCH, MOVE, Project, SIZE, gpu, load_live, load_live_with, shader_worker, square, step,
};
use std::time::Duration;

#[test]
fn unchanged_live_text_does_not_signal_a_visible_change() {
    let script = "export function update(v){ return engine.runtime < 1.0 ? 'A' : 'B'; }";
    let project = Project::new(serde_json::json!([
        {"text":{"value":"A","script":script},"font":"font.ttf","pointsize":12,"origin":"32 16 0"}
    ]));
    let (_, mut live) = load_live(&project);

    for runtime in [0.0, 0.2] {
        step(&mut live, runtime);
        assert!(!live.take_visible_change(), "unchanged A at {runtime}");
    }
    step(&mut live, 1.0);
    step(&mut live, 1.2);
    assert!(
        live.take_visible_change(),
        "the transition survives an unchanged reply"
    );
    assert!(
        !live.take_visible_change(),
        "the transition is reported once"
    );
    step(&mut live, 1.4);
    assert!(!live.take_visible_change(), "unchanged B");
    assert_eq!(live.frozen(), None);
}

#[test]
fn each_live_layer_move_signals_a_visible_change() {
    let project = Project::new(serde_json::json!([square(MOVE)]));
    let (_, mut live) = load_live(&project);

    for runtime in [0.2, 0.4, 0.6] {
        step(&mut live, runtime);
        assert!(live.take_visible_change(), "layer moved at {runtime}");
        assert!(
            !live.take_visible_change(),
            "move at {runtime} was reported once"
        );
    }
    assert_eq!(live.frozen(), None);
}

fn constant_project(expression: &str) -> Project {
    let script = format!(
        "export function init(v){{ return 1; }} export function update(v){{ return {expression}; }}"
    );
    let project = Project::new(serde_json::json!([
        {"image":"models/sq.json","size":"8 8","origin":"8 16 0"}
    ]));
    project.write(
        "materials/sq.json",
        &serde_json::to_vec(&serde_json::json!({"passes":[{
            "shader":"gain", "textures":["white"],
            "constantshadervalues":{"gain":{"value":0.25,"script":script}}
        }]}))
        .unwrap(),
    );
    project.write(
        "shaders/gain.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    project.write(
        "shaders/gain.frag",
        b"uniform sampler2D g_Texture0;\nuniform float u_Gain; // {\"material\":\"gain\",\"default\":1}\nvarying vec2 v_TexCoord;\nvoid main(){ vec4 c = texSample2D(g_Texture0, v_TexCoord); gl_FragColor = vec4(c.rgb * u_Gain, c.a); }",
    );
    project
}

#[test]
fn scripted_constant_requests_frames_only_when_its_uniform_changes() {
    let gpu = gpu();
    let shader_worker = shader_worker();
    for (expression, expected) in [
        ("1 + 1e-9*Math.sin(engine.runtime)", [(false, false); 3]),
        (
            "engine.runtime < 0.3 ? 0.75 : 0.5 + 1e-9*Math.sin(engine.runtime)",
            [(true, true), (true, true), (false, true)],
        ),
    ] {
        let project = constant_project(expression);
        let (scene, mut live) = load_live_with(&project, Some(&shader_worker));
        assert_eq!(live.constants.len(), 1, "the gain uniform is bound");
        let program = live.constants[0].program;
        let mut renderer =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("gain renderer");
        live.attach();
        live.commit(&mut renderer, &gpu);
        let value = |live: &super::LiveScripts| {
            let Some(wlr_script::ScriptValue::Number(value)) =
                live.state.outcome().programs[program].value.as_ref()
            else {
                panic!("the gain program returns a scalar");
            };
            *value
        };
        let mut previous = value(&live);
        // Leave the writes pending so the last reply also compares to a queued value.
        for (runtime, (changes_uniform, pending)) in [0.2, 0.4, 0.6].into_iter().zip(expected) {
            step(&mut live, runtime);
            let current = value(&live);
            assert_ne!(current, previous, "f64 result changed at {runtime}");
            previous = current;
            assert_eq!(
                live.take_visible_change(),
                changes_uniform,
                "{expression} at {runtime}"
            );
            assert_eq!(live.pending_constants.contains(&program), pending);
        }
        assert_eq!(live.frozen(), None);
        live.commit(&mut renderer, &gpu);

        let mut reconnected =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm)
                .expect("fresh gain renderer");
        let contents = |renderer: &mut wlr_render::SceneRenderer| {
            renderer.capture(&gpu, SIZE, Duration::ZERO, EPOCH).unwrap()
        };
        let authored = contents(&mut reconnected);
        live.attach();
        live.commit(&mut reconnected, &gpu);
        let restored = contents(&mut reconnected);
        assert_ne!(
            restored, authored,
            "restore writes the script value over authored gain"
        );
        assert_eq!(restored, contents(&mut renderer));
    }
}
