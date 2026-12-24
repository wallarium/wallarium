//! Parking a managed independent display through the real presenter on the
//! sim platform (a Vulkan GPU; ignored by default): the surface goes, the
//! source pauses, and no thread of this process wakes while parked (driver
//! threads aside); a show brings the surface back on the running source with
//! the new request's prepared and first present. The compiled pipelines are on
//! disk by the time it parks, for the processes shown meanwhile.
use crate::cache_store::CacheStore;
use crate::managed_audio::{CutReceipt, clock::monotonic_ns, ipc};
use crate::manager::{Ticket, WorkerControl, parking::ShowTerms};
use crate::output_sink::Backend;
use crate::shared_host::{GroupStart, single};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    os::unix::net::UnixDatagram,
    sync::{Arc, mpsc::Receiver},
    time::Duration,
};
use wlr_host_env::scene_cache::{CacheKind, DiskCache};
use wlr_platform::sim::{SimConfig, SimDisplay};
use wlr_platform::{FpsMode, OutputMode, PhysicalSize, PointerPolicy, StopReason};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const SIZE: [u32; 2] = [320, 180];

/// Threads of GPU drivers that wake on their own while a device is open:
/// not ours, and no switch turns them off (decision
/// `manager/output-change-parked-processes`, the driver floor). The NVIDIA
/// driver leaves one of them without a name of its own: it carries that of the
/// thread that opened the device, which has ended by then.
const DRIVER_THREADS: &[&str] = &["[vkps] Update", "process-gpu"];

/// Context switches (voluntary and not) of every thread of this process,
/// by thread id, with the thread's name.
fn thread_switches() -> BTreeMap<u32, (String, u64)> {
    let mut threads = BTreeMap::new();
    for entry in std::fs::read_dir("/proc/self/task").expect("own threads") {
        let entry = entry.expect("thread entry");
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue; // The thread ended meanwhile.
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::trim)
        };
        let switches = ["voluntary_ctxt_switches:", "nonvoluntary_ctxt_switches:"]
            .iter()
            .map(|name| {
                field(name)
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0)
            })
            .sum();
        let tid = entry
            .file_name()
            .to_string_lossy()
            .parse()
            .expect("thread id");
        threads.insert(tid, (field("Name:").unwrap_or("").to_owned(), switches));
    }
    threads
}

/// Our threads that woke between `before` and now, with how often; the
/// calling thread and driver threads aside.
fn woken_since(before: &BTreeMap<u32, (String, u64)>) -> Vec<(String, u64)> {
    let me = rustix::thread::gettid()
        .as_raw_nonzero()
        .get()
        .cast_unsigned();
    thread_switches()
        .into_iter()
        .filter(|(tid, (name, _))| *tid != me && !DRIVER_THREADS.contains(&name.as_str()))
        .filter_map(|(tid, (name, now))| {
            let then = before.get(&tid).map_or(0, |(_, switches)| *switches);
            (now > then).then(|| (name, now - then))
        })
        .collect()
}

/// Waits for what the pause edge started, such as one write of the image cache:
/// a slow disk or a busy machine only makes it longer. What never ends fails.
fn settle() {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let before = thread_switches();
        std::thread::sleep(Duration::from_millis(300));
        let woken = woken_since(&before);
        if woken.is_empty() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "threads never settled after parking: {woken:?}"
        );
    }
}

/// A managed worker control of request 7 that a show may bring back.
pub(super) fn control() -> (WorkerControl, Receiver<Value>) {
    let (control, events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 3,
    });
    control
        .set_show_terms(ShowTerms::new(
            TOKEN,
            true,
            &crate::config::WallpaperAudio::default(),
        ))
        .expect("show terms");
    (control, events)
}

/// Stops the display when the test's manager thread fails: the run on the main
/// thread would otherwise wait for its commands until the test times out.
struct StopOnPanic(WorkerControl);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.command_for_test(&json!({"command":"stop"}));
        }
    }
}

/// The manager's sound actor of one request, on real time: its endpoint is
/// the renderer's, and its clock runs from its cut to its end.
struct Actor {
    clock: ipc::Writer,
    request: u64,
}

