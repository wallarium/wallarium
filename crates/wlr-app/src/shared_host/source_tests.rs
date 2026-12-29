//! Variant B production rule, cadence, service scheduling, membership and
//! lock policy, plus offscreen tests of production and composition.
use super::*;
use crate::live_properties::{apply_property_changes, replay_applied_properties};

#[cfg(all(feature = "bench", unix))]
#[path = "../../../wlr-content/tests/support/shader_host.rs"]
mod shader_host;
#[cfg(all(feature = "bench", unix))]
#[allow(dead_code, clippy::upper_case_acronyms)]
#[path = "../../../wlr-content/tests/support/local_multipass.rs"]
mod snapshot_controls;

#[cfg(feature = "bench")]
#[path = "../../tests/shared_host/parking_gpu.rs"]
mod parking_gpu;

#[path = "service_wakeup_tests.rs"]
mod service_wakeups;

const MS: Duration = Duration::from_millis(1);

// Only the native Web view test reads the producer back.
#[cfg(target_os = "linux")]
impl SourceCore {
    /// The installed producer, for tests that drive one through the source.
    pub(in crate::shared_host) fn producer_for_test(&self) -> Option<&GroupProducer> {
        self.producer.as_ref()
    }
}

fn core(caps: Vec<u32>) -> SourceCore {
    SourceCore::new(source_setup(caps))
}

/// The one canvas of a Scene or Video source.
fn sole(core: &SourceCore) -> &crate::shared_host::canvas::Canvas {
    core.canvases
        .get(CanvasId::SOLE)
        .expect("the sole canvas is open")
}

fn source_setup(caps: Vec<u32>) -> SourceSetup {
    SourceSetup {
        started: Instant::now(),
        mode: crate::presentation::Mode::Source,
        management: None,
        control: None,
        properties: None,
        measurement: None,
        caps,
        signals: Arc::new(SourceSignals::default()),
        rate: wlr_control::protocol::PlaybackRate::NORMAL,
        clock: crate::shared_host::single::ClockPolicy::GROUP,
    }
}

fn pointer_test_output(
    gpu: &Gpu,
    [width, height]: [u32; 2],
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pointer-test-output"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

fn compose_pointer_frame(
    core: &mut SourceCore,
    gpu: &Gpu,
    output: &wgpu::Texture,
    (lifetime, generation): (u64, u64),
    frame: FrameTiming,
) -> Receipt {
    let composed = core
        .compose(0, gpu, output, (lifetime, generation), frame, None)
        .unwrap()
        .expect("compose the current publication");
    Receipt {
        lifetime,
        generation,
        demand: composed.demand,
        publication: composed.publication,
        measurement_source: composed.measured,
    }
}

#[test]
fn recompose_after_resize_updates_pointer_fit() {
    use crate::{
        scene_producer::live_static_tests::{cursor_geometry, cursor_scene, cursor_tick},
        scene_script_live::tests::gpu,
    };
    use wlr_platform::{SurfaceInputEvent, SurfacePointerEvent, SurfacePointerKind};
    use wlr_render::{Fit, Placement};
    use wlr_script::CursorEventKind;

    let gpu = gpu();
    let original = [100, 100];
    let resized = [200, 100];
    let (mut producer, _) = cursor_scene(&gpu, resized, &[[50, 90]]);
    producer
        .renderer_mut()
        .set_placement(Placement::new(Fit::Contain, Placement::CENTER).unwrap());
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut core = core(vec![60]);
    core.install(format, GroupProducer::Scene(Box::new(producer)), None)
        .unwrap();

    // The point is in the top margin on the square output and on the layer
    // once the output fits the scene. Reuse the publication on resize.
    let position = [50.0, 10.0];
    for (revision, size, frame, expected_clicks) in [
        (1, original, FrameTiming::default(), 0),
        (2, resized, FrameTiming::Reuse, 1),
    ] {
        let geometry = cursor_geometry(revision, size);
        core.surface_input(0, Some(SurfaceInputEvent::Geometry(geometry)))
            .unwrap();
        let output = pointer_test_output(&gpu, size, format);
        let identity = (1, revision);
        let receipt = compose_pointer_frame(&mut core, &gpu, &output, identity, frame);
        core.presented(0, receipt, identity, Instant::now(), true)
            .unwrap();
        for (ordinal, kind) in [
            (1, SurfacePointerKind::LeftDown { position }),
            (2, SurfacePointerKind::LeftUp { position }),
        ] {
            core.surface_input(
                0,
                Some(SurfaceInputEvent::Pointer(SurfacePointerEvent {
                    geometry,
                    ordinal,
                    left_pressed: ordinal == 1,
                    kind,
                })),
            )
            .unwrap();
        }
        let GroupProducer::Scene(producer) = core.producer.as_mut().unwrap() else {
            panic!("expected a scene producer");
        };
        let clicks = cursor_tick(producer)
            .into_iter()
            .filter(|event| event.kind == CursorEventKind::Click && event.layer == 0)
            .count();
        assert_eq!(clicks, expected_clicks, "click on {size:?} output");
    }
    assert_eq!(core.totals.productions, 1);
}

#[test]
fn skipped_composition_keeps_presented_pointer_geometry() {
    use crate::{
        scene_producer::live_static_tests::{cursor_geometry, cursor_scene, cursor_tick},
        scene_script_live::tests::{SIZE, gpu},
    };
    use wlr_platform::{SurfaceInputEvent, SurfacePointerEvent, SurfacePointerKind};
    use wlr_script::CursorEventKind;

    let gpu = gpu();
    let (producer, mut layers) = cursor_scene(&gpu, SIZE, &[[8, 16], [40, 16]]);
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut core = core(vec![60]);
    core.install(format, GroupProducer::Scene(Box::new(producer)), None)
        .unwrap();
    let geometry = cursor_geometry(1, SIZE);
    core.surface_input(0, Some(SurfaceInputEvent::Geometry(geometry)))
        .unwrap();

    let identity = (1, 1);
    let output = pointer_test_output(&gpu, SIZE, format);
    let first = compose_pointer_frame(&mut core, &gpu, &output, identity, FrameTiming::default());
    core.presented(0, first, identity, Instant::now(), true)
        .unwrap();

    // Move the two hit quads so the same click lands on a different layer.
    let GroupProducer::Scene(producer) = core.producer.as_mut().unwrap() else {
        panic!("expected a scene producer");
    };
    layers[0].origin[0] = 40.0;
    layers[1].origin[0] = 8.0;
    for (index, layer) in layers.iter().enumerate() {
        producer
            .renderer_mut()
            .set_image_layer(&gpu, index, layer)
            .unwrap();
    }
    let output = pointer_test_output(&gpu, SIZE, format);
    let second = compose_pointer_frame(&mut core, &gpu, &output, identity, FrameTiming::default());
    assert_ne!(first.publication, second.publication);

    let click_layers = |core: &mut SourceCore, ordinal: u64| {
        let position = [9.0, 16.0];
        for (ordinal, left_pressed, kind) in [
            (ordinal, true, SurfacePointerKind::LeftDown { position }),
            (ordinal + 1, false, SurfacePointerKind::LeftUp { position }),
        ] {
            core.surface_input(
                0,
                Some(SurfaceInputEvent::Pointer(SurfacePointerEvent {
                    geometry,
                    ordinal,
                    left_pressed,
                    kind,
                })),
            )
            .unwrap();
        }
        let GroupProducer::Scene(producer) = core.producer.as_mut().unwrap() else {
            panic!("expected a scene producer");
        };
        cursor_tick(producer)
            .into_iter()
            .filter(|event| event.kind == CursorEventKind::Click)
            .map(|event| event.layer)
            .collect::<Vec<_>>()
    };

    assert_eq!(click_layers(&mut core, 1), [0], "after a skipped present");
    core.presented(0, first, identity, Instant::now(), true)
        .unwrap();
    assert_eq!(click_layers(&mut core, 3), [0], "after an older receipt");
    core.presented(0, second, identity, Instant::now(), true)
        .unwrap();
    assert_eq!(
        click_layers(&mut core, 5),
        [1],
        "after presenting frame two"
    );
}

#[test]
fn production_rule_reuses_only_a_young_uncomposed_unchanged_publication() {
    let fast = Some(8 * MS);
    // Younger than half the fastest interval: a second output reuses it.
    assert!(reuse_publication(3 * MS, fast, false, false));
    // At or beyond half the interval the fastest output would see stale content.
    assert!(!reuse_publication(4 * MS, fast, false, false));
    assert!(!reuse_publication(7 * MS, fast, false, false));
    // An output never shows the same publication twice (N=1 degenerates to
    // a new production every frame), and a source change forces production.
    assert!(!reuse_publication(Duration::ZERO, fast, true, false));
    assert!(!reuse_publication(Duration::ZERO, fast, false, true));
    // No active output (all paused): nothing to share with.
    assert!(!reuse_publication(Duration::ZERO, None, false, false));
}

/// Replays the production rule for outputs presenting at fixed `periods`
/// (`None`: paused) for `seconds`, with their cadences learned from their own
/// presents, and returns the productions.
fn replay(periods: &[Option<Duration>], seconds: u64) -> u64 {
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut cadences: Vec<_> = periods
        .iter()
        .map(|period| Cadence::new(period.unwrap_or(Duration::from_secs(1)).min(16 * MS)))
        .collect();
    // Phase offsets so the outputs do not start in lockstep.
    let mut next: Vec<_> = (0..periods.len())
        .map(|index| start + Duration::from_micros(1_300 * index as u64))
        .collect();
    let mut composed = vec![0_u64; periods.len()];
    let (mut productions, mut produced_at) = (0_u64, None::<Instant>);
    loop {
        let Some((index, now)) = next
            .iter()
            .enumerate()
            .filter(|(index, _)| periods[*index].is_some())
            .min_by_key(|(_, at)| **at)
            .map(|(index, at)| (index, *at))
        else {
            return productions;
        };
        if now >= end {
            return productions;
        }
        let fastest = periods
            .iter()
            .zip(&cadences)
            .filter(|(period, _)| period.is_some())
            .filter_map(|(_, cadence)| cadence.current(now))
            .min();
        let reuse = produced_at.is_some_and(|at| {
            reuse_publication(now - at, fastest, composed[index] == productions, false)
        });
        if !reuse {
            productions += 1;
            produced_at = Some(now);
        }
        composed[index] = productions;
        cadences[index].presented(now);
        next[index] = now + periods[index].expect("only active outputs present");
    }
}

/// N=2 (research §3, П7): the fastest output drives production; the slower
/// one reuses its publications. A paused output does not count, and a slow
/// output (acquire +50 ms) neither adds productions nor slows the fast one.
#[test]
fn production_follows_the_fastest_active_of_two_outputs() {
    let hz = |rate: f64| Some(Duration::from_secs_f64(1.0 / rate));
    let seconds = 4;
    let fast = 144.0 * seconds as f64;
    let both = replay(&[hz(120.0), hz(144.0)], seconds) as f64;
    assert!(
        both <= fast * 1.05,
        "120+144 Hz: {both} productions for {fast} fast frames"
    );
    assert!(
        both >= fast * 0.95,
        "the fast output still produces each frame"
    );
    let paused = replay(&[hz(120.0), None], seconds) as f64;
    assert!(
        (paused - 120.0 * seconds as f64).abs() <= 2.0,
        "the paused fast output does not count: {paused}"
    );
    let slow = replay(&[hz(60.0), Some(Duration::from_millis(58))], seconds) as f64;
    let sixty = 60.0 * seconds as f64;
    assert!(
        slow <= sixty * 1.05,
        "cap60 with a slow output: {slow} productions for {sixty} fast frames"
    );
}

#[test]
fn cadence_follows_actual_presents_bounded_by_cap_and_ignores_gaps() {
    let cap = Duration::from_secs_f64(1.0 / 180.0);
    let mut cadence = Cadence::new(cap);
    assert_eq!(cadence.interval(), cap, "cap until a cadence is observed");
    let start = Instant::now();
    cadence.presented(start);
    cadence.presented(start + Duration::from_micros(8_333));
    assert_eq!(cadence.interval(), Duration::from_micros(8_333));
    // Faster than the cap is impossible for this output; clamp to the cap.
    cadence.presented(start + Duration::from_micros(9_333));
    assert_eq!(cadence.interval(), cap);
    // A pause-length gap is not a cadence; the last interval stays.
    cadence.presented(start + Duration::from_secs(5));
    assert_eq!(cadence.interval(), cap);
    cadence.interrupt();
    cadence.presented(start + Duration::from_secs(6));
    assert_eq!(cadence.interval(), cap, "first present after interrupt");
}

/// An exact `cap` of 100 on 144 Hz (decision `power/cap-exact-average`): the
/// platform applies the average 1 / fps, and frames held one and two
/// refreshes alternately neither speed the source service up to the refresh
/// nor let the observed cadence fall under the cap
/// (decision `shared/service-follows-production`).
#[test]
fn exact_cap_services_at_the_average_not_the_last_hold() {
    let mut core = core(vec![100]);
    let step = Duration::from_millis(10);
    let period = Duration::from_secs_f64(1.0 / 144.0);
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    core.set_member_interval(0, step);
    assert_eq!(core.service.member_interval(0), Some(step));
    let mut at = Instant::now();
    for hold in [1_u32, 2, 1, 1, 2, 1] {
        let slot = core.slot(0);
        slot.cadence.presented(at);
        at += period * hold;
        assert!(slot.cadence.interval() >= step, "{hold}");
        assert_eq!(core.cap(), step, "{hold}");
    }
}

/// Decision `particles/late-time-is-dropped`: the particles keep up with the slowest
/// output that shows the scene, under the cap applied to it now.
#[test]
fn planned_interval_follows_the_slowest_shown_output_and_its_applied_cap() {
    let mut core = core(vec![120, 60]);
    let interval = |fps: f64| Duration::from_secs_f64(1.0 / fps);
    assert_eq!(core.planned_interval(), None);
    for index in 0..2 {
        core.slot(index).attached = true;
        core.slot(index).active = true;
    }
    assert_eq!(core.planned_interval(), Some(interval(60.)));
    // Windows over the second output lower its cap, and it returns.
    core.set_member_interval(1, interval(15.));
    assert_eq!(core.planned_interval(), Some(interval(15.)));
    core.set_member_interval(1, interval(60.));
    assert_eq!(core.planned_interval(), Some(interval(60.)));
    core.slot(1).active = false;
    assert_eq!(core.planned_interval(), Some(interval(120.)));
}

#[test]
fn particle_frame_interval_uses_attached_outputs_that_can_present() {
    let mut core = core(vec![120, 30]);
    let fast = Duration::from_secs_f64(1.0 / 120.0);
    let slow = Duration::from_secs_f64(1.0 / 30.0);
    let now = Instant::now();
    core.slot(0).attached = true;
    core.slot(1).attached = true;

    core.slot(1).active = true;
    core.slot(1).cadence.presented(now);
    assert_eq!(core.particle_frame_interval(now), Some(slow));
    assert_eq!(
        core.cap(),
        fast,
        "the audio service cap includes the paused output"
    );

    core.slot(1).active = false;
    assert_eq!(core.particle_frame_interval(now), None);

    core.slot(0).active = true;
    core.slot(1).active = true;
    assert_eq!(core.particle_frame_interval(now), Some(slow));

    core.slot(0).active = false;
    core.slot(0).bootstrap_candidate = true;
    assert_eq!(core.particle_frame_interval(now), Some(slow));

    core.slot(0).active = true;
    core.slot(0).cadence.presented(now);
    assert_eq!(core.particle_frame_interval(now), Some(fast));
    core.set_member_interval(0, 2 * fast);
    assert_eq!(core.particle_frame_interval(now + 4 * fast), Some(2 * fast));

    let blocked = now + 7 * fast;
    core.slot(1).cadence.presented(blocked);
    assert_eq!(
        core.particle_frame_interval(blocked),
        Some(slow),
        "the fast output missed several of its applied intervals"
    );
    core.slot(0).cadence.presented(blocked + MS);
    assert_eq!(core.particle_frame_interval(blocked + MS), Some(2 * fast));

    core.slot(0).attached = false;
    assert_eq!(core.particle_frame_interval(blocked + MS), Some(slow));
    assert_eq!(core.particle_frame_interval(blocked + 4 * slow), None);
}

#[test]
fn late_acquire_reuses_the_service_time_past_the_commit_deadline() {
    let mut core = core(vec![60]);
    core.slot(0).attached = true;
    core.slot(0).active = true;
    let now = Instant::now();
    let commit_at = now + 20 * MS;
    let time = core
        .frame_time(now, Some(commit_at), 0)
        .expect("service sample");
    assert_eq!(time.frame_at, commit_at);
    core.service.serviced(now, 16 * MS);
    core.last_service_elapsed = Some(time.elapsed);

    let after_acquire = commit_at + 30 * MS;
    let draw = core
        .frame_time_after_acquire(after_acquire, Some(commit_at), 0, Some(time))
        .expect("sample for drawing");
    assert_eq!(draw.frame_at, commit_at);
    assert_eq!(
        draw.elapsed, time.elapsed,
        "the tick and render share their scene time"
    );
    assert!(
        core.frame_time(after_acquire, None, 0).unwrap().elapsed > time.elapsed,
        "the next iteration advances normally"
    );
}

#[test]
fn a_saved_frame_sample_cannot_rewind_a_shared_scene_after_another_output_advances_it() {
    let mut core = core(vec![60, 60]);
    let now = Instant::now();
    core.time_override = Some(10 * MS);
    let saved = core.frame_time(now, None, 0).expect("first output's time");
    core.service.serviced(now, 16 * MS);
    core.last_service_elapsed = Some(saved.elapsed);

    core.time_override = Some(20 * MS);
    let other = core
        .frame_time(now + MS, None, 1)
        .expect("second output's time");
    core.time_override = Some(15 * MS);
    let resumed = core
        .frame_time_after_acquire(now + 2 * MS, None, 0, Some(saved))
        .expect("first output resumes after acquire");
    assert!(resumed.elapsed > saved.elapsed);
    assert_eq!(resumed.elapsed, other.elapsed);
}

/// A source of `caps` outputs serving a continuous scene (a shaking camera,
/// no images, scripts, sounds or videos), managed by `management`.
/// A source of an empty scene that moves with its camera shake.
fn scene_core(
    gpu: &Gpu,
    management: Option<crate::manager::WorkerControl>,
    caps: Vec<u32>,
) -> SourceCore {
    let shake = wlr_content::CameraShake {
        amplitude: 2.0,
        roughness: 0.0,
        speed: 1.0,
    };
    empty_scene_core(gpu, management, caps, Some(shake))
}

fn empty_scene_core(
    gpu: &Gpu,
    management: Option<crate::manager::WorkerControl>,
    caps: Vec<u32>,
    shake: Option<wlr_content::CameraShake>,
) -> SourceCore {
    use crate::{
        scene_producer::{SceneProducer, Start},
        scene_script_host::Factory,
    };

    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut core = SourceCore::new(SourceSetup {
        management,
        ..source_setup(caps)
    });
    let mut scene = wlr_content::Scene {
        width: 16,
        height: 16,
        clear_color: [0.0, 0.0, 0.0, 1.0],
        images: vec![],
        property_animations: vec![],
        draw_order: None,
        particles: vec![],
        particle_atlases: vec![],
        sounds: vec![],
        property_modules: vec![],
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake,
    };
    let producer = SceneProducer::prepare(
        gpu,
        format,
        Start {
            scene: &mut scene,
            scripts: &mut Factory::new(None, 144, None).unwrap(),
            management: None,
            stop: &wlr_platform::StopToken::default(),
            monitor: None,
            sound: None,
            placement: wlr_render::Placement::default(),
            images: None,
        },
        0,
    )
    .unwrap();
    core.install(format, GroupProducer::Scene(Box::new(producer)), None)
        .unwrap();
    core
}

#[test]
fn paused_fast_member_does_not_drive_live_service() {
    let gpu = crate::scene_script_live::tests::gpu();
    let (control, _events) = property_control();
    let mut core = scene_core(&gpu, Some(control.clone()), vec![144, 15]);

    let fast = Duration::from_secs_f64(1.0 / 144.0);
    let slow = Duration::from_secs_f64(1.0 / 15.0);
    for (index, interval) in [(0, fast), (1, slow)] {
        let slot = core.slot(index);
        slot.attached = true;
        slot.active = true;
        core.set_member_interval(index, interval);
    }

    let start = core.service.next().expect("running");
    let mut now = start;
    for hosted_audio in [false, true] {
        control.set_controller_audio(hosted_audio);
        for (fast_active, tick_interval) in [(true, fast), (false, slow), (true, fast)] {
            core.slot(0).active = fast_active;
            core.sync_pause(now).unwrap();

            let service_interval = if hosted_audio {
                tick_interval.min(34 * MS)
            } else {
                tick_interval
            };
            // Particles count only outputs with a recent present; mark one now
            // without feeding the observed cadence.
            for index in [0, 1] {
                core.slot(index).cadence.last = Some(now);
            }
            assert_eq!(core.particle_frame_interval(now), Some(tick_interval));
            assert_eq!(
                core.signals.service_interval(),
                service_interval,
                "hosted audio {hosted_audio}, fast output active {fast_active}"
            );

            // Supply a visual sample directly so the hosted control needs no audio device.
            core.service_at(
                FrameTime {
                    now,
                    frame_at: now,
                    elapsed: now - start,
                },
                1,
            )
            .unwrap();
            assert_eq!(
                core.service.next().expect("running"),
                now + service_interval
            );
            now += slow;
        }
    }
}

/// Pauses `core` with `pause(core, true)`, services the pause edge and
/// resumes ten seconds later with `pause(core, false)`.
fn assert_paused_source_sleeps(core: &mut SourceCore, pause: impl Fn(&mut SourceCore, bool)) {
    let start = Instant::now();
    core.sync_pause(start).unwrap();
    assert!(!core.paused());
    core.service(start, None, 0).unwrap();
    let at = start + 100 * MS;
    pause(core, true);
    core.sync_pause(at).unwrap();
    assert!(core.paused(), "the pause takes effect");
    assert!(core.service_due(at), "the pause edge is serviced once");
    let paused = core
        .service(at, None, 0)
        .unwrap()
        .expect("installed")
        .elapsed;
    let resumed_at = at + Duration::from_secs(10);
    assert!(
        !core.service_due(resumed_at),
        "a paused source has no service deadline"
    );
    assert_eq!(core.signals.next_service(), None);
    pause(core, false);
    core.sync_pause(resumed_at).unwrap();
    assert!(!core.paused());
    assert!(
        core.service_due(resumed_at),
        "the resume is serviced at once"
    );
    let resumed = core
        .service(resumed_at, None, 0)
        .unwrap()
        .expect("installed")
        .elapsed;
    assert!(
        resumed.abs_diff(paused) < Duration::from_micros(1),
        "the scene time continues from the pause: {paused:?} -> {resumed:?}"
    );
}

#[test]
fn paused_source_has_no_service_deadline_and_resumes_at_once() {
    let gpu = crate::scene_script_live::tests::gpu();
    let mut core = scene_core(&gpu, None, vec![30]);
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    // Without an attached surface the source pauses.
    assert_paused_source_sleeps(&mut core, |core, paused| {
        let slot = core.slot(0);
        slot.attached = !paused;
        slot.active = !paused;
    });
}

#[test]
fn desktop_paused_source_has_no_service_deadline_and_resumes_at_once() {
    let gpu = crate::scene_script_live::tests::gpu();
    let (control, _events) = property_control();
    let mut core = scene_core(&gpu, Some(control.clone()), vec![30]);
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    let revision = std::cell::Cell::new(0);
    assert_paused_source_sleeps(&mut core, |core, paused| {
        revision.set(revision.get() + 1);
        control
            .command_for_test(&serde_json::json!({"command":"desktop-pause","policy":{
                "request":5,"sequence":control.submission_identity().0,
                "revision":revision.get(),"paused":paused,"cap":null,"members":null,
                "muted":false}}))
            .expect("desktop policy");
        core.slot(0).active = !paused;
    });
}

#[test]
fn fastest_interval_counts_only_active_outputs() {
    let mut core = core(vec![60, 144]);
    let start = Instant::now();
    assert_eq!(
        fastest_interval(&core.slots, |_| Some(CanvasId::SOLE), CanvasId::SOLE, start),
        None
    );
    for (index, period) in [(0, 16_667), (1, 7_000)] {
        let slot = core.slot(index);
        slot.attached = true;
        slot.cadence.presented(start);
        slot.cadence
            .presented(start + Duration::from_micros(period));
    }
    let now = start + Duration::from_micros(17_000);
    core.slot(0).active = true;
    assert_eq!(
        fastest_interval(&core.slots, |_| Some(CanvasId::SOLE), CanvasId::SOLE, now),
        Some(Duration::from_micros(16_667))
    );
    core.slot(1).active = true;
    assert_eq!(
        fastest_interval(&core.slots, |_| Some(CanvasId::SOLE), CanvasId::SOLE, now),
        Some(Duration::from_micros(7_000))
    );
    // A paused or fenced output is not "the fastest".
    core.slot(1).active = false;
    assert_eq!(
        fastest_interval(&core.slots, |_| Some(CanvasId::SOLE), CanvasId::SOLE, now),
        Some(Duration::from_micros(16_667))
    );
    // Neither is a blocked one: no present for three of its intervals.
    core.slot(1).active = true;
    let blocked = start + Duration::from_micros(7_000 + 3 * 7_000 + 1);
    assert_eq!(
        fastest_interval(
            &core.slots,
            |_| Some(CanvasId::SOLE),
            CanvasId::SOLE,
            blocked
        ),
        Some(Duration::from_micros(16_667))
    );
}

#[test]
fn service_before_frame_only_when_due_before_the_next_frame() {
    let now = Instant::now();
    let mut clock = ServiceClock::new(now);
    clock.serviced(now - 30 * MS, 50 * MS);
    assert_eq!(
        clock.frame(now, 16 * MS),
        FrameService::NotDue,
        "due after the next frame: keep deadline"
    );
    assert_eq!(
        clock.frame(now, 25 * MS),
        FrameService::Service,
        "due before the next frame: service with this frame"
    );
}

/// A faster cadence advances a pending service from the last service time.
/// Leaving the old deadline pending delays the first service at the new rate.
#[test]
fn shorter_service_interval_advances_the_deadline() {
    let now = Instant::now();
    let mut clock = ServiceClock::new(now);
    clock.serviced(now, 50 * MS);
    clock.repace(16 * MS);
    assert_eq!(clock.next().expect("running"), now + 16 * MS);
    assert_eq!(clock.interval(), 16 * MS);
}

/// A slower cadence takes effect at the next service. Recomputing the pending
/// deadline from the last service would discard the frame's re-anchor.
#[test]
fn longer_service_interval_keeps_the_pending_deadline() {
    let now = Instant::now();
    let mut clock = ServiceClock::new(now);
    clock.serviced(now, 16 * MS);
    clock.reanchor(now + 10 * MS);
    clock.repace(20 * MS);
    let next = now + 26 * MS;
    assert_eq!(clock.next().expect("running"), next);
    assert_eq!(clock.interval(), 20 * MS);
    clock.serviced(next, clock.interval());
    assert_eq!(clock.next().expect("running"), next + 20 * MS);
}

/// A restart schedules service at once. The old service time would move
/// that deadline back into the paused span when the cadence gets faster.
#[test]
fn repacing_a_restarted_clock_keeps_the_immediate_deadline() {
    let now = Instant::now();
    let mut clock = ServiceClock::new(now);
    clock.serviced(now, 50 * MS);
    let resumed = now + Duration::from_secs(1);
    clock.restart(resumed);
    clock.repace(16 * MS);
    assert_eq!(clock.next().expect("running"), resumed);
    assert_eq!(clock.interval(), 16 * MS);
}

/// The first service stays immediately due. A clock that paces from
/// initialization would postpone it by the new interval.
#[test]
fn repacing_before_the_first_service_only_changes_the_interval() {
    let now = Instant::now();
    let mut clock = ServiceClock::new(now);
    clock.repace(16 * MS);
    assert_eq!(clock.next().expect("running"), now);
    assert_eq!(clock.interval(), 16 * MS);
}

/// The fastest attached slot bounds service using its actual or configured
/// interval. Configured-only pacing ignores reduce, and a detached fastest
/// output would keep the remaining source servicing at its old rate.
#[test]
fn service_cap_uses_only_attached_slots_and_prefers_applied_intervals() {
    let mut core = core(vec![60, 30]);
    assert_eq!(core.cap(), Duration::from_secs(1));
    core.slot(0).attached = true;
    core.slot(1).attached = true;
    assert_eq!(core.cap(), Duration::from_secs_f64(1.0 / 60.0));

    let reduced = Duration::from_secs(1) / 15;
    core.set_member_interval(0, reduced);
    assert_eq!(core.cap(), Duration::from_secs_f64(1.0 / 30.0));
    core.set_member_interval(1, 50 * MS);
    assert_eq!(core.cap(), 50 * MS);

    core.slot(1).attached = false;
    assert_eq!(core.cap(), reduced);
    core.slot(0).attached = false;
    assert_eq!(core.cap(), Duration::from_secs(1));
}

/// Regression: a service in `update` sets a deadline within one frame
/// interval (`s <= cap <= interval`), so a present right after it used to
/// service again with a near-zero step. Now the frame takes that service as
/// its own (re-anchoring the deadline at its end) without repeating it.
#[test]
fn a_frame_does_not_repeat_a_recent_service() {
    let serviced = Instant::now();
    let mut clock = ServiceClock::new(serviced);
    // State after `service(serviced)` with s = cap: what `update` leaves.
    clock.serviced(serviced, Duration::from_micros(5_556));
    let interval = Duration::from_micros(8_333);
    for late in [Duration::ZERO, MS, 2 * MS] {
        assert_eq!(
            clock.frame(serviced + late, interval),
            FrameService::Recent,
            "present {late:?} after a service: this frame's service"
        );
    }
    clock.reanchor(serviced + 2 * MS);
    assert_eq!(
        clock.next().expect("running"),
        serviced + 2 * MS + Duration::from_micros(5_556)
    );
    // A slow-service scene: a recent service that is not due before the next
    // frame leaves the deadline alone, so frames cannot postpone it forever.
    clock.serviced(serviced, 100 * MS);
    assert_eq!(
        clock.frame(serviced + 2 * MS, interval),
        FrameService::NotDue
    );
}

/// Two participants reaching the same routine deadline service the source
/// once: the first one under the lock moves the deadline, the second finds it
/// not due. Services follow the deadline, not the number of outputs.
#[test]
fn one_participant_services_each_deadline() {
    let interval = 10 * MS;
    let started = Instant::now();
    let mut clock = ServiceClock::new(started);
    let mut services = Vec::new();
    for elapsed in (0..=200).map(|ms| ms * MS) {
        // Both reach the source at the same time, one after the other.
        for participant in 0..2 {
            if clock.due(started + elapsed) {
                clock.serviced(started + elapsed, interval);
                services.push((participant, elapsed));
            }
        }
    }
    let deadlines: Vec<_> = (0..=20).map(|index| (0, index * interval)).collect();
    assert_eq!(services, deadlines, "(participant, time) of each service");
}

/// Only a change other outputs must show wakes them: a static source's change
/// and the readiness edge. A continuous source presents on every schedule.
#[test]
fn a_static_source_change_wakes_the_other_participants() {
    assert!(wakes_others(false, true, false), "static content changed");
    assert!(wakes_others(true, true, true), "the source became ready");
    assert!(!wakes_others(false, true, true), "continuous: own schedule");
    assert!(!wakes_others(false, false, false), "nothing changed");

    let signals = SourceSignals::default();
    let (servicer, other) = (
        Arc::new(WakeCount::default()),
        Arc::new(WakeCount::default()),
    );
    signals.join(0, Waker::from(Arc::clone(&servicer)));
    signals.join(1, Waker::from(Arc::clone(&other)));
    signals.notify(Some(0));
    assert_eq!(
        servicer.0.load(Ordering::Acquire),
        0,
        "it saw its own change"
    );
    assert_eq!(other.0.load(Ordering::Acquire), 1);
    assert!(!signals.take_stale(0));
    assert!(signals.take_stale(1), "the next update waits for the lock");
    assert!(!signals.take_stale(1), "once");
    // A participant still waiting for its output (no presenter) is marked,
    // so its first update after attaching looks at the source.
    assert!(signals.take_stale(3));
    signals.notify(None);
    assert!(
        signals.take_stale(0),
        "a source-level edge reaches everyone"
    );
}

/// A managed source control and the `property` events it reports.
fn property_control() -> (
    crate::manager::WorkerControl,
    std::sync::mpsc::Receiver<serde_json::Value>,
) {
    crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 5,
        connection: 1,
    })
}

