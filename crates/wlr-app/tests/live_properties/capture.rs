//! Worker inbox controls (CPU) and an explicit GPU capture proof of a change
//! in place against a fresh preparation with the same value.
use super::*;
use serde_json::json;
use wlr_content::ComboValue;

#[test]
fn inbox_accepts_typed_increasing_changes_and_keeps_applied_values() {
    let mut inbox = PropertyInbox::default();
    let change = |revision: u64, name: &str| PropertyChange {
        revision,
        name: name.into(),
        value: PropertyValue::Bool(true),
    };
    inbox.push(&change(1, "a").command()).unwrap();
    inbox.push(&change(2, "b").command()).unwrap();
    assert!(inbox.push(&change(2, "c").command()).is_err(), "stale");
    assert!(
        inbox
            .push(&json!({"revision":3,"name":"a","value":true}))
            .is_err(),
        "untyped"
    );
    assert!(
        inbox
            .push(&json!({"revision":3,"name":"a","value":{"type":"bool","value":true},"x":1}))
            .is_err(),
        "unknown field"
    );
    let taken = inbox.take();
    assert_eq!(taken, [change(1, "a"), change(2, "b")]);
    assert!(inbox.take().is_empty());
    inbox.record(&taken[0], &ApplyOutcome::applied());
    inbox.record(&taken[1], &ApplyOutcome::NeedsReprepare);
    assert_eq!(inbox.applied(), [("a".into(), PropertyValue::Bool(true))]);
    for revision in 10..10 + MAX_PENDING as u64 {
        inbox.push(&change(revision, "a").command()).unwrap();
    }
    assert!(inbox.push(&change(999, "a").command()).is_err(), "bounded");
}

#[test]
fn video_and_unbound_values_are_validated_then_applied_without_a_consumer() {
    let snapshot = wlr_content::Project::property_snapshot(
        &wlr_content::load_project(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../fixtures/web/user-properties"),
        )
        .unwrap(),
    )
    .unwrap();
    let mut live = LiveProperties::new(snapshot, None);
    assert_eq!(
        live.apply(LiveTarget::Video, "phase", &PropertyValue::Number(2.0)),
        ApplyOutcome::no_consumer(),
        "Video reads no property: stored, explicitly without a consumer"
    );
    let ApplyOutcome::Rejected { reason } = live.apply(
        LiveTarget::Video,
        "choice",
        &PropertyValue::Combo(ComboValue::Number(7.0)),
    ) else {
        panic!("unknown option must be rejected");
    };
    assert_eq!(reason.code, RejectionCode::NoSuchOption);
    assert_eq!(
        live.snapshot.definitions()["phase"].value(),
        Some(&json!(2.0)),
        "applied value is the new baseline"
    );
}

/// Environment of the explicit GPU proof (nothing is searched):
/// `WLR_PROPERTY_PROJECT` scene directory, `WLR_PROPERTY_ASSETS` shared assets,
/// `WLR_SHADER_WORKER` trusted worker, `WLR_PROPERTY_INITIAL` optional
/// `NAME=VALUE` set at preparation, `WLR_PROPERTY_CHANGE` `NAME=VALUE` applied
/// in place, `WLR_PROPERTY_OUT` directory for the three PNG frames.
#[test]
#[ignore = "requires a GPU, a local Scene wallpaper and WLR_* paths"]
fn change_in_place_matches_a_fresh_preparation_with_the_same_value() {
    use std::path::PathBuf;
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} not set"));
    let project = PathBuf::from(var("WLR_PROPERTY_PROJECT"));
    let assets = PathBuf::from(var("WLR_PROPERTY_ASSETS"));
    let worker = PathBuf::from(var("WLR_SHADER_WORKER"));
    let out = PathBuf::from(var("WLR_PROPERTY_OUT"));
    let initial = std::env::var("WLR_PROPERTY_INITIAL").ok();
    let change = var("WLR_PROPERTY_CHANGE");
    let (name, text) = change.split_once('=').expect("NAME=VALUE");
    let gpu = wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).unwrap();
    let stop = wlr_platform::StopToken::default();

    let resolve = |sets: &[&str]| {
        let mut arguments = crate::project_selection::PropertyArguments::default();
        for set in sets {
            assert!(arguments.argument("capture", "--set", set).unwrap());
        }
        arguments
            .resolve(&project, &std::collections::BTreeMap::new())
            .unwrap()
    };
    let prepare = |resolved: &wlr_content::ResolvedProject| {
        let mut images = Vec::new();
        let scene = crate::shader_host::load_scene_indexed(
            resolved,
            Some(&assets),
            crate::shader_host::ShaderWorker::uncached(&worker),
            &stop,
            None,
            &mut images,
        )
        .unwrap()
        .expect("not cancelled");
        let renderer =
            wlr_render::SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
        (scene, images, renderer)
    };
    let capture = |renderer: &mut wlr_render::SceneRenderer, size: [u32; 2], file: &str| {
        let pixels = renderer
            .capture(&gpu, size, std::time::Duration::ZERO, 0)
            .unwrap();
        image::save_buffer(
            out.join(file),
            &pixels,
            size[0],
            size[1],
            image::ExtendedColorType::Rgba8,
        )
        .unwrap();
        pixels
    };

    let base_sets: Vec<&str> = initial.as_deref().into_iter().collect();
    let resolved = resolve(&base_sets);
    let (scene, images, mut renderer) = prepare(&resolved);
    let size = [scene.width.min(1280), scene.height.min(720)];
    let before = capture(&mut renderer, size, "property-before.png");
    let bindings = wlr_content::ScenePropertyBindings::load(&resolved, Some(&assets)).unwrap();
    let mut live = LiveProperties::new(
        resolved.properties().clone(),
        Some(SceneTargets::new(bindings, images, &scene)),
    );
    let value = resolved
        .properties()
        .schema(name)
        .expect("property exists")
        .parse_text(text)
        .unwrap();
    let outcome = live.apply(
        LiveTarget::Scene {
            renderer: &mut renderer,
            gpu: &gpu,
        },
        name,
        &value,
    );
    assert_eq!(
        outcome,
        ApplyOutcome::applied(),
        "change must apply in place"
    );
    let live_frame = capture(&mut renderer, size, "property-in-place.png");

    // The changed value replaces an initial value of the same property.
    let mut fresh_sets: Vec<&str> = base_sets
        .iter()
        .copied()
        .filter(|set| set.split_once('=').map(|(n, _)| n) != Some(name))
        .collect();
    fresh_sets.push(&change);
    let (_scene, _images, mut fresh_renderer) = prepare(&resolve(&fresh_sets));
    let fresh = capture(&mut fresh_renderer, size, "property-fresh.png");

    let differing = |a: &[u8], b: &[u8]| {
        a.chunks(4)
            .zip(b.chunks(4))
            .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 2))
            .count()
    };
    let changed = differing(&before, &live_frame);
    let mismatch = differing(&live_frame, &fresh);
    let total = before.len() / 4;
    println!(
        "PROPERTY {name}={text}: changed {changed}/{total} px in place; \
         {mismatch} px differ from a fresh preparation"
    );
    assert!(changed > total / 200, "the change is visible on the frame");
    assert!(
        mismatch <= total / 1000,
        "in place equals a fresh preparation with the same value"
    );
}
