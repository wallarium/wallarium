//! Scene video textures in a live `SceneProducer`: frames follow the active
//! scene clock, stop with the wallpaper, and no decoder outlives the producer
//! or a failed preparation.
use std::time::{Duration, Instant};

use super::{SceneVideos, fixture};
use crate::scene_producer::{Activity, SceneProducer, Start};

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

fn gpu() -> wlr_render::Gpu {
    wlr_render::Gpu::new(wlr_render::Gpu::instance(), None).expect("offscreen GPU adapter")
}

fn load(scene: &fixture::VideoScene) -> wlr_content::Scene {
    wlr_content::load_scene(scene.root(), None).expect("video scene loads")
}

/// Child processes of this test process; nextest runs each test alone.
fn children() -> Vec<u32> {
    std::fs::read_dir("/proc/self/task")
        .expect("own tasks")
        .flat_map(|task| {
            std::fs::read_to_string(task.expect("task entry").path().join("children"))
                .unwrap_or_default()
                .split_whitespace()
                .map(|pid| pid.parse().expect("numeric child pid"))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Freezes the next `probes` ffprobe processes of this test and then asks `stop` to stop;
/// returns when it asked.
#[cfg(target_os = "linux")]
pub(crate) fn stop_during_hung_probes(
    stop: &wlr_platform::StopToken,
    probes: usize,
) -> std::thread::JoinHandle<Instant> {
    use rustix::process::{Pid, Signal, kill_process};
    let stop = stop.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut hung = std::collections::BTreeSet::new();
        while hung.len() < probes {
            assert!(Instant::now() < deadline, "no ffprobe to freeze");
            for pid in children() {
                let name = std::fs::read_to_string(format!("/proc/{pid}/comm"));
                if name.is_ok_and(|name| name == "ffprobe\n") && !hung.contains(&pid) {
                    let id = Pid::from_raw(pid.cast_signed()).expect("child pid");
                    kill_process(id, Signal::STOP).expect("freeze ffprobe");
                    hung.insert(pid);
                }
            }
            std::thread::yield_now();
        }
        let requested = Instant::now();
        stop.stop();
        requested
    })
}

fn prepare(
    gpu: &wlr_render::Gpu,
    scene: &mut wlr_content::Scene,
) -> Result<SceneProducer, crate::cleanup::Cleanup> {
    prepare_managed(gpu, scene, None, &wlr_platform::StopToken::default())
}

fn prepare_managed(
    gpu: &wlr_render::Gpu,
    scene: &mut wlr_content::Scene,
    management: Option<&crate::manager::WorkerControl>,
    stop: &wlr_platform::StopToken,
) -> Result<SceneProducer, crate::cleanup::Cleanup> {
    let mut scripts = crate::scene_script_host::Factory::new(None, 60, None).unwrap();
    SceneProducer::prepare(
        gpu,
        FORMAT,
        Start {
            scene,
            scripts: &mut scripts,
            management,
            stop,
            monitor: None,
            sound: None,
            placement: wlr_render::Placement::default(),
            images: None,
        },
        0,
    )
}

/// Services the producer at host `elapsed`, as the host does before
/// activation, until every video has its first frame.
fn activate(producer: &mut SceneProducer, elapsed: Duration) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !producer.prepared_for_activation() {
        assert!(Instant::now() < deadline, "first video frames within 5 s");
        let now = Instant::now();
        producer
            .update(elapsed, Activity::Running, now, now)
            .expect("service before activation");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Produces at host `elapsed` and reads back the scene at active time `active`.
fn frame(
    producer: &mut SceneProducer,
    gpu: &wlr_render::Gpu,
    elapsed: Duration,
    active: Duration,
) -> Vec<u8> {
    producer.produce(gpu, elapsed, 0, None).expect("production");
    producer
        .renderer_mut()
        .capture(gpu, fixture::SCENE, active, 0)
        .expect("readback")
}

/// Produces at host `elapsed` until the frame of active scene time `active`
/// shows (decoding runs asynchronously), and returns it.
fn shows(
    producer: &mut SceneProducer,
    gpu: &wlr_render::Gpu,
    elapsed: Duration,
    active: Duration,
) -> Vec<u8> {
    let colour = fixture::COLORS[fixture::segment_at(active)];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let rgba = frame(producer, gpu, elapsed, active);
        let left = fixture::pixel(&rgba, [8, 8]);
        if left
            .iter()
            .zip(colour)
            .all(|(left, colour)| left.abs_diff(colour) <= 12)
        {
            fixture::assert_shows(&rgba, colour, &format!("active time {active:?}"));
            return rgba;
        }
        assert!(
            Instant::now() < deadline,
            "active time {active:?} (host {elapsed:?}) shows {left:?}, expected {colour:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; live scene video texture"]
fn scene_video_frames_follow_the_active_clock_pause_with_the_wallpaper_and_stop_with_the_producer()
{
    let fixture = fixture::VideoScene::new();
    let mut scene = load(&fixture);
    let gpu = gpu();
    let mut producer = prepare(&gpu, &mut scene).expect("video scene producer");
    assert!(producer.continuous(), "a playing video needs every frame");
    assert!(
        !producer.prepared_for_activation(),
        "a scene without its first video frame is not activated"
    );
    activate(&mut producer, Duration::ZERO);
    // The decoded first frame proves the decoder started; the clip outlasts
    // its bounded read-ahead, so the process waits until it is stopped.
    assert!(!children().is_empty(), "a decoder process plays the clip");

    let ms = Duration::from_millis;
    // The first production already shows the clip's first frame.
    let red = frame(&mut producer, &gpu, ms(0), ms(0));
    fixture::assert_shows(&red, fixture::COLORS[0], "first production");
    shows(&mut producer, &gpu, ms(250), ms(250));
    let green = shows(&mut producer, &gpu, ms(750), ms(750));
    assert_ne!(red, green, "frames change with the active clock");
    shows(&mut producer, &gpu, ms(1250), ms(1250));
    // Past the clip's end the video loops by the stream's duration.
    shows(&mut producer, &gpu, ms(1850), ms(1850));
    let held = shows(&mut producer, &gpu, ms(2400), ms(2400));

    // While the wallpaper is paused the host's elapsed time stands still;
    // the decoder keeps running ahead, the shown frame does not change.
    producer.set_desktop_paused(true).unwrap();
    for _ in 0..3 {
        let now = Instant::now();
        producer
            .update(ms(2400), Activity::Paused, now, now)
            .unwrap();
        std::thread::sleep(ms(100));
        assert_eq!(
            frame(&mut producer, &gpu, ms(2400), ms(2400)),
            held,
            "a paused wallpaper holds its video frame"
        );
    }
    // Resuming continues playback from the held time.
    producer.set_desktop_paused(false).unwrap();
    assert_eq!(frame(&mut producer, &gpu, ms(2400), ms(2400)), held);
    shows(&mut producer, &gpu, ms(2800), ms(2800));

    producer.shutdown().expect("clean producer stop");
    assert_eq!(
        children(),
        Vec::<u32>::new(),
        "no decoder outlives the producer"
    );
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; live scene video texture"]
fn scene_video_on_a_hosted_clock_starts_at_its_first_frame_when_shown_late() {
    let (control, _events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 9,
        connection: 1,
    });
    // The hosted sound position is the media time: no active scene clock.
    control.set_controller_audio(true);
    let fixture = fixture::VideoScene::new();
    let mut scene = load(&fixture);
    let gpu = gpu();
    let mut producer = prepare_managed(&gpu, &mut scene, Some(&control), &control.stop_token())
        .expect("video scene producer");
    let ms = Duration::from_millis;
    let start = ms(100_100);
    activate(&mut producer, start);
    // Without catching up through the clip: the first production shows frame 0.
    let first = frame(&mut producer, &gpu, start, start);
    fixture::assert_shows(&first, fixture::COLORS[0], "first production at 100.1 s");
    shows(&mut producer, &gpu, start + ms(600), ms(600));
    shows(&mut producer, &gpu, start + ms(1200), ms(1200));
    producer.shutdown().expect("clean producer stop");
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; scene video preparation"]
fn scene_video_first_frame_decoded_before_a_late_service_counts_after_the_deadline() {
    let fixture = fixture::VideoScene::new();
    let scene = load(&fixture);
    let gpu = gpu();
    let renderer = wlr_render::SceneRenderer::new(&gpu, &scene, FORMAT).unwrap();
    let control = wlr_video::PrepareCancel::new();
    let mut videos = SceneVideos::open(&scene, &renderer, control.clone()).expect("decoder opens");
    // The first service comes only after the preparation deadline.
    while control.check(wlr_video::PrepareStage::FirstFrame).is_ok() {
        std::thread::sleep(Duration::from_millis(10));
    }
    videos
        .service(Duration::ZERO)
        .expect("a frame decoded within the deadline is not refused");
    assert!(videos.ready());
    videos.stop().expect("clean stop");
    assert_eq!(children(), Vec::<u32>::new());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; stop while a probe hangs"]
fn scene_video_stop_request_ends_a_preparation_whose_probe_hangs() {
    let fixture = fixture::VideoScene::new();
    let mut scene = load(&fixture);
    let gpu = gpu();
    let stop = wlr_platform::StopToken::default();
    let requested = stop_during_hung_probes(&stop, 1);
    let refused = prepare_managed(&gpu, &mut scene, None, &stop)
        .err()
        .expect("a stopped preparation");
    let took = requested.join().expect("stop request").elapsed();
    eprintln!("stop with a hung probe of a scene video: {took:?}");
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert!(refused.confirmed, "{}", refused.error);
    assert_eq!(children(), Vec::<u32>::new());
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; scene video preparation"]
fn scene_video_cancelled_preparation_opens_no_decoder() {
    let fixture = fixture::VideoScene::new();
    let scene = load(&fixture);
    let gpu = gpu();
    let renderer = wlr_render::SceneRenderer::new(&gpu, &scene, FORMAT).unwrap();
    let control = wlr_video::PrepareCancel::new();
    control.cancel();
    let error = SceneVideos::open(&scene, &renderer, control)
        .err()
        .expect("cancelled preparation fails");
    assert!(
        error.chain().any(|cause| matches!(
            cause.downcast_ref::<wlr_video::VideoError>(),
            Some(wlr_video::VideoError::Cancelled)
        )),
        "{error:#}"
    );
    assert_eq!(children(), Vec::<u32>::new());
}

#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; scene video preparation"]
fn scene_video_whose_stream_size_differs_from_its_tex_fails_preparation_by_name() {
    let fixture = fixture::VideoScene::declaring([32, 16]);
    let mut scene = load(&fixture);
    let gpu = gpu();
    let renderer = wlr_render::SceneRenderer::new(&gpu, &scene, FORMAT).unwrap();
    let error = SceneVideos::open(&scene, &renderer, wlr_video::PrepareCancel::new())
        .err()
        .expect("size mismatch is refused");
    assert_eq!(
        format!("{error:#}"),
        format!(
            "scene video texture {}: stream is 64x32, the TEX declares 32x16",
            fixture::TEX
        )
    );
    assert_eq!(
        children(),
        Vec::<u32>::new(),
        "the refused decoder is stopped"
    );
    drop(renderer);

    let refused = prepare(&gpu, &mut scene);
    let Err(refusal) = refused else {
        panic!("a producer never shows the refused video scene");
    };
    assert!(refusal.confirmed, "a refused scene left nothing running");
    let error = refusal.error;
    assert!(error.to_string().contains(fixture::TEX), "{error}");
}

/// The only moving layer is a video that is hidden for longer than its loop.
/// Frames go on meanwhile, so its decoder keeps up and the first picture shown
/// again is the one of that time, not a fast run through the missed frames.
///
/// The test keeps the time: it moves one clip frame at a time and only after the
/// decoder gave the previous one, however long that takes.
#[test]
#[ignore = "requires FFmpeg with libx264 and Vulkan; live scene video texture"]
fn a_hidden_scene_video_is_at_its_time_when_shown_again() {
    let fixture = fixture::VideoScene::new();
    let mut scene = load(&fixture);
    let gpu = gpu();
    let mut producer = prepare(&gpu, &mut scene).expect("video scene producer");
    activate(&mut producer, Duration::ZERO);
    // The middle of frame `index` of the 60 fps clip, counted through its loops.
    let at = |index: u32| Duration::from_secs(1) * (2 * index + 1) / 120;
    let step = |producer: &mut SceneProducer, index| {
        let uploads = producer.source_upload_count();
        let began = Instant::now();
        // As the host: frames only while the producer asks for them.
        while producer.continuous() {
            producer
                .produce(&gpu, at(index), 0, None)
                .expect("production");
            if producer.source_upload_count() > uploads {
                return;
            }
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the decoder gave no frame {index}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        // A host without frames still samples the scene clock.
        producer.media_time(at(index));
    };
    let show = |producer: &mut SceneProducer, visible| {
        for (image, layer) in scene.images.iter().enumerate() {
            let state = wlr_content::ImageLayerState {
                origin: layer.origin,
                pivot: layer.pivot,
                size: layer.size,
                scale: layer.scale,
                angles: layer.angles,
                color: layer.color,
                visible: layer.initially_visible && visible,
            };
            producer
                .renderer_mut()
                .set_image_layer(&gpu, image, &state)
                .expect("layer visibility");
        }
    };
    // Hidden in the first colour of the first loop, shown in the last colour of the third.
    let (hidden, shown) = (15, 252);
    for index in 0..=hidden {
        step(&mut producer, index);
    }
    show(&mut producer, false);
    let blank = frame(&mut producer, &gpu, at(hidden), at(hidden));
    assert_eq!(
        fixture::pixel(&blank, [8, 8]),
        [0; 3],
        "the video is hidden"
    );
    for index in hidden + 1..=shown {
        step(&mut producer, index);
    }
    show(&mut producer, true);
    let again = frame(&mut producer, &gpu, at(shown), at(shown));
    assert_eq!(fixture::segment_at(at(shown)), 2);
    fixture::assert_shows(&again, fixture::COLORS[2], "first picture shown again");
    producer.shutdown().expect("clean producer stop");
}