/// A reset of the card often takes the compositor down with it. The other ends
/// of the device are no reset, and a run that was only asked to stop has no cause.
#[test]
fn only_a_lost_device_is_named_gpu_lost_and_only_for_a_failure() {
    use wlr_render::DeviceEnd;
    let compositor = || {
        Err::<(), _>(anyhow::Error::from(
            wlr_platform::PlatformError::WaylandCompositorLost {
                stage: "dispatch",
                message: "connection closed".into(),
            },
        ))
    };
    let failed = || Err(anyhow::anyhow!("present failed"));
    for (end, result, cause) in [
        (None, failed(), None),
        (None, compositor(), Some("compositor-lost")),
        (Some(DeviceEnd::Lost), failed(), Some("gpu-lost")),
        (Some(DeviceEnd::Lost), compositor(), Some("gpu-lost")),
        (Some(DeviceEnd::Lost), Ok(()), None),
        (
            Some(DeviceEnd::OutOfMemory),
            failed(),
            Some("gpu-out-of-memory"),
        ),
        (
            Some(DeviceEnd::OutOfMemory),
            compositor(),
            Some("compositor-lost"),
        ),
        (Some(DeviceEnd::Driver), failed(), None),
    ] {
        let (control, events) = property_control();
        if let Some(end) = end {
            control.device_ended(end);
        }
        control.finish(&result).expect("terminal receipt");
        let receipt = events.try_recv().expect("receipt");
        assert_eq!(receipt["cause"].as_str(), cause, "{end:?} {result:?}");
    }
}

fn set_property(
    control: &crate::manager::WorkerControl,
    revision: u64,
    name: &str,
    value: wlr_content::PropertyValue,
) {
    let change = crate::live_properties::PropertyChange {
        revision,
        name: name.into(),
        value,
    };
    control
        .command_for_test(
            &serde_json::json!({"command":"set-property","property":change.command()}),
        )
        .expect("queued");
}

fn video_properties() -> crate::live_properties::LiveProperties {
    let project = wlr_content::load_project(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/web/user-properties"),
    )
    .expect("fixture project");
    crate::live_properties::LiveProperties::new(
        wlr_content::Project::property_snapshot(&project).expect("fixture snapshot"),
        None,
    )
}

/// The group source takes the manager's changes from the root worker's
/// inbox once, applies them to its one session and reports each outcome as
/// an independent worker does. A Video source has no consumer.
#[test]
fn group_property_changes_are_applied_once_and_reported() {
    use crate::live_properties::LiveTarget;
    use wlr_content::{ComboValue, PropertyValue};
    let (control, events) = property_control();
    set_property(&control, 1, "phase", PropertyValue::Number(2.0));
    set_property(
        &control,
        2,
        "choice",
        PropertyValue::Combo(ComboValue::Number(7.0)),
    );
    let mut live = video_properties();
    let mut seen = Vec::new();
    let applied = apply_property_changes(&control, |change| {
        seen.push(change.revision);
        live.apply(LiveTarget::Video, &change.name, &change.value)
    });
    assert!(applied, "the valid change is applied (without a consumer)");
    assert_eq!(seen, [1, 2], "oldest first");
    let first = events.try_recv().expect("first outcome");
    assert_eq!(
        first,
        serde_json::json!({"event":"property","revision":1,"name":"phase",
            "result":{"outcome":"applied","note":"no_consumer"},"request":5,"connection":1})
    );
    let second = events.try_recv().expect("second outcome");
    assert_eq!(second["event"], "property");
    assert_eq!(second["revision"], 2);
    assert_eq!(second["result"]["outcome"], "rejected");
    assert!(events.try_recv().is_err(), "one event per change");
    assert_eq!(
        control.applied_properties(),
        [("phase".to_owned(), PropertyValue::Number(2.0))],
        "only the applied value is recorded"
    );
    assert!(
        !apply_property_changes(&control, |_| panic!("taken once")),
        "the inbox is drained"
    );
}

/// A recreated source receives the recorded value before new commands. A
/// replay through the command queue would consume the pending value or emit
/// a duplicate outcome for the recorded one.
#[test]
fn replay_applies_recorded_properties_without_reporting_or_draining_changes() {
    use wlr_content::{ApplyOutcome, PropertyValue};
    let (control, events) = property_control();
    let recorded = 2.0;
    set_property(&control, 1, "phase", PropertyValue::Number(recorded));
    assert!(apply_property_changes(&control, |_| ApplyOutcome::applied()));
    assert_eq!(events.try_recv().expect("original outcome")["revision"], 1);

    let pending = 3.0;
    set_property(&control, 2, "phase", PropertyValue::Number(pending));
    let mut replayed = 0;
    assert!(replay_applied_properties(&control, |name, value| {
        assert_eq!((name, value), ("phase", &PropertyValue::Number(recorded)));
        replayed += 1;
        ApplyOutcome::applied()
    }));
    assert_eq!(replayed, 1);
    assert!(events.try_recv().is_err(), "replay reports no outcome");

    assert!(apply_property_changes(&control, |change| {
        assert_eq!(change.revision, 2);
        assert_eq!(change.value, PropertyValue::Number(pending));
        ApplyOutcome::applied()
    }));
    assert_eq!(events.try_recv().expect("pending outcome")["revision"], 2);
}

