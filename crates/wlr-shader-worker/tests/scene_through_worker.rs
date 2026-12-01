//! The public scene loader compiles authored shaders through the real isolated
//! worker binary exactly as through the pure in-process compiler step.
#[path = "../../wlr-content/tests/support/shader_host.rs"]
mod shader_host;
#[path = "../../wlr-content/tests/support/text_effects.rs"]
mod text;

use std::path::Path;
use std::time::{Duration, Instant};

use wlr_content::{ContentError, ImageEffect, Scene, SceneLoadOptions};
use wlr_shader_worker::ShaderWorkerLauncher;

fn worker() -> ShaderWorkerLauncher<'static> {
    ShaderWorkerLauncher::new(Path::new(env!("CARGO_BIN_EXE_wlr-shader-worker")))
}

fn authored(scene: &Scene) -> &wlr_content::AuthoredPass {
    let [image] = scene.images.as_slice() else {
        panic!("one text layer")
    };
    let [ImageEffect::AuthoredPass(pass)] = image.effects.as_slice() else {
        panic!("one authored pass")
    };
    pass
}

#[test]
fn scene_authored_pass_compiles_in_the_worker_identically_to_the_pure_step() {
    let fixture = text::Fixture::new("worker-differential", true);
    let isolated = fixture
        .load(&worker())
        .expect("real worker compiles the pass");
    let reference = fixture
        .load(&shader_host::InProcess)
        .expect("pure step compiles the pass");
    let (isolated, reference) = (authored(&isolated), authored(&reference));
    assert_eq!(
        isolated.program.route,
        wlr_content::shader::model::CompilerRoute::NagaGlsl
    );
    assert!(!isolated.program.fragment.wgsl.is_empty());
    for (a, b) in [
        (&isolated.program.vertex, &reference.program.vertex),
        (&isolated.program.fragment, &reference.program.fragment),
    ] {
        assert_eq!(a.wgsl, b.wgsl);
        assert_eq!(a.entry_point, b.entry_point);
        assert_eq!(
            serde_json::to_value(&a.bindings).unwrap(),
            serde_json::to_value(&b.bindings).unwrap()
        );
    }
    assert_eq!(
        isolated.pipeline.source_sha256,
        reference.pipeline.source_sha256
    );
    assert_eq!(isolated.output_extent, reference.output_extent);
}

#[test]
fn scene_cancellation_and_missing_worker_are_ordinary_material_errors() {
    let fixture = text::Fixture::new("worker-refusals", true);
    let metadata = wlr_content::load_project(&fixture.0).unwrap();
    let cancelled = SceneLoadOptions {
        shader_host: &worker(),
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| true,
    };
    assert!(matches!(
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &cancelled),
        Err(ContentError::Invalid { reason, .. }) if reason.contains("cancelled")
    ));
    let missing = ShaderWorkerLauncher::new(Path::new("/nonexistent/wlr-shader-worker"));
    let options = SceneLoadOptions {
        shader_host: &missing,
        deadline: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
    };
    assert!(matches!(
        wlr_content::load_scene_with_options(&fixture.0, None, &metadata, &options),
        Err(ContentError::Invalid { reason, .. }) if reason.contains("shader worker spawn")
    ));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "scene_through_worker/pool.rs"]
mod pool;
