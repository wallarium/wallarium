use super::scene_snapshot_tests::controls;
use super::*;
use std::time::Instant;

fn history_pixels(gpu: &Gpu, renderer: &SceneRenderer) -> Vec<Vec<u8>> {
    renderer
        .histories
        .iter()
        .map(|&index| {
            readback(
                gpu,
                &renderer.targets[index],
                [
                    renderer.targets[index].texture.width(),
                    renderer.targets[index].texture.height(),
                ],
            )
            .unwrap()
        })
        .collect()
}
fn expect_histories(gpu: &Gpu, renderer: &SceneRenderer, expected: [[u8; 4]; 2]) {
    let actual = history_pixels(gpu, renderer);
    assert_eq!(
        actual.len(),
        2,
        "history storage is image-owned even when effect scope and target names coincide"
    );
    for (actual, pixel) in actual.iter().zip(expected) {
        assert_eq!(
            actual,
            &pixel.repeat(actual.len() / 4),
            "literal RGBA recurrence, including temporal alpha"
        );
    }
}

#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan; explicit persistent history temporal gate"]
fn typed_history_copy_retains_alpha_mask_isolation_and_source_prepare_cadence() {
    let worker = controls::worker().unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    for (mask, first, second) in [
        (
            None,
            [[64, 0, 0, 64], [32, 0, 0, 32]],
            [[32, 0, 64, 96], [24, 0, 32, 56]],
        ),
        (
            Some(255),
            [[64, 0, 0, 64], [32, 0, 0, 32]],
            [[32, 0, 64, 96], [24, 0, 32, 56]],
        ),
        (
            Some(0),
            [[128, 0, 0, 128], [128, 0, 0, 128]],
            [[0, 0, 128, 128], [0, 0, 128, 128]],
        ),
    ] {
        let (fixture, scene) = controls::history_fixture(
            &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
            Instant::now() + Duration::from_secs(40),
            mask,
        )
        .unwrap();
        let mut renderer =
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        let output = ImageTarget::new(&gpu, 4, 2, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        let resized = ImageTarget::new(&gpu, 8, 4, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        let stats = renderer
            .produce_into(&gpu, Duration::ZERO, &[&output, &resized])
            .unwrap();
        assert_eq!(stats.productions, 1);
        assert_eq!(stats.outputs, 2);
        expect_histories(&gpu, &renderer, first);
        // No prepare during pause/hidden/output inactivity: storage must remain.
        assert_eq!(
            history_pixels(&gpu, &renderer),
            first.map(|pixel| pixel.repeat(4)).to_vec()
        );
        renderer.produce(&gpu, Duration::from_secs(1)).unwrap();
        expect_histories(&gpu, &renderer, second);
        // Final draw must consume the scratch just copied, not stale history or ingress.
        for (index, image) in renderer.images.iter().enumerate() {
            let Some(PreparedPass::Authored(last)) = image.passes.last() else {
                panic!("final authored combine")
            };
            let destination = renderer.histories[index];
            assert_eq!(
                readback(&gpu, &renderer.targets[last.output], [2, 2]).unwrap(),
                readback(&gpu, &renderer.targets[destination], [2, 2]).unwrap()
            );
        }
        let before = history_pixels(&gpu, &renderer);
        assert!(
            renderer
                .produce(&gpu, Duration::ZERO)
                .unwrap_err()
                .to_string()
                .contains("nondecreasing")
        );
        assert_eq!(
            history_pixels(&gpu, &renderer),
            before,
            "backward refusal precedes all history mutation"
        );
        let mut recreated =
            SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
        recreated.produce(&gpu, Duration::ZERO).unwrap();
        expect_histories(&gpu, &recreated, first);
        if mask.is_none() {
            // Equal time is a NEW source frame, not an output/view reuse. No FPS law.
            renderer.produce(&gpu, Duration::from_secs(1)).unwrap();
            expect_histories(&gpu, &renderer, [[16, 0, 96, 112], [18, 0, 56, 74]]);
            fixture
                .write(
                    "materials/source0.tex",
                    &controls::tex([1, 2], [1, 2], &[128, 0, 0, 128].repeat(2)),
                )
                .unwrap();
            fixture
                .write(
                    "models/source0.json",
                    br#"{"material":"materials/source0.json","width":1,"height":2}"#,
                )
                .unwrap();
            let mut data: serde_json::Value =
                serde_json::from_slice(&std::fs::read(fixture.root().join("scene.json")).unwrap())
                    .unwrap();
            for object in data["objects"].as_array_mut().unwrap() {
                object["size"] = serde_json::json!("1 2");
            }
            fixture
                .write("scene.json", &serde_json::to_vec(&data).unwrap())
                .unwrap();
            let resized_scene = fixture
                .load(
                    &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
                    Instant::now() + Duration::from_secs(30),
                )
                .unwrap();
            let mut resized_source =
                SceneRenderer::new(&gpu, &resized_scene, wgpu::TextureFormat::Bgra8Unorm).unwrap();
            resized_source.produce(&gpu, Duration::ZERO).unwrap();
            assert!(
                resized_source
                    .histories
                    .iter()
                    .all(|&index| resized_source.targets[index].texture.width() == 1)
            );
            expect_histories(&gpu, &resized_source, first);
        }
    }
}

/// Decision `shared/history-localcopy-allowed`: a Shared group of two outputs shows a history-copy scene
/// (the `motionblur` shape of 1894907615) like independent sessions. One
/// production copies each history exactly once per frame, whatever the
/// number of outputs composed from it, and each output equals an
/// independent session of its size.
#[test]
#[ignore = "requires matched WLR_SHADER_WORKER and Vulkan; Shared fan-out of history copies"]
fn shared_history_copy_runs_once_per_frame_and_matches_independent_outputs() {
    let worker = controls::worker().unwrap();
    let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
    let (_fixture, scene) = controls::history_fixture(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        Instant::now() + Duration::from_secs(40),
        None,
    )
    .unwrap();
    let format = wgpu::TextureFormat::Bgra8Unorm;
    let sizes = [[4, 2], [8, 4]];
    let mut shared = SceneRenderer::new(&gpu, &scene, format).unwrap();
    let mut independent = sizes.map(|_| SceneRenderer::new(&gpu, &scene, format).unwrap());
    let outputs =
        sizes.map(|[width, height]| ImageTarget::new(&gpu, width, height, format).unwrap());
    let references =
        sizes.map(|[width, height]| ImageTarget::new(&gpu, width, height, format).unwrap());
    let histories = shared.histories.len() as u64;
    assert_eq!(histories, 2, "fixture has two history targets");
    for millis in [0, 500, 1_000, 1_000, 2_500] {
        let time = Duration::from_millis(millis);
        let publication = shared.produce(&gpu, time).unwrap();
        let camera = shared.camera_offset();
        for output in &outputs {
            shared
                .compose_current(&gpu, &output.texture, camera, publication)
                .unwrap();
        }
        let stats = shared.production_statistics().unwrap();
        assert_eq!(
            (stats.productions, stats.history_copies, stats.outputs),
            (1, histories, 2),
            "{millis} ms: one copy per history per frame for two outputs"
        );
        for ((renderer, reference), (output, size)) in independent
            .iter_mut()
            .zip(&references)
            .zip(outputs.iter().zip(sizes))
        {
            renderer.render(&gpu, &reference.texture, time, 0).unwrap();
            assert_eq!(
                renderer.production_statistics().unwrap().history_copies,
                histories,
                "independent session copies the same histories"
            );
            assert_eq!(
                readback(&gpu, output, size).unwrap(),
                readback(&gpu, reference, size).unwrap(),
                "{millis} ms, {size:?}: shared output equals independent session"
            );
        }
        assert_eq!(
            history_pixels(&gpu, &shared),
            history_pixels(&gpu, &independent[0]),
            "{millis} ms: history recurrence advanced once"
        );
    }
}