impl Actor {
    fn new(request: u64) -> (Self, UnixDatagram) {
        let identity = ipc::Identity::new(request, TOKEN).expect("identity");
        let (clock, endpoint) = ipc::Writer::pair(identity).expect("clock endpoint");
        (Self { clock, request }, endpoint)
    }

    /// Plays from media time `origin` until the returned value is dropped.
    fn play(mut self, origin: Duration) -> Playing {
        let frames = |time: Duration| u64::try_from(time.as_nanos() * 48 / 1_000_000).unwrap();
        let request = self.request;
        let cut = json!({"request":request,"generation":1,"output_frame":0,
            "epoch":request,"origin":frames(origin),"ordinal":1});
        let cut = CutReceipt::parse(&cut, request).expect("cut");
        self.clock.cut(cut).expect("one cut");
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let began = std::time::Instant::now();
            while stopped.recv_timeout(Duration::from_millis(10))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                let frame = frames(began.elapsed());
                let _ = self.clock.send(Some(ipc::Observation {
                    generation: 1,
                    frame,
                    accepted: frame + 7_200,
                    at: monotonic_ns().expect("clock"),
                    running: true,
                    detached: false,
                    mapping: None,
                }));
            }
        });
        Playing {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

struct Playing {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Playing {
    fn drop(&mut self) {
        drop(self.stop.take());
        let _ = self.thread.take().expect("one drop").join();
    }
}

/// Shows `start` as request 7, parks it, checks that nothing of ours wakes,
/// then shows request 9 and stops. The report's GPU bytes are the Scene's
/// share of the budget, so other sources report none. With `sound`, the actor
/// of request 7, the show is hosted by a new actor on a new endpoint, whose
/// sound starts where the picture stood.
fn park_and_show(
    start: GroupStart<'_>,
    control: &WorkerControl,
    events: Receiver<Value>,
    sound: Option<Actor>,
) {
    let scene = matches!(start, GroupStart::Scene(_));
    let [width, height] = SIZE;
    let display = SimDisplay::new(SimConfig {
        refresh_hz: 60.0,
        jitter: Duration::ZERO,
        acquire_delay: Duration::ZERO,
        idle_callback: None,
        callback_jitter: Duration::ZERO,
        size: PhysicalSize { width, height },
    });
    let cache = tempfile::tempdir().expect("cache base");
    let pipelines = || {
        let cache = DiskCache::open_at(cache.path(), CacheKind::GpuPipelines).expect("cache");
        let store = CacheStore::open(cache, Arc::new(|line| panic!("{line}")));
        Some(crate::pipeline_store::open(store.expect("cache writer")))
    };
    let stored = cache.path().join("wallarium/scene-cache/gpu-pipelines");
    // On a thread named as the display's own opening thread: the driver's
    // unnamed thread takes that name, not the platform loop's.
    let adapter = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("process-gpu".into())
            .spawn_scoped(scope, || single::Adapter::process(pipelines))
            .expect("GPU opening thread")
            .join()
            .expect("GPU opening thread")
    })
    .expect("process GPU");
    let (output, setup) = single::setup(
        &start,
        OutputMode::Background {
            output: "sim-single".into(),
        },
        single::Options {
            duration: None,
            member: single::MemberOptions {
                pointer_policy: PointerPolicy::Passthrough,
                fps_mode: FpsMode::Cap,
                max_fps: 60,
            },
            mode: crate::presentation::Mode::Source,
            properties: None,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        },
        adapter,
        Backend::Sim(Arc::clone(&display)),
    );
    let manager = {
        let (control, display) = (control.clone(), Arc::clone(&display));
        std::thread::spawn(move || {
            let _stop = StopOnPanic(control.clone());
            let next = |name: &str| loop {
                let event = events
                    .recv_timeout(Duration::from_secs(20))
                    .unwrap_or_else(|error| panic!("no {name}: {error}"));
                assert_ne!(event["event"], "waiting-for-output", "{event}");
                if event["event"] == name {
                    return event;
                }
            };
            let activate = |prepared: &Value| {
                control
                    .command_for_test(
                        &json!({"command":"activate","sequence":prepared["sequence"]}),
                    )
                    .expect("activate this prepared surface");
            };
            activate(&next("prepared"));
            assert_eq!(next("first-present-submitted")["request"], 7);
            // Far from its start, where a position added twice shows.
            let origin = Duration::from_secs(60);
            let hosted = sound.is_some();
            let playing = sound.map(|actor| actor.play(origin));
            // Let the content run a while: its threads are all up.
            std::thread::sleep(Duration::from_millis(300));
            control
                .command_for_test(&json!({"command":"park","request":7,"nonce":5}))
                .expect("park");
            let parked = loop {
                control.poll_park_for_test().expect("hold receipt");
                match events.recv_timeout(Duration::from_millis(10)) {
                    Ok(event) if event["event"] == "parked" => break event,
                    Ok(event) => assert_ne!(event["event"], "waiting-for-output", "{event}"),
                    Err(_) => {}
                }
            };
            assert_eq!(parked["nonce"], 5);
            drop(playing);
            let released = if hosted { "released" } else { "none" };
            assert_eq!(parked["report"]["sound"], released);
            let stood =
                Duration::from_nanos(parked["report"]["position_ns"].as_u64().expect("position"));
            if hosted {
                let ran = stood.checked_sub(origin).expect("the picture's time");
                assert!(!ran.is_zero() && ran < Duration::from_secs(10), "{stood:?}");
            }
            assert!(
                std::fs::read_dir(&stored).expect("store").next().is_some(),
                "the pipelines are stored while the process lives"
            );
            let gpu_bytes = parked["report"]["gpu_bytes"].as_u64();
            assert_eq!(gpu_bytes.map(|bytes| bytes > 0), Some(scene), "{parked}");
            settle();
            let (before, stats) = (thread_switches(), display.stats());
            std::thread::sleep(Duration::from_millis(1000));
            let woken = woken_since(&before);
            let idle = display.stats().since(&stats);
            assert_eq!((idle.loop_iterations, idle.presents), (0, 0), "{idle:?}");
            assert!(woken.is_empty(), "threads woke while parked: {woken:?}");
            let next_actor = hosted.then(|| Actor::new(9));
            let (next_actor, endpoint) = next_actor.unzip();
            control
                .show_for_test(
                    &json!({"command":"show","request":9,"connection":4,
                        "desktop":{"muted":false},
                        "sound":{"audio":{},"controller_audio":hosted,
                            "audio_endpoint":hosted.then_some(TOKEN)},
                        "pointer":true}),
                    endpoint.into_iter().map(Into::into).collect(),
                )
                .expect("show");
            let waiting = events
                .recv_timeout(Duration::from_secs(20))
                .expect("a shown process reports first");
            assert_eq!(waiting["event"], "waiting-for-output", "{waiting}");
            let prepared = next("prepared");
            assert_eq!(prepared["request"], 9);
            activate(&prepared);
            assert_eq!(next("first-present-submitted")["request"], 9);
            if let Some(actor) = next_actor {
                // The picture shows at once and stands until its sound starts,
                // then goes on with it from there.
                std::thread::sleep(Duration::from_millis(100));
                assert_eq!(control.picture_time(), stood);
                let began = std::time::Instant::now();
                let _playing = actor.play(stood);
                std::thread::sleep(Duration::from_millis(400));
                let ran = control.picture_time().checked_sub(stood);
                let ran = ran.expect("the picture never goes back");
                assert!(
                    ran > Duration::from_millis(100)
                        && ran < began.elapsed() + Duration::from_millis(200),
                    "the picture ran {ran:?} from {stood:?} in {:?}",
                    began.elapsed()
                );
            }
            control
                .command_for_test(&json!({"command":"stop"}))
                .expect("stop after the shown frame");
        })
    };
    let report = single::run_on(start, output, setup, None);
    manager.join().expect("test manager");
    let report = report.expect("independent run");
    assert_eq!(report.reason, StopReason::Requested);
}

