use super::*;

fn sprite(rgb: [u8; 3], blend: ParticleBlend) -> ParticleSystem {
    let mut particle = super::tests::system();
    particle.blend = blend;
    particle.perspective = false;
    particle.max_count = 1;
    particle.rate = 1.;
    particle.start_time = 1.;
    particle.lifetime = [100.; 2];
    particle.size = [2.; 2];
    particle.velocity_min = [0.; 3];
    particle.velocity_max = [0.; 3];
    particle.fade_in = 0.;
    particle.fade_out = 1.;
    particle.alpha_multiplier = 255. / 512.;
    particle.texture = wlr_content::ParticleTexture::Static(wlr_content::DecodedImage {
        width: 1,
        height: 1,
        rgba: vec![rgb[0], rgb[1], rgb[2], 128],
    });
    // Texture128/255 times initialized alpha255/512 is exactly1/4.
    // RGB remains straight; neither factor is applied to RGB a second time.
    particle
}
fn scene(blends: [ParticleBlend; 2]) -> Scene {
    Scene {
        draw_order: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        images: vec![],
        particles: vec![
            sprite([128, 16, 32], blends[0]),
            sprite([16, 128, 64], blends[1]),
        ],
        particle_atlases: vec![],
        sounds: vec![],
        property_animations: Vec::new(),
        property_modules: vec![],
        bloom: None,
    }
}
fn draw(gpu: &Gpu, scene: &Scene, background: [u8; 4]) -> Vec<u8> {
    let mut renderer = crate::pipeline_builds::scope(gpu, |builds| {
        ParticleRenderer::new(gpu, builds, scene, wgpu::TextureFormat::Rgba8Unorm)
    })
    .unwrap();
    assert_eq!(
        renderer.translucent_pipeline.is_some(),
        scene
            .particles
            .iter()
            .any(|system| system.blend == ParticleBlend::Translucent)
    );
    let prepared = renderer.prepare(gpu, Duration::ZERO).unwrap();
    assert_eq!(prepared.systems.len(), 2);
    assert!(
        prepared.systems.iter().all(|system| system.count == 1),
        "both live sprites must rasterize"
    );
    let target = ImageTarget::new(gpu, 1, 1, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    drop(crate::begin_pass(
        &mut encoder,
        &target.view,
        wgpu::LoadOp::Clear(wgpu::Color {
            r: f64::from(background[0]) / 255.,
            g: f64::from(background[1]) / 255.,
            b: f64::from(background[2]) / 255.,
            a: f64::from(background[3]) / 255.,
        }),
    ));
    renderer
        .draw_range(gpu, &mut encoder, &target.view, &prepared, 0, 2)
        .unwrap();
    gpu.queue.submit([encoder.finish()]);
    crate::readback(gpu, &target, [1, 1]).unwrap()
}

#[test]
#[ignore = "requires Vulkan and matched WLR_SHADER_WORKER; explicit straight sprite blend gate"]
fn straight_translucent_overlap_order_alpha_and_additive_control_use_actual_draw_range() {
    use ParticleBlend::{Additive, Translucent};
    let gpu = Gpu::new(Gpu::instance(), None).expect("explicit translucent particle GPU gate");
    let mut translucent = scene([Translucent; 2]);
    // As=1/4 for BOTH sprites. First RGB=(44,28,44), A rounds112;
    // second RGB=(37,53,49), A rounds148. Neither alpha is a .5 tie.
    // Upstream As² law instead leaves A64, so nonopaque destination is decisive.
    assert_eq!(
        draw(&gpu, &translucent, [16, 32, 48, 64]),
        [37, 53, 49, 148]
    );
    translucent.particles.swap(0, 1);
    assert_eq!(
        draw(&gpu, &translucent, [16, 32, 48, 64]),
        [44, 46, 47, 148],
        "source order must not be regrouped by sprite state"
    );
    translucent.particles.swap(0, 1);
    assert_eq!(
        draw(&gpu, &translucent, [0; 4]),
        [28, 35, 22, 112],
        "transparent target uses the same store law, no extra premultiply/unpremultiply"
    );
    assert_eq!(
        draw(&gpu, &scene([Additive; 2]), [16, 32, 48, 64]),
        [52, 68, 72, 148],
        "existing additive RGB AND alpha remain unchanged"
    );
    assert_eq!(
        draw(&gpu, &scene([Translucent, Additive]), [16, 32, 48, 64]),
        [48, 60, 60, 148],
        "mixed modes preserve authored order, no pipeline grouping"
    );
    let worker = crate::scene_snapshot_tests::controls::worker().unwrap();
    let (_fixture, mut prefix) = crate::scene_snapshot_tests::controls::snapshot_fixture(
        &wlr_shader_worker::ShaderWorkerLauncher::new(&worker),
        std::time::Instant::now() + Duration::from_secs(30),
    )
    .unwrap();
    prefix.particles = vec![
        sprite([128, 16, 32], Translucent),
        sprite([16, 128, 64], Translucent),
    ];
    for particle in &mut prefix.particles {
        particle.size = [4.; 2];
    }
    // Nonopaque sentinel is ONLY to isolate the production prefix write mask.
    // Real prefix clears alpha1; RGB-only particle stores must never change it.
    assert_eq!(draw(&gpu, &prefix, [16, 32, 48, 64]), [37, 53, 49, 64]);
    assert_eq!(draw(&gpu, &prefix, [16, 32, 48, 255]), [37, 53, 49, 255]);
}
