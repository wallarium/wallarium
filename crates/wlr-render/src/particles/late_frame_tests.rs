use std::time::Duration;

use wlr_content::{ParticleSystem, ParticleVortex};

use super::fireworks_tests::scene;
use crate::{Gpu, RenderError, SceneRenderer};

const INTERVAL: Duration = Duration::from_millis(20);

/// Every step of a full system costs 8192 × 8 units of the frame budget.
fn heavy() -> ParticleSystem {
    let mut system = super::tests::system();
    system.perspective = false;
    system.max_count = 8192;
    system.rate = 6000.;
    system.lifetime = [1.5; 2];
    system.emitter_origin = [16., 16., 0.];
    system.control_points.vortices = vec![
        ParticleVortex {
            distance: [4., 12.],
            speed: [40., 0.],
            center: [16., 16., 0.],
            axis: [0., 0., 1.],
            infinite_axis: true,
            audio: None,
        };
        7
    ];
    system
}

fn play(renderer: &mut SceneRenderer, gpu: &Gpu, millis: u64) -> Result<Vec<u8>, RenderError> {
    renderer.capture(gpu, [32, 32], Duration::from_millis(millis), 0)
}

#[test]
fn a_late_frame_neither_ends_the_display_nor_makes_up_for_the_delay() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let scene = scene(vec![heavy()], [32, 32]);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut live = SceneRenderer::new(&gpu, &scene, format).unwrap();
    live.set_planned_interval(INTERVAL);
    let mut exact = SceneRenderer::new(&gpu, &scene, format).unwrap();
    for millis in (0..=1600).step_by(40) {
        let shown = play(&mut live, &gpu, millis).unwrap();
        assert!(shown == play(&mut exact, &gpu, millis).unwrap(), "{millis}");
    }
    // 1.4 s late: 168 steps. Two planned intervals later the particles go on.
    let shown = play(&mut live, &gpu, 3000).unwrap();
    assert!(shown == play(&mut exact, &gpu, 1640).unwrap());
    let shown = play(&mut live, &gpu, 3020).unwrap();
    assert!(shown == play(&mut exact, &gpu, 1660).unwrap());
    // Without a planned interval the time is computed exactly or refused.
    let error = play(&mut exact, &gpu, 3060).unwrap_err().to_string();
    assert!(error.contains("particle frame work exceeds"), "{error}");
}

#[test]
fn the_longest_step_fits_the_work_of_a_frame_with_every_particle_alive() {
    let gpu = Gpu::new(Gpu::instance(), None).unwrap();
    let scene = scene(vec![heavy()], [32, 32]);
    let mut live = SceneRenderer::new(&gpu, &scene, wgpu::TextureFormat::Rgba8Unorm).unwrap();
    // One planned frame a second, whose 120 steps do not fit.
    live.set_planned_interval(Duration::from_secs(1));
    for second in 0..6 {
        play(&mut live, &gpu, second * 1000).unwrap();
    }
}