/// A Scene with hosted sound (its clock reader) and a sound analysis
/// capture: parking ends the reader and releases the capture, and the show
/// goes on with a new sound from where the picture stood.
#[test]
#[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
fn a_parked_scene_with_hosted_sound_and_analysis_wakes_nothing() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/scenes/layered-anchors");
    let resolved =
        crate::project_selection::resolve(&path, &Default::default()).expect("fixture project");
    let mut scene = wlr_content::load_scene_from_resolved(&resolved, None).expect("fixture scene");
    let mut scripts =
        crate::scene_script_host::Factory::new(None, 60, None).expect("script factory");
    let (control, events) = control();
    control.set_controller_audio(true);
    let (actor, endpoint) = Actor::new(7);
    control
        .attach_hosted_sound(endpoint, ipc::Identity::new(7, TOKEN).expect("identity"))
        .expect("hosted sound");
    let stop = control.stop_token();
    let start = GroupStart::Scene(crate::scene_producer::Start {
        scene: &mut scene,
        scripts: &mut scripts,
        management: Some(&control),
        stop: &stop,
        monitor: Some(crate::audio::DEFAULT_MONITOR),
        sound: None,
        placement: wlr_render::Placement::default(),
        images: None,
    });
    park_and_show(start, &control, events, Some(actor));
}