/// A queued change wakes every participant (stale), so one of them takes
/// the source lock and applies it without waiting for a service deadline;
/// the removed waker is not called again.
#[test]
fn a_queued_property_change_wakes_the_group_participants() {
    let (control, _events) = property_control();
    let signals = Arc::new(SourceSignals::default());
    control.set_property_waker(Some(Waker::from(Arc::clone(&signals))));
    set_property(
        &control,
        1,
        "phase",
        wlr_content::PropertyValue::Number(1.0),
    );
    assert!(signals.take_stale(0) && signals.take_stale(1));
    control.set_property_waker(None);
    set_property(
        &control,
        2,
        "phase",
        wlr_content::PropertyValue::Number(2.0),
    );
    assert!(!signals.take_stale(0), "uninstalled");
}

/// A picture request wakes the source like a property change does.
#[test]
fn a_picture_request_wakes_the_source() {
    let (control, _events) = property_control();
    let signals = Arc::new(SourceSignals::default());
    control.set_property_waker(Some(Waker::from(Arc::clone(&signals))));
    let request = crate::still::StillRequest {
        id: 1,
        output: "DP-2".into(),
        path: "/cache/still.jpg".into(),
    };
    control
        .command_for_test(&serde_json::json!({"command":"save-still","still":request.command()}))
        .unwrap();
    assert!(signals.take_stale(0) && signals.take_stale(1));
    assert_eq!(control.stills().take(Some("DP-2")), Some(request));
}

/// The reuse window of a canvas follows the fastest active output composing
/// that canvas, not a faster output of another canvas.
#[test]
fn reuse_counts_the_fastest_output_of_the_same_canvas() {
    let first = CanvasId::SOLE;
    let second = first.next().expect("second canvas");
    let third = second.next().expect("third canvas");
    let slot = |fps: u32, active: bool| {
        let mut slot = Slot::new(Duration::from_secs(1) / fps);
        slot.active = active;
        slot
    };
    // A fast output on the first canvas, a slow one and an idle fast one on the second.
    let slots = [slot(60, true), slot(30, true), slot(144, false)];
    let canvas_of = |index: usize| [Some(first), Some(second), Some(second)][index];
    let now = Instant::now();
    let fastest = |canvas| fastest_interval(&slots, canvas_of, canvas, now);
    assert_eq!(fastest(first), Some(Duration::from_secs(1) / 60));
    assert_eq!(fastest(second), Some(Duration::from_secs(1) / 30));
    assert_eq!(fastest(third), None, "nobody composes the third canvas");
    let age = Duration::from_millis(10);
    assert!(!reuse_publication(age, fastest(first), false, false));
    assert!(
        reuse_publication(age, fastest(second), false, false),
        "the 60 Hz output of the first canvas does not shorten the second's window"
    );
    assert!(!reuse_publication(age, fastest(third), false, false));
}

/// A change applied in place makes every output compose a new production of
/// a static source; the other outputs are woken to show it.
#[test]
fn an_applied_property_change_repaints_every_output() {
    let mut core = core(vec![60, 60]);
    core.canvases
        .sync(&CanvasSet::sole(), |_| Some(CanvasId::SOLE))
        .expect("the source's one picture");
    let before = [core.demand(0), core.demand(1)];
    core.property_changed(0).expect("counted");
    assert_eq!(
        [core.demand(0), core.demand(1)],
        [before[0] + 1, before[1] + 1]
    );
    assert!(sole(&core).changed, "a static source must produce again");
    assert!(!core.signals.take_stale(0), "the applying output saw it");
    assert!(core.signals.take_stale(1), "the other output is woken");
}

/// Without any attached surface the source pauses; one attached surface is
/// enough to run it (the policy then decides).
#[test]
fn a_source_without_surfaces_pauses() {
    let mut core = core(vec![60, 60]);
    assert!(pause_requested(false, &core.slots), "nothing attached");
    core.slot(1).attached = true;
    assert!(!pause_requested(false, &core.slots));
    assert!(pause_requested(true, &core.slots), "policy pause");
}

/// The fastest active output owns the routine service wakeup; without an
/// active one, the first attached surface does.
#[test]
fn the_fastest_active_output_owns_the_service_wakeup() {
    let mut core = core(vec![60, 144, 60]);
    let start = Instant::now();
    core.slot(2).attached = true;
    core.refresh_owner();
    assert_eq!(core.signals.owner(), 2, "only attached surface");
    for (index, period) in [(0, 16_667), (1, 6_944)] {
        let slot = core.slot(index);
        slot.attached = true;
        slot.active = true;
        slot.cadence.presented(start);
        slot.cadence
            .presented(start + Duration::from_micros(period));
    }
    core.refresh_owner();
    assert_eq!(core.signals.owner(), 1);
    core.slot(1).active = false;
    core.refresh_owner();
    assert_eq!(core.signals.owner(), 0, "a paused output hands it over");
}

/// Among equally fast outputs (equal caps, cadences apart by jitter) the
/// wakeup stays with the output whose frame serviced last: its frame moved
/// the deadline to its own end. A clearly faster output still owns it, and a
/// servicer that stopped presenting hands it back.
#[test]
fn the_last_servicing_frame_owns_the_wakeup_among_equally_fast_outputs() {
    let us = Duration::from_micros;
    let sixty = [Some(us(16_667)), Some(us(16_702))];
    assert_eq!(service_owner(sixty.into_iter(), None, Some(0)), 0);
    assert_eq!(
        service_owner(sixty.into_iter(), Some(1), Some(0)),
        1,
        "jitter does not move the wakeup away from the servicer"
    );
    let mixed = [Some(us(8_333)), Some(us(6_944))];
    assert_eq!(
        service_owner(mixed.into_iter(), Some(0), Some(0)),
        1,
        "a 120 Hz servicer is not as fast as a 144 Hz output"
    );
    let paused = [Some(us(16_667)), None];
    assert_eq!(service_owner(paused.into_iter(), Some(1), Some(0)), 0);
    assert_eq!(
        service_owner([None, None].into_iter(), Some(1), Some(1)),
        1,
        "no active output: the first attached surface"
    );
    assert_eq!(service_owner([None, None].into_iter(), None, None), 0);
}

/// Regression (comparison.md, 2×cap60: 2.03–2.24 iterations per frame): the
/// wakeup went to the jitter-fastest output while the other one's frames
/// serviced, so that output woke for a deadline the servicing frame then
/// moved. A frame that services now takes the wakeup.
#[test]
fn a_servicing_frame_takes_the_service_wakeup() {
    let mut core = core(vec![60, 60]);
    let start = Instant::now();
    for (index, period) in [(0, 16_667), (1, 16_702)] {
        let slot = core.slot(index);
        slot.attached = true;
        slot.active = true;
        slot.cadence.presented(start);
        slot.cadence
            .presented(start + Duration::from_micros(period));
    }
    core.refresh_owner();
    assert_eq!(core.signals.owner(), 0, "jitter-fastest before any frame");
    let now = Instant::now();
    let time = core.frame_time(now, None, 1).expect("frame time");
    assert!(
        core.service_before_frame(time, core.interval(1), 1, None)
            .expect("service without a scene"),
        "the first deadline is due"
    );
    assert_eq!(core.signals.owner(), 1);
    core.refresh_owner();
    assert_eq!(core.signals.owner(), 1, "kept across exchanges");
    let time = core.frame_time(now + MS, None, 0).expect("frame time");
    assert!(
        core.service_before_frame(time, core.interval(0), 0, None)
            .expect("service without a scene"),
        "the next due frame services"
    );
    assert_eq!(core.signals.owner(), 0, "and takes the wakeup back");
}

#[test]
fn source_membership_retires_once_with_the_last_participant() {
    let source = SharedSource::new(core(vec![60, 60]));
    source.join(0).expect("first output");
    assert!(source.join(0).is_err(), "one participant per slot");
    assert!(source.join(4).is_err(), "at most four outputs");
    source.join(1).expect("second output");
    source.leave(0).expect("sibling still holds the source");
    assert!(source.take_completion().is_none());
    // An output that comes back mid-run takes its slot on the same source.
    source.join(0).expect("rejoin while the group runs");
    source.leave(1).expect("sibling still holds the source");
    assert!(source.take_completion().is_none());
    source.leave(0).expect("clean retirement");
    let completion = source.take_completion().expect("last participant retired");
    assert!(completion.result.is_ok());
    assert!(
        completion.cleanup_clean,
        "no surface ever admitted a scene: nothing to clean"
    );
    assert_eq!(completion.summary.totals.native_presented, [0; 4]);
    assert!(
        source.join(1).is_err(),
        "a retired group takes no new participant"
    );
}

#[test]
fn source_failure_reaches_every_participant_and_the_completion() {
    let mut failing = core(vec![60]);
    let error = failing.fail(invalid("producer failed"));
    assert!(error.to_string().contains("producer failed"));
    failing.fail(invalid("later failure"));
    assert!(failing.check().is_err());
    let source = SharedSource::new(failing);
    source.join(0).expect("joined");
    let result = source.leave(0);
    assert!(
        result
            .expect_err("first failure")
            .to_string()
            .contains("producer failed")
    );
    assert!(source.take_completion().expect("stored").result.is_err());
}

/// The worker's control hears that the source's preparation was cut short; a
/// refusal of the wallpaper is told from it.
#[test]
fn a_source_cut_short_by_a_stop_is_no_failure_of_its_worker() {
    use crate::{
        cleanup::Cleanup,
        manager::{Ticket, WorkerControl},
    };
    for (error, requested) in [
        (wlr_video::VideoError::Cancelled, true),
        (wlr_video::VideoError::Unsupported("codec"), false),
    ] {
        let (control, _events) = WorkerControl::for_test(Ticket {
            request: 1,
            connection: 0,
        });
        control.stop_token().stop();
        let mut core = core(vec![60]);
        core.management = Some(control.clone());
        let refused = core.refuse(Cleanup::of_preparation(&error.into()));
        let ended = control.as_requested(Err(refused.into()));
        assert_eq!(ended.is_ok(), requested, "{ended:?}");
    }
}

/// A source that was refused before it existed has nothing to retire: the
/// worker's receipt is clean and carries the refusal itself. Only a
/// preparation that left work running is a doubt.
#[test]
fn a_refused_source_is_retired_unless_its_preparation_left_work_running() {
    use crate::{
        cleanup::Cleanup,
        manager::{Ticket, WorkerControl},
    };
    let unreadable = || invalid("the media file cannot be read: moov atom not found");
    for (refusal, clean) in [
        (Cleanup::confirmed(unreadable()), true),
        (Cleanup::unconfirmed(unreadable()), false),
    ] {
        let mut core = core(vec![60]);
        let error = core.refuse(refusal);
        assert!(error.to_string().contains("moov atom not found"));
        assert!(core.check().is_err(), "every participant hears it");
        let source = SharedSource::new(core);
        source.join(0).expect("joined");
        source.leave(0).expect_err("the refusal ends the run");
        let completion = source.take_completion().expect("retired");
        assert_eq!(completion.cleanup_clean, clean);

        let (control, events) = WorkerControl::for_test(Ticket {
            request: 1,
            connection: 0,
        });
        crate::shared_host::group::independent_source_retired(
            &control,
            completion.cleanup_clean,
            completion.result.as_ref().err(),
        );
        let doubt = events.try_recv().ok();
        assert_eq!(doubt.is_none(), clean, "{doubt:?}");
        if let Some(doubt) = doubt {
            assert_eq!(doubt["event"], "cleanup-unconfirmed");
            let reason = doubt["error"].as_str().expect("a reason");
            assert!(reason.contains("moov atom not found"), "{reason}");
        }
    }
}

/// The dispatch loop reads both values without the source lock. Publishing
/// only the deadline would leave the owner using the initial interval.
#[test]
fn service_deadline_mirror_round_trips_without_the_lock() {
    let signals = SourceSignals::default();
    assert_eq!(signals.service_interval(), Duration::from_secs(1));
    let deadline = Instant::now() + 37 * MS;
    let interval = Duration::from_nanos(16_666_667);
    signals.publish_service(Some(deadline), interval);
    let read = signals.next_service().expect("a deadline");
    assert!(read <= deadline && deadline - read < Duration::from_micros(1));
    assert_eq!(signals.service_interval(), interval);
    signals.publish_service(Some(deadline), Duration::MAX);
    assert_eq!(signals.service_interval(), Duration::from_nanos(u64::MAX));
    // A sleeping source publishes no deadline; its interval stays readable.
    signals.publish_service(None, interval);
    assert_eq!(signals.next_service(), None);
    assert_eq!(signals.service_interval(), interval);
}

/// A finished preparation the paused source does not poll wakes every
/// participant and requests one service: the source has no deadline.
#[test]
fn preparation_wake_requests_one_paused_service() {
    let gpu = crate::scene_script_live::tests::gpu();
    let mut core = scene_core(&gpu, None, vec![30, 30]);
    let now = Instant::now();
    core.sync_pause(now).unwrap();
    assert!(core.paused(), "no surface is attached");
    core.service(now, None, 0).unwrap();
    assert_eq!(core.signals.next_service(), None, "the source sleeps");
    let woken = Arc::new(WakeCount::default());
    let other = Arc::new(WakeCount::default());
    core.signals.join(0, Waker::from(Arc::clone(&woken)));
    core.signals.join(1, Waker::from(Arc::clone(&other)));
    assert!(!core.signals.take_service_request());
    for index in [0, 1] {
        core.signals.take_stale(index);
    }

    core.signals.preparation_waker().wake();
    for (index, count) in [&woken, &other].into_iter().enumerate() {
        assert_eq!(
            count.0.load(Ordering::Acquire),
            1,
            "participant {index} woken"
        );
        assert!(
            core.signals.take_stale(index),
            "its update takes the source"
        );
    }
    assert!(core.signals.take_service_request(), "the first services it");
    assert!(!core.signals.take_service_request(), "once");
    // The requested service finds nothing left to poll: the source sleeps on.
    core.service(now + 50 * MS, None, 0).unwrap();
    assert_eq!(core.signals.next_service(), None);
}

/// A running source polls its work on its own cadence: script events and
/// preparation ends (a property script publishes on every tick) neither
/// request a service nor wake a participant until the pause edge arms the
/// waker; the resume disarms it again.
#[test]
fn preparation_wake_is_armed_only_while_paused() {
    let gpu = crate::scene_script_live::tests::gpu();
    let mut core = scene_core(&gpu, None, vec![30]);
    let woken = Arc::new(WakeCount::default());
    core.signals.join(0, Waker::from(Arc::clone(&woken)));
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    let now = Instant::now();
    core.sync_pause(now).unwrap();
    core.service(now, None, 0).unwrap();
    let next = core.signals.next_service();
    let waker = core.signals.preparation_waker();
    for _ in 0..30 {
        waker.wake_by_ref();
    }
    assert_eq!(woken.0.load(Ordering::Acquire), 0, "no participant woken");
    assert!(!core.signals.take_stale(0));
    assert!(!core.signals.take_service_request(), "no extra service");
    assert_eq!(
        core.signals.next_service(),
        next,
        "the cadence is unchanged"
    );

    let paused_at = now + 100 * MS;
    let slot = core.slot(0);
    slot.attached = false;
    slot.active = false;
    core.sync_pause(paused_at).unwrap();
    core.service(paused_at, None, 0).unwrap();
    core.signals.take_stale(0);
    let before = woken.0.load(Ordering::Acquire);
    waker.wake_by_ref();
    assert_eq!(
        woken.0.load(Ordering::Acquire),
        before + 1,
        "armed on pause"
    );
    assert!(core.signals.take_service_request());

    waker.wake_by_ref();
    let resumed_at = paused_at + 100 * MS;
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    core.sync_pause(resumed_at).unwrap();
    assert!(
        !core.signals.take_service_request(),
        "the resume drops a paused request"
    );
    waker.wake_by_ref();
    assert!(!core.signals.take_service_request(), "disarmed on resume");
}

/// Counts the wakes of a participant's loop.
#[derive(Default)]
struct WakeCount(std::sync::atomic::AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn poisoned_source_panics_with_its_reason() {
    let source = Arc::new(SharedSource::new(core(vec![60])));
    let holder = Arc::clone(&source);
    let panicked = std::thread::spawn(move || {
        let _core = holder.lock();
        panic!("output thread failed while holding the source");
    })
    .join();
    assert!(panicked.is_err());
    for attempt in [
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(source.lock()))),
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(source.try_lock()))),
    ] {
        let payload = attempt.expect_err("a poisoned source is not reused");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                payload
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
            })
            .unwrap_or_default();
        assert!(message.contains("shared source poisoned"), "{message}");
    }
}

/// Backlog 48 at the source: a rate change on the fly keeps the media
/// position. Ten seconds in, a rebuilt 4x clock would show 40 s; the source
/// stays at about 10 s and only runs faster from there.
#[test]
fn a_source_rate_change_on_the_fly_keeps_the_media_position() {
    let started = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .expect("the monotonic clock is more than ten seconds past its origin");
    let mut core = SourceCore::new(SourceSetup {
        started,
        ..source_setup(vec![60])
    });
    let before = core.source_time(Instant::now()).expect("local time");
    let fast = wlr_control::protocol::PlaybackRate::from_hundredths(400).expect("4x");
    core.set_playback_rate(fast);
    assert_eq!(core.clock.rate(), fast);
    let after = core.source_time(Instant::now()).expect("local time");
    assert!(before >= Duration::from_secs(10), "{before:?}");
    assert!(
        after >= before && after - before < Duration::from_secs(1),
        "no jump at the change: {before:?} -> {after:?}"
    );
}

#[cfg(feature = "bench")]
mod gpu {
    use super::*;

    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
    const SIZE: [u32; 2] = [320, 180];

    use crate::scene_producer::SceneProducer;
    use crate::shared_host::single::OutputControl;

