//! CPU cost per prepared frame of heavy systems (timing, ignored by default):
//! `cargo test --release -p wlr-render --lib wave2_bench -- --ignored --nocapture`.
use super::*;
use std::time::Instant;

fn heavy_pool() -> ParticleSystem {
    // The bench scene's heavy system (decision `perf/snapshot-buffers-outlive-frame`): 4000 slots at 700/s.
    let mut system = tests::system();
    system.rate = 700.;
    system.lifetime = [3., 6.];
    system.max_count = 4000;
    system.start_time = 4.;
    system.velocity_min = [-80., -80., 0.];
    system.velocity_max = [80., 80., 0.];
    system.gravity = [0., -15., 0.];
    system
}

pub(super) fn heavy_turbulence() -> ParticleSystem {
    // 2888377632 ember profile scaled up: continuous field, drag, trail.
    let mut system = heavy_pool();
    system.rate = 200.;
    system.lifetime = [3., 5.];
    system.max_count = 1000;
    system.linear_drag = 1.;
    system.trail = Some(wlr_content::ParticleTrail {
        length: 0.05,
        min_length: 0.,
        max_length: 10.,
    });
    system.turbulence = Some(wlr_content::ParticleTurbulence {
        speed: [30., 50.],
        phase: [0.; 2],
        scale: 0.01,
        time_scale: 0.1,
        mask: [1., 1., 0.],
        audio: None,
    });
    system
}

pub(super) fn snow_946001349() -> ParticleSystem {
    // 946001349 `1.json`: 15000/s into 10000 slots, worldspace, drag 4,
    // turbulence, spritetrail, 2 s prewarm.
    let mut system = heavy_turbulence();
    system.rate = 15_000.;
    system.lifetime = [0.5, 5.];
    system.max_count = 10_000;
    system.start_time = 2.;
    system.linear_drag = 4.;
    system.velocity_min = [-200., -200., 0.];
    system.velocity_max = [200., 200., 0.];
    system.gravity = [0.; 3];
    system.placement.worldspace = true;
    system.turbulence = Some(wlr_content::ParticleTurbulence {
        speed: [100., 300.],
        phase: [0.; 2],
        scale: 0.0053,
        time_scale: -50.,
        mask: [1.; 3],
        audio: None,
    });
    system
}

#[test]
#[ignore = "timing benchmark; run in release with --ignored --nocapture"]
fn wave2_bench_cpu_per_frame() {
    for (name, system) in [
        ("heavy_pool 4000@700", heavy_pool()),
        ("heavy_turbulence 1000@200", heavy_turbulence()),
        ("snow_946001349 10000@15000", snow_946001349()),
    ] {
        let alone: simulation::PoolSource = || None;
        for (kind, workers) in [("alone", alone), ("with workers", simulation::shared_pool)] {
            for (rate, cadence) in [(60, 16_666_667), (120, 8_333_333)] {
                let name = format!("{name}, {kind} at {rate} Hz");
                bench_system(&name, &system, cadence, workers);
            }
        }
    }
}

fn bench_system(
    name: &str,
    system: &ParticleSystem,
    cadence_ns: u64,
    workers: simulation::PoolSource,
) {
    let params = make_uniform(system, [1920, 1080]).unwrap();
    let mut simulation = match Simulation::new(system, SEED) {
        Ok(simulation) => simulation,
        Err(error) => {
            eprintln!("{name}: refused ({error})");
            return;
        }
    };
    simulation.plan_frame(workers, false);
    let mut frame = |at: Duration| -> usize {
        simulation.set_model(params.model).unwrap();
        let snapshot = simulation.frame(at, None, &mut 0).unwrap();
        let count = snapshot.instances.len();
        std::hint::black_box(&snapshot.instances);
        simulation.recycle(snapshot);
        count
    };
    let warm = Duration::from_secs(8);
    for index in 0..60u64 {
        frame(warm + Duration::from_nanos(index * cadence_ns));
    }
    const FRAMES: u64 = 600;
    let mut times = Vec::with_capacity(FRAMES as usize);
    let mut drawn = 0;
    for index in 60..60 + FRAMES {
        let start = Instant::now();
        drawn = frame(warm + Duration::from_nanos(index * cadence_ns));
        times.push(start.elapsed().as_secs_f64() * 1e6);
    }
    times.sort_by(f64::total_cmp);
    let mean = times.iter().sum::<f64>() / times.len() as f64;
    eprintln!(
        "{name}: {drawn} particles, mean {mean:.1} us, median {:.1} us, p95 {:.1} us",
        times[times.len() / 2],
        times[times.len() * 95 / 100]
    );
}