/// A Scene whose decoded image goes to the disk cache after the first frame: the
/// writer has stored it by the time the process parks, and then sleeps.
#[test]
#[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
fn a_parked_scene_that_stored_its_image_wakes_nothing() {
    use crate::image_cache::tests::{load_scene, project, quiet_cache};
    let (root, base) = (project(2), tempfile::tempdir().expect("cache base"));
    let images = Arc::new(quiet_cache(base.path()));
    let mut scene = load_scene(root.path(), Some(images.clone()), 1);
    let mut scripts =
        crate::scene_script_host::Factory::new(None, 60, None).expect("script factory");
    let (control, events) = control();
    let stop = control.stop_token();
    let start = GroupStart::Scene(crate::scene_producer::Start {
        scene: &mut scene,
        scripts: &mut scripts,
        management: Some(&control),
        stop: &stop,
        monitor: None,
        sound: None,
        placement: wlr_render::Placement::default(),
        images: Some(images.clone()),
    });
    park_and_show(start, &control, events, None);
    let stored = base.path().join("wallarium/scene-cache/decoded-textures");
    let entries = std::fs::read_dir(stored).expect("store").count();
    assert_eq!(entries, 1, "stored while the process lives");
}

/// A Scene whose scripts run in a live script session.
#[test]
#[ignore = "needs a Vulkan GPU and the script worker; run with --features bench -- --ignored"]
fn a_parked_scripted_scene_wakes_nothing() {
    use crate::scene_script_live::tests::{EPOCH, Project, load_live, square, worker};
    let project = Project::new(json!([square(
        "export function update(v){ v.x += 1; return v; }"
    )]));
    let (mut scene, live) = load_live(&project);
    let mut scripts = crate::scene_script_host::Factory::new(Some(&worker()), 30, Some(EPOCH))
        .expect("script factory");
    scripts.set_live(live);
    let (control, events) = control();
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
    park_and_show(start, &control, events, None);
}

/// A silent Video decoded on the CPU.
#[test]
#[ignore = "needs a Vulkan GPU and ffmpeg; run with --features bench -- --ignored"]
fn a_parked_video_wakes_nothing() {
    let dir = std::env::temp_dir().join(format!("wlr-parked-video-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("fixture directory");
    let clip = super::video_gpu::clip(&dir);
    let (control, events) = control();
    let stop = control.stop_token();
    let start = GroupStart::Video(crate::shared_host::VideoStart {
        input: std::fs::File::open(&clip).expect("clip"),
        output: wlr_video::VideoOutput::RgbaSrgb,
        sound: None,
        management: Some(&control),
        stop: &stop,
        placement: wlr_render::Placement::default(),
    });
    park_and_show(start, &control, events, None);
    let _ = std::fs::remove_dir_all(dir);
}