    fn producer(gpu: &Gpu, path: &std::path::Path) -> SceneProducer {
        producer_with(gpu, path, |_| {})
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn held_commit_checks_the_new_cap_even_before_platform_dispatch_is_notified() {
        use crate::{
            manager::{Ticket, WorkerControl},
            shared_host::single::SingleControl,
        };
        use serde_json::json;
        use std::{
            sync::mpsc::{Receiver, SyncSender, sync_channel},
            task::{Wake, Waker},
        };
        use wlr_platform::{PresentOutcome, Presenter};

        struct DelayedDispatch {
            published: SyncSender<()>,
            resume: Mutex<Receiver<()>>,
        }
        impl Wake for DelayedDispatch {
            fn wake(self: Arc<Self>) {
                self.published.send(()).expect("observe policy publication");
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .expect("release platform notification");
            }
        }

        let ticket = Ticket {
            request: 1,
            connection: 1,
        };
        let (control, _events) = WorkerControl::for_test(ticket);
        let (mut presenter, source, _gpu, display) = static_output(
            Some(OutputControl::Single(SingleControl::new(
                control.clone(),
                false,
            ))),
            vec![60],
        );
        let sequence = control.submission_identity().0;
        control
            .command_for_test(&json!({"command":"activate","sequence":sequence}))
            .expect("activate member");
        assert_eq!(
            presenter.presentation_cap(),
            None,
            "platform paced without a cap"
        );
        presenter.hold_commit(Some(Instant::now()));

        let (checked, recheck) = sync_channel(0);
        let (published, policy_written) = sync_channel(0);
        let (release, resume) = sync_channel(0);
        let dispatch =
            control.register_presentation_waker(Waker::from(Arc::new(DelayedDispatch {
                published,
                resume: Mutex::new(resume),
            })));
        presenter.before_hold_check = Some(Box::new(move || {
            // On the split implementation this is the gap after reading the
            // old cap and before checking its separate notification epoch.
            checked.send(()).expect("presenter reached its hold");
            policy_written
                .recv_timeout(Duration::from_secs(2))
                .expect("new cap was published");
        }));
        let outcome = std::thread::scope(|scope| {
            let control = &control;
            let policy = scope.spawn(move || {
                recheck
                    .recv_timeout(Duration::from_secs(2))
                    .expect("start policy update");
                control
                    .command_for_test(&json!({"command":"desktop-pause","policy":{
                    "request":ticket.request,"sequence":sequence,"revision":1,"paused":false,
                    "cap":15,"members":null,"muted":false}}))
                    .expect("tighten the cap");
            });
            let outcome = presenter.present(Duration::ZERO);
            release.send(()).expect("resume ordinary platform dispatch");
            policy.join().expect("complete policy change");
            outcome.expect("held attempt")
        });
        drop(dispatch);
        assert_eq!(outcome, PresentOutcome::Skipped);
        let stats = display.stats();
        assert_eq!(stats.presents, 0);
        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    /// The scene of `path` after `edit`.
    fn producer_with(
        gpu: &Gpu,
        path: &std::path::Path,
        edit: impl FnOnce(&mut wlr_content::Scene),
    ) -> SceneProducer {
        let resolved =
            crate::project_selection::resolve(path, &Default::default()).expect("bench scene");
        let mut scene = wlr_content::load_scene_from_resolved(&resolved, None).expect("scene");
        edit(&mut scene);
        let mut scripts =
            crate::scene_script_host::Factory::new(None, 60, None).expect("script factory");
        let stop = wlr_platform::StopToken::default();
        SceneProducer::prepare(
            gpu,
            FORMAT,
            crate::scene_producer::Start {
                scene: &mut scene,
                scripts: &mut scripts,
                management: None,
                stop: &stop,
                monitor: None,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            },
            0,
        )
        .expect("producer")
    }

    fn gpu_core(producer: SceneProducer, caps: Vec<u32>) -> SourceCore {
        let mut core = core(caps);
        core.install(
            FORMAT,
            crate::shared_host::producer::GroupProducer::Scene(Box::new(producer)),
            None,
        )
        .expect("installed");
        core
    }

    fn static_output(
        control: Option<OutputControl>,
        caps: Vec<u32>,
    ) -> (
        crate::shared_host::output::SharedOutputPresenter,
        Arc<SharedSource>,
        Arc<Gpu>,
        Arc<wlr_platform::sim::SimDisplay>,
    ) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required"));
        let producer = producer(&gpu, &path);
        assert!(!producer.continuous(), "fixture must be static");
        let source = Arc::new(SharedSource::new(gpu_core(producer, caps)));
        let (presenter, display) = attach_static_output(&source, &gpu, 0, control);
        (presenter, source, gpu, display)
    }

    fn attach_static_output(
        source: &Arc<SharedSource>,
        gpu: &Arc<Gpu>,
        index: usize,
        control: Option<OutputControl>,
    ) -> (
        crate::shared_host::output::SharedOutputPresenter,
        Arc<wlr_platform::sim::SimDisplay>,
    ) {
        use crate::{
            output_sink::{OutputSink, OutputTarget, SurfaceState},
            shared_host::output::{Join, Member, SharedOutputPresenter},
        };
        use wlr_platform::{
            PhysicalSize, Presenter, StopToken,
            sim::{SimConfig, SimDisplay, SimTarget},
        };

        source.join(index).expect("join the source");
        let [width, height] = SIZE;
        let display = SimDisplay::new(SimConfig {
            refresh_hz: 60.0,
            jitter: Duration::ZERO,
            acquire_delay: Duration::ZERO,
            idle_callback: None,
            callback_jitter: Duration::ZERO,
            size: PhysicalSize { width, height },
        });
        let mut sink = OutputSink::create(gpu, OutputTarget::Sim(SimTarget(Arc::clone(&display))))
            .expect("offscreen sink");
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: FORMAT,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Opaque,
            view_formats: Vec::new(),
        };
        sink.configure(gpu, &config)
            .and_then(SurfaceState::require_configured)
            .expect("configure offscreen sink");
        let mut budget = Budget::default();
        budget
            .reserve(index, SIZE)
            .expect("reserve offscreen extent");
        let member = Member::new(index, control, None, None, StopToken::default()).expect("member");
        let mut presenter = SharedOutputPresenter::attach(Join {
            member,
            surface: wlr_platform::SurfaceSize {
                physical: PhysicalSize { width, height },
                css_size: SIZE,
                scale120: 120,
            },
            source: Arc::clone(source),
            sink,
            gpu: Arc::clone(gpu),
            config,
            budget: Arc::new(Mutex::new(budget)),
            external_stop: StopToken::default(),
            probe_clock: None,
            images: None,
            last_presented: None,
        })
        .expect("attach offscreen output");
        presenter.update(Duration::ZERO).expect("prepare scene");
        assert!(presenter.frame_pending(), "first static frame is pending");
        presenter.take_submission_request();
        (presenter, display)
    }

