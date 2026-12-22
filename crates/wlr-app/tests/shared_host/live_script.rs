//! Live SceneScript in a Shared group, through the real source core: one
//! script worker for the source, one tick per service, and every output
//! composes the same production (decision `shared/live-scenescript-in-shared`).
//! A real script worker and shader worker child, an offscreen GPU, a
//! synthetic project (no Steam assets).
use super::*;
use crate::scene_script_live::tests::{EPOCH, Project, shader_worker, worker};
use crate::shared_host::producer::GroupProducer;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
/// Both outputs have the scene's extent: equal pixels mean equal state.
const SIZE: [u32; 2] = crate::scene_script_live::tests::SIZE;

/// Counts its own ticks: each tick moves the square 8 px right, so the
/// position on screen is the number of ticks the script ran. A tick per
/// output would move it twice as far.
const COUNT: &str = "let n = 0; export function update(v){ n += 1; v.x = 4 + n * 8; return v; }";
/// A `constant_script` on the base material: authored red, written green by
/// the script into the one shared renderer.
const GREEN: &str = "export function update(v){ v.x = 0; v.y = 1; v.z = 0; return v; }";

fn project() -> Project {
    let project = Project::new(serde_json::json!([
        {"image":"models/cs.json","size":"8 8","origin":{"value":"8 16 0","script":COUNT}}
    ]));
    project.write("models/cs.json", br#"{"material":"materials/cs.json"}"#);
    project.write(
        "materials/cs.json",
        &serde_json::to_vec(
            &serde_json::json!({"passes":[{"shader":"cs","textures":["white"],
            "constantshadervalues":{"color":{"value":"1 0 0","script":GREEN}}}]}),
        )
        .unwrap(),
    );
    project.write(
        "shaders/cs.vert",
        include_bytes!("../../../wlr-content/src/shader/reference/genericimage2.vert"),
    );
    project.write(
        "shaders/cs.frag",
        b"uniform sampler2D g_Texture0;\nuniform vec3 u_Color; // {\"material\":\"color\",\"default\":\"1 1 1\"}\nvarying vec2 v_TexCoord;\nvoid main(){ vec4 c = texSample2D(g_Texture0, v_TexCoord); gl_FragColor = vec4(c.rgb * u_Color, c.a); }",
    );
    project
}

fn core(caps: Vec<u32>) -> SourceCore {
    SourceCore::new(SourceSetup {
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
    })
}

fn load(project: &Project) -> (wlr_content::Scene, crate::scene_script_live::LiveScripts) {
    crate::scene_script_live::load(
        &project.resolved(),
        None,
        Some(&worker()),
        crate::scene_script_live::Clock::Fixed(EPOCH),
        30,
        wlr_content::SceneCpuBudget::default(),
        Some(crate::shader_host::ShaderWorker::uncached(&shader_worker())),
        &wlr_platform::StopToken::default(),
        None,
    )
    .expect("load")
    .expect("not cancelled")
    .expect("scene has scripts")
}

fn texture(gpu: &Gpu) -> wgpu::Texture {
    gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("live-script-group-output"),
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
        label: Some("live-script-group-readback"),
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

/// Lit pixel columns of the middle row, and whether every lit pixel there is
/// green (the scripted constant), not the authored red.
fn middle_row(rgba: &[u8]) -> (Vec<usize>, bool) {
    let y = SIZE[1] as usize / 2;
    let pixel = |x: usize| &rgba[(y * SIZE[0] as usize + x) * 4..][..3];
    let lit: Vec<usize> = (0..SIZE[0] as usize)
        .filter(|&x| pixel(x).iter().any(|channel| *channel > 128))
        .collect();
    let green = lit
        .iter()
        .all(|&x| pixel(x)[1] > 128 && pixel(x)[0] < 64 && pixel(x)[2] < 64);
    (lit, green)
}

/// Backlog C2: two outputs of a group see one script step and one state.
/// The scene is prepared as the group process prepares it (`PreparedSource`
/// with live scripts, the factory's lease, one `SceneProducer`); both
/// members service and compose through the source core.
#[test]
fn group_outputs_see_one_script_step_and_one_state() {
    let project = project();
    let worker = worker();
    // Without live scripts a scripted constant would freeze at its authored
    // value: the group still refuses it.
    let (unscripted, _) = load(&project);
    let refusal = crate::manager_runtime::group_runtime::PreparedSource::new(unscripted, false)
        .err()
        .expect("a scripted constant without live scripts is refused");
    assert!(
        refusal.to_string().contains("constant_script"),
        "{refusal:#}"
    );
    let (scene, live) = load(&project);
    // The admission the group process runs on its prepared source.
    let mut source = crate::manager_runtime::group_runtime::PreparedSource::new(scene, true)
        .expect("a group with live scripts accepts its scripted material constant");
    let mut scripts = crate::scene_script_host::Factory::new(Some(&worker), 30, Some(EPOCH))
        .expect("script factory");
    scripts.set_live(live);
    let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen GPU adapter");
    let stop = wlr_platform::StopToken::default();
    let producer = crate::scene_producer::SceneProducer::prepare(
        &gpu,
        FORMAT,
        crate::scene_producer::Start {
            scene: source.scene(),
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
    .expect("group producer");
    // One producer holds the scripts: another lease has nothing to take.
    assert!(
        scripts.lease_live().is_err(),
        "the group's one producer holds the live scripts"
    );
    // Cap 1: the reuse window is wide, so both members compose one production.
    let mut core = core(vec![1, 1]);
    core.install(FORMAT, Some(GroupProducer::Scene(Box::new(producer))), None)
        .expect("installed");
    for index in 0..2 {
        let slot = core.slot(index);
        slot.attached = true;
        slot.active = true;
    }
    let mut identity = 0;
    for step in 1..=3usize {
        // Scene time advances one script interval per step; both members
        // service at that time, as the fastest output and another would.
        core.time_override = Some(Duration::from_millis(100 * step as u64));
        let expected_x = 4 + step * 8;
        let expected: Vec<usize> = (expected_x - 4..expected_x + 4).collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        let frames = loop {
            for member in 0..2 {
                core.service(Instant::now(), None, member).expect("service");
            }
            let outputs = [texture(&gpu), texture(&gpu)];
            identity += 1;
            for (index, output) in outputs.iter().enumerate() {
                core.compose(
                    index,
                    &gpu,
                    output,
                    (index as u64 + 1, identity),
                    crate::shared_host::source::FrameTiming::default(),
                    None,
                )
                .expect("group composition");
            }
            let frames = outputs.map(|output| readback(&gpu, &output));
            if middle_row(&frames[0]).0 == expected || Instant::now() > deadline {
                break frames;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let (lit, green) = middle_row(&frames[0]);
        assert_eq!(
            lit, expected,
            "step {step}: the script ran once per scene step, not once per output"
        );
        assert!(
            green,
            "step {step}: the scripted constant reaches the frame"
        );
        assert!(
            frames[0] == frames[1],
            "step {step}: both outputs show the same script state"
        );
    }
    drop(core);
    // The lease went back with the producer's shutdown: a later producer of
    // this factory (none in a group process) could take it.
    assert!(scripts.lease_live().is_ok_and(|lease| lease.is_some()));
}

/// The live script worker children (`--scene-live`) this test thread spawned.
/// Linux only: it reads the thread's children from `/proc`.
/// A child's parent is the thread that forked it, so workers of tests running
/// in other threads of the same process are not counted.
#[cfg(target_os = "linux")]
fn own_live_workers() -> Vec<rustix::process::Pid> {
    let thread = rustix::thread::gettid().as_raw_nonzero();
    let children = std::fs::read_to_string(format!(
        "/proc/{}/task/{thread}/children",
        std::process::id()
    ))
    .expect("this thread's children");
    children
        .split_whitespace()
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|cmdline| cmdline.split(|b| *b == 0).any(|arg| arg == b"--scene-live"))
        })
        .filter_map(|pid| rustix::process::Pid::from_raw(pid.parse().ok()?))
        .collect()
}

/// A tick in flight on the pause edge keeps the paused source servicing until
/// the worker replies; then the source sleeps without a service deadline. The
/// worker child is stopped while the tick is sent, so the reply is held until
/// the test lets it run.
#[cfg(target_os = "linux")]
#[test]
fn paused_source_waits_for_the_tick_in_flight_then_sleeps() {
    use crate::scene_script_live::TICK_DEADLINE;
    use rustix::process::{Signal, kill_process};

    let project = project();
    let worker = worker();
    let (scene, live) = load(&project);
    let mut source = crate::manager_runtime::group_runtime::PreparedSource::new(scene, true)
        .expect("a group with live scripts");
    let mut scripts = crate::scene_script_host::Factory::new(Some(&worker), 30, Some(EPOCH))
        .expect("script factory");
    scripts.set_live(live);
    let gpu = Gpu::new(Gpu::instance(), None).expect("offscreen GPU adapter");
    let stop = wlr_platform::StopToken::default();
    let producer = crate::scene_producer::SceneProducer::prepare(
        &gpu,
        FORMAT,
        crate::scene_producer::Start {
            scene: source.scene(),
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
    .expect("group producer");
    let mut core = core(vec![30]);
    core.install(FORMAT, Some(GroupProducer::Scene(Box::new(producer))), None)
        .expect("installed");
    let slot = core.slot(0);
    slot.attached = true;
    slot.active = true;
    fn paused_work(core: &mut SourceCore) -> PausedWork {
        core.producer.as_mut().expect("installed").paused_work()
    }
    // Running: the worker answers every tick of the first scene step.
    core.time_override = Some(Duration::from_millis(100));
    let deadline = Instant::now() + 10 * TICK_DEADLINE;
    loop {
        core.service(Instant::now(), None, 0)
            .expect("running service");
        if paused_work(&mut core) == PausedWork::Idle {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the worker answers its setup and first tick"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let [worker_child] = own_live_workers()[..] else {
        panic!("one live script worker: {:?}", own_live_workers());
    };
    kill_process(worker_child, Signal::STOP).expect("stop the worker child");
    // The next scene step sends a tick the stopped worker cannot answer.
    core.time_override = Some(Duration::from_millis(200));
    let now = Instant::now();
    core.service(now, None, 0).expect("running service");
    assert_eq!(
        paused_work(&mut core),
        PausedWork::Poll,
        "a tick is in flight"
    );
    let slot = core.slot(0);
    slot.attached = false;
    slot.active = false;
    core.sync_pause(now).expect("pause edge");
    assert!(core.paused() && core.service_due(now));
    core.service(now, None, 0).expect("pause edge service");
    assert!(
        core.signals.next_service().is_some(),
        "the paused source polls for the reply in flight"
    );
    kill_process(worker_child, Signal::CONT).expect("resume the worker child");
    let deadline = Instant::now() + 2 * TICK_DEADLINE;
    while core.signals.next_service().is_some() {
        let now = Instant::now();
        assert!(
            now < deadline,
            "the paused source takes the reply and sleeps"
        );
        if core.service_due(now) {
            core.service(now, None, 0).expect("paused service");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!core.service_due(Instant::now() + Duration::from_secs(10)));
}