    fn report_device_loss(gpu: &Gpu) {
        gpu.device.destroy();
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(20)),
            })
            .expect("drain the queue and deliver the device-loss callback");
        assert!(gpu.ensure_device_available().is_err());
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn unheld_present_reports_only_diagnostic_native_completion() {
        use wlr_platform::{PresentOutcome, Presenter};

        let (mut presenter, source, _gpu, display) = static_output(None, vec![60]);
        for clear_deadline in [false, true] {
            if clear_deadline {
                assert!(presenter.hold_commit(Some(Instant::now())));
                assert!(presenter.hold_commit(None));
            }
            assert_eq!(
                presenter.present(Duration::ZERO).expect("unheld present"),
                PresentOutcome::Presented
            );
            assert!(presenter.last_submission_time().is_none());
            assert!(presenter.last_ready_time().is_none());
            assert!(presenter.diagnostic_native_completion().is_some());
        }
        assert_eq!(display.stats().presents, 2);

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    /// Two 1x1 frames of 100 ms each, repeated forever.
    fn blinking() -> wlr_content::ImageSource {
        let mut data = b"GIF89a\x01\0\x01\0\xf2\0\0".to_vec();
        data.extend([[0; 3], [255, 0, 0], [0, 255, 0]].as_flattened());
        data.extend([0; 5 * 3]);
        data.extend_from_slice(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\0\0\0");
        for colour in [1u8, 2] {
            data.extend_from_slice(b"\x21\xf9\x04\x04\x0a\0\0\0");
            data.extend_from_slice(b"\x2c\0\0\0\0\x01\0\x01\0\0\x03\x02");
            data.extend([8 | (colour << 4), 9, 0]);
        }
        data.push(0x3b);
        let image = wlr_content::decode_raw_image(
            &data,
            "blinking.gif",
            wlr_content::Limits::default(),
            &mut || Ok(()),
        )
        .expect("animation");
        let sampling = wlr_content::TextureSampling {
            address: wlr_content::TextureAddress::ClampToEdge,
            mag: wlr_content::TextureFilter::Nearest,
            min: wlr_content::TextureFilter::Nearest,
            mip: wlr_content::TextureFilter::Nearest,
        };
        wlr_content::ImageSource::Raw(wlr_content::RawImageSource::new(image, sampling))
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn prepared_frames_are_freed_when_the_last_surface_leaves() {
        use wlr_platform::Presenter;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required"));
        let producer = producer_with(&gpu, &path, |scene| scene.images[0].source = blinking());
        let source = Arc::new(SharedSource::new(gpu_core(producer, vec![60, 60])));
        let buffers = || {
            let mut core = source.lock();
            let Some(crate::shared_host::producer::GroupProducer::Scene(producer)) =
                &mut core.producer
            else {
                panic!("a scene is installed");
            };
            producer.prepared_frame_buffers()
        };
        let (mut first, _first_display) = attach_static_output(&source, &gpu, 0, None);
        first.present(Duration::ZERO).expect("present");
        assert!(buffers() > 0, "the next frame is prepared");
        let (mut second, _second_display) = attach_static_output(&source, &gpu, 1, None);

        first.shutdown().expect("detach the first output");
        assert!(buffers() > 0, "the second output still shows the scene");
        second.shutdown().expect("detach the second output");
        assert_eq!(buffers(), 0);
        source.leave(0).expect("leave the source");
        source.leave(1).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn held_present_reaches_the_sink_at_or_after_the_deadline() {
        use wlr_platform::{PresentOutcome, Presenter};

        let (mut presenter, source, _gpu, display) = static_output(None, vec![60]);
        assert_eq!(
            presenter.present(Duration::ZERO).expect("warm-up present"),
            PresentOutcome::Presented
        );
        let before = display.stats();
        // Long enough that composition finishes first even on a loaded GPU.
        let deadline = Instant::now() + Duration::from_millis(300);
        assert!(presenter.hold_commit(Some(deadline)));
        assert_eq!(
            presenter.present(Duration::ZERO).expect("held present"),
            PresentOutcome::Presented
        );
        let ready = presenter.last_ready_time().expect("frame ready time");
        let submitted = presenter.last_submission_time().expect("submission time");
        assert!(
            ready < deadline,
            "composition must finish before the hold ends"
        );
        // An unchanged policy wakes the hold exactly once, at the deadline.
        assert_eq!(presenter.hold_wakeups, 1);
        assert!(ready <= submitted);
        assert_eq!(presenter.diagnostic_native_completion(), Some(submitted));

        let stats = display.stats().since(&before);
        assert_eq!(stats.presents, 1);
        assert_eq!(stats.production_age.count, 1);
        let produced = sole(&source.lock())
            .current
            .as_ref()
            .expect("production")
            .produced_at;
        let age = Duration::from_nanos(
            u64::try_from(stats.production_age.sum_ns).expect("one frame's production age"),
        );
        let sink_present = produced + age;
        assert!(deadline <= sink_present && sink_present <= submitted);

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn sim_cap_paces_unheld_frames_from_the_attempt_start() {
        use crate::shared_host::output::SharedOutputPresenter;
        use wlr_platform::{
            FactoryError, FpsMode, OutputMode, PointerPolicy, PresentOutcome, Presenter,
            RunOptions, StopReason, StopToken, SurfaceSize, sim,
        };

        // A slow cap and long work keep the commit anchor apart from wake-up jitter
        // of a loaded machine running the GPU tests in parallel.
        const CAP: u32 = 5;
        const WORK: Duration = Duration::from_millis(100);

        // Keep the static scene eligible for both attempts and record the starts
        // supplied by the platform loop.
        struct TimedOutput<'a> {
            presenter: &'a mut SharedOutputPresenter,
            starts: &'a mut Vec<Duration>,
            stop: StopToken,
        }

        impl Presenter for TimedOutput<'_> {
            type Error = RenderError;

            fn resize(&mut self, surface: SurfaceSize) -> Result<(), RenderError> {
                self.presenter.resize(surface)
            }

            fn present(&mut self, elapsed: Duration) -> Result<PresentOutcome, RenderError> {
                self.starts.push(elapsed);
                std::thread::sleep(WORK);
                let outcome = self.presenter.present(elapsed)?;
                if self.starts.len() == 2 {
                    self.stop.stop();
                }
                Ok(outcome)
            }

            fn last_submission_time(&self) -> Option<Instant> {
                self.presenter.last_submission_time()
            }
        }

        let (mut presenter, source, _gpu, display) = static_output(None, vec![CAP]);
        assert_eq!(
            presenter.present(Duration::ZERO).expect("warm-up present"),
            PresentOutcome::Presented
        );
        let mut starts = Vec::with_capacity(2);
        let stop = StopToken::default();
        // Installed once: the run is never held, so the factory is not called again.
        let mut output = Some(TimedOutput {
            presenter: &mut presenter,
            starts: &mut starts,
            stop: stop.clone(),
        });
        let report = sim::run(
            RunOptions {
                pointer_policy: PointerPolicy::Passthrough,
                mode: OutputMode::Background {
                    output: "sim-cap".into(),
                },
                duration: Some(Duration::from_secs(2)),
                max_fps: CAP,
                fps_mode: FpsMode::Cap,
                stop,
                hold: wlr_platform::SurfaceHold::default(),
                compositor_ipc: None,
            },
            display,
            |_, _| Ok::<_, FactoryError<RenderError>>(output.take().expect("one factory call")),
        )
        .expect("run the simulator without presentation feedback");
        assert_eq!(report.reason, StopReason::Requested);
        assert_eq!(report.frames_presented, 2);
        let spacing = starts[1] - starts[0];
        let interval = Duration::from_secs_f64(1.0 / f64::from(CAP));
        // The first present anchors the timer. A commit anchor adds at least WORK;
        // up to 60 % of it is left for scheduling jitter of a loaded machine.
        assert!(
            (interval..interval + WORK * 3 / 5).contains(&spacing),
            "expected a start-to-start interval near {interval:?}, got {spacing:?}"
        );

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    /// Every acquired image is presented, still held for the next frame or replaced with the
    /// whole ring, whatever a frame was given up for. None is lost.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn frames_given_up_after_acquire_never_use_up_the_images() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::shared_host::single::SingleControl;
        use serde_json::json;
        use wlr_platform::{PhysicalSize, PresentOutcome, Presenter};

        let ticket = Ticket {
            request: 1,
            connection: 1,
        };
        let (control, _events) = WorkerControl::for_test(ticket);
        let (mut presenter, source, _gpu, display) = static_output(
            Some(OutputControl::Single(SingleControl::new(
                control.clone(),
                false,
            ))),
            vec![60],
        );
        let activate = || {
            let sequence = control.submission_identity().0;
            control
                .command_for_test(&json!({"command":"activate","sequence":sequence}))
                .expect("activate the prepared output");
        };
        let revision = std::cell::Cell::new(0);
        let set_policy = |paused: bool, cap: Option<u32>| {
            revision.set(revision.get() + 1);
            control
                .command_for_test(&json!({"command":"desktop-pause","policy":{
                    "request":ticket.request,"sequence":control.submission_identity().0,
                    "revision":revision.get(),"paused":paused,"cap":cap,"members":null,
                    "muted":false}}))
                .expect("set the desktop policy");
        };
        // Images acquired, presented, and waits for an image that never came.
        let images = || {
            let stats = display.stats();
            (
                stats.acquire_wait.count,
                stats.presents,
                stats.acquire_timeouts,
            )
        };
        let given_up = |presenter: &mut crate::shared_host::output::SharedOutputPresenter,
                        paused: bool,
                        cap: Option<u32>| {
            set_policy(false, None);
            presenter.update(Duration::ZERO).expect("follow the policy");
            presenter.presentation_cap();
            presenter.hold_commit(Some(Instant::now()));
            presenter.before_hold_check = Some(Box::new({
                let control = control.clone();
                let next = revision.get() + 1;
                revision.set(next);
                move || {
                    control
                        .command_for_test(&json!({"command":"desktop-pause","policy":{
                            "request":ticket.request,"sequence":control.submission_identity().0,
                            "revision":next,"paused":paused,"cap":cap,"members":null,
                            "muted":false}}))
                        .expect("the policy changes while the frame is held");
                }
            }));
            assert_eq!(
                presenter.present(Duration::ZERO).expect("given up"),
                PresentOutcome::Skipped
            );
        };
        let shown = |presenter: &mut crate::shared_host::output::SharedOutputPresenter| {
            set_policy(false, None);
            presenter.update(Duration::ZERO).expect("follow the policy");
            presenter.presentation_cap();
            presenter.hold_commit(Some(Instant::now()));
            assert_eq!(
                presenter.present(Duration::ZERO).expect("allowed frame"),
                PresentOutcome::Presented
            );
        };

        activate();
        for _ in 0..=wlr_platform::sim::IMAGES {
            given_up(&mut presenter, false, Some(30));
            given_up(&mut presenter, true, None);
        }
        assert_eq!(images(), (1, 0, 0), "one image waits for its frame");
        shown(&mut presenter);
        assert_eq!(images(), (1, 1, 0), "and is shown with it");

        given_up(&mut presenter, false, Some(30));
        assert_eq!(images(), (2, 1, 0));
        let css_size = [SIZE[0] * 2, SIZE[1]];
        presenter
            .resize(wlr_platform::SurfaceSize {
                physical: PhysicalSize {
                    width: css_size[0],
                    height: css_size[1],
                },
                css_size,
                scale120: 120,
            })
            .expect("resize replaces the images");
        presenter.update(Duration::ZERO).expect("prepare again");
        activate();
        for presented in 2..2 + wlr_platform::sim::IMAGES as u64 {
            shown(&mut presenter);
            assert_eq!(
                images(),
                (presented + 1, presented, 0),
                "the image held at the resize went with the old ring"
            );
        }
        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn held_present_rechecks_desktop_policy_before_committing() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::shared_host::single::SingleControl;
        use serde_json::json;
        use wlr_platform::{PresentOutcome, Presenter};

        const TICKET: Ticket = Ticket {
            request: 1,
            connection: 1,
        };
        fn set_policy(control: &WorkerControl, revision: u64, paused: bool, cap: Option<u32>) {
            control
                .command_for_test(&json!({"command":"desktop-pause","policy":{
                    "request":TICKET.request,"sequence":control.submission_identity().0,
                    "revision":revision,"paused":paused,"cap":cap,"members":null,"muted":false}}))
                .expect("set the desktop policy");
        }

        for (old_cap, cap, paused, expected) in [
            (Some(30), Some(15), false, PresentOutcome::Skipped),
            (None, Some(15), false, PresentOutcome::Skipped),
            (Some(30), None, true, PresentOutcome::Skipped),
            (Some(15), Some(30), false, PresentOutcome::Presented),
        ] {
            let (control, _events) = WorkerControl::for_test(TICKET);
            let (mut presenter, source, _gpu, display) = static_output(
                Some(OutputControl::Single(SingleControl::new(
                    control.clone(),
                    false,
                ))),
                vec![60],
            );
            control
                .command_for_test(
                    &json!({"command":"activate","sequence":control.submission_identity().0}),
                )
                .expect("activate the prepared output");
            assert!(presenter.presentation_allowed());
            presenter.take_submission_request();
            set_policy(&control, 1, false, old_cap);
            // The platform reads the cap it paces with before supplying the deadline.
            assert_eq!(presenter.presentation_cap(), old_cap);
            let started = Instant::now();
            let deadline = started + Duration::from_secs(1);
            assert!(presenter.hold_commit(Some(deadline)));
            let (hold_started, waiting) = std::sync::mpsc::sync_channel(1);
            presenter.hold_wait_started = Some(hold_started);
            let policy_control = control.clone();
            let policy_thread = std::thread::spawn(move || {
                waiting
                    .recv_timeout(Duration::from_secs(2))
                    .expect("the frame entered its hold");
                set_policy(&policy_control, 2, paused, cap);
                Instant::now()
            });

            let actual = presenter.present(Duration::ZERO).expect("held attempt");
            let finished = Instant::now();
            let changed_at = policy_thread.join().expect("policy thread");
            assert!(changed_at < deadline, "policy must change during the hold");
            assert_eq!(
                actual, expected,
                "cap {old_cap:?} to {cap:?}, paused {paused}"
            );
            let stats = display.stats();
            if expected == PresentOutcome::Presented {
                assert_eq!(presenter.hold_wakeups, 2, "policy event and deadline");
                assert_eq!(stats.presents, 1);
                assert!(presenter.last_submission_time().expect("native commit") >= deadline);
                assert!(!presenter.frame_pending());
            } else {
                assert!(finished - started < Duration::from_millis(500));
                assert!((1..=3).contains(&presenter.hold_wakeups));
                assert_eq!(stats.presents, 0);
                assert!(presenter.last_submission_time().is_none());
                if paused {
                    assert!(!presenter.presentation_allowed() && !presenter.frame_pending());
                    set_policy(&control, 3, false, None);
                    presenter.update(Duration::ZERO).expect("observe resume");
                }
                assert!(presenter.presentation_allowed());
                assert!(presenter.take_submission_request());
                assert!(presenter.frame_pending(), "pending until native present");
            }
            presenter.shutdown().expect("detach offscreen output");
            source.leave(0).expect("retire the source");
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn only_a_members_own_policy_wakes_its_held_frame() {
        use crate::manager::{
            Ticket, WorkerControl,
            group_control::{MemberEvent, Message},
        };
        use serde_json::json;
        use wlr_platform::{PresentOutcome, Presenter};

        let root = Ticket {
            request: 9,
            connection: 1,
        };
        let (control, _events) = WorkerControl::for_test(root);
        control
            .shared_profile_prepared()
            .expect("prepare group root");
        let assignments =
            ["A", "B"].map(|output| json!({"output":output,"project":"/variant-b-fixture"}));
        let config = crate::config::Config::parse(
            &serde_json::to_vec(
                &json!({"version":crate::config::CURRENT_VERSION,"assignments":assignments}),
            )
            .unwrap(),
        )
        .expect("group assignments");
        let group = control
            .install_group(
                config
                    .assignments
                    .into_iter()
                    .enumerate()
                    .map(|(index, assignment)| {
                        (
                            assignment,
                            Ticket {
                                request: root.request + 1 + index as u64,
                                ..root
                            },
                        )
                    })
                    .collect(),
            )
            .expect("group control");
        let (mut presenter, source, _gpu, display) = static_output(
            Some(OutputControl::Group {
                control: Arc::clone(&group),
                index: 0,
            }),
            vec![60, 60],
        );
        let binding = crate::manager_visual::binding(&json!({
            "connection":1,"surface":1,"geometry":1,"physical":SIZE,"logical":SIZE,"scale120":120
        }))
        .expect("test binding");
        for index in 0..2 {
            group.visual(index, binding).expect("bind member");
            group.prepared(index).expect("prepare member");
            let member = group.snapshot(index).expect("group member");
            let context = member.current.expect("bound member");
            group
                .command(Message::Member {
                    address: member.address,
                    event: MemberEvent::Activate {
                        sequence: context.sequence,
                        confirmation: context.confirmation,
                    },
                })
                .expect("activate member");
        }
        assert!(presenter.presentation_allowed());

        let set_policy = |control: &WorkerControl, revision, cap_a, cap_b, muted| {
            control
                .command_for_test(&json!({"command":"desktop-pause","policy":{
                "request":root.request,"sequence":1,"revision":revision,"paused":false,
                "cap":null,"members":{"A":{"paused":false,"cap":cap_a},
                    "B":{"paused":false,"cap":cap_b}},"muted":muted}}))
                .expect("apply group desktop policy");
        };
        set_policy(&control, 1, Some(30), Some(30), false);
        assert_eq!(presenter.presentation_cap(), Some(30));
        for change_own_cap in [false, true] {
            let wakeups = presenter.hold_wakeups;
            let before = display.stats();
            let deadline = Instant::now() + Duration::from_secs(1);
            presenter.hold_commit(Some(deadline));
            let (hold_started, waiting) = std::sync::mpsc::sync_channel(1);
            presenter.hold_wait_started = Some(hold_started);
            let (outcome, finished) = std::thread::scope(|scope| {
                let control = &control;
                let set_policy = &set_policy;
                let policy = scope.spawn(move || {
                    waiting
                        .recv_timeout(Duration::from_secs(2))
                        .expect("frame is holding");
                    if change_own_cap {
                        set_policy(control, 4, Some(15), Some(15), true);
                    } else {
                        set_policy(control, 2, Some(30), Some(15), false);
                        set_policy(control, 3, Some(30), Some(15), true);
                    }
                    assert!(
                        Instant::now() < deadline,
                        "policy changed before the deadline"
                    );
                });
                let outcome = presenter.present(Duration::ZERO).expect("held frame");
                let finished = Instant::now();
                policy.join().expect("policy update");
                (outcome, finished)
            });
            assert_eq!(presenter.hold_wakeups - wakeups, 1);
            let stats = display.stats().since(&before);
            if change_own_cap {
                assert_eq!(outcome, PresentOutcome::Skipped);
                assert!(finished < deadline, "A's cap interrupted the hold");
                assert_eq!(stats.presents, 0);
            } else {
                assert_eq!(outcome, PresentOutcome::Presented);
                assert_eq!(stats.presents, 1);
                assert!(presenter.last_submission_time().expect("native commit") >= deadline);
                assert!(control.desktop_muted());
            }
        }
        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    /// The picture is the frame on screen, pixel for pixel, and costs the
    /// output nothing: no present is owed for it and the next one is ordinary.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_still_is_the_presented_frame_and_owes_no_present() {
        use wlr_platform::{PresentOutcome, Presenter};

        let (mut presenter, source, gpu, display) = static_output(None, vec![60]);
        assert!(
            source.lock().still(0, &gpu, SIZE).unwrap().is_none(),
            "nothing is drawn yet"
        );
        assert_eq!(
            presenter.present(Duration::ZERO).unwrap(),
            PresentOutcome::Presented
        );
        let mut shown = readback(&gpu, &presenter.presented_frame().expect("presented"));
        for pixel in shown.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let still = source.lock().still(0, &gpu, SIZE).unwrap().expect("drawn");
        assert_eq!(still.size, SIZE);
        assert!(
            shown.iter().any(|&byte| byte != shown[0]),
            "not a flat frame"
        );
        assert!(
            still.readback.rgba(&gpu).unwrap() == shown,
            "the same pixels"
        );
        presenter.update(Duration::ZERO).unwrap();
        assert!(!presenter.frame_pending());
        assert_eq!(display.stats().presents, 1);

        // A pause edge ends the frame the outputs reuse, not the picture.
        source
            .lock()
            .canvases
            .get_mut(CanvasId::SOLE)
            .unwrap()
            .current = None;
        let paused = source.lock().still(0, &gpu, SIZE).unwrap().expect("kept");
        assert!(paused.readback.rgba(&gpu).unwrap() == shown, "still them");

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn device_loss_reaches_update_after_the_last_static_frame() {
        use wlr_platform::{PresentOutcome, Presenter};

        let (mut presenter, source, gpu, display) = static_output(None, vec![60]);
        assert_eq!(
            presenter.present(Duration::ZERO).unwrap(),
            PresentOutcome::Presented
        );
        assert!(!presenter.frame_pending());
        let before = display.stats();

        report_device_loss(&gpu);
        let error = presenter
            .update(Duration::ZERO)
            .expect_err("lost device on idle update");
        assert!(
            matches!(error, RenderError::Initialization(message) if message.starts_with("GPU device lost"))
        );
        assert_eq!(display.stats(), before, "no new acquisition or present");

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn device_loss_during_present_leaves_the_frame_unacknowledged() {
        use wlr_platform::Presenter;

        let (mut presenter, source, _gpu, display) = static_output(None, vec![60]);
        presenter.after_sink_present = Some(report_device_loss);

        let error = presenter
            .present(Duration::ZERO)
            .expect_err("lost device during present");
        assert!(
            matches!(error, RenderError::Initialization(message) if message.starts_with("GPU device lost"))
        );
        assert_eq!(display.stats().presents, 1, "the sink reached present");
        assert!(presenter.diagnostic_native_completion().is_none());
        assert!(presenter.last_ready_time().is_none());
        assert!(presenter.last_submission_time().is_none());
        assert_eq!(source.lock().totals.native_presented[0], 0);
        assert!(
            presenter.frame_pending(),
            "the member never acknowledged the frame"
        );

        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    /// A script hides the only moving layer: the frame that stops the scene is
    /// drawn by one output, and every output ends on it.
    #[test]
    #[ignore = "needs a Vulkan GPU"]
    fn every_output_ends_on_the_picture_that_stopped_the_scene() {
        for caps in [vec![60], vec![60, 60], vec![120, 30]] {
            stops_on_one_picture(&caps);
        }
    }

    fn stops_on_one_picture(caps: &[u32]) {
        use crate::scene_script_live::tests::{
            Project, effect_text, load_live_with, shader_worker,
        };
        use wlr_platform::Presenter;
        let mut text = effect_text("export function update(v){ return engine.runtime < 1; }");
        let script = text["text"]["script"].take();
        text["text"] = serde_json::json!("I");
        text["visible"] = serde_json::json!({"value": true, "script": script});
        let project = Project::new(serde_json::json!([{"image": "models/sq.json"}, text]))
            .with_green_effect();
        project.write(
            "shaders/green.frag",
            br#"uniform sampler2D g_Texture0;
uniform float g_Time;
varying vec2 uv;
void main() {
    vec4 c = texSample2D(g_Texture0, uv);
    gl_FragColor = vec4(0.0, c.r * (0.5 + 0.5 * sin(g_Time)), 0.0, c.a);
}"#,
        );
        let (scene, live) = load_live_with(&project, Some(&shader_worker()));
        let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required"));
        let producer =
            crate::scene_producer::live_static_tests::prepare_as(&gpu, scene, live, FORMAT);
        assert!(producer.continuous(), "the shown layer moves");
        let source = Arc::new(SharedSource::new(gpu_core(producer, caps.to_vec())));
        let mut outputs: Vec<_> = (0..caps.len())
            .map(|index| attach_static_output(&source, &gpu, index, None))
            .collect();
        let started = Instant::now();
        let mut last = vec![started; caps.len()];
        let mut stopped: Option<Instant> = None;
        // Every output gets a second after the stop to present what it owes.
        while stopped.is_none_or(|at| at.elapsed() < Duration::from_secs(1)) {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{caps:?}: the scene never stopped"
            );
            for (index, (output, _)) in outputs.iter_mut().enumerate() {
                output.update(Duration::ZERO).unwrap();
                output.take_submission_request();
                let interval = Duration::from_secs(1) / caps[index];
                if output.frame_pending() && last[index].elapsed() >= interval {
                    last[index] = Instant::now();
                    output.present(Duration::ZERO).unwrap();
                }
            }
            if !source.lock().continuous() {
                stopped.get_or_insert_with(Instant::now);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let still = source.lock().still(0, &gpu, SIZE).unwrap().unwrap();
        let mut picture = still.readback.rgba(&gpu).unwrap();
        for pixel in picture.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        for (index, (mut output, _)) in outputs.into_iter().enumerate() {
            assert!(!output.frame_pending(), "{caps:?}: output {index} rests");
            let shown = readback(&gpu, &output.presented_frame().unwrap());
            assert!(shown == picture, "{caps:?}: output {index} kept a picture");
            output.shutdown().unwrap();
            source.leave(index).unwrap();
        }
    }

    fn output(gpu: &Gpu) -> wgpu::Texture {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("variant-b-pixel-output"),
            size: wgpu::Extent3d {
                width: SIZE[0],
                height: SIZE[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn readback(gpu: &Gpu, texture: &wgpu::Texture) -> Vec<u8> {
        let stride = (SIZE[0] * 4).div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("variant-b-readback"),
            size: u64::from(stride) * u64::from(SIZE[1]),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(SIZE[1]),
                },
            },
            wgpu::Extent3d {
                width: SIZE[0],
                height: SIZE[1],
                depth_or_array_layers: 1,
            },
        );
        gpu.queue.submit([encoder.finish()]);
        let (sender, mapped) = std::sync::mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(20)),
            })
            .expect("GPU idle");
        mapped
            .recv_timeout(Duration::from_secs(1))
            .expect("mapped")
            .expect("map");
        let bytes = buffer.slice(..).get_mapped_range().expect("range");
        bytes
            .chunks(stride as usize)
            .flat_map(|row| row[..SIZE[0] as usize * 4].iter().copied())
            .collect()
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn run_single_prepares_activates_and_presents_a_scene() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::output_sink::Backend;
        use crate::shared_host::{GroupStart, output::LastPresented, single};
        use serde_json::json;
        use wlr_platform::sim::{SimConfig, SimDisplay};
        use wlr_platform::{FpsMode, OutputMode, PhysicalSize, PointerPolicy, StopReason};

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let resolved =
            crate::project_selection::resolve(&path, &Default::default()).expect("fixture project");
        let mut scene =
            wlr_content::load_scene_from_resolved(&resolved, None).expect("fixture scene");
        let mut scripts =
            crate::scene_script_host::Factory::new(None, 60, None).expect("script factory");
        let (control, events) = WorkerControl::for_test(Ticket {
            request: 7,
            connection: 3,
        });
        let stop = control.stop_token();
        let start = GroupStart::Scene(crate::scene_producer::Start {
            scene: &mut scene,
            scripts: &mut scripts,
            management: Some(&control),
            stop: &stop,
            monitor: None,
            sound: None,
            placement: wlr_render::Placement::default(),
            images: None,
        });
        let [width, height] = SIZE;
        let display = SimDisplay::new(SimConfig {
            refresh_hz: 60.0,
            jitter: Duration::ZERO,
            acquire_delay: Duration::ZERO,
            idle_callback: None,
            callback_jitter: Duration::ZERO,
            size: PhysicalSize { width, height },
        });
        let timeout = Duration::from_secs(20);
        let (output, mut setup) = single::setup(
            &start,
            OutputMode::Background {
                output: "sim-single".into(),
            },
            single::Options {
                duration: Some(timeout),
                member: single::MemberOptions {
                    pointer_policy: PointerPolicy::SurfaceLocal,
                    fps_mode: FpsMode::Cap,
                    max_fps: 60,
                },
                mode: crate::presentation::Mode::Source,
                properties: None,
                rate: wlr_control::protocol::PlaybackRate::NORMAL,
            },
            single::Adapter::process(|| None).expect("process GPU"),
            Backend::Sim(Arc::clone(&display)),
        );
        let last = LastPresented::default();
        setup.last_presented = Some(Arc::clone(&last));
        let test_manager = control.clone();
        let manager = std::thread::spawn(move || {
            let deadline = Instant::now() + timeout;
            let mut entered = false;
            let mut prepared = None;
            while let Ok(event) =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                match event["event"].as_str() {
                    Some("preparing-source") => entered = true,
                    Some("prepared") => {
                        assert!(entered, "factory entry must precede preparation");
                        test_manager
                            .command_for_test(
                                &json!({"command":"activate", "sequence":event["sequence"]}),
                            )
                            .expect("activate this prepared surface");
                        prepared = Some(event);
                    }
                    Some("first-present-submitted") => {
                        test_manager
                            .command_for_test(&json!({"command":"stop"}))
                            .expect("stop after the first native submission");
                        return (prepared, Some(event), events);
                    }
                    Some("shared-source-retired") => {
                        panic!("group retirement from a single worker")
                    }
                    _ => {}
                }
            }
            test_manager.stop_token().stop();
            (prepared, None, events)
        });
        let report = single::run_on(start, output, setup, None);
        let (prepared, presented, events) = manager.join().expect("test manager");
        let report = report.expect("independent scene run");
        let prepared = prepared.expect("single worker prepared receipt");
        assert_eq!(prepared["width"], width);
        assert_eq!(prepared["height"], height);
        assert_eq!(prepared["rgba_bytes"], width * height * 4);
        assert_eq!(
            presented.expect("first-present-submitted")["sequence"],
            prepared["sequence"]
        );
        assert!(
            events
                .try_iter()
                .all(|event| event["event"] != "shared-source-retired")
        );
        assert_eq!(report.reason, StopReason::Requested);
        assert!(report.frames_presented > 0);
        assert_eq!(report.frames_presented, display.stats().presents);
        let (gpu, texture) = last
            .lock()
            .expect("last frame")
            .take()
            .expect("presented image");
        let pixels = readback(&gpu, &texture);
        assert!(
            pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[..3] != [0; 3])
        );
    }

    /// What a run shows when its device is lost.
    #[derive(Clone, Copy, Debug)]
    enum Shown {
        Scene,
        Video,
        Group,
    }

    /// The receipt of a run whose device is lost once `at` has happened.
    fn receipt_of_a_lost_device(shown: Shown) -> serde_json::Value {
        use crate::manager::{Ticket, WorkerControl};
        use crate::shared_host::{
            Budget, GroupStart, OutputSpec, VideoStart,
            group::{Control, Setup},
            single::{Adapter, ClockPolicy},
        };
        use wlr_platform::sim::{SimConfig, SimDisplay};

        let dir = tempfile::tempdir().expect("fixture directory");
        let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required"));
        let ticket = |request| Ticket {
            request,
            connection: 3,
        };
        let (control, events) = WorkerControl::for_test(ticket(7));
        let stop = control.stop_token();
        let scene_dir = dir.path().join("heavy");
        crate::bench::scene::write_heavy(&scene_dir).expect("moving scene");
        let resolved = crate::project_selection::resolve(&scene_dir, &Default::default())
            .expect("fixture project");
        let mut scene =
            wlr_content::load_scene_from_resolved(&resolved, None).expect("fixture scene");
        let mut scripts =
            crate::scene_script_host::Factory::new(None, 60, None).expect("script factory");
        let start = if matches!(shown, Shown::Video) {
            GroupStart::Video(VideoStart {
                input: std::fs::File::open(super::video_gpu::clip(dir.path())).expect("clip"),
                output: wlr_video::VideoOutput::RgbaSrgb,
                sound: None,
                management: Some(&control),
                stop: &stop,
                placement: wlr_render::Placement::default(),
            })
        } else {
            GroupStart::Scene(crate::scene_producer::Start {
                scene: &mut scene,
                scripts: &mut scripts,
                management: Some(&control),
                stop: &stop,
                monitor: None,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            })
        };
        let names: &[&str] = match shown {
            Shown::Group => &["A", "B"],
            Shown::Scene | Shown::Video => &["A"],
        };
        let group = matches!(shown, Shown::Group).then(|| {
            control.shared_profile_prepared().expect("prepare group");
            let members = crate::shared_host::output::tests::group_assignments(names)
                .into_iter()
                .zip(11..)
                .map(|(assignment, request)| (assignment, ticket(request)))
                .collect();
            control.install_group(members).expect("group control")
        });
        let [width, height] = SIZE;
        let outputs = names
            .iter()
            .map(|name| OutputSpec {
                mode: wlr_platform::OutputMode::Background {
                    output: (*name).into(),
                },
                max_fps: 60,
                fps_mode: wlr_platform::FpsMode::Cap,
                backend: crate::output_sink::Backend::Sim(SimDisplay::new(SimConfig {
                    refresh_hz: 60.0,
                    jitter: Duration::ZERO,
                    acquire_delay: Duration::ZERO,
                    idle_callback: None,
                    callback_jitter: Duration::ZERO,
                    size: wlr_platform::PhysicalSize { width, height },
                })),
                stop: None,
                gate: None,
            })
            .collect();
        let limit = Duration::from_secs(20);
        let setup = Setup {
            started: Instant::now(),
            duration: Some(limit),
            mode: crate::presentation::Mode::Source,
            adapter: Adapter(Arc::clone(&gpu)),
            budget: Arc::new(Mutex::new(Budget::default())),
            measurement: None,
            control: group.map_or(Control::Independent, Control::ManagedGroup),
            properties: None,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
            clock: ClockPolicy::GROUP,
            surface_pointer: None,
            last_presented: None,
        };
        let driver = control.clone();
        let service = std::thread::spawn(move || {
            let deadline = Instant::now() + limit;
            let mut seen = Vec::new();
            let mut lost = false;
            while let Ok(event) =
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                let text = event.to_string();
                let ready = text.contains("prepared") && text.contains("sequence");
                if event["event"] == "prepared" {
                    driver
                        .command_for_test(&serde_json::json!({
                            "command":"activate", "sequence":event["sequence"]}))
                        .expect("activate");
                }
                let showing = event["event"] == "first-present-submitted";
                if !lost && (showing || (matches!(shown, Shown::Group) && ready)) {
                    report_device_loss(&gpu);
                    lost = true;
                }
                let retired = event["event"] == "retired";
                seen.push(event);
                if retired {
                    break;
                }
            }
            (lost, seen)
        });
        let result = crate::shared_host::group::run(start, outputs, setup, None).map(drop);
        assert!(result.is_err(), "{shown:?} went on without its device");
        control.finish(&result).expect("terminal receipt");
        let (lost, seen) = service.join().expect("test service");
        assert!(lost, "{shown:?} never got ready: {seen:?}");
        assert!(
            !seen
                .iter()
                .any(|event| event.to_string().contains("member-failed")),
            "one device ends the group, not a member: {seen:?}"
        );
        seen.into_iter().last().expect("a receipt")
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; run with --features bench -- --ignored"]
    fn a_lost_device_is_the_named_cause_of_every_kind_of_run() {
        for shown in [Shown::Scene, Shown::Video, Shown::Group] {
            let receipt = receipt_of_a_lost_device(shown);
            assert_eq!(receipt["event"], "retired", "{shown:?}");
            assert_eq!(receipt["ok"], false, "{shown:?}");
            assert_eq!(receipt["cause"], "gpu-lost", "{shown:?}: {receipt}");
        }
    }

    /// Variant B composes through the source core (production rule, owned
    /// production, compose_current); the ordinary path renders through
    /// `SceneProducer::render`. At the same source times every frame must be
    /// byte-identical, and N=1 must produce once per frame.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn variant_b_composes_the_same_pixels_as_the_ordinary_presenter() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("variant-b-pixels-{}", std::process::id()));
        let heavy = root.join("heavy");
        crate::bench::scene::write_heavy(&heavy).expect("synthetic heavy scene");
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let times = [0, 16, 33, 50, 500, 1_000, 1_017];
        for path in [heavy.as_path(), fixtures.as_path()] {
            let mut ordinary = producer(&gpu, path);
            // The times jump: particles drop a delay on both paths alike, to the
            // nanosecond of the interval the source plans with.
            ordinary
                .renderer_mut()
                .set_planned_interval(Duration::from_secs_f64(1.0 / 60.0));
            let mut core = gpu_core(producer(&gpu, path), vec![60]);
            core.slot(0).attached = true;
            core.slot(0).active = true;
            let mut differing_frames = 0;
            let mut frames = Vec::new();
            for millis in times {
                let time = Duration::from_millis(millis);
                let expected = output(&gpu);
                ordinary
                    .render(&gpu, &expected, time, 0)
                    .expect("ordinary render");
                core.time_override = Some(time);
                let actual = output(&gpu);
                core.compose(0, &gpu, &actual, (1, 1), FrameTiming::default(), None)
                    .expect("variant B composition")
                    .expect("a composed frame");
                let (expected, actual) = (readback(&gpu, &expected), readback(&gpu, &actual));
                assert!(expected.iter().any(|byte| *byte != 0), "blank frame");
                if expected != actual {
                    differing_frames += 1;
                }
                if !frames.contains(&expected) {
                    frames.push(expected);
                }
            }
            assert_eq!(differing_frames, 0, "{}", path.display());
            if path == heavy {
                assert!(frames.len() > 3, "time must change the heavy scene");
            }
            assert_eq!(
                core.totals.productions,
                times.len() as u64,
                "N=1 produces every frame"
            );
            assert_eq!(core.totals.output_submissions[0], times.len() as u64);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Authored camera parallax that moves every layer with the pointer.
    fn parallax(scene: &mut wlr_content::Scene) {
        scene.parallax = Some(wlr_content::CameraParallax {
            amount: 1.0,
            delay: 0.1,
            mouse_influence: 1.0,
        });
        for image in &mut scene.images {
            image.parallax_depth = [1.0, 1.0];
        }
    }

    /// The surface-local pointer of one `size` output moving to its top-right
    /// corner, as the platform delivers it.
    fn pointer_to_corner(size: [u32; 2]) -> [wlr_platform::SurfaceInputEvent; 2] {
        let geometry = wlr_platform::SurfaceInputGeometry {
            identity: wlr_platform::SurfaceInputIdentity {
                generation: 1,
                geometry_revision: 1,
            },
            size: wlr_platform::SurfaceSize {
                physical: wlr_platform::PhysicalSize {
                    width: size[0],
                    height: size[1],
                },
                css_size: size,
                scale120: 120,
            },
        };
        [
            wlr_platform::SurfaceInputEvent::Geometry(geometry),
            wlr_platform::SurfaceInputEvent::Pointer(wlr_platform::SurfacePointerEvent {
                geometry,
                ordinal: 1,
                left_pressed: false,
                kind: wlr_platform::SurfacePointerKind::Enter {
                    position: [f64::from(size[0]) - 4.0, 4.0],
                },
            }),
        ]
    }

    /// Compares the managed single output's submitted pixels with the old
    /// Independent Scene update/render sequence at the same source times.
    /// Keep this test after step 7: the reference uses the producer directly.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn independent_through_shared_one_presents_the_independent_frames() {
        use crate::{
            manager::{Ticket, WorkerControl},
            output_sink::{OutputSink, OutputTarget, SurfaceState},
            scene_producer::Activity,
            shared_host::{
                logic::Budget,
                output::{Join, Member, SharedOutputPresenter},
                single::{OutputControl, SingleControl},
            },
        };
        use serde_json::json;
        use wlr_platform::{
            PhysicalSize, PresentOutcome, Presenter, StopToken,
            sim::{SimConfig, SimDisplay, SimTarget},
        };

        let heavy = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("independent-frame-parity-{}", std::process::id()));
        crate::bench::scene::write_heavy(&heavy).expect("synthetic heavy scene");
        let layered = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Arc::new(Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required"));
        let [width, height] = SIZE;
        let binding = crate::manager_visual::binding(&json!({
            "connection": 1, "surface": 1, "geometry": 1,
            "physical": SIZE, "logical": SIZE, "scale120": 120
        }))
        .expect("synthetic visual binding");
        let times = [0, 16, 33, 50, 500, 1_000, 1_017];
        let render = |producer: &mut SceneProducer, time| {
            let now = Instant::now();
            let _ = producer
                .update(time, Activity::Running, now, now)
                .expect("reference update");
            let texture = output(&gpu);
            producer
                .render(&gpu, &texture, time, 0)
                .expect("reference render");
            readback(&gpu, &texture)
        };

        for (path, check_parallax) in [(&heavy, false), (&layered, true)] {
            let edit: fn(&mut wlr_content::Scene) = if check_parallax { parallax } else { |_| {} };
            let mut ordinary = producer_with(&gpu, path, edit);
            // The times jump: particles drop a delay on both paths alike, to the
            // nanosecond of the interval the source plans with.
            ordinary
                .renderer_mut()
                .set_planned_interval(Duration::from_secs_f64(1.0 / 60.0));
            let mut centred = check_parallax.then(|| producer_with(&gpu, path, edit));
            let source = Arc::new(SharedSource::new(gpu_core(
                producer_with(&gpu, path, edit),
                vec![60],
            )));
            source.join(0).expect("single participant");
            let (control, _events) = WorkerControl::for_test(Ticket {
                request: 7,
                connection: 3,
            });
            let member = Member::new(
                0,
                Some(OutputControl::Single(SingleControl::new(
                    control.clone(),
                    false,
                ))),
                Some(control.clone()),
                None,
                StopToken::default(),
            )
            .expect("managed single member")
            .with_pointer(Some(StopToken::default()), None);
            let display = SimDisplay::new(SimConfig {
                refresh_hz: 60.0,
                jitter: Duration::ZERO,
                acquire_delay: Duration::ZERO,
                idle_callback: None,
                callback_jitter: Duration::ZERO,
                size: PhysicalSize { width, height },
            });
            let mut sink =
                OutputSink::create(&gpu, OutputTarget::Sim(SimTarget(Arc::clone(&display))))
                    .expect("simulated output sink");
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: FORMAT,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width,
                height,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 2,
                alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                view_formats: Vec::new(),
            };
            sink.configure(&gpu, &config)
                .and_then(SurfaceState::require_configured)
                .expect("configure simulated output");
            let mut budget = Budget::default();
            budget.reserve(0, SIZE).expect("single output reservation");
            let mut presenter = SharedOutputPresenter::attach(Join {
                member,
                surface: binding.size,
                source: Arc::clone(&source),
                sink,
                gpu: Arc::clone(&gpu),
                config,
                budget: Arc::new(Mutex::new(budget)),
                external_stop: StopToken::default(),
                probe_clock: None,
                images: None,
                last_presented: None,
            })
            .expect("attach the simulated surface");
            presenter
                .visual_state(binding)
                .expect("bind visual identity");
            for event in pointer_to_corner(SIZE) {
                ordinary.surface_input(event);
                presenter
                    .surface_input(event)
                    .expect("deliver pointer input");
            }
            source.lock().time_override = Some(Duration::ZERO);
            presenter
                .update(Duration::ZERO)
                .expect("prepare single output");
            let sequence = control.submission_identity().0;
            control
                .command_for_test(&json!({"command": "activate", "sequence": sequence}))
                .expect("activate prepared single output");

            let mut camera_moved = false;
            for millis in times {
                let time = Duration::from_millis(millis);
                {
                    let mut core = source.lock();
                    core.time_override = Some(time);
                    core.service.restart(Instant::now());
                }
                presenter.update(time).expect("update single output");
                presenter.take_submission_request();
                assert!(
                    presenter.presentation_allowed(),
                    "{} at {millis} ms",
                    path.display()
                );
                assert_eq!(
                    presenter.present(time).expect("present single output"),
                    PresentOutcome::Presented,
                    "{} at {millis} ms",
                    path.display()
                );
                let presented = presenter
                    .presented_frame()
                    .expect("submitted offscreen frame");
                let actual = readback(&gpu, &presented);
                let expected = render(&mut ordinary, time);
                assert!(
                    actual
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|pixel| pixel[..3] != [0; 3]),
                    "{} at {millis} ms was blank",
                    path.display()
                );
                assert!(
                    actual == expected,
                    "{} at {millis} ms differs",
                    path.display()
                );
                if let Some(centred) = &mut centred {
                    camera_moved |= expected != render(centred, time);
                }
            }
            let presents = display.stats().presents;
            assert_eq!(presents, times.len() as u64, "{}", path.display());
            assert_eq!(
                source.lock().totals.productions,
                presents,
                "one production per present"
            );
            assert!(
                !check_parallax || camera_moved,
                "the pointer must move the camera"
            );
            presenter.shutdown().expect("retire the simulated surface");
            source.leave(0).expect("retire the single participant");
        }
        std::fs::remove_dir_all(heavy).expect("remove synthetic heavy scene");
    }

    /// One-presenter step 3c: a source of one output moves the parallax
    /// camera from that output's pointer exactly as the ordinary presenter
    /// does (`surface_input`, then `SceneProducer::render`). Before, the
    /// Shared host never advanced the camera: it stayed centred.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn one_output_moves_the_parallax_camera_like_the_ordinary_presenter() {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut ordinary = producer_with(&gpu, &fixtures, parallax);
        let mut centred = producer_with(&gpu, &fixtures, parallax);
        let mut core = gpu_core(producer_with(&gpu, &fixtures, parallax), vec![60]);
        core.slot(0).attached = true;
        core.slot(0).active = true;
        for event in pointer_to_corner(SIZE) {
            ordinary.surface_input(event);
            core.surface_input(0, Some(event)).unwrap();
        }
        let mut moved = false;
        for millis in [0, 100, 250, 500, 1_000] {
            let time = Duration::from_millis(millis);
            let render = |producer: &mut SceneProducer| {
                let texture = output(&gpu);
                producer.render(&gpu, &texture, time, 0).expect("render");
                readback(&gpu, &texture)
            };
            let (expected, still) = (render(&mut ordinary), render(&mut centred));
            core.time_override = Some(time);
            let actual = output(&gpu);
            core.compose(0, &gpu, &actual, (1, 1), FrameTiming::default(), None)
                .expect("variant B composition")
                .expect("a composed frame");
            assert!(
                readback(&gpu, &actual) == expected,
                "camera at {millis} ms differs from the ordinary presenter"
            );
            moved |= expected != still;
        }
        assert!(moved, "the pointer must move the camera at all");
    }

    /// N=2: the second output reuses the first output's publication (one
    /// production), and composing that one publication into each output gives
    /// the same pixels as a separate ordinary render at that time.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn one_publication_composes_into_two_outputs_like_a_separate_render() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("variant-b-two-{}", std::process::id()));
        crate::bench::scene::write_heavy(&root).expect("synthetic heavy scene");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut ordinary = producer(&gpu, &root);
        // Cap 1: the reuse window (half the fastest interval) is 500 ms, wider
        // than a debug-build production, so reuse does not depend on speed.
        let mut core = gpu_core(producer(&gpu, &root), vec![1, 1]);
        for index in 0..2 {
            let slot = core.slot(index);
            slot.attached = true;
            slot.active = true;
        }
        let times = [0, 16, 33, 500];
        for (step, millis) in times.into_iter().enumerate() {
            let time = Duration::from_millis(millis);
            let expected = output(&gpu);
            ordinary
                .render(&gpu, &expected, time, 0)
                .expect("ordinary render");
            let expected = readback(&gpu, &expected);
            assert!(expected.iter().any(|byte| *byte != 0), "blank frame");
            core.time_override = Some(time);
            // Compose both before any readback: the reuse window is half the
            // fastest interval, shorter than a GPU wait.
            let actual = [output(&gpu), output(&gpu)];
            for (index, actual) in actual.iter().enumerate() {
                core.compose(
                    index,
                    &gpu,
                    actual,
                    (index as u64 + 1, 1),
                    FrameTiming::default(),
                    None,
                )
                .expect("variant B composition")
                .expect("a composed frame");
            }
            for (index, actual) in actual.iter().enumerate() {
                assert!(
                    readback(&gpu, actual) == expected,
                    "output {index} at {millis} ms"
                );
            }
            assert_eq!(
                core.totals.productions,
                step as u64 + 1,
                "the second output reuses the first output's production"
            );
        }
        assert_eq!(core.totals.output_submissions, [4, 4, 0, 0]);
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn shared_composition_total_includes_the_production_prefix_once() {
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let (_fixture, mut snapshot_scene) = snapshot_controls::snapshot_fixture(
            &shader_host::InProcess,
            Instant::now() + Duration::from_secs(30),
        )
        .expect("prefix snapshot scene");
        let snapshot_producer = SceneProducer::prepare(
            &gpu,
            FORMAT,
            crate::scene_producer::Start {
                scene: &mut snapshot_scene,
                scripts: &mut crate::scene_script_host::Factory::new(None, 60, None).unwrap(),
                management: None,
                stop: &wlr_platform::StopToken::default(),
                monitor: None,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            },
            0,
        )
        .expect("snapshot producer");

        let compositions = |core: &SourceCore| {
            core.producer
                .as_ref()
                .unwrap()
                .production_statistics()
                .unwrap()
                .compositions
        };
        for (prefix_compositions, producer) in [(0, producer(&gpu, &path)), (1, snapshot_producer)]
        {
            let mut core = gpu_core(producer, vec![60, 60]);
            core.produce(&gpu, Instant::now(), Duration::ZERO, None, 0)
                .expect("produce the shared frame");
            assert_eq!(compositions(&core), prefix_compositions);
            let publication = sole(&core).current.as_ref().unwrap().publication;

            for (index, target) in [output(&gpu), output(&gpu)].iter().enumerate() {
                let before = compositions(&core);
                let composed = core
                    .compose(index, &gpu, target, (1, 1), FrameTiming::Reuse, None)
                    .expect("compose into an output")
                    .expect("compose the shared publication");
                assert_eq!(composed.publication, publication);
                let delta = compositions(&core) - before;
                assert_eq!(delta, 1, "renderer composition for output {index}");
                assert_eq!(core.totals.output_compositions[index], delta);
            }

            assert_eq!(core.totals.productions, 1);
            assert_eq!(
                core.totals.compositions,
                prefix_compositions + core.totals.output_compositions.iter().sum::<u64>(),
                "shared composition total for a scene with {prefix_compositions} prefix compositions"
            );
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn frame_service_samples_the_predicted_commit_and_routine_service_keeps_it() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut core = gpu_core(producer(&gpu, &path), vec![60]);
        core.slot(0).attached = true;
        core.slot(0).active = true;
        let now = Instant::now();
        let lead = 200 * MS;
        let commit = now + lead;
        let predicted = core.source_time(now).expect("initial local time") + lead;
        let time = core.frame_time(now, Some(commit), 0).expect("frame time");
        assert_eq!(time.frame_at, commit);
        assert_eq!(time.elapsed, predicted);
        assert!(
            core.service_before_frame(time, core.interval(0), 0, None)
                .expect("frame service")
        );
        assert_eq!(core.totals.services, 1);
        let last_update_instants = |core: &SourceCore| {
            core.producer
                .as_ref()
                .and_then(GroupProducer::scene)
                .expect("scene producer")
                .last_update_instants
        };
        assert_eq!(last_update_instants(&core), Some((commit, now)));
        assert_eq!(core.source_time(now).expect("frame sample"), predicted);
        assert_eq!(core.service.last(), Some(now), "service uses real time");

        let update_at = core.service.next().expect("running");
        assert!(
            update_at < commit,
            "routine service is due before the commit"
        );
        core.service(update_at, None, 0).expect("routine service");
        assert_eq!(core.totals.services, 2);
        assert_eq!(last_update_instants(&core), Some((update_at, update_at)));
        assert_eq!(
            core.source_time(update_at).expect("routine sample"),
            predicted
        );
        assert_eq!(
            core.source_time(commit + MS).expect("caught up"),
            predicted + MS
        );
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn two_presenting_members_sample_real_time_despite_different_commit_deadlines() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut core = gpu_core(producer(&gpu, &path), vec![60, 60]);
        for index in 0..2 {
            let slot = core.slot(index);
            slot.attached = true;
            slot.active = true;
        }
        let start = core.service.next().expect("running");
        let initial = core.source_time(start).expect("initial local time");
        for (index, wall_ms, commit_ms) in [(0, 0, 100), (1, 16, 72), (1, 32, 88), (0, 48, 116)] {
            let now = start + wall_ms * MS;
            let commit_at = Some(start + commit_ms * MS);
            let expected = initial + wall_ms * MS;
            core.service(now, commit_at, index)
                .expect("service the source");
            assert_eq!(
                core.last_service_elapsed,
                Some(expected),
                "member {index} service"
            );
            assert_eq!(core.service.last(), Some(now));
            let time = core.frame_time(now, commit_at, index).expect("frame time");
            core.produce(&gpu, now, time.elapsed, None, index)
                .expect("produce independently of service");
            assert_eq!(
                sole(&core).current.as_ref().expect("production").elapsed,
                expected
            );
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_second_presenting_member_waits_for_real_time_to_catch_up_to_the_prediction() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut core = gpu_core(producer(&gpu, &path), vec![60, 60]);
        for index in 0..2 {
            core.slot(index).attached = true;
        }
        core.slot(0).active = true;
        let start = core.service.next().expect("running");
        let initial = core.source_time(start).expect("initial local time");
        core.service(start, Some(start + 100 * MS), 0)
            .expect("sole presenting member");
        assert_eq!(core.last_service_elapsed, Some(initial + 100 * MS));

        core.slot(1).active = true;
        for (wall_ms, commit_ms, expected_ms) in [(16, 72, 100), (32, 88, 100), (116, 148, 116)] {
            core.service(start + wall_ms * MS, Some(start + commit_ms * MS), 1)
                .expect("second presenting member");
            assert_eq!(core.last_service_elapsed, Some(initial + expected_ms * MS));
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_held_frame_services_at_the_new_sample_when_its_deadline_changes() {
        use wlr_platform::Presenter;

        let (mut presenter, source, gpu, _display) = static_output(None, vec![60]);
        let start = Instant::now();
        let initial = {
            let mut core = source.lock();
            core.service.restart(start);
            core.source_time(start).expect("initial local time")
        };
        assert!(presenter.hold_commit(Some(start + Duration::from_secs(1))));
        presenter
            .update(Duration::ZERO)
            .expect("routine wake at a slow cap");
        {
            let mut core = source.lock();
            let updated_at = core.service.last().expect("routine service ran");
            assert_eq!(
                core.last_service_elapsed,
                Some(initial + (updated_at - start))
            );
            core.service.restart(Instant::now());
        }

        let commit = Instant::now() + 100 * MS;
        assert!(presenter.hold_commit(Some(commit)));
        presenter
            .update(Duration::ZERO)
            .expect("service at the commit deadline");

        let mut core = source.lock();
        let updated_at = core.service.last().expect("update serviced the source");
        let update_sample = core
            .last_service_elapsed
            .expect("time handed to producer.update");
        assert_eq!(update_sample, initial + (commit - start));
        assert_eq!(
            core.service.next().expect("running"),
            updated_at + core.service.interval()
        );

        let frame_now = updated_at + MS;
        let interval = core.service.interval();
        assert_eq!(
            core.service.frame(frame_now, interval),
            FrameService::Recent
        );
        let commit_at = Some(commit + 20 * MS);
        let reads = core.source_time_reads;
        let time = core
            .frame_time(frame_now, commit_at, 0)
            .expect("frame time");
        let serviced = core
            .service_before_frame(time, interval, 0, None)
            .expect("service at the new deadline");
        assert!(serviced);
        assert_eq!(core.service.last(), Some(frame_now));
        core.compose(
            0,
            &gpu,
            &output(&gpu),
            (1, 1),
            FrameTiming::Produce { time, serviced },
            None,
        )
        .expect("compose the held frame")
        .expect("production");
        assert_eq!(core.source_time_reads - reads, 1);
        let render_time = sole(&core).current.as_ref().expect("production").elapsed;
        assert_eq!(render_time, update_sample + 20 * MS);
        assert_eq!(core.last_service_elapsed, Some(render_time));

        drop(core);
        presenter.shutdown().expect("detach offscreen output");
        source.leave(0).expect("retire the source");
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn present_samples_once_and_renders_at_its_service_time_with_one_or_two_outputs() {
        use wlr_platform::{PresentOutcome, Presenter};

        for outputs in [1, 2] {
            let (mut presenter, source, gpu, _display) = static_output(None, vec![1; outputs]);
            // The 1 fps cap gives the second output a 500 ms reuse window.
            let other = (outputs == 2).then(|| attach_static_output(&source, &gpu, 1, None).0);
            let baseline = source.lock().last_scene_elapsed;
            for (update, render) in [(None, 100), (Some(200), 200), (Some(300), 301)] {
                let expected = baseline + update.unwrap_or(render) * MS;
                let reads = {
                    let mut core = source.lock();
                    assert!(core.slots.iter().all(|slot| slot.attached && slot.active));
                    // Force fresh service if this iteration has no routine update.
                    core.service.restart(Instant::now());
                    core.time_override = update.map(|elapsed| baseline + elapsed * MS);
                    core.source_time_reads
                };
                if let Some(update) = update {
                    presenter.update(Duration::ZERO).expect("routine update");
                    let core = source.lock();
                    assert_eq!(core.source_time_reads - reads, 1, "update samples once");
                    assert_eq!(core.last_service_elapsed, Some(baseline + update * MS));
                }
                let (reads, services) = {
                    let mut core = source.lock();
                    core.time_override = Some(baseline + render * MS);
                    (core.source_time_reads, core.totals.services)
                };
                assert_eq!(
                    presenter.present(Duration::ZERO).expect("frame"),
                    PresentOutcome::Presented
                );
                let core = source.lock();
                assert_eq!(
                    core.source_time_reads - reads,
                    usize::from(update.is_none()),
                    "{outputs} outputs, update {update:?}, render {render} ms"
                );
                assert_eq!(
                    core.totals.services - services,
                    u64::from(update.is_none()),
                    "reuse a recent service at the same sample"
                );
                let render_time = sole(&core).current.as_ref().expect("production").elapsed;
                assert_eq!(render_time, expected);
                assert_eq!(core.last_service_elapsed, Some(render_time));
            }

            if let Some(mut other) = other {
                let (reads, services, productions) = {
                    let mut core = source.lock();
                    core.time_override = Some(baseline + 302 * MS);
                    (
                        core.source_time_reads,
                        core.totals.services,
                        core.totals.productions,
                    )
                };
                assert_eq!(
                    other
                        .present(Duration::ZERO)
                        .expect("reuse the latest frame"),
                    PresentOutcome::Presented
                );
                {
                    let core = source.lock();
                    assert_eq!(core.source_time_reads - reads, 1, "reuse samples once");
                    assert_eq!(core.totals.services, services);
                    assert_eq!(core.totals.productions, productions);
                }
                other.shutdown().expect("detach second offscreen output");
                source.leave(1).expect("leave the source");
            }
            presenter.shutdown().expect("detach offscreen output");
            source.leave(0).expect("retire the source");
        }
    }

    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn dropping_to_one_output_with_a_recent_service_keeps_the_stateful_scene_clock() {
        use crate::shared_host::producer::GroupProducer;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut producer = producer(&gpu, &path);
        producer.active_clock_for_test();
        let mut core = gpu_core(producer, vec![60, 60]);
        for index in 0..2 {
            let slot = core.slot(index);
            slot.attached = true;
            slot.active = true;
        }
        let start = core.service.next().expect("running");
        let time = core.frame_time(start, None, 0).expect("first frame time");
        core.produce(&gpu, start, time.elapsed, None, 0)
            .expect("anchor the stateful producer clock");
        let updated = start + 100 * MS;
        core.service(updated, None, 0).expect("routine service");
        let previous = updated + 4 * MS;
        let time = core
            .frame_time(previous, None, 0)
            .expect("previous frame time");
        core.produce(&gpu, previous, time.elapsed, None, 0)
            .expect("unserviced real-time production with two outputs");
        let last_render = sole(&core).current.as_ref().expect("production").elapsed;
        let Some(GroupProducer::Scene(producer)) = core.producer.as_mut() else {
            panic!("expected a scene");
        };
        let active_before = producer.active_clock_for_test().active;
        assert_eq!(active_before, 104 * MS);
        assert!(core.last_service_elapsed.expect("routine sample") < last_render);

        core.slot(1).active = false;
        core.slot(1).attached = false;
        // The new sample can still trail the latest production.
        core.time_override = core.last_service_elapsed;
        let frame_now = previous + MS;
        let commit_at = Some(frame_now + 30 * MS);
        let interval = core.service.interval();
        assert_eq!(
            core.service.frame(frame_now, interval),
            FrameService::Recent
        );
        let time = core
            .frame_time(frame_now, commit_at, 0)
            .expect("frame time");
        let serviced = core
            .service_before_frame(time, interval, 0, None)
            .expect("frame service after the second output leaves");
        assert!(serviced);
        core.produce(&gpu, frame_now, time.elapsed, None, 0)
            .expect("production with one output");
        assert_eq!(
            sole(&core).current.as_ref().expect("production").elapsed,
            last_render
        );
        assert_eq!(core.last_service_elapsed, Some(last_render));
        let Some(GroupProducer::Scene(producer)) = core.producer.as_mut() else {
            panic!("expected a scene");
        };
        let clock = producer.active_clock_for_test();
        assert_eq!(clock.active, active_before);
        assert!(
            !clock.discontinuity,
            "no backwards sample reached the producer"
        );
    }

    /// Regression with a real producer: `update` services when its deadline
    /// passed, then the frame inside the service interval does not service
    /// scripts and sound again.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_service_in_update_is_not_repeated_by_the_next_frame() {
        // A continuous scene: its service interval is bounded by the cap.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("variant-b-service-{}", std::process::id()));
        crate::bench::scene::write_heavy(&root).expect("synthetic heavy scene");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut core = gpu_core(producer(&gpu, &root), vec![180]);
        core.slot(0).attached = true;
        core.slot(0).active = true;
        let now = Instant::now();
        assert!(core.service_due(now), "first service is due at once");
        let commit = now + 20 * MS;
        core.service(now, Some(commit), 0).expect("update service");
        assert_eq!(core.totals.services, 1);
        let interval = Duration::from_micros(8_333);
        assert!(
            now + interval >= core.service.next().expect("running"),
            "the deadline lies within one frame: the old rule serviced again"
        );
        let time = core
            .frame_time(now + MS, Some(commit), 0)
            .expect("frame time");
        let serviced = core
            .service_before_frame(time, interval, 0, None)
            .expect("frame service");
        assert!(serviced, "the update's service is this frame's");
        assert_eq!(core.totals.services, 1, "one service per service interval");
        drop(core);
        let _ = std::fs::remove_dir_all(root);
    }

    /// What the platform does to output `index` of `source` when it applies a
    /// new spacing: `SharedOutputPresenter::frame_interval_changed`, then
    /// four presents at that spacing.
    fn platform_applies(source: &SharedSource, index: usize, interval: Duration, from: Instant) {
        let member = crate::shared_host::output::Member::new(
            index,
            None,
            None,
            None,
            wlr_platform::StopToken::default(),
        )
        .expect("member");
        crate::shared_host::output::frame_interval_changed(source, &member, interval);
        let mut core = source.lock();
        for frame in 0..4 {
            core.slot(index).cadence.presented(from + interval * frame);
        }
    }

    /// An output configured at max_fps 60 under `reduce` to 15 fps presents
    /// every 66.7 ms. The applied interval also paces source service through
    /// `frame_interval_changed`.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn shared_source_service_follows_the_applied_frame_interval() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("variant-b-g1-{}", std::process::id()));
        crate::bench::scene::write_heavy(&root).expect("synthetic heavy scene");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let source = SharedSource::new(gpu_core(producer(&gpu, &root), vec![60]));
        let reduced = Duration::from_secs(1) / 15;
        let start = Instant::now();
        {
            let mut core = source.lock();
            core.slot(0).attached = true;
            core.slot(0).active = true;
        }
        platform_applies(&source, 0, reduced, start);
        let now = start + reduced * 4;
        let mut core = source.lock();
        core.service(now, None, 0).expect("service");
        let step = core.service.next().expect("running") - now;
        // What Independent computes for the same scene and applied interval.
        let independent = match core.producer.as_ref().expect("installed") {
            crate::shared_host::producer::GroupProducer::Scene(producer) => {
                producer.update_interval(crate::scene_producer::AudioClock::Local, reduced)
            }
            crate::shared_host::producer::GroupProducer::Video(_)
            | crate::shared_host::producer::GroupProducer::Web(_) => unreachable!("scene"),
        };
        eprintln!(
            "G1: shared step {step:?} ({:.1}/s), independent step {independent:?} ({:.1}/s)",
            1.0 / step.as_secs_f64(),
            1.0 / independent.as_secs_f64()
        );
        drop(core);
        drop(source);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(
            step, independent,
            "Shared services every {step:?}; Independent at the applied interval every {independent:?}"
        );
    }

    /// Leaving reduce advances the next service immediately. With only the
    /// new applied interval recorded, the pending 15 fps deadline would stay.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn restoring_the_frame_interval_advances_the_shared_service_deadline() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../artifacts")
            .join(format!("variant-b-repace-{}", std::process::id()));
        crate::bench::scene::write_heavy(&root).expect("synthetic heavy scene");
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let source = SharedSource::new(gpu_core(producer(&gpu, &root), vec![60]));
        let reduced = Duration::from_secs(1) / 15;
        let restored = Duration::from_secs(1) / 60;
        let start = Instant::now();
        {
            let mut core = source.lock();
            core.slot(0).attached = true;
            core.slot(0).active = true;
        }
        platform_applies(&source, 0, reduced, start);
        let serviced = start + reduced * 4;
        let (previous, reduced_interval, expected_interval) = {
            let mut core = source.lock();
            core.service(serviced, None, 0)
                .expect("service at the reduced rate");
            let producer = core.producer.as_ref().expect("installed");
            (
                core.service.next().expect("running"),
                producer.update_interval(
                    crate::scene_producer::AudioClock::Local,
                    reduced,
                    Some(reduced),
                ),
                producer.update_interval(
                    crate::scene_producer::AudioClock::Local,
                    restored,
                    Some(restored),
                ),
            )
        };
        platform_applies(&source, 0, restored, serviced);
        let next = source.next_service().expect("running");
        let interval = source.signals().service_interval();
        drop(source);
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(previous, serviced + reduced_interval);
        assert!(
            expected_interval < reduced_interval,
            "the scene must service faster at the restored cadence for this test to mean anything"
        );
        assert!(
            next <= serviced + expected_interval && next < previous,
            "restoring cadence must advance the deadline from {previous:?} to at most {:?}, got {next:?}",
            serviced + expected_interval
        );
        assert_eq!(interval, expected_interval);
    }
}

/// Video in a Shared group, through the real source core: one decoder and one
/// upload per frame, composed into outputs of different size and aspect.
mod video_gpu {
    use super::*;
    use crate::shared_host::{producer::GroupProducer, video::VideoProducer};

    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
    /// Different extent and aspect: 16:9 crops the 16:9 clip not at all,
    /// 5:4 crops its sides.
    const SIZES: [[u32; 2]; 2] = [[1920, 1080], [1280, 1024]];
    const FPS: u32 = 10;

    fn texture(gpu: &Gpu, [width, height]: [u32; 2]) -> wgpu::Texture {
        gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video-group-output"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    /// RGBA bytes of a BGRA texture.
    fn readback(gpu: &Gpu, texture: &wgpu::Texture) -> Vec<u8> {
        let [width, height] = [texture.width(), texture.height()];
        let stride = (width * 4).div_ceil(256) * 256;
        let buffer = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("video-group-readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        gpu.queue.submit([encoder.finish()]);
        buffer.slice(..).map_async(wgpu::MapMode::Read, |_| {});
        gpu.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(20)),
            })
            .expect("GPU idle");
        let bytes = buffer.slice(..).get_mapped_range().expect("range");
        let mut rgba: Vec<u8> = bytes
            .chunks(stride as usize)
            .flat_map(|row| row[..width as usize * 4].iter().copied())
            .collect();
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        rgba
    }

    /// A 16:9 clip whose red channel encodes the frame number at every pixel
    /// and whose green/blue are a horizontal/vertical ramp (crop is visible).
    pub(super) fn clip(dir: &std::path::Path) -> std::path::PathBuf {
        let path = dir.join("clip.mp4");
        let ffmpeg = wlr_video::trusted_ffmpeg().expect("trusted ffmpeg");
        let status = std::process::Command::new(ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!(
                "color=c=black:s=640x360:r={FPS}:d=4,format=yuv444p,geq=lum='16+N*5':cb='16+X*224/W':cr='16+Y*224/H'"
            ))
            .args(["-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv420p"])
            .arg(&path)
            .status()
            .expect("ffmpeg required");
        assert!(status.success(), "ffmpeg fixture");
        path
    }

    fn playback(path: &std::path::Path) -> crate::video::LiveVideoPlayback {
        crate::video::LiveVideoPlayback::new_with_output(
            std::fs::File::open(path).expect("clip"),
            None,
            wlr_video::VideoOutput::RgbaSrgb,
            &wlr_video::PrepareCancel::new(),
        )
        .expect("decoder")
    }

    /// A worker asked to stop while ffprobe hangs is gone long before the service's grace
    /// period ends, with and without sound.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; stop while a probe hangs"]
    fn a_stop_request_ends_a_video_preparation_whose_probe_hangs() {
        use crate::scene_video::tests::stop_during_hung_probes;
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = clip(dir.path());
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan device");
        let policy = crate::audio::GroupPolicy::new(dir.path(), None).expect("sound group");
        for sound in [false, true] {
            let stop = wlr_platform::StopToken::default();
            let requested = stop_during_hung_probes(&stop, 1 + usize::from(sound));
            let start = crate::shared_host::VideoStart {
                input: std::fs::File::open(&path).expect("clip"),
                output: wlr_video::VideoOutput::RgbaSrgb,
                sound: sound.then(|| {
                    let options = wlr_audio::PlaybackOptions {
                        sink: None,
                        volume: 1.,
                        muted: false,
                    };
                    (options, policy.client())
                }),
                management: None,
                stop: &stop,
                placement: wlr_render::Placement::default(),
            };
            let refused = crate::shared_host::video::VideoProducer::prepare(
                &gpu,
                wgpu::TextureFormat::Rgba8Unorm,
                start,
            )
            .err()
            .expect("a stopped preparation");
            let took = requested.join().expect("stop request").elapsed();
            eprintln!("stop with a hung probe, sound {sound}: {took:?}");
            assert!(took < Duration::from_secs(1), "{took:?}");
            assert!(refused.confirmed, "{}", refused.error);
        }
    }

    fn staged(core: &SourceCore) -> Option<Duration> {
        match core.producer.as_ref() {
            Some(GroupProducer::Video(video)) => video.staged_pts(),
            _ => None,
        }
    }

    fn shown(core: &SourceCore) -> Option<Duration> {
        match core.producer.as_ref() {
            Some(GroupProducer::Video(video)) => video.shown_pts(),
            _ => None,
        }
    }

    /// Polls an independent session until it returns the frame due at `time`.
    fn independent_frame(
        playback: &mut crate::video::LiveVideoPlayback,
        time: Duration,
        due: Duration,
        publication: Option<Publication>,
    ) -> crate::video::PresentedVideoFrame {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut latest = None;
        while Instant::now() < deadline {
            if let Some(frame) = playback.poll_output(time, publication).expect("poll") {
                latest = Some(frame);
            }
            if latest.as_ref().is_some_and(|frame| frame.pts() == due) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        latest.expect("independent frame")
    }

    /// A group whose outputs are ready waits for the manager with its source paused. The
    /// frame it was ready with is there all along, and the source is not started again.
    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan"]
    fn a_video_ready_to_show_keeps_its_first_frame_while_it_waits() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = clip(dir.path());
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan device");
        let mut core = core(vec![FPS]);
        core.install(
            FORMAT,
            GroupProducer::Video(Box::new(VideoProducer::new(
                wlr_render::FrameRenderer::new(&gpu, FORMAT).expect("renderer"),
                playback(&path),
            ))),
            None,
        )
        .expect("install video");
        // Nobody shows the source yet, one output is about to.
        core.slot(0).bootstrap_candidate = true;
        let until = Instant::now() + Duration::from_secs(20);
        while !core.paused() {
            assert!(
                Instant::now() < until,
                "the first frame ends the wait for it"
            );
            let now = Instant::now();
            core.sync_pause(now).expect("pause");
            core.service(now, None, 0).expect("service");
            std::thread::sleep(MS);
        }
        for _ in 0..20 {
            let now = Instant::now();
            core.service(now, None, 0).expect("service");
            core.sync_pause(now).expect("pause");
            assert!(core.ready(0) && core.paused());
        }
        core.slot(0).attached = true;
        core.sync_pause(Instant::now()).expect("resume");
        let output = texture(&gpu, SIZES[0]);
        assert!(
            core.compose(0, &gpu, &output, (1, 1), FrameTiming::default(), None)
                .expect("composition")
                .is_some(),
            "shown without waiting for another frame"
        );
    }

    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; a paused Video source sleeps"]
    fn paused_video_source_has_no_service_deadline_and_resumes_at_once() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = clip(dir.path());
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan device");
        let mut core = core(vec![FPS]);
        core.install(
            FORMAT,
            GroupProducer::Video(Box::new(VideoProducer::new(
                wlr_render::FrameRenderer::new(&gpu, FORMAT).expect("renderer"),
                playback(&path),
            ))),
            None,
        )
        .expect("install video");
        let slot = core.slot(0);
        slot.attached = true;
        slot.active = true;
        assert_paused_source_sleeps(&mut core, |core, paused| {
            let slot = core.slot(0);
            slot.attached = !paused;
            slot.active = !paused;
        });
    }

    /// A group of two monitors gets a video whose file is broken: the source
    /// is refused before a presenter exists, so the root's receipt is clean
    /// and each member names the file, not the step that met it.
    #[cfg(feature = "bench")]
    #[test]
    #[ignore = "requires FFmpeg and Vulkan; refuses a broken file"]
    fn a_broken_video_ends_a_group_of_two_with_a_clean_receipt() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::output_sink::Backend;
        use crate::shared_host::{GroupStart, Managed, OutputSpec, VideoStart, single};
        use wlr_platform::sim::{SimConfig, SimDisplay};
        use wlr_platform::{FpsMode, OutputMode, PhysicalSize, PointerPolicy};

        let dir = tempfile::tempdir().expect("fixture directory");
        let path = dir.path().join("noise.mp4");
        std::fs::write(&path, vec![0x5a; 200_000]).expect("broken file");
        let (source, _source_events) = WorkerControl::for_test(Ticket {
            request: 90,
            connection: 1,
        });
        let (sender, events) = crate::manager::WorkerEvents::channel(64).expect("events");
        let ticket = Ticket {
            request: 90,
            connection: 1,
        };
        let members = ["A", "B"]
            .map(|output| {
                let assignment = serde_json::json!({"version": crate::config::CURRENT_VERSION,
                    "assignments": [{"output": output, "project": "/broken-video"}]});
                let assignment = crate::config::Config::parse(assignment.to_string().as_bytes())
                    .expect("assignment")
                    .assignments
                    .remove(0);
                (assignment, ticket)
            })
            .into();
        let control = crate::shared_host::output::GroupControl::new(
            ticket,
            members,
            sender,
            wlr_platform::StopToken::default(),
        )
        .expect("in-memory group");
        let stop = source.stop_token();
        let start = GroupStart::Video(VideoStart {
            input: std::fs::File::open(&path).expect("file"),
            output: wlr_video::VideoOutput::Yuv420 { p010: false },
            sound: None,
            management: Some(&source),
            stop: &stop,
            placement: wlr_render::Placement::default(),
        });
        let outputs = ["A", "B"]
            .map(|name| OutputSpec {
                mode: OutputMode::Background {
                    output: name.into(),
                },
                max_fps: 60,
                fps_mode: FpsMode::Cap,
                backend: Backend::Sim(SimDisplay::new(SimConfig {
                    refresh_hz: 60.0,
                    jitter: Duration::ZERO,
                    acquire_delay: Duration::ZERO,
                    idle_callback: None,
                    callback_jitter: Duration::ZERO,
                    size: PhysicalSize {
                        width: 64,
                        height: 64,
                    },
                })),
                stop: None,
                gate: None,
            })
            .into();
        let result = crate::shared_host::run_outputs_inner(
            start,
            single::EarlyGpu::inline(|| None),
            outputs,
            None,
            crate::presentation::Mode::Source,
            None,
            Some(Managed {
                control: Arc::clone(&control),
                properties: super::video_properties(),
                rate: wlr_control::protocol::PlaybackRate::NORMAL,
                pointer_policy: PointerPolicy::Passthrough,
            }),
        );
        let error = format!("{:#}", result.expect_err("a broken file"));
        assert!(
            error.starts_with("the media file cannot be read: "),
            "{error}"
        );
        assert!(control.cleanup_confirmed(), "nothing was left running");
        let reasons: Vec<_> = events
            .try_iter()
            .filter_map(|event| {
                let member = &event["message"];
                serde_json::to_string(member)
                    .ok()
                    .filter(|text| text.contains("member-failed"))
            })
            .collect();
        assert_eq!(reasons.len(), 2, "{reasons:?}");
        for reason in reasons {
            assert!(reason.contains("the media file cannot be read"), "{reason}");
            assert!(!reason.contains("presenter"), "{reason}");
            assert!(!reason.contains("invalid render input"), "{reason}");
        }
    }

    /// A managed worker shows a video whose file is broken: random bytes, a
    /// clip whose media data is zeroed, a GIF and a picture cut short. Each
    /// run ends with a clean receipt that names the file, not a doubt about
    /// the source.
    #[cfg(feature = "bench")]
    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; refuses broken files"]
    fn a_broken_video_file_ends_with_a_clean_receipt_and_its_own_reason() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::output_sink::Backend;
        use crate::shared_host::{GroupStart, VideoStart, single};
        use wlr_platform::sim::{SimConfig, SimDisplay};
        use wlr_platform::{FpsMode, OutputMode, PhysicalSize, PointerPolicy};

        let dir = tempfile::tempdir().expect("fixture directory");
        let clip = std::fs::read(clip(dir.path())).expect("clip");
        let media = clip
            .windows(4)
            .position(|tag| tag == b"mdat")
            .expect("media data")
            + 4;
        let size = u32::from_be_bytes(clip[media - 8..media - 4].try_into().unwrap()) as usize;
        let mut zeroed = clip.clone();
        zeroed[media..media - 8 + size].fill(0);
        let noise: Vec<u8> = (0..200_000_u32)
            .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for (name, bytes) in [
            ("noise.mp4", noise),
            ("zeroed.mp4", zeroed),
            ("cut.gif", b"GIF89a\x40\x00\x40\x00".to_vec()),
            ("cut.png", b"\x89PNG\r\n\x1a\n\x00\x00".to_vec()),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("broken file");
            let (control, events) = WorkerControl::for_test(Ticket {
                request: 7,
                connection: 3,
            });
            let stop = control.stop_token();
            let start = GroupStart::Video(VideoStart {
                input: std::fs::File::open(&path).expect("file"),
                output: wlr_video::VideoOutput::Yuv420 { p010: false },
                sound: None,
                management: Some(&control),
                stop: &stop,
                placement: wlr_render::Placement::default(),
            });
            let display = SimDisplay::new(SimConfig {
                refresh_hz: 60.0,
                jitter: Duration::ZERO,
                acquire_delay: Duration::ZERO,
                idle_callback: None,
                callback_jitter: Duration::ZERO,
                size: PhysicalSize {
                    width: 64,
                    height: 64,
                },
            });
            let (output, setup) = single::setup(
                &start,
                OutputMode::Background {
                    output: "sim-single".into(),
                },
                single::Options {
                    duration: Some(Duration::from_secs(20)),
                    member: single::MemberOptions {
                        pointer_policy: PointerPolicy::Passthrough,
                        fps_mode: FpsMode::Cap,
                        max_fps: 60,
                    },
                    mode: crate::presentation::Mode::Source,
                    properties: None,
                    rate: wlr_control::protocol::PlaybackRate::NORMAL,
                },
                single::Adapter::process(|| None).expect("process GPU"),
                Backend::Sim(Arc::clone(&display)),
            );
            let result = single::run_on(start, output, setup, None).map(drop);
            let error = format!("{:#}", result.as_ref().expect_err("a broken file"));
            control.finish(&result).expect("receipt");
            let events: Vec<_> = events.try_iter().collect();
            assert!(
                events
                    .iter()
                    .all(|event| event["event"] != "cleanup-unconfirmed"),
                "{name}: {error}: {events:?}"
            );
            let receipt = events.last().expect("a terminal receipt");
            assert_eq!(receipt["event"], "retired", "{name}");
            assert_eq!(receipt["clean"], true, "{name}: {error}: {events:?}");
            assert_eq!(receipt["ok"], false, "{name}");
            assert!(!error.contains("GPU"), "{name}: {error}");
            eprintln!("{name}: {error}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; retry the first Video import"]
    fn managed_video_retries_failed_first_import_at_zero_and_prepares_once() {
        use crate::manager::{Ticket, WorkerControl};
        use crate::shared_host::{
            output::Member,
            single::{ClockPolicy, OutputControl, SingleControl},
        };
        use serde_json::json;

        let dir = tempfile::tempdir().expect("fixture directory");
        let path = clip(dir.path());
        let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen Vulkan device");
        let (control, events) = WorkerControl::for_test(Ticket {
            request: 1,
            connection: 1,
        });
        let mut core = SourceCore::new(SourceSetup {
            management: Some(control.clone()),
            clock: ClockPolicy {
                hold_until_audio: true,
                reports_rate: true,
            },
            ..source_setup(vec![60])
        });
        core.install(
            FORMAT,
            GroupProducer::Video(Box::new(VideoProducer::new(
                wlr_render::FrameRenderer::new(&gpu, FORMAT).expect("renderer"),
                playback(&path),
            ))),
            None,
        )
        .expect("install video");
        core.slot(0).attached = true;
        let mut member = Member::new(
            0,
            Some(OutputControl::Single(SingleControl::new(
                control.clone(),
                false,
            ))),
            Some(control.clone()),
            None,
            control.stop_token(),
        )
        .expect("managed output");
        let size = [64, 64];
        let output = texture(&gpu, size);
        let stage_at_zero = |core: &mut SourceCore| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while staged(core).is_none() {
                core.service(Instant::now(), None, 0)
                    .expect("service video");
                assert!(
                    Instant::now() < deadline,
                    "no frame due with the clock held at zero"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(staged(core), Some(Duration::ZERO));
            assert_eq!(
                core.source_time(Instant::now()).expect("source time"),
                Duration::ZERO
            );
        };

        stage_at_zero(&mut core);
        let Some(GroupProducer::Video(video)) = core.producer.as_mut() else {
            panic!("video producer not installed");
        };
        video.reject_staged_import_for_test();
        member.ready = core.ready(0);
        member.prepare(size).expect("first prepared receipt");
        let sequence = control.submission_identity().0;
        control
            .command_for_test(&json!({"command": "activate", "sequence": sequence}))
            .expect("activate prepared output");
        core.slot(0).active = true;
        let identity = (member.lifetime, member.generation);
        assert!(
            core.compose(0, &gpu, &output, identity, FrameTiming::default(), None)
                .expect("rejected import is recoverable")
                .is_none()
        );
        assert_eq!(shown(&core), None);
        assert!(!core.ready(0));

        stage_at_zero(&mut core);
        member.ready = core.ready(0);
        member.prepare(size).expect("preparation remains valid");
        assert!(
            core.compose(0, &gpu, &output, identity, FrameTiming::default(), None)
                .expect("compose CPU retry")
                .is_some()
        );
        assert_eq!(shown(&core), Some(Duration::ZERO));
        assert_eq!(core.totals.output_submissions[0], 1);
        core.check().expect("no terminal source failure");
        assert!(!control.audio_allowed());
        assert_eq!(
            events
                .try_iter()
                .filter(|event| event["event"] == "prepared")
                .count(),
            1
        );
    }

    /// Both outputs of a Video group show the same frame (same PTS, one
    /// upload) and each shows exactly what an independent Video session of
    /// its size shows (same fit/crop).
    #[test]
    #[ignore = "requires FFmpeg with libx264 and Vulkan; one Video group upload matches independent sessions"]
    fn video_group_outputs_show_one_frame_by_pts_with_independent_fill() {
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = clip(dir.path());
        let gpu = Gpu::new(Gpu::instance(), None).expect("Vulkan GPU required");
        let mut core = core(vec![1, 1]);
        core.install(
            FORMAT,
            GroupProducer::Video(Box::new(VideoProducer::new(
                wlr_render::FrameRenderer::new(&gpu, FORMAT).expect("renderer"),
                playback(&path),
            ))),
            None,
        )
        .expect("installed");
        for index in 0..2 {
            let slot = core.slot(index);
            slot.attached = true;
            slot.active = true;
        }
        // One independent session per output, as two separate workers would run.
        let mut independent: Vec<_> = SIZES
            .iter()
            .map(|_| {
                (
                    playback(&path),
                    wlr_render::FrameRenderer::new(&gpu, FORMAT).expect("renderer"),
                )
            })
            .collect();
        // The media clock starts at 0 for every session.
        core.time_override = Some(Duration::ZERO);
        core.service(Instant::now(), None, 0).expect("service at 0");
        for (session, _) in &mut independent {
            session
                .poll_output(Duration::ZERO, None)
                .expect("poll at 0");
        }
        for (step, millis) in [1_250u64, 2_050, 3_330].into_iter().enumerate() {
            let time = Duration::from_millis(millis);
            let due = Duration::from_millis(millis / 100 * 100);
            core.time_override = Some(time);
            let deadline = Instant::now() + Duration::from_secs(10);
            while staged(&core) != Some(due) && Instant::now() < deadline {
                core.service(Instant::now(), None, 0).expect("service");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(staged(&core), Some(due), "group decoder at {millis} ms");
            let outputs = SIZES.map(|size| texture(&gpu, size));
            for (index, output) in outputs.iter().enumerate() {
                core.compose(
                    index,
                    &gpu,
                    output,
                    (index as u64 + 1, 1),
                    FrameTiming::default(),
                    None,
                )
                .expect("group composition")
                .expect("a composed video frame");
            }
            assert_eq!(shown(&core), Some(due));
            assert_eq!(
                core.totals.productions,
                step as u64 + 1,
                "one upload of each frame serves both outputs"
            );
            let group: Vec<_> = outputs.iter().map(|o| readback(&gpu, o)).collect();
            for (index, (session, renderer)) in independent.iter_mut().enumerate() {
                let frame = independent_frame(session, time, due, renderer.publication());
                assert_eq!(frame.pts(), due);
                assert!(
                    session
                        .upload_frame(frame, renderer, &gpu)
                        .expect("independent upload")
                );
                let reference = texture(&gpu, SIZES[index]);
                let publication = renderer.publication().expect("uploaded");
                renderer
                    .compose(&gpu, &reference, publication)
                    .expect("independent render");
                let reference = readback(&gpu, &reference);
                assert!(
                    reference == group[index],
                    "output {index} at {millis} ms differs from an independent session"
                );
            }
            // The red channel encodes the frame number: both outputs show frame N.
            let frame_number = |rgba: &[u8], [width, height]: [u32; 2]| {
                let center = ((height / 2 * width + width / 2) * 4) as usize;
                rgba[center]
            };
            let reds: Vec<_> = group
                .iter()
                .zip(SIZES)
                .map(|(rgba, size)| frame_number(rgba, size))
                .collect();
            assert_eq!(reds[0], reds[1], "same frame on both outputs");
        }
        assert_eq!(core.totals.output_submissions, [3, 3, 0, 0]);
    }
}
