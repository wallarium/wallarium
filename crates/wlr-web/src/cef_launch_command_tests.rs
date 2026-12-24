//! Characterization of the complete CEF launch argv: the bubblewrap profile,
//! the owned resource-scope wrapper and the helper arguments, for the software
//! and hardware renderer profiles. Building a launch command executes nothing.
//!
//! The expected argv is fixed here. Renderer projections owned by `cef_gpu`
//! (runtime, GPU node) are taken from their own `mount` calls.
use super::*;
use crate::cef_gpu::{
    ACCELERATED_FLAGS, BrowserProfile, CPU_FLAGS, HARDWARE_FLAGS, Hardware, SoftwareRenderer,
};
use crate::{GpuSelection, Viewport};

struct Runtime(PathBuf);
impl Runtime {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "wlr-cef-launch-argv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("runtime/locales")).expect("fixture runtime");
        for name in [
            "libcef.so",
            "icudtl.dat",
            "resources.pak",
            "chrome_100_percent.pak",
            "chrome_200_percent.pak",
            "v8_context_snapshot.bin",
            "libvk_swiftshader.so",
            "vk_swiftshader_icd.json",
        ] {
            std::fs::write(root.join("runtime").join(name), name).expect("fixture file");
        }
        std::fs::write(root.join("libvulkan.so.1"), b"fixture loader").expect("loader");
        std::fs::create_dir(root.join("project")).expect("fixture project");
        Self(root)
    }
    fn runtime(&self) -> PathBuf {
        self.0.join("runtime")
    }
    fn loader(&self) -> File {
        File::open(self.0.join("libvulkan.so.1")).expect("fixture loader")
    }
    fn project(&self) -> File {
        File::open(self.0.join("project")).expect("fixture project root")
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const HELPER: &str = "/opt/wlr-test/wlr-cef-helper";

fn config(runtime: &Runtime, lifetime: CefLifetime, local_audio: bool) -> CefConfig {
    let mut tools = crate::cef_tools::CefTools::unexecuted();
    tools.sandbox.bwrap = PathBuf::from("/test/bwrap");
    tools.sandbox.timeout = PathBuf::from("/usr/test/timeout");
    tools.sandbox.sh = PathBuf::from("/usr/test/sh");
    tools.systemd_run = crate::cef_tools::ScopeTool::Resolved(PathBuf::from("/test/systemd-run"));
    tools.software = Some(std::sync::Arc::new(SoftwareRenderer::with_loader(
        runtime.loader(),
    )));
    CefConfig {
        helper: PathBuf::from(HELPER),
        runtime: runtime.runtime(),
        lifetime,
        timezone: "UTC".into(),
        local_audio,
        contained_service: false,
        contained_parent: None,
        frame_rate: 30,
        properties: None,
        hardware: None,
        gpu_frames: GpuFrameConfig::default(),
        tools,
        injected_fault: None,
    }
}

/// Program and argv with descriptor numbers and the random unit name replaced.
fn normalized(command: &Command) -> Vec<String> {
    let mut args = vec![command.get_program().to_string_lossy().into_owned()];
    args.extend(command.get_args().map(|a| a.to_string_lossy().into_owned()));
    let unit = args
        .windows(2)
        .find(|pair| pair[0] == "--unit")
        .map(|pair| pair[1].clone());
    let mut previous = String::new();
    for arg in &mut args {
        let next = if previous == "--ro-bind-fd" || previous == "--ro-bind-data" {
            "<fd>".to_owned()
        } else if Some(&*arg) == unit.as_ref() {
            "<unit>".to_owned()
        } else if let Some(prefix) = [
            "/proc/self/fd/",
            "--wlr-frame-fd=",
            "--wlr-pcm-fd=",
            sandbox::SYSTEMD_SCOPE_ARG,
            cef_gpu_frames::FD_ARG,
        ]
        .into_iter()
        .find(|prefix| arg.starts_with(prefix))
        {
            format!("{prefix}<fd>")
        } else {
            arg.clone()
        };
        previous = std::mem::replace(arg, next);
    }
    args
}

fn segment(mount: impl FnOnce(&mut Command) -> Result<Vec<File>, WebError>) -> Vec<String> {
    let mut command = Command::new("segment");
    let _files = mount(&mut command).expect("renderer projection");
    normalized(&command)[1..].to_vec()
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

struct Expected<'a> {
    timeout: Option<&'a str>,
    runtime: Vec<String>,
    gpu: Vec<String>,
    flags: &'a [&'a str],
    accelerated: bool,
    gpu_composited: bool,
    session_ms: &'a str,
    local_audio: bool,
}
impl Expected<'_> {
    fn argv(self) -> Vec<String> {
        let mut argv = Vec::new();
        // The scope starts with the limits of one view; /tmp is sized for all views.
        let (memory_max, tmp_bytes, scope_profile_arg) = if self.gpu_composited {
            ("1879048192", "8321499136", "--wlr-scope-profile=gpu")
        } else {
            ("1073741824", "4294967296", "--wlr-scope-profile=software")
        };
        {
            argv.extend(strings(&[
                "/test/systemd-run",
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--unit",
                "<unit>",
                "-p",
                &format!("MemoryMax={memory_max}"),
                "-p",
                "MemorySwapMax=0",
                "-p",
                "TasksMax=192",
                "-p",
                "OOMPolicy=stop",
                "-p",
                "TimeoutStopSec=2s",
                "-p",
                "KillMode=control-group",
                "-p",
            ]));
            argv.push(format!(
                "RuntimeMaxSec={}",
                self.timeout.unwrap_or("infinity")
            ));
            argv.extend(strings(&[
                HELPER,
                "--caps-bootstrap",
                "<unit>",
                scope_profile_arg,
                "--systemd-scope=<fd>",
            ]));
        }
        argv.extend(strings(&[
            "/test/bwrap",
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--ro-bind",
            "/usr",
            "/usr",
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--size",
            tmp_bytes,
            "--tmpfs",
            "/tmp",
            "--size",
            "16777216",
            "--tmpfs",
            "/home",
            "--dir",
            "/run",
            "--dir",
            "/etc",
        ]));
        argv.extend(self.runtime);
        argv.extend(strings(&[
            "--dir",
            "/app",
            "--ro-bind",
            HELPER,
            "/app/wlr-cef-helper",
        ]));
        for name in ["libvk_swiftshader.so", "vk_swiftshader_icd.json"] {
            argv.push("--symlink".into());
            argv.push(format!("/runtime/{name}"));
            argv.push(format!("/app/{name}"));
        }
        argv.extend(self.gpu);
        for directory in ["/etc/fonts", "/var/cache/fontconfig"] {
            if Path::new(directory).is_dir() {
                argv.extend(strings(&["--ro-bind", directory, directory]));
            }
        }
        {
            argv.extend(strings(&["--ro-bind-fd", "<fd>", "/assets"]));
        }
        if self.accelerated {
            argv.extend(strings(&[
                "--setenv",
                "WAYLAND_DISPLAY",
                "/tmp/wlr-wayland/wayland-0",
                "--setenv",
                "XDG_RUNTIME_DIR",
                "/tmp/wlr-wayland",
            ]));
        }
        argv.extend(strings(&[
            "--remount-ro",
            "/",
            "--setenv",
            "HOME",
            "/home",
            "--setenv",
            "TZ",
            "UTC",
            "--setenv",
            "PATH",
            "/usr/bin",
            "--setenv",
            "LD_LIBRARY_PATH",
            "/runtime",
            "--chdir",
            "/tmp",
        ]));
        if let Some(timeout) = self.timeout {
            argv.extend(strings(&["/usr/test/timeout", "--signal=KILL", timeout]));
        }
        argv.extend(strings(&["/usr/test/sh", "-c"]));
        argv.push(format!(
            "ulimit -c 0 && exec /app/wlr-cef-helper {} --no-first-run --no-default-browser-check --disable-background-networking --disable-component-update --disable-extensions --disable-component-extensions-with-background-pages --disable-dev-shm-usage --lang=en-US \"$@\" 3<&0 4>&1 0</dev/null 1>/dev/null",
            self.flags.join(" ")
        ));
        argv.extend(strings(&[
            "wlr-cef",
            "--wlr-width=128",
            "--wlr-height=96",
            "--wlr-scale120=120",
        ]));
        argv.push(format!("--wlr-session-ms={}", self.session_ms));
        argv.push("--wlr-fps=30".into());
        if crate::cef_metrics::enabled() {
            argv.push("--wlr-transfer-trace".into());
        }
        argv.push("--autoplay-policy=no-user-gesture-required".into());
        argv.push(
            if self.local_audio {
                "--wlr-local-audio"
            } else {
                "--mute-audio"
            }
            .into(),
        );
        {
            argv.push("--wlr-entry=index.html".into());
            argv.push("--wlr-frame-fd=<fd>".into());
        }
        if self.accelerated {
            argv.extend(strings(&[
                "--wlr-frame-path=gpu",
                "--wlr-frame-modifiers=0",
                "--wlr-gpu-frame-fd=<fd>",
            ]));
        }
        if self.local_audio {
            argv.push("--wlr-pcm-fd=<fd>".into());
        }
        argv.push("--wlr-epoch=0".into());
        argv
    }
}

fn launch(config: &CefConfig, runtime: &Runtime) -> Vec<String> {
    let accelerated = config.gpu_frames.sink(config.hardware.is_some()).is_some();
    launch_with_sockets(config, runtime, accelerated)
}

fn launch_with_sockets(config: &CefConfig, runtime: &Runtime, accelerated: bool) -> Vec<String> {
    let timeout = match config.lifetime {
        CefLifetime::Bounded(duration) => Some(duration),
        CefLifetime::Continuous => None,
    };
    let (_host, frame_writer) = crate::cef_frames::pair().expect("frame socketpair");
    let pcm_writer = config
        .local_audio
        .then(|| File::open("/dev/null").expect("PCM writer stand-in"));
    let gpu_pair = accelerated.then(|| crate::cef_frames::pair().expect("GPU frame socketpair"));
    let (_gpu_host, gpu_writer) = gpu_pair.unzip();
    let launch = CefInstance::launch_command(
        config,
        (runtime.project(), "index.html".to_owned()),
        Viewport::new(128, 96).expect("viewport").into(),
        timeout,
        0,
        LaunchWriters {
            frame: frame_writer,
            pcm: pcm_writer,
            gpu: gpu_writer,
        },
    )
    .expect("launch command");
    assert!(launch.scope.is_some());
    assert!(matches!(
        launch.owned_scope,
        sandbox::OwnedScope::Systemd(_)
    ));
    normalized(&launch.command)
}

/// The systemd scope starts with the limits of one view of `profile`, the
/// sandbox `/tmp` is sized for the most views and the bootstrap checks `profile`.
fn assert_scope_memory(argv: &[String], profile: crate::sandbox::ScopeProfile) {
    let limits = profile.limits(crate::cef_scope_limits::ViewCount::ONE);
    for property in [
        format!("MemoryMax={}", limits.memory_max),
        format!("TasksMax={}", limits.pids_max),
    ] {
        assert!(
            argv.windows(2).any(|args| args
                .iter()
                .map(String::as_str)
                .eq(["-p", property.as_str()])),
            "expected systemd property {property}: {argv:?}"
        );
    }
    let tmp_bytes = profile.tmp_bytes().to_string();
    assert!(
        argv.windows(4)
            .any(|args| args.iter().map(String::as_str).eq([
                "--size",
                tmp_bytes.as_str(),
                "--tmpfs",
                "/tmp"
            ])),
        "expected /tmp tmpfs size {tmp_bytes}: {argv:?}"
    );
    assert!(
        argv.windows(5)
            .any(|args| args.iter().map(String::as_str).eq([
                "--caps-bootstrap",
                "<unit>",
                profile.bootstrap_arg(),
                "--systemd-scope=<fd>",
                "/test/bwrap"
            ])),
        "expected bootstrap argument {}: {argv:?}",
        profile.bootstrap_arg()
    );
}

/// `/tmp` is mounted once for the largest memory limit the scope can get; the
/// scope itself starts with the limits of one view.
#[test]
fn launch_tmpfs_is_sized_for_the_view_ceiling() {
    let runtime = Runtime::new();
    let config = config(&runtime, CefLifetime::Continuous, false);
    let cpu = launch(&config, &runtime);
    let config = gpu_frames(config, Arc::new(Sink));
    let gpu = config
        .launch_frame_path(true, |sink| {
            Ok(launch_with_sockets(&config, &runtime, sink.is_some()))
        })
        .unwrap();
    for (argv, memory_max, tmp_bytes) in [
        (&cpu, "MemoryMax=1073741824", "4294967296"),
        (&gpu, "MemoryMax=1879048192", "8321499136"),
    ] {
        let after = |flag: &str| {
            argv.windows(2)
                .filter(|pair| pair[0] == flag)
                .map(|pair| pair[1].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(after("--size"), [tmp_bytes, "16777216"], "{argv:?}");
        let properties = after("-p");
        assert!(properties.contains(&memory_max), "{properties:?}");
        assert!(properties.contains(&"TasksMax=192"), "{properties:?}");
    }
}

#[test]
fn software_profile_launch_argv_is_the_fixed_sandbox_profile() {
    let runtime = Runtime::new();
    let config = config(
        &runtime,
        CefLifetime::Bounded(Duration::from_secs(20)),
        false,
    );
    let software = config.tools.software.clone().expect("software renderer");
    let projection = segment(|command| software.mount(command, &runtime.runtime()));
    assert_eq!(
        launch(&config, &runtime),
        Expected {
            timeout: Some("22s"),
            runtime: projection.clone(),
            gpu: Vec::new(),
            flags: &CPU_FLAGS,
            accelerated: false,
            gpu_composited: false,
            session_ms: "20000",
            local_audio: false,
        }
        .argv()
    );
}

#[test]
#[ignore = "host-specific: opens a /dev/dri render node and the system Vulkan ICD"]
fn hardware_profile_launch_argv_is_the_fixed_sandbox_profile() {
    let runtime = Runtime::new();
    let hardware = std::sync::Arc::new(
        Hardware::open_system(&GpuSelection::default()).expect("host hardware WebGL"),
    );
    let mut config = config(&runtime, CefLifetime::Continuous, true);
    config.hardware = Some(std::sync::Arc::clone(&hardware));
    assert_eq!(
        launch(&config, &runtime),
        Expected {
            timeout: None,
            runtime: segment(|command| hardware.mount_runtime(command, &runtime.runtime())),
            gpu: segment(|command| hardware.mount(command)),
            flags: &HARDWARE_FLAGS,
            accelerated: false,
            gpu_composited: true,
            session_ms: "0",
            local_audio: true,
        }
        .argv()
    );
}

struct Sink;
impl GpuFrameSink for Sink {
    fn copy_in(
        &self,
        _: crate::CefViewId,
        _: usize,
        _: crate::GpuFrame<'_>,
    ) -> Result<(), crate::GpuFrameError> {
        panic!("building the command must not copy a frame");
    }
    fn release_view(&self, _: crate::CefViewId) {}
    fn forget_sources(&self, _: crate::CefViewId) {}
}

/// `config` on the DMA-BUF frame path with one agreed layout.
fn gpu_frames(mut config: CefConfig, sink: Arc<dyn GpuFrameSink>) -> CefConfig {
    config.gpu_frames.modifiers = Some(cef_gpu_frames::FrameModifiers::new(vec![0]).unwrap());
    config.with_gpu_frames(sink)
}

#[test]
#[ignore = "host-specific: opens a /dev/dri render node and the system Vulkan ICD"]
fn hardware_launch_with_sink_adds_wayland_and_the_second_socket() {
    let runtime = Runtime::new();
    let hardware = Arc::new(Hardware::open_system(&GpuSelection::default()).unwrap());
    let mut config = gpu_frames(
        config(&runtime, CefLifetime::Continuous, false),
        Arc::new(Sink),
    );
    config.hardware = Some(Arc::clone(&hardware));
    assert_eq!(
        launch(&config, &runtime),
        Expected {
            timeout: None,
            runtime: segment(|command| hardware.mount_runtime(command, &runtime.runtime())),
            gpu: segment(|command| hardware.mount(command)),
            flags: BrowserProfile::GpuDmabuf(hardware.angle()).flags(),
            accelerated: true,
            gpu_composited: true,
            session_ms: "0",
            local_audio: false,
        }
        .argv()
    );
}

#[test]
fn failed_accelerated_start_retries_once_then_config_clones_start_cpu() {
    let runtime = Runtime::new();
    let mut config = gpu_frames(
        config(&runtime, CefLifetime::Continuous, false),
        Arc::new(Sink),
    );
    config.injected_fault = Some("--wlr-fail-gpu-before-launch");
    let recovered = config.clone();
    let mut paths = Vec::new();
    for config in [&config, &recovered] {
        config
            .launch_frame_path(true, |sink| {
                let accelerated = sink.is_some();
                paths.push(accelerated);
                config.check_launch_fault(accelerated)
            })
            .unwrap();
    }
    assert_eq!(paths, [true, false, false]);
    assert!(recovered.gpu_frames.sink(true).is_none());
}

#[test]
fn isolation_failure_does_not_retry_the_launch_as_cpu() {
    let runtime = Runtime::new();
    let mut config = gpu_frames(
        config(&runtime, CefLifetime::Continuous, false),
        Arc::new(Sink),
    );
    config.injected_fault = Some("--wlr-fail-before-launch");
    let mut paths = Vec::new();
    let result = config.launch_frame_path(true, |sink| {
        paths.push(sink.is_some());
        config.check_launch_fault(sink.is_some())
    });
    assert!(matches!(result, Err(WebError::IsolationUnavailable(_))));
    assert_eq!(paths, [true]);
    assert!(config.gpu_frames.sink(true).is_some());
}

#[test]
fn software_profile_ignores_a_gpu_sink_without_hardware_authority() {
    let runtime = Runtime::new();
    let config = config(&runtime, CefLifetime::Continuous, false);
    let cpu = launch(&config, &runtime);
    assert_eq!(launch(&gpu_frames(config, Arc::new(Sink)), &runtime), cpu);
}

#[test]
fn acceleration_switches_and_socket_handoff_are_applied_in_bwrap_argv() {
    // Stand in for the hardware authority in path selection. Building argv
    // with real socketpairs exercises handoff without opening a DRM node.
    let runtime = Runtime::new();
    let config = config(&runtime, CefLifetime::Continuous, false);
    let cpu = launch(&config, &runtime);
    let config = gpu_frames(config, Arc::new(Sink));
    let gpu = config
        .launch_frame_path(true, |sink| {
            Ok(launch_with_sockets(&config, &runtime, sink.is_some()))
        })
        .unwrap();
    assert_scope_memory(&cpu, crate::sandbox::ScopeProfile::SoftwareComposited);
    assert_scope_memory(&gpu, crate::sandbox::ScopeProfile::GpuComposited);
    for (args, flags) in [
        (&cpu, CPU_FLAGS.as_slice()),
        (&gpu, ACCELERATED_FLAGS.as_slice()),
    ] {
        let shell = args
            .iter()
            .find(|arg| arg.starts_with("ulimit -c 0"))
            .unwrap();
        for flag in flags {
            assert!(
                shell.split_ascii_whitespace().any(|arg| arg == *flag),
                "{flag}"
            );
        }
    }
    let gpu_shell = gpu
        .iter()
        .find(|arg| arg.starts_with("ulimit -c 0"))
        .unwrap();
    assert!(!gpu_shell.contains("--disable-gpu-compositing"));
    assert_eq!(
        gpu.iter()
            .filter(|arg| arg.starts_with("--wlr-frame-fd="))
            .count(),
        1
    );
    assert_eq!(
        gpu.iter()
            .filter(|arg| arg.starts_with(cef_gpu_frames::FD_ARG))
            .count(),
        1
    );
    assert!(gpu.iter().any(|arg| arg == cef_gpu_frames::PATH_ARG));
    assert!(
        gpu.windows(3)
            .any(|args| args.iter().map(String::as_str).eq([
                "--setenv",
                "WAYLAND_DISPLAY",
                "/tmp/wlr-wayland/wayland-0"
            ]))
    );
    assert!(
        gpu.windows(3)
            .any(|args| args.iter().map(String::as_str).eq([
                "--setenv",
                "XDG_RUNTIME_DIR",
                "/tmp/wlr-wayland"
            ]))
    );
    assert!(!cpu.iter().any(|arg| {
        arg == "WAYLAND_DISPLAY"
            || arg == "XDG_RUNTIME_DIR"
            || arg == cef_gpu_frames::PATH_ARG
            || arg.starts_with(cef_gpu_frames::FD_ARG)
    }));
}

#[test]
fn gpu_fault_status_requires_an_approved_final_to_select_cpu() {
    let runtime = Runtime::new();
    for (ready, fault) in [
        (false, cef_gpu_frames::CopyFault::Startup),
        (true, cef_gpu_frames::CopyFault::Timeout),
        (true, cef_gpu_frames::CopyFault::SoftwareFrame),
    ] {
        // A clean ChildExit/86 Final authorizes recovery. No Final, a denied
        // first cause, or exhausted resources must leave the owner terminal.
        for (final_cause, exhausted, recover) in [
            (None, false, false),
            (Some(7), false, true),
            (Some(1), false, false),
            (Some(7), true, false),
        ] {
            let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
            owner.instance.first_paint = ready.then(Instant::now);
            owner.instance.caps_verified = true;
            resource_counters(&mut owner, exhausted);
            record_child_exit(&mut owner, "1");
            owner.instance.disconnected_since = None;
            let pid = owner.instance.child.as_ref().unwrap().id();
            owner.instance.supervisor.bind(pid);
            let mut writer = status_pipe(&mut owner);
            writer
                .write_all(
                    &Header {
                        kind: crate::cef_ipc::Kind::GpuFault,
                        generation: 0,
                        sequence: fault.encode().unwrap(),
                        nanos: 0,
                        width: 0,
                        height: 0,
                        payload: 0,
                    }
                    .encode(),
                )
                .unwrap();
            assert!(matches!(
                owner
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .unwrap(),
                CefPoll::Pending
            ));
            assert_eq!(owner.recovery_reason(), None);

            if let Some(cause) = final_cause {
                let sequence = 2
                    | (2 << 4)
                    | (cause << 6)
                    | (1 << 10)
                    | (u64::from(cef_gpu_frames::FAILURE_EXIT_CODE) << 12)
                    | (1 << 20)
                    | (1 << 34)
                    | (1 << 48);
                writer
                    .write_all(
                        &Header {
                            kind: crate::cef_ipc::Kind::Supervisor,
                            generation: u64::from(pid),
                            sequence,
                            nanos: if cause == 7 {
                                0
                            } else {
                                crate::audio::monotonic_nanos()
                            },
                            width: 0,
                            height: 0,
                            payload: 0,
                        }
                        .encode(),
                    )
                    .unwrap();
            } else {
                owner.instance.disconnected_since = Some(Instant::now() - Duration::from_secs(1));
            }
            let error = owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap_err();
            if exhausted {
                assert!(matches!(error, WebError::MemoryExhausted));
            } else {
                assert_eq!(
                    cef_gpu_frames::failure_reason(&error),
                    Some(fault.to_string().as_str())
                );
            }
            assert_eq!(
                owner.recovery_reason(),
                recover.then_some(CefRecoveryReason::TransportDisconnected)
            );
            assert_eq!(owner.gpu_frames_active(), !recover);
            assert_eq!(config.gpu_frames.sink(true).is_none(), recover);
            if exhausted {
                assert!(matches!(owner.stop(), Err(WebError::MemoryExhausted)));
            } else {
                owner.stop().unwrap();
            }
        }
    }
}

fn gpu_owner(
    runtime: &Runtime,
    sink: Arc<impl GpuFrameSink + 'static>,
) -> (CefInstance, CefConfig, File, File) {
    let config = gpu_frames(config(runtime, CefLifetime::Continuous, false), sink);
    let mut owner = CefInstance::inert();
    owner.instance.terminal = None;
    owner.instance.cleanup_failure = None;
    owner.instance.rooted = Some(Rooted {
        recipe: LaunchRecipe {
            instance: owner.instance.id,
            config: config.clone(),
            root: Arc::new(runtime.project()),
            entry: "index.html".into(),
            pointer_ordinal: 0,
        },
        scope: None,
    });
    let slots = Arc::new(Mutex::new(cef_gpu_frames::ViewSlotTables::launched(
        1,
        [1, 1],
    )));
    let (host, frame_peer) = crate::cef_frames::pair().unwrap();
    owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(host));
    let mut receiver = crate::cef_frames::FrameReceiver::with_identity(
        0,
        owner.instance.id,
        owner.views.open[0].id,
        1,
    );
    receiver.allow_gpu(Arc::clone(&slots));
    owner.views.open[0].frames = Some(receiver);
    let (host, copy_peer) = crate::cef_frames::pair().unwrap();
    owner.instance.gpu_worker =
        Some(CopyWorker::start(host, config.gpu_frames.sink(true).unwrap(), slots).unwrap());
    (owner, config, copy_peer, frame_peer)
}

fn status_pipe(owner: &mut CefInstance) -> File {
    let (reader, writer) = std::io::pipe().unwrap();
    let reader = File::from(OwnedFd::from(reader));
    rustix::fs::fcntl_setfl(&reader, OFlags::NONBLOCK).unwrap();
    owner.instance.output = reader;
    File::from(OwnedFd::from(writer))
}

fn status_heartbeat() -> Header {
    Header {
        kind: crate::cef_ipc::Kind::Heartbeat,
        generation: 1,
        sequence: 0,
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

fn child_exit_final(pid: u32, code: u64, pids_bits: u64) -> Header {
    Header {
        kind: crate::cef_ipc::Kind::Supervisor,
        generation: u64::from(pid),
        sequence: 2
            | (2 << 4)
            | (7 << 6) // ChildExit
            | (1 << 10)
            | (code << 12)
            | (1 << 20)
            | (1 << 34)
            | (pids_bits << 48),
        nanos: 0,
        width: 0,
        height: 0,
        payload: 0,
    }
}

fn record_child_exit(owner: &mut CefInstance, code: &str) {
    let mut child = Command::new("/usr/bin/sh")
        .args(["-c", "exit \"$1\"", "sh", code])
        .env_clear()
        .spawn()
        .unwrap();
    assert_eq!(child.wait().unwrap().code().unwrap().to_string(), code);
    owner.instance.child = Some(child);
    owner.instance.disconnected_since = Some(Instant::now() - Duration::from_secs(1));
}

fn resource_counter(bytes: &[u8]) -> File {
    let mut file = File::from(
        rustix::fs::memfd_create(c"test-cef-counts", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
    );
    file.write_all(bytes).unwrap();
    file
}

fn resource_counters(owner: &mut CefInstance, exhausted: bool) {
    owner.instance.oom_events = Some(resource_counter(if exhausted {
        b"oom 1\noom_kill 1\n"
    } else {
        b"oom 0\noom_kill 0\n"
    }));
    owner.instance.pids_events = Some(resource_counter(b"max 0\n"));
}

fn start_cat_peer(owner: &mut CefInstance) {
    let mut child = Command::new("/usr/bin/cat")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let input = child.stdin.take().unwrap();
    rustix::fs::fcntl_setfl(&input, OFlags::NONBLOCK).unwrap();
    owner.instance.input = Some(File::from(OwnedFd::from(input)));
    owner.instance.child = Some(child);
}

fn expire_first_paint_with_clean_status_and_pcm(owner: &mut CefInstance) -> (File, File) {
    start_cat_peer(owner);
    owner.instance.first_paint = None;
    owner.instance.startup_deadline_ns = crate::audio::monotonic_nanos().saturating_sub(1);
    resource_counters(owner, false);
    let mut status = status_pipe(owner);
    status.write_all(&status_heartbeat().encode()).unwrap();
    let (pcm, pcm_peer) = pcm_pipe().unwrap();
    rustix::fs::fcntl_setfl(&pcm, OFlags::NONBLOCK).unwrap();
    owner.instance.pcm_output = Some(pcm);
    (status, pcm_peer)
}

#[test]
fn uninitialized_first_paint_budget_is_thirty_seconds_on_cpu_and_gpu() {
    let runtime = Runtime::new();
    for accelerated in [false, true] {
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        if !accelerated {
            owner.instance.gpu_worker.take();
        }
        owner.instance.first_paint = None;
        owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
        resource_counters(&mut owner, false);
        let _status = status_pipe(&mut owner);
        for seconds in 10..30 {
            let elapsed = Duration::from_secs(seconds);
            let now = owner.instance.started + elapsed;
            owner
                .instance
                .health_with_clock(&mut owner.views, || (now, elapsed.as_nanos() as u64))
                .unwrap();
        }
        let elapsed = Duration::from_secs(30);
        let deadline = owner.instance.started + elapsed;
        let error = owner
            .instance
            .health_with_clock(&mut owner.views, || (deadline, elapsed.as_nanos() as u64))
            .unwrap_err();
        assert!(!owner.instance.initialized());
        assert!(matches!(&error, WebError::Browser(message)
            if message.contains("CEF authored first paint timeout")));
        assert_eq!(
            owner.recovery_reason(),
            accelerated.then_some(CefRecoveryReason::AcceleratedStartupTimeout)
        );
        owner
            .instance
            .note_frame_path_failure(&mut owner.views, &error);
        assert!(!owner.gpu_frames_active());
        assert_eq!(config.gpu_frames.sink(true).is_none(), accelerated);
        if accelerated {
            let mut launches = Vec::new();
            owner
                .instance
                .recipe_mut()
                .unwrap()
                .config
                .launch_frame_path(true, |sink| {
                    launches.push(sink.is_some());
                    Ok(())
                })
                .unwrap();
            assert_eq!(launches, [false], "the recovery recipe tries CPU once");
        }
        owner.stop().unwrap();
    }
}

#[test]
fn accelerated_first_paint_timeout_requires_clean_attested_ipc_and_resource_counters() {
    let runtime = Runtime::new();
    for (fresh, exhausted, partial_status, recover) in [
        (true, Some(false), false, true),
        (false, Some(false), false, true),
        (true, Some(true), false, false),
        (true, None, false, false),
        (true, Some(false), true, false),
    ] {
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        owner.instance.first_paint = None;
        owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
        if let Some(exhausted) = exhausted {
            resource_counters(&mut owner, exhausted);
        }
        let mut writer = status_pipe(&mut owner);
        writer.write_all(&status_heartbeat().encode()).unwrap();
        if !fresh {
            let early = owner.instance.started + Duration::from_secs(1);
            owner
                .instance
                .health_with_clock(&mut owner.views, || (early, 1_000_000_000))
                .unwrap();
        }
        if partial_status {
            writer.write_all(&[0]).unwrap();
        }

        let now = owner.instance.started + CEF_FIRST_PAINT_BUDGET;
        let kernel = owner.instance.startup_deadline_ns;
        let error = owner
            .instance
            .health_with_clock(&mut owner.views, || (now, kernel))
            .unwrap_err();
        assert!(owner.instance.initialized());
        owner
            .instance
            .note_frame_path_failure(&mut owner.views, &error);
        owner.instance.mark_terminal(&mut owner.views);
        assert!(
            error
                .to_string()
                .contains("CEF authored first paint timeout")
        );
        assert_eq!(
            owner.recovery_reason(),
            recover.then_some(CefRecoveryReason::AcceleratedStartupTimeout)
        );
        assert_eq!(config.gpu_frames.sink(true).is_none(), recover);
        assert_eq!(owner.gpu_frames_active(), !recover);
        owner.stop().unwrap();
    }
}

#[test]
fn malformed_frame_at_the_accelerated_startup_deadline_cannot_select_cpu() {
    let runtime = Runtime::new();
    for malformed in [false, true] {
        let (mut owner, config, _copy_peer, mut frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        let (_status, _pcm_peer) = expire_first_paint_with_clean_status_and_pcm(&mut owner);
        if malformed {
            frame_peer.write_all(&[0]).unwrap();
        }

        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        if malformed {
            assert!(matches!(
                error,
                WebError::Limit("truncated immutable frame/ancillary packet")
            ));
        } else {
            assert!(
                cef_gpu_frames::failure_reason(&error)
                    .is_some_and(|reason| reason.contains("CEF authored first paint timeout"))
            );
        }
        assert_eq!(
            owner.recovery_reason(),
            (!malformed).then_some(CefRecoveryReason::AcceleratedStartupTimeout)
        );
        assert_eq!(owner.gpu_frames_active(), malformed);
        assert_eq!(
            config
                .launch_frame_path(true, |sink| Ok(sink.is_some()))
                .unwrap(),
            malformed
        );
        owner.stop().unwrap();
    }
}

#[test]
fn old_generation_backlog_cannot_keep_accelerated_startup_alive() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    let (_status, _pcm_peer) = expire_first_paint_with_clean_status_and_pcm(&mut owner);
    let old_generation = owner.view(crate::CefViewId::FIRST).unwrap().generation();
    let viewport = owner.views.open[0].viewport;
    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .resize_viewport(viewport)
        .unwrap();
    let mut sender = crate::cef_frames::OneViewSender::new(frame_peer, owner.epoch());
    let until = Instant::now() + Duration::from_secs(1);
    let error = loop {
        assert!(
            Instant::now() < until,
            "old-generation backlog kept startup alive"
        );
        queue_startup_paints(&mut sender, old_generation, until);
        match owner.poll_audio() {
            Ok(pcm) => assert!(pcm.is_none()),
            Err(error) => break error,
        }
        std::thread::sleep(Duration::from_millis(1));
    };

    assert_accelerated_first_paint_timeout(&owner, &config, &error);
    owner.stop().unwrap();
}

#[test]
fn paints_below_the_activity_floor_cannot_keep_accelerated_startup_alive() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    let (_status, _pcm_peer) = expire_first_paint_with_clean_status_and_pcm(&mut owner);
    owner.views.open[0].activity.paint_floor = u64::MAX;
    let generation = owner.view(crate::CefViewId::FIRST).unwrap().generation();
    let mut sender = crate::cef_frames::OneViewSender::new(frame_peer, owner.epoch());
    let until = Instant::now() + Duration::from_secs(1);
    let error = loop {
        assert!(
            Instant::now() < until,
            "discarded paints kept startup alive"
        );
        queue_startup_paints(&mut sender, generation, until);
        match owner.poll_audio() {
            Ok(pcm) => assert!(pcm.is_none()),
            Err(error) => break error,
        }
        match owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
        {
            Ok(CefPoll::Pending) => {}
            Ok(poll) => panic!("unexpected frame poll result: {poll:?}"),
            Err(error) => break error,
        }
        std::thread::sleep(Duration::from_millis(1));
    };

    assert_accelerated_first_paint_timeout(&owner, &config, &error);
    owner.stop().unwrap();
}

fn queue_startup_paints(
    sender: &mut crate::cef_frames::OneViewSender,
    generation: u64,
    until: Instant,
) {
    sender.tick().unwrap();
    while sender.has_credit() {
        let sequence = sender.published_sequence().unwrap_or(0) + 1;
        // Each paint follows its own document barrier, filling the receiver's two-packet poll.
        sender
            .begin_view_damage(
                Header {
                    kind: crate::cef_ipc::Kind::Frame,
                    generation,
                    sequence,
                    nanos: 0,
                    width: 1,
                    height: 1,
                    payload: 4,
                },
                crate::cef_frames::Pixels::Cpu(vec![0, 0, 0, 255]),
                crate::cef_damage::Damage::Full,
                sequence,
                0,
                crate::cef_frames::PublicationFlags {
                    document_ready: false,
                    activation: 0,
                },
            )
            .unwrap();
        while sender.published_sequence() != Some(sequence) {
            assert!(Instant::now() < until, "paint {sequence} was not sent");
            sender.tick().unwrap();
        }
    }
}

fn assert_accelerated_first_paint_timeout(
    owner: &CefInstance,
    config: &CefConfig,
    error: &WebError,
) {
    assert!(owner.instance.first_paint.is_none());
    assert!(
        cef_gpu_frames::failure_reason(error)
            .is_some_and(|reason| reason.contains("CEF authored first paint timeout"))
    );
    assert_eq!(
        owner.recovery_reason(),
        Some(CefRecoveryReason::AcceleratedStartupTimeout)
    );
    assert!(!owner.gpu_frames_active());
    assert!(
        !config
            .launch_frame_path(true, |sink| Ok(sink.is_some()))
            .unwrap()
    );
}

#[test]
fn first_frame_queued_at_the_accelerated_deadline_survives_audio_polling() {
    let runtime = Runtime::new();
    let (mut owner, _config, _copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    let (_status, _pcm_peer) = expire_first_paint_with_clean_status_and_pcm(&mut owner);
    // The receiver's bounded copy work requires more than one poll for this paint.
    let viewport = CefViewport::new([1024, 1024], 120).unwrap();
    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .resize_viewport(viewport)
        .unwrap();
    let [width, height] = viewport.physical_size();
    let size = cef_ipc::frame_bytes(width, height).unwrap();
    let generation = owner.view(crate::CefViewId::FIRST).unwrap().generation();
    let mut sender = crate::cef_frames::OneViewSender::new(frame_peer, owner.epoch());
    sender
        .begin(
            Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation,
                sequence: 1,
                nanos: 0,
                width,
                height,
                payload: size as u32,
            },
            vec![0x7f; size],
        )
        .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while sender.published_sequence() != Some(1) {
        assert!(Instant::now() < until, "first paint was not queued");
        sender.tick().unwrap();
    }
    owner.instance.startup_deadline_ns = crate::audio::monotonic_nanos();
    let until = Instant::now() + Duration::from_secs(2);
    while owner.instance.first_paint.is_none() {
        assert!(Instant::now() < until, "first paint was not recorded");
        assert!(owner.poll_audio().unwrap().is_none());
    }

    assert!(owner.needs_frame_service());
    let CefPoll::Frame(frame) = owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .poll_frame()
        .unwrap()
    else {
        panic!("first paint was not delivered after audio polling");
    };
    assert_eq!(frame.sequence, 1);
    assert_eq!(frame.generation, generation);
    assert_eq!(frame.pixels.len(), size);
    assert!(frame.pixels.iter().all(|&byte| byte == 0x7f));
    assert_eq!(owner.recovery_reason(), None);
    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .recycle_paint(frame)
        .unwrap();
    assert!(matches!(
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap(),
        CefPoll::Pending
    ));
    owner.stop().unwrap();
}

#[test]
fn recreate_stops_when_retirement_records_a_late_task_limit() {
    let runtime = Runtime::new();
    let (mut owner, _config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    start_cat_peer(&mut owner);
    let _status = status_pipe(&mut owner);
    resource_counters(&mut owner, false);
    owner.instance.startup_deadline_ns = u64::MAX;
    owner.instance.first_paint =
        Some(Instant::now() - UI_HEARTBEAT_BUDGET - Duration::from_millis(1));
    let error = owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .poll_frame()
        .unwrap_err();
    assert!(error.to_string().contains("CEF UI heartbeat timeout"));
    assert_eq!(
        owner.recovery_reason(),
        Some(CefRecoveryReason::HeartbeatTimeout)
    );
    let updated = b"max 1\n";
    assert_eq!(
        rustix::io::pwrite(owner.instance.pids_events.as_ref().unwrap(), updated, 0).unwrap(),
        updated.len()
    );

    let mut owner = Some(owner);
    let mut recovery = CefRecovery::recreate(&mut owner).unwrap();
    assert!(owner.is_none());
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match recovery.poll().unwrap() {
            CefRecoveryPoll::Pending => {
                assert!(Instant::now() < until, "retirement did not finish");
                std::thread::sleep(Duration::from_millis(1));
            }
            CefRecoveryPoll::Stopped => break,
            other => panic!("unexpected {other:?}; {:?}", recovery.failure()),
        }
    }
    assert_eq!(recovery.failure(), Some("browser task limit reached"));
    assert!(recovery.take_retired_diagnostics().is_some());
    assert!(recovery.result.as_ref().unwrap().work.owner.is_none());
    assert!(matches!(
        recovery.retry(),
        Err(WebError::Limit("CEF recovery is not retryable"))
    ));
}

#[test]
fn first_paint_received_while_paused_keeps_the_session_past_startup_deadline() {
    use crate::{CefBrowserActivity, CefBrowserActivityStatus};

    let runtime = Runtime::new();
    for accelerated in [false, true] {
        let (mut owner, frame_peer, _copy_peer) = if accelerated {
            let (owner, _config, copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
            (owner, frame_peer, Some(copy_peer))
        } else {
            let mut owner = CefInstance::inert();
            owner.instance.terminal = None;
            owner.instance.cleanup_failure = None;
            let (host, frame_peer) = crate::cef_frames::pair().unwrap();
            owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(host));
            owner.views.open[0].frames = Some(crate::cef_frames::FrameReceiver::with_identity(
                owner.epoch(),
                owner.instance.id,
                owner.views.open[0].id,
                owner.views.open[0].generation,
            ));
            (owner, frame_peer, None)
        };
        let epoch = owner.epoch();
        owner.instance.first_paint = None;
        owner.instance.startup_deadline_ns = u64::MAX;
        owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
        resource_counters(&mut owner, false);
        let mut status = status_pipe(&mut owner);
        let (reader, keepalive) = std::io::pipe().unwrap();
        owner.instance.child = Some(
            Command::new("/usr/bin/cat")
                .stdin(Stdio::from(reader))
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut sender = crate::cef_frames::OneViewSender::new(frame_peer, epoch);
        let mut send_cpu_paint = |sequence| {
            let paint = Header {
                kind: crate::cef_ipc::Kind::Frame,
                generation: 1,
                sequence,
                nanos: 0,
                width: 1,
                height: 1,
                payload: 4,
            };
            sender.begin(paint, vec![0, 0, 0, 255]).unwrap();
            send_paint(&mut sender, sequence);
        };

        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .request_browser_activity(CefBrowserActivity::Paused)
            .unwrap();
        send_cpu_paint(2);
        status.write_all(&activity_ack(1, true)).unwrap();
        status.write_all(&status_heartbeat().encode()).unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        loop {
            assert!(matches!(
                owner
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .unwrap(),
                CefPoll::Pending
            ));
            if owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap()
                == CefBrowserActivityStatus::Paused
                && !owner
                    .view(crate::CefViewId::FIRST)
                    .unwrap()
                    .paint_update_waiting()
            {
                break;
            }
            assert!(
                Instant::now() < until,
                "pause and first paint did not drain"
            );
            std::thread::yield_now();
        }

        assert!(owner.instance.first_paint.is_some());
        owner.instance.startup_deadline_ns =
            crate::audio::monotonic_nanos().saturating_sub(31_000_000_000);
        status.write_all(&status_heartbeat().encode()).unwrap();
        assert!(matches!(
            owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .expect("paused session past startup deadline"),
            CefPoll::Pending
        ));
        assert_eq!(owner.recovery_reason(), None);
        assert_eq!(owner.epoch(), epoch);
        assert_eq!(owner.gpu_frames_active(), accelerated);
        assert_eq!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            CefBrowserActivityStatus::Paused
        );

        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .request_browser_activity(CefBrowserActivity::Active)
            .unwrap();
        status.write_all(&activity_ack(2, false)).unwrap();
        send_cpu_paint(3);
        status.write_all(&status_heartbeat().encode()).unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        let frame = loop {
            match owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap()
            {
                CefPoll::Frame(frame) => break frame,
                CefPoll::Pending => {}
                CefPoll::Stopped => panic!("session stopped on resume"),
            }
            assert!(Instant::now() < until, "resumed paint was not delivered");
            std::thread::yield_now();
        };
        assert_eq!(frame.sequence, 3);
        assert_eq!(owner.epoch(), epoch);
        assert_eq!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            CefBrowserActivityStatus::Active
        );
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
        drop(keepalive);
        owner.stop().unwrap();
    }
}

fn send_paint(sender: &mut crate::cef_frames::OneViewSender, sequence: u64) {
    let until = Instant::now() + Duration::from_secs(1);
    while sender.published_sequence() != Some(sequence) {
        assert!(Instant::now() < until, "paint {sequence} was not sent");
        sender.tick().unwrap();
    }
}

fn activity_ack(serial: u64, paused: bool) -> [u8; HEADER_BYTES] {
    Header {
        kind: crate::cef_ipc::Kind::Activity(crate::CefViewId::FIRST),
        generation: 0,
        sequence: serial,
        nanos: 1, // paint floor
        width: 0,
        height: u32::from(paused),
        payload: 0,
    }
    .encode()
}

#[test]
fn first_gpu_paint_while_pausing_prevents_startup_timeout_and_cpu_fallback() {
    use crate::cef_frames::{GpuPaint, OneViewSender, Pixels};
    use crate::{CefBrowserActivity, CefBrowserActivityStatus};

    let runtime = Runtime::new();
    for receive_in_grace in [false, true] {
        let sink = Arc::new(ViewSink::default());
        let (mut owner, config, copy_peer, frame_peer) = gpu_owner(&runtime, sink.clone());
        start_cat_peer(&mut owner);
        resource_counters(&mut owner, false);
        let mut status = status_pipe(&mut owner);
        owner.instance.first_paint = None;
        let deadline = crate::audio::monotonic_nanos() + CEF_FIRST_PAINT_BUDGET.as_nanos() as u64;
        owner.instance.startup_deadline_ns = deadline;
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .request_browser_activity(CefBrowserActivity::Paused)
            .unwrap();
        assert_eq!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            CefBrowserActivityStatus::Pausing
        );

        let request = gpu_copy_request();
        let source = File::open("/dev/null").unwrap();
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, request, source.as_fd()),
            Ok(cef_gpu_frames::CopyOutcome::Copied)
        );
        let mut sender = OneViewSender::new(frame_peer, owner.epoch());
        sender
            .begin_view_damage(
                Header {
                    kind: crate::cef_ipc::Kind::Frame,
                    generation: request.generation,
                    sequence: request.sequence,
                    nanos: 0,
                    width: 1,
                    height: 1,
                    payload: 0,
                },
                Pixels::Gpu(GpuPaint {
                    slot: request.slot,
                    copy_sequence: request.sequence,
                }),
                crate::cef_damage::Damage::Full,
                1,
                0,
                crate::cef_frames::PublicationFlags {
                    document_ready: true,
                    activation: 0,
                },
            )
            .unwrap();
        send_paint(&mut sender, request.sequence);

        if receive_in_grace {
            health_with_heartbeat(&mut owner, &mut status, deadline - 1).unwrap();
            assert!(owner.instance.first_paint.is_none());
            health_with_heartbeat(&mut owner, &mut status, deadline).unwrap();
            assert!(owner.views.open[0].pending_paint.is_none());
        } else {
            status.write_all(&status_heartbeat().encode()).unwrap();
            assert!(matches!(
                owner
                    .view_mut(crate::CefViewId::FIRST)
                    .unwrap()
                    .poll_frame()
                    .unwrap(),
                CefPoll::Pending
            ));
        }
        assert!(owner.instance.first_paint.is_some());
        sender.tick().unwrap();
        assert!(matches!(sender.take_recycled(), Some(Pixels::Gpu(_))));

        // Advance the startup clock while the activity acknowledgement is pending.
        let after_grace = deadline + ACCELERATED_FIRST_PAINT_GRACE_NS + 1;
        health_with_heartbeat(&mut owner, &mut status, after_grace).unwrap();
        assert_eq!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            CefBrowserActivityStatus::Pausing
        );
        assert_eq!(owner.recovery_reason(), None);
        assert!(!owner.cpu_frames_on_next_launch());
        assert!(config.gpu_frames.sink(true).is_some());

        assert!(sink.forgotten.lock().unwrap().is_empty(), "not paused yet");
        status.write_all(&activity_ack(1, true)).unwrap();
        health_with_heartbeat(&mut owner, &mut status, after_grace).unwrap();
        assert_eq!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .browser_activity()
                .unwrap(),
            CefBrowserActivityStatus::Paused
        );
        assert_eq!(
            *sink.forgotten.lock().unwrap(),
            [crate::CefViewId::FIRST],
            "a confirmed pause frees the view's imports"
        );
        owner.stop().unwrap();
    }
}

/// A non-accelerated owner with a pause requested before the first Ready.
fn pausing_cpu_owner(
    first_paint: Option<Instant>,
    startup_deadline_ns: u64,
) -> (CefInstance, File, File) {
    use crate::{CefBrowserActivity, CefBrowserActivityStatus};

    let mut owner = CefInstance::inert();
    owner.instance.terminal = None;
    owner.instance.cleanup_failure = None;
    let (host, frame_peer) = crate::cef_frames::pair().unwrap();
    owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(host));
    owner.views.open[0].frames = Some(crate::cef_frames::FrameReceiver::with_identity(
        owner.epoch(),
        owner.instance.id,
        owner.views.open[0].id,
        owner.views.open[0].generation,
    ));
    owner.instance.first_paint = first_paint;
    owner.instance.startup_deadline_ns = startup_deadline_ns;
    resource_counters(&mut owner, false);
    let status = status_pipe(&mut owner);
    let (reader, writer) = std::io::pipe().unwrap();
    owner.instance.input = Some(File::from(OwnedFd::from(writer)));
    owner.instance.child = Some(
        Command::new("/usr/bin/cat")
            .stdin(Stdio::from(reader))
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );

    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(CefBrowserActivity::Paused)
        .unwrap();
    assert_eq!(
        owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap(),
        CefBrowserActivityStatus::Pausing
    );
    assert_eq!(owner.views.open[0].activity_clock_from, None);
    (owner, status, frame_peer)
}

#[test]
fn first_ready_frame_starts_the_activity_ack_clock() {
    use crate::cef_frames::{OneViewSender, Pixels};

    // poll_frame uses the real clock; keep the startup budget far away.
    let deadline = crate::audio::monotonic_nanos() + 30_000_000_000;
    let (mut owner, mut status, frame_peer) = pausing_cpu_owner(None, deadline);
    let mut sender = OneViewSender::new(frame_peer, owner.epoch());
    let ready = Header {
        kind: crate::cef_ipc::Kind::Frame,
        generation: owner.views.open[0].generation,
        sequence: 1,
        nanos: 0,
        width: 1,
        height: 1,
        payload: 4,
    };
    sender
        .begin_view_damage(
            ready,
            Pixels::Cpu(vec![0, 0, 0, 255]),
            crate::cef_damage::Damage::Full,
            1,
            0,
            crate::cef_frames::PublicationFlags {
                document_ready: true,
                activation: 0,
            },
        )
        .unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while sender.published_sequence() != Some(1) {
        assert!(Instant::now() < until, "Ready frame was not sent");
        sender.tick().unwrap();
    }
    while owner.views.open[0].activity_clock_from.is_none() {
        assert!(Instant::now() < until, "Ready frame was not received");
        status.write_all(&status_heartbeat().encode()).unwrap();
        // While pausing, the paint proves progress but is not presented.
        assert!(matches!(
            owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        std::thread::yield_now();
    }
    assert!(matches!(
        owner.views.open[0]
            .frames
            .as_ref()
            .unwrap()
            .document_state(),
        crate::CefDocumentState::Ready { .. }
    ));
    assert!(owner.instance.first_paint.is_some());
    let anchor = owner.views.open[0].activity_clock_from.unwrap();
    owner
        .instance
        .service_activity(
            owner.views.first_mut(),
            anchor + crate::cef_activity::ACK_BUDGET - Duration::from_nanos(1),
        )
        .unwrap();
    assert!(matches!(
        owner.instance.service_activity(
            owner.views.first_mut(),
            anchor + crate::cef_activity::ACK_BUDGET
        ),
        Err(WebError::Limit(
            "browser activity applied acknowledgement timeout"
        ))
    ));
    owner.stop().unwrap();
}

#[test]
fn startup_budget_end_starts_the_activity_ack_clock_without_ready() {
    use crate::CefBrowserActivityStatus;

    let deadline = 31_000_000_000;
    // A paint was seen while the document is still Pending; Ready never arrives.
    let (mut owner, mut status, _frame_peer) = pausing_cpu_owner(Some(Instant::now()), deadline);
    health_with_heartbeat(&mut owner, &mut status, deadline - 1).unwrap();
    assert_eq!(
        owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap(),
        CefBrowserActivityStatus::Pausing
    );
    assert_eq!(owner.views.open[0].activity_clock_from, None);
    owner
        .instance
        .service_activity(
            owner.views.first_mut(),
            Instant::now() + crate::cef_activity::ACK_BUDGET * 2,
        )
        .expect("startup readiness bounds the pause before its budget ends");

    health_with_heartbeat(&mut owner, &mut status, deadline).unwrap();
    let anchor = owner.views.open[0]
        .activity_clock_from
        .expect("the end of the startup budget starts the activity clock");
    owner
        .instance
        .service_activity(
            owner.views.first_mut(),
            anchor + crate::cef_activity::ACK_BUDGET - Duration::from_nanos(1),
        )
        .unwrap();
    assert!(matches!(
        owner.instance.service_activity(
            owner.views.first_mut(),
            anchor + crate::cef_activity::ACK_BUDGET
        ),
        Err(WebError::Limit(
            "browser activity applied acknowledgement timeout"
        ))
    ));
    assert_eq!(
        owner.recovery_reason(),
        Some(crate::CefRecoveryReason::HeartbeatTimeout),
        "a helper without a verdict is replaced, and the wallpaper stays"
    );
    owner.stop().unwrap();
}

fn health_with_heartbeat(
    owner: &mut CefInstance,
    status: &mut File,
    kernel_ns: u64,
) -> Result<(), WebError> {
    status.write_all(&status_heartbeat().encode()).unwrap();
    owner
        .instance
        .health_with_clock(&mut owner.views, || (Instant::now(), kernel_ns))
}

fn resumed_startup_owner(
    runtime: &Runtime,
    accelerated: bool,
    kernel_start: u64,
) -> (CefInstance, File, File, Option<File>) {
    use crate::{CefBrowserActivity, CefBrowserActivityStatus};

    let (mut owner, frame_peer, copy_peer) = if accelerated {
        let (owner, _config, copy_peer, frame_peer) = gpu_owner(runtime, Arc::new(Sink));
        (owner, frame_peer, Some(copy_peer))
    } else {
        let mut owner = CefInstance::inert();
        owner.instance.terminal = None;
        owner.instance.cleanup_failure = None;
        let (host, frame_peer) = crate::cef_frames::pair().unwrap();
        owner.instance.frames = Some(crate::cef_frames::FrameChannel::new(host));
        owner.views.open[0].frames = Some(crate::cef_frames::FrameReceiver::with_identity(
            owner.epoch(),
            owner.instance.id,
            owner.views.open[0].id,
            owner.views.open[0].generation,
        ));
        (owner, frame_peer, None)
    };
    owner.instance.first_paint = None;
    owner.instance.startup_deadline_ns = kernel_start + 30_000_000_000;
    resource_counters(&mut owner, false);
    let mut status = status_pipe(&mut owner);
    let (reader, writer) = std::io::pipe().unwrap();
    owner.instance.input = Some(File::from(OwnedFd::from(writer)));
    owner.instance.child = Some(
        Command::new("/usr/bin/cat")
            .stdin(Stdio::from(reader))
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let activity_ack = |serial, paused: bool| {
        Header {
            kind: crate::cef_ipc::Kind::Activity(crate::CefViewId::FIRST),
            generation: serial,
            sequence: serial,
            nanos: 0, // No paints have been sent.
            width: 0,
            height: u32::from(paused),
            payload: 0,
        }
        .encode()
    };

    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(CefBrowserActivity::Paused)
        .unwrap();
    health_with_heartbeat(&mut owner, &mut status, kernel_start).unwrap();
    assert_eq!(
        owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap(),
        CefBrowserActivityStatus::Pausing
    );
    status.write_all(&activity_ack(1, true)).unwrap();
    health_with_heartbeat(&mut owner, &mut status, kernel_start + 1_000_000_000).unwrap();
    assert_eq!(
        owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap(),
        CefBrowserActivityStatus::Paused
    );

    let resumed_at = kernel_start + 40_000_000_000;
    health_with_heartbeat(&mut owner, &mut status, resumed_at)
        .expect("confirmed pause keeps the session alive beyond the original deadline");
    assert_eq!(owner.recovery_reason(), None);
    assert!(owner.instance.first_paint.is_none());

    owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .request_browser_activity(CefBrowserActivity::Active)
        .unwrap();
    status.write_all(&activity_ack(2, false)).unwrap();
    health_with_heartbeat(&mut owner, &mut status, resumed_at).unwrap();
    assert_eq!(
        owner
            .view(crate::CefViewId::FIRST)
            .unwrap()
            .browser_activity()
            .unwrap(),
        CefBrowserActivityStatus::Active
    );
    (owner, status, frame_peer, copy_peer)
}

#[test]
fn first_paint_can_arrive_after_a_pause_beyond_the_startup_deadline() {
    let runtime = Runtime::new();
    for accelerated in [false, true] {
        // poll_frame uses the real clock. Base the synthetic offsets on that same clock.
        let kernel_start = crate::audio::monotonic_nanos();
        let (mut owner, mut status, frame_peer, _copy_peer) =
            resumed_startup_owner(&runtime, accelerated, kernel_start);
        let mut sender = crate::cef_frames::OneViewSender::new(frame_peer, owner.epoch());
        let paint = Header {
            kind: crate::cef_ipc::Kind::Frame,
            generation: owner.views.open[0].generation,
            sequence: 1,
            nanos: 0,
            width: 1,
            height: 1,
            payload: 4,
        };
        sender.begin(paint, vec![0, 0, 0, 255]).unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        while sender.published_sequence() != Some(1) {
            assert!(Instant::now() < until, "first paint was not sent");
            sender.tick().unwrap();
        }
        let frame = loop {
            status.write_all(&status_heartbeat().encode()).unwrap();
            match owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap()
            {
                CefPoll::Frame(frame) => break frame,
                CefPoll::Pending => {}
                CefPoll::Stopped => panic!("session stopped on resume"),
            }
            assert!(Instant::now() < until, "first paint was not delivered");
            std::thread::yield_now();
        };
        assert_eq!(frame.sequence, 1);
        assert!(owner.instance.first_paint.is_some());
        assert_eq!(
            owner.instance.startup_deadline_ns,
            kernel_start + 69_000_000_000
        );
        assert_eq!(owner.recovery_reason(), None);
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(frame)
            .unwrap();
        owner.stop().unwrap();
    }
}

#[test]
fn resumed_startup_without_first_paint_expires_after_the_remaining_budget() {
    let runtime = Runtime::new();
    for accelerated in [false, true] {
        let (mut owner, mut status, _frame_peer, _copy_peer) =
            resumed_startup_owner(&runtime, accelerated, 0);
        let deadline = 69_000_000_000;
        health_with_heartbeat(&mut owner, &mut status, deadline - 1).unwrap();
        assert_eq!(owner.recovery_reason(), None);

        let error = health_with_heartbeat(&mut owner, &mut status, deadline + 1).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("CEF authored first paint timeout")
        );
        assert_eq!(
            cef_gpu_frames::failure_reason(&error).is_some(),
            accelerated
        );
        assert_eq!(
            owner.recovery_reason(),
            accelerated.then_some(CefRecoveryReason::AcceleratedStartupTimeout)
        );
        owner.stop().unwrap();
    }
}

#[test]
fn first_paint_timeout_defers_to_final_on_clean_eof() {
    let runtime = Runtime::new();
    for (pcm_eof, child_code) in [(true, 1), (false, 1), (true, 0), (false, 0)] {
        let (mut owner, config, _copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        owner.instance.first_paint = None;
        owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
        resource_counters(&mut owner, false);
        let mut status = status_pipe(&mut owner);
        let pid = 123;
        owner.instance.supervisor.bind(pid);
        if pcm_eof {
            let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            owner.instance.pcm_output = Some(File::from(OwnedFd::from(reader)));
            rustix::net::shutdown(&writer, rustix::net::Shutdown::Both).unwrap();
        } else {
            rustix::net::shutdown(&frame_peer, rustix::net::Shutdown::Both).unwrap();
        }

        let disconnect = Instant::now();
        let mono = 1_000_000_000;
        owner.instance.startup_deadline_ns = mono - 1;
        for _ in 0..4 {
            status.write_all(&status_heartbeat().encode()).unwrap();
        }
        owner
            .instance
            .health_with_clock(&mut owner.views, || (disconnect, mono))
            .unwrap();
        assert!(owner.instance.disconnected_since.is_some());
        assert_eq!(owner.recovery_reason(), None);

        status
            .write_all(&child_exit_final(pid, child_code, 1).encode())
            .unwrap();
        let error = owner
            .instance
            .health_with_clock(&mut owner.views, || {
                (disconnect + Duration::from_millis(1), mono + 1_000_000)
            })
            .unwrap_err();
        owner
            .instance
            .note_frame_path_failure(&mut owner.views, &error);
        owner.instance.mark_terminal(&mut owner.views);
        let reason = (child_code == 0).then_some(CefRecoveryReason::TransportDisconnected);
        assert_eq!(owner.instance.supervisor.final_reason(), Some(reason));
        assert!(error.to_string().contains("CEF helper closed IPC"));
        assert_eq!(owner.recovery_reason(), reason);
        assert!(config.gpu_frames.sink(true).is_some());
        owner.stop().unwrap();
    }
}

#[test]
fn first_paint_timeout_with_unread_status_on_open_pipe_cannot_select_cpu() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
    resource_counters(&mut owner, false);
    let mut status = status_pipe(&mut owner);
    for _ in 0..5 {
        status.write_all(&status_heartbeat().encode()).unwrap();
    }

    owner.instance.first_paint = None;
    let late = owner.instance.started + CEF_FIRST_PAINT_BUDGET + Duration::from_secs(1);
    let mono = owner.instance.startup_deadline_ns + 1;
    let error = owner
        .instance
        .health_with_clock(&mut owner.views, || (late, mono))
        .unwrap_err();
    assert!(rustix::io::ioctl_fionread(&owner.instance.output).unwrap() > 0);
    assert!(owner.instance.disconnected_since.is_none());
    assert!(
        error
            .to_string()
            .contains("CEF authored first paint timeout")
    );
    assert_eq!(owner.recovery_reason(), None);
    owner
        .instance
        .note_frame_path_failure(&mut owner.views, &error);
    owner.instance.mark_terminal(&mut owner.views);
    assert!(config.gpu_frames.sink(true).is_some());
    owner.stop().unwrap();
}

#[test]
fn status_hangup_with_queued_final_starts_a_window_after_the_startup_budget() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    resource_counters(&mut owner, false);
    let pid = 123;
    owner.instance.supervisor.bind(pid);
    let (writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    owner.instance.output = File::from(OwnedFd::from(reader));
    let mut status = File::from(OwnedFd::from(writer));
    for _ in 0..4 {
        status.write_all(&status_heartbeat().encode()).unwrap();
    }
    status
        .write_all(&child_exit_final(pid, u64::from(cef_gpu_frames::FAILURE_EXIT_CODE), 1).encode())
        .unwrap();
    rustix::net::shutdown(&status, rustix::net::Shutdown::Write).unwrap();

    owner.instance.first_paint = None;
    let late = owner.instance.started + CEF_FIRST_PAINT_BUDGET + Duration::from_secs(1);
    let mono = owner.instance.startup_deadline_ns + 1;
    owner
        .instance
        .health_with_clock(&mut owner.views, || (late, mono))
        .unwrap();
    assert_eq!(owner.instance.disconnected_since, Some(late));
    assert!(rustix::io::ioctl_fionread(&owner.instance.output).unwrap() > 0);
    assert_eq!(owner.recovery_reason(), None);

    let error = owner
        .instance
        .health_with_clock(&mut owner.views, || {
            (late + Duration::from_millis(1), mono + 1_000_000)
        })
        .unwrap_err();
    assert_eq!(
        cef_gpu_frames::failure_reason(&error),
        Some("helper exit code 86")
    );
    assert_eq!(
        rustix::io::ioctl_fionread(&owner.instance.output).unwrap(),
        0
    );
    owner
        .instance
        .note_frame_path_failure(&mut owner.views, &error);
    assert!(config.gpu_frames.sink(true).is_none());
    owner.stop().unwrap();
}

/// A driver that cannot start leaves Chromium without a GPU: it ends itself or draws in
/// software. Neither may reach the desktop as a frame of the DMA-BUF path.
#[test]
#[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME and a GPU; browser with a broken driver"]
fn a_browser_with_a_broken_driver_never_stays_on_the_dmabuf_path() {
    use crate::{CefRecovery, CefRecoveryPoll, Viewport};
    let helper = std::env::var_os("WLR_CEF_HELPER").expect("WLR_CEF_HELPER");
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    for (run, angle) in [Angle::Gl, Angle::Gl, Angle::Gl, Angle::Vulkan]
        .into_iter()
        .enumerate()
    {
        let mut config = gpu_frames(
            CefConfig::new(Path::new(&helper), Path::new(&runtime)).unwrap(),
            Arc::new(Sink),
        );
        let hardware = Hardware::open_system(&GpuSelection::default()).unwrap();
        config.hardware = Some(Arc::new(hardware.with_broken_driver(angle)));
        let mut owner = Some(
            CefInstance::launch_project(
                &config,
                crate::WebAssets::open(&root, "index.html").unwrap(),
                Viewport::new(128, 96).unwrap(),
            )
            .unwrap(),
        );
        let until = Instant::now() + Duration::from_secs(15);
        let session = owner.as_mut().unwrap();
        let error = loop {
            assert!(
                Instant::now() < until,
                "run {run}: {}",
                session.diagnostics()
            );
            match session
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
            {
                Ok(CefPoll::Frame(_)) => panic!("run {run} {angle:?}: a frame without a GPU"),
                Ok(_) => std::thread::sleep(Duration::from_millis(2)),
                Err(error) => break error,
            }
        };
        assert!(
            cef_gpu_frames::failure_reason(&error).is_some(),
            "run {run} {angle:?}: {error}"
        );
        assert!(config.gpu_frames.sink(true).is_none());
        if angle == Angle::Vulkan {
            continue; // Shared memory needs the same driver.
        }
        let mut recovery = CefRecovery::recreate(&mut owner).unwrap();
        let mut session = loop {
            assert!(Instant::now() < until, "run {run}: bounded recreation");
            match recovery.poll().unwrap() {
                CefRecoveryPoll::Pending => std::thread::sleep(Duration::from_millis(2)),
                CefRecoveryPoll::Ready(session) => break *session,
                other => panic!("run {run}: {other:?}; {:?}", recovery.failure()),
            }
        };
        loop {
            assert!(
                Instant::now() < until,
                "run {run}: {}",
                session.diagnostics()
            );
            let mut view = session.view_mut(crate::CefViewId::FIRST).unwrap();
            if let CefPoll::Frame(paint) = view.poll_frame().unwrap() {
                view.recycle_paint(paint).unwrap();
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        session.stop().unwrap();
    }
}

/// Chromium traps when no GPU process starts. Before the first paint that ends the
/// DMA-BUF path; later, or while the first GPU process lasted, the same browser is
/// started again.
#[test]
fn a_browser_crash_before_the_first_paint_falls_back_to_shared_memory() {
    for (painted, gpu_launches) in [(false, 2), (false, 4), (false, 1), (true, 2)] {
        let falls_back = !painted && gpu_launches > 1;
        let runtime = Runtime::new();
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        resource_counters(&mut owner, false);
        let pid = 123;
        owner.instance.supervisor.bind(pid);
        let (writer, reader) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        owner.instance.output = File::from(OwnedFd::from(reader));
        let mut status = File::from(OwnedFd::from(writer));
        status
            .write_all(&cef_ipc::gpu_launched_status(gpu_launches).encode())
            .unwrap();
        status
            .write_all(&child_exit_final(pid, 133, 1).encode())
            .unwrap();
        rustix::net::shutdown(&status, rustix::net::Shutdown::Write).unwrap();
        owner.instance.diagnostics =
            b"[2:2:FATAL:a.cc:385] GPU process isn't usable. Goodbye.\n\nWLR_CAPS_STOP1 {}\n"
                .to_vec();
        owner.instance.first_paint = painted.then(Instant::now);

        let error = loop {
            if let Err(error) = owner.instance.health(&mut owner.views) {
                break error;
            }
        };
        assert_eq!(
            owner.recovery_reason(),
            Some(CefRecoveryReason::ProcessExited)
        );
        assert_eq!(
            cef_gpu_frames::failure_reason(&error),
            falls_back.then_some(
                "the browser crashed before its first paint: GPU process isn't usable. Goodbye."
            ),
            "{error}"
        );
        owner
            .instance
            .note_frame_path_failure(&mut owner.views, &error);
        assert_eq!(config.gpu_frames.sink(true).is_none(), falls_back);
        owner.stop().unwrap();
    }
}

/// CEF tells of every GPU process it starts, also of one that takes the place of another.
/// Without that the engine would not notice a page that lost WebGL.
#[test]
#[ignore = "requires explicit WLR_CEF_HELPER/WLR_CEF_RUNTIME, user scope and sandbox"]
fn the_browser_tells_of_every_gpu_process_it_starts() {
    use crate::{CefBrowserActivity, CefBrowserActivityStatus, CefViewId, Viewport};
    let helper = std::env::var_os("WLR_CEF_HELPER").expect("WLR_CEF_HELPER");
    let runtime = std::env::var_os("WLR_CEF_RUNTIME").expect("WLR_CEF_RUNTIME");
    let root = std::env::temp_dir().join(format!("wlr-gpu-launches-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("index.html"),
        r#"<!doctype html><canvas></canvas><script>
        const gl = document.querySelector('canvas').getContext('webgl');
        (function draw(time) {
          gl.clearColor((time % 1000) / 1000, 0.5, 0, 1);
          gl.clear(gl.COLOR_BUFFER_BIT);
          requestAnimationFrame(draw);
        })(0);
        </script>"#,
    )
    .unwrap();
    let config = CefConfig::new(Path::new(&helper), Path::new(&runtime))
        .unwrap()
        .with_lifetime(CefLifetime::Continuous)
        .unwrap();
    let mut session = CefInstance::launch_project(
        &config,
        crate::WebAssets::open(&root, "index.html").unwrap(),
        Viewport::new(128, 96).unwrap(),
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    let serve = |session: &mut CefInstance, done: &dyn Fn(&CefInstance) -> bool| {
        while !done(session) {
            assert!(Instant::now() < until, "{}", session.diagnostics());
            let mut view = session.view_mut(CefViewId::FIRST).unwrap();
            if let CefPoll::Frame(frame) = view.poll_frame().expect("the browser stays") {
                view.recycle_paint(frame).unwrap();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    serve(&mut session, &|session| {
        session.instance.first_paint.is_some() && session.instance.gpu_launches > 0
    });
    assert_eq!(session.instance.gpu_launches, 1);
    assert!(!session.page_graphics_lost());

    session.instance.priority.restart_gpu();
    session.instance.flush_priority(&mut session.views).unwrap();
    serve(&mut session, &|session| session.page_graphics_lost());
    assert_eq!(session.instance.gpu_launches, 2);

    // A page nobody sees stands still, and its browser tells it all the same.
    let paused = |session: &CefInstance| {
        let activity = session.view(CefViewId::FIRST).unwrap().browser_activity();
        activity.unwrap() == CefBrowserActivityStatus::Paused
    };
    let mut view = session.view_mut(CefViewId::FIRST).unwrap();
    view.request_browser_activity(CefBrowserActivity::Paused)
        .unwrap();
    serve(&mut session, &paused);
    session.instance.priority.restart_gpu();
    session.instance.flush_priority(&mut session.views).unwrap();
    serve(&mut session, &|session| session.instance.gpu_launches == 3);
    session.stop().unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

fn gpu_copy_request() -> cef_gpu_frames::Request {
    cef_gpu_frames::Request {
        view: crate::CefViewId::FIRST,
        slot: 0,
        extent: [1, 1],
        stride: 4,
        offset: 0,
        plane_count: 1,
        format: cef_gpu_frames::BGRA_8888,
        modifier: 0,
        generation: 1,
        sequence: 1,
    }
}

struct CopySink;
impl GpuFrameSink for CopySink {
    fn copy_in(
        &self,
        _: crate::CefViewId,
        _: usize,
        _: crate::GpuFrame<'_>,
    ) -> Result<(), crate::GpuFrameError> {
        Ok(())
    }
    fn release_view(&self, _: crate::CefViewId) {}
    fn forget_sources(&self, _: crate::CefViewId) {}
}

#[test]
fn frame_peer_close_after_ready_waits_for_final_before_selecting_cpu() {
    use crate::cef_frames::{GpuPaint, OneViewSender, Pixels};

    let runtime = Runtime::new();
    for (final_arrives, oom) in [(true, false), (true, true), (false, false)] {
        let (mut owner, config, copy_peer, frame_peer) = gpu_owner(&runtime, Arc::new(CopySink));
        // The inert fixture's startup budget is already spent; only EOF decides here.
        owner.instance.startup_deadline_ns = u64::MAX;
        let mut status = status_pipe(&mut owner);
        owner.instance.input = Some(File::options().write(true).open("/dev/null").unwrap());
        owner.instance.child = Some(
            Command::new("/usr/bin/cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = owner.instance.child.as_ref().unwrap().id();
        owner.instance.supervisor.bind(pid);
        resource_counters(&mut owner, false);

        let request = gpu_copy_request();
        let source = File::open("/dev/null").unwrap();
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, request, source.as_fd()),
            Ok(cef_gpu_frames::CopyOutcome::Copied)
        );
        let shutdown_peer = frame_peer.try_clone().unwrap();
        let mut sender = OneViewSender::new(frame_peer, 0);
        sender
            .begin_view_damage(
                Header {
                    kind: crate::cef_ipc::Kind::Frame,
                    generation: 1,
                    sequence: 1,
                    nanos: 1,
                    width: 1,
                    height: 1,
                    payload: 0,
                },
                Pixels::Gpu(GpuPaint {
                    slot: request.slot,
                    copy_sequence: request.sequence,
                }),
                crate::cef_damage::Damage::Full,
                1,
                0,
                crate::cef_frames::PublicationFlags {
                    document_ready: true,
                    activation: 0,
                },
            )
            .unwrap();
        sender.tick().unwrap();
        let CefPoll::Frame(paint) = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
        else {
            panic!("expected the qualifying GPU paint");
        };
        assert!(matches!(
            owner
                .view(crate::CefViewId::FIRST)
                .unwrap()
                .document_state(),
            crate::CefDocumentState::Ready { .. }
        ));

        rustix::net::shutdown(&shutdown_peer, rustix::net::Shutdown::Both).unwrap();
        // Keep the canvas leased to exercise EOF without receiving a new notice.
        // The OOM case also exercises EOF at the heartbeat watchdog deadline.
        if oom {
            owner.instance.first_paint =
                Some(Instant::now() - UI_HEARTBEAT_BUDGET - Duration::from_millis(1));
        }
        assert!(matches!(
            owner
                .view_mut(crate::CefViewId::FIRST)
                .unwrap()
                .poll_frame()
                .unwrap(),
            CefPoll::Pending
        ));
        assert!(owner.instance.frame_transport_closed);
        let anchor = owner.instance.disconnected_since.unwrap();
        assert!(owner.instance.terminal.is_none());
        assert_eq!(owner.recovery_reason(), None);
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .recycle_paint(paint)
            .unwrap();
        assert_eq!(owner.instance.disconnected_since, Some(anchor));

        if final_arrives {
            let mut outcome =
                child_exit_final(pid, u64::from(cef_gpu_frames::FAILURE_EXIT_CODE), 1);
            if oom {
                owner.instance.oom_events = None;
                outcome.sequence = 2
                    | (2 << 4)
                    | (8 << 6)
                    | (2 << 10)
                    | (9 << 12)
                    | (3 << 20)
                    | (4 << 34)
                    | (1 << 48); // ChildSignal/SIGKILL, OOM counts.
            }
            status.write_all(&outcome.encode()).unwrap();
        } else {
            owner.instance.disconnected_since =
                Some(Instant::now() - cef_caps::supervisor::DELIVERY - Duration::from_millis(1));
        }

        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        let recover = final_arrives && !oom;
        assert_eq!(
            owner.recovery_reason(),
            recover.then_some(CefRecoveryReason::TransportDisconnected)
        );
        assert_eq!(owner.gpu_frames_active(), !recover);
        assert_eq!(config.gpu_frames.sink(true).is_none(), recover);
        if recover {
            assert_eq!(
                cef_gpu_frames::failure_reason(&error),
                Some("helper exit code 86")
            );
            let args = config
                .launch_frame_path(true, |sink| {
                    Ok(launch_with_sockets(&config, &runtime, sink.is_some()))
                })
                .unwrap();
            assert!(args.iter().any(|arg| {
                arg.split_ascii_whitespace()
                    .any(|flag| flag == "--disable-gpu-compositing")
            }));
            assert!(!args.iter().any(|arg| arg == cef_gpu_frames::PATH_ARG));
        } else {
            if oom {
                assert!(matches!(error, WebError::MemoryExhausted));
            } else {
                assert!(error.to_string().contains("CEF helper closed IPC"));
            }
            let mut slot = Some(owner);
            assert!(matches!(
                CefRecovery::recreate(&mut slot),
                Err(WebError::Limit(
                    "fatal CEF protocol/resource/cleanup failure cannot recreate"
                ))
            ));
            owner = slot.unwrap();
        }
        owner.instance.child.as_mut().unwrap().stdin.take();
        if oom {
            assert!(matches!(owner.stop(), Err(WebError::MemoryExhausted)));
        } else {
            owner.stop().unwrap();
        }
    }
}

#[test]
fn copy_protocol_violations_are_terminal_without_cpu_fallback() {
    struct CopySink;
    impl GpuFrameSink for CopySink {
        fn copy_in(
            &self,
            _: crate::CefViewId,
            _: usize,
            _: crate::GpuFrame<'_>,
        ) -> Result<(), crate::GpuFrameError> {
            Ok(())
        }
        fn release_view(&self, _: crate::CefViewId) {}
        fn forget_sources(&self, _: crate::CefViewId) {}
    }

    let runtime = Runtime::new();
    for bad_packet in [Some(&[0; 64][..]), Some(&[0][..]), None] {
        let (mut owner, config, peer, _frame_peer) = gpu_owner(&runtime, Arc::new(CopySink));
        let _status = status_pipe(&mut owner);
        resource_counters(&mut owner, false);
        let expected = if let Some(bytes) = bad_packet {
            assert_eq!(
                rustix::net::send(&peer, bytes, rustix::net::SendFlags::NOSIGNAL).unwrap(),
                bytes.len()
            );
            let mut watched = [rustix::event::PollFd::new(
                &peer,
                rustix::event::PollFlags::IN,
            )];
            let timeout = rustix::event::Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            assert_eq!(
                rustix::event::poll(&mut watched, Some(&timeout)).unwrap(),
                1
            );
            assert!(watched[0].revents().contains(rustix::event::PollFlags::IN));
            if bytes.len() == 64 {
                "invalid DMA-BUF request envelope"
            } else {
                "invalid DMA-BUF request packet"
            }
        } else {
            let fd = File::open("/dev/null").unwrap();
            let request = gpu_copy_request();
            assert_eq!(
                cef_gpu_frames::copy(&peer, request, fd.as_fd()),
                Ok(cef_gpu_frames::CopyOutcome::Copied)
            );
            assert_eq!(
                cef_gpu_frames::copy(&peer, request, fd.as_fd()),
                Err(cef_gpu_frames::CopyFault::ProtocolViolation)
            );
            "nonmonotonic GPU copy sequence"
        };
        record_child_exit(&mut owner, "1");
        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        assert!(matches!(error, WebError::Limit(message) if message == expected));
        assert!(owner.instance.terminal.is_some());
        assert_eq!(owner.recovery_reason(), None);
        assert!(config.gpu_frames.sink(true).is_some());
        owner.stop().unwrap();
    }
}

#[test]
fn sink_import_refusal_reports_the_sink_error_without_an_authorizing_final() {
    struct RefusingSink;
    impl GpuFrameSink for RefusingSink {
        fn copy_in(
            &self,
            _: crate::CefViewId,
            _: usize,
            _: crate::GpuFrame<'_>,
        ) -> Result<(), crate::GpuFrameError> {
            Err(crate::GpuFrameError::Failed(
                "fixture DMA-BUF import refusal".into(),
            ))
        }
        fn release_view(&self, _: crate::CefViewId) {}
        fn forget_sources(&self, _: crate::CefViewId) {}
    }

    let runtime = Runtime::new();
    let (mut owner, config, peer, _frame_peer) = gpu_owner(&runtime, Arc::new(RefusingSink));
    resource_counters(&mut owner, false);
    let fd = File::open("/dev/null").unwrap();
    let fault = cef_gpu_frames::CopyFault::Refused;
    assert_eq!(
        cef_gpu_frames::copy(&peer, gpu_copy_request(), fd.as_fd()),
        Err(fault)
    );
    let mut status = status_pipe(&mut owner);
    status
        .write_all(
            &Header {
                kind: crate::cef_ipc::Kind::GpuFault,
                generation: 0,
                sequence: fault.encode().unwrap(),
                nanos: 0,
                width: 0,
                height: 0,
                payload: 0,
            }
            .encode(),
        )
        .unwrap();
    record_child_exit(&mut owner, "86");

    let error = owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .poll_frame()
        .unwrap_err();
    assert_eq!(
        cef_gpu_frames::failure_reason(&error),
        Some("fixture DMA-BUF import refusal")
    );
    assert_eq!(owner.recovery_reason(), None);
    assert!(config.gpu_frames.sink(true).is_some());
    owner.stop().unwrap();
}

#[test]
fn exit_86_without_final_reports_the_code_and_cannot_recreate() {
    let runtime = Runtime::new();
    for attested in [false, true] {
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        owner.instance.first_paint = attested.then(Instant::now);
        owner.instance.caps_verified = attested;
        if attested {
            resource_counters(&mut owner, false);
        }
        drop(status_pipe(&mut owner));
        record_child_exit(&mut owner, "86");

        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        assert_eq!(
            cef_gpu_frames::failure_reason(&error),
            Some("helper exit code 86")
        );
        assert_eq!(owner.recovery_reason(), None);
        assert!(config.gpu_frames.sink(true).is_some());
        let mut owner = Some(owner);
        assert!(matches!(
            CefRecovery::recreate(&mut owner),
            Err(WebError::Limit(
                "fatal CEF protocol/resource/cleanup failure cannot recreate"
            ))
        ));
        owner.unwrap().stop().unwrap();
    }
}

#[test]
fn child_exit_86_final_authorizes_cpu_recreation_only_with_clean_counters() {
    let runtime = Runtime::new();
    let clean = b"oom 0\noom_kill 0\n";
    for (memory, host_pids, final_pids, recover) in [
        (clean, Some(0), 1, true),
        (clean, None, 1, false),
        (clean, Some(4), 1, false),
        (clean, None, 5, false),
        (clean, None, 0, false),
        (b"oom 0\noom_kill 1\n", Some(0), 1, false),
        (b"oom 1\noom_kill 1\n", Some(0), 1, false),
    ] {
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        owner.instance.oom_events = Some(resource_counter(memory));
        owner.instance.pids_events = if let Some(max) = host_pids {
            Some(resource_counter(format!("max {max}\n").as_bytes()))
        } else {
            let (reader, _writer) = std::io::pipe().unwrap();
            let reader = File::from(OwnedFd::from(reader));
            assert!(rustix::io::pread(&reader, &mut [0], 0).is_err());
            Some(reader)
        };
        record_child_exit(&mut owner, "86");
        owner.instance.disconnected_since = None;
        let pid = owner.instance.child.as_ref().unwrap().id();
        owner.instance.supervisor.bind(pid);
        let mut status = status_pipe(&mut owner);
        status
            .write_all(
                &child_exit_final(
                    pid,
                    u64::from(cef_gpu_frames::FAILURE_EXIT_CODE),
                    final_pids,
                )
                .encode(),
            )
            .unwrap();

        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        assert_eq!(
            owner.recovery_reason(),
            recover.then_some(CefRecoveryReason::TransportDisconnected)
        );
        assert_eq!(owner.gpu_frames_active(), !recover);
        config
            .launch_frame_path(true, |sink| {
                assert_eq!(sink.is_none(), recover);
                Ok(())
            })
            .unwrap();
        if recover {
            assert_eq!(
                cef_gpu_frames::failure_reason(&error),
                Some("helper exit code 86")
            );
        }
        if host_pids.is_none() && final_pids == 1 {
            let mut retained = Some(owner);
            assert!(matches!(
                CefRecovery::recreate(&mut retained),
                Err(WebError::Limit(
                    "fatal CEF protocol/resource/cleanup failure cannot recreate"
                ))
            ));
            owner = retained.unwrap();
        }
        if memory == b"oom 1\noom_kill 1\n" {
            assert!(matches!(error, WebError::MemoryExhausted));
            assert!(matches!(owner.stop(), Err(WebError::MemoryExhausted)));
        } else {
            assert!(matches!(&error, WebError::Browser(_)));
            assert_eq!(
                error.to_string().contains("browser task limit reached"),
                host_pids == Some(4) || final_pids == 5
            );
            owner.stop().unwrap();
        }
    }
}

#[test]
fn fourth_status_final_after_the_first_paint_budget_selects_cpu() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    owner.instance.startup_deadline_ns = crate::audio::monotonic_nanos() - 1;
    resource_counters(&mut owner, false);
    record_child_exit(&mut owner, "86");
    let pid = owner.instance.child.as_ref().unwrap().id();
    owner.instance.supervisor.bind(pid);
    let mut status = status_pipe(&mut owner);
    for _ in 0..3 {
        status.write_all(&status_heartbeat().encode()).unwrap();
    }
    status
        .write_all(&child_exit_final(pid, u64::from(cef_gpu_frames::FAILURE_EXIT_CODE), 1).encode())
        .unwrap();

    let error = owner
        .view_mut(crate::CefViewId::FIRST)
        .unwrap()
        .poll_frame()
        .unwrap_err();
    assert_eq!(
        cef_gpu_frames::failure_reason(&error),
        Some("helper exit code 86")
    );
    assert_eq!(
        owner.recovery_reason(),
        Some(CefRecoveryReason::TransportDisconnected)
    );
    assert!(!owner.gpu_frames_active());
    let args = config
        .launch_frame_path(true, |sink| {
            Ok(launch_with_sockets(&config, &runtime, sink.is_some()))
        })
        .unwrap();
    assert_scope_memory(&args, crate::sandbox::ScopeProfile::SoftwareComposited);
    assert!(args.iter().any(|arg| {
        arg.split_ascii_whitespace()
            .any(|flag| flag == "--disable-gpu-compositing")
    }));
    assert!(!args.iter().any(|arg| arg == cef_gpu_frames::PATH_ARG));
    owner.stop().unwrap();
}

#[test]
fn final_after_gpu_ready_waits_only_for_the_original_status_window() {
    let runtime = Runtime::new();
    let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    owner.instance.first_paint = Some(Instant::now());
    resource_counters(&mut owner, false);
    let pid = 123;
    owner.instance.supervisor.bind(pid);
    let mut status = status_pipe(&mut owner);
    for _ in 0..3 {
        status.write_all(&status_heartbeat().encode()).unwrap();
    }
    status
        .write_all(&child_exit_final(pid, u64::from(cef_gpu_frames::FAILURE_EXIT_CODE), 1).encode())
        .unwrap();
    for _ in 0..9 {
        status.write_all(&status_heartbeat().encode()).unwrap();
    }

    let first = owner.instance.started + CEF_FIRST_PAINT_BUDGET + Duration::from_secs(1);
    let mono = owner.instance.startup_deadline_ns + 1;
    owner
        .instance
        .health_with_clock(&mut owner.views, || (first, mono))
        .unwrap();
    assert_eq!(owner.instance.supervisor.final_reason(), Some(None));
    assert_eq!(owner.recovery_reason(), None);
    let window = cef_caps::supervisor::DELIVERY;
    owner
        .instance
        .health_with_clock(&mut owner.views, || {
            (first + window, mono + window.as_nanos() as u64)
        })
        .unwrap();
    assert_eq!(owner.instance.disconnected_since, Some(first));
    let delay = window + Duration::from_millis(1);
    let error = owner
        .instance
        .health_with_clock(&mut owner.views, || {
            (first + delay, mono + delay.as_nanos() as u64)
        })
        .unwrap_err();
    assert!(rustix::io::ioctl_fionread(&owner.instance.output).unwrap() > 0);
    assert!(error.to_string().contains("CEF helper closed IPC"));
    assert_eq!(owner.recovery_reason(), None);
    owner
        .instance
        .note_frame_path_failure(&mut owner.views, &error);
    assert!(config.gpu_frames.sink(true).is_some());
    owner.stop().unwrap();
}

#[test]
fn terminal_startup_errors_preserve_classification_and_do_not_select_cpu() {
    let runtime = Runtime::new();
    for (exit, oom, corrupt) in [
        ("137", true, false),
        ("1", false, true),
        ("1", false, false),
    ] {
        let (mut owner, config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
        let mut writer = status_pipe(&mut owner);
        if oom {
            resource_counters(&mut owner, true);
        }
        if corrupt {
            writer.write_all(&[0; HEADER_BYTES]).unwrap();
        }
        drop(writer);
        record_child_exit(&mut owner, exit);
        let error = owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap_err();
        assert!(cef_gpu_frames::failure_reason(&error).is_none());
        if oom {
            assert!(matches!(error, WebError::MemoryExhausted));
        } else if corrupt {
            assert!(matches!(
                error,
                WebError::Browser(message) if message == "invalid CEF IPC magic/version/header length"
            ));
        }
        assert_eq!(owner.recovery_reason(), None);
        assert!(config.gpu_frames.sink(true).is_some());
    }
}

#[test]
fn malformed_pcm_remains_terminal_when_the_wrapper_reports_exit_86() {
    let runtime = Runtime::new();
    let (mut owner, _config, _copy_peer, _frame_peer) = gpu_owner(&runtime, Arc::new(Sink));
    owner.instance.caps_verified = true;
    resource_counters(&mut owner, false);
    let pcm = File::from(
        rustix::fs::memfd_create(c"test-cef-pcm", rustix::fs::MemfdFlags::CLOEXEC).unwrap(),
    );
    rustix::io::pwrite(&pcm, &[0], 0).unwrap();
    owner.instance.pcm_output = Some(pcm);
    drop(status_pipe(&mut owner));
    record_child_exit(&mut owner, "86");

    assert!(matches!(
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame(),
        Err(WebError::Limit("truncated CEF PCM header"))
    ));
    assert_eq!(owner.recovery_reason(), None);
    owner.stop().unwrap();
}

/// Records the copies, releases and pauses of every view.
#[derive(Default)]
struct ViewSink {
    copies: Mutex<Vec<(crate::CefViewId, usize, [u32; 2])>>,
    released: Mutex<Vec<crate::CefViewId>>,
    forgotten: Mutex<Vec<crate::CefViewId>>,
}
impl GpuFrameSink for ViewSink {
    fn copy_in(
        &self,
        view: crate::CefViewId,
        slot: usize,
        frame: crate::GpuFrame<'_>,
    ) -> Result<(), crate::GpuFrameError> {
        self.copies.lock().unwrap().push((view, slot, frame.extent));
        Ok(())
    }
    fn release_view(&self, view: crate::CefViewId) {
        self.released.lock().unwrap().push(view);
    }
    fn forget_sources(&self, view: crate::CefViewId) {
        self.forgotten.lock().unwrap().push(view);
    }
}

/// The stand-in directory of a contained scope, removed with it.
struct ScopeDirectory(PathBuf);
impl Drop for ScopeDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A [`gpu_owner`] whose `cat` stand-in runs verified in a contained scope over a
/// plain directory, as a launched instance does, so views open and close. Returns
/// the copy peer, the frame peer, the status writer and the scope directory.
fn gpu_views_owner(
    runtime: &Runtime,
    sink: Arc<ViewSink>,
) -> (CefInstance, File, File, File, ScopeDirectory) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (mut owner, _config, copy_peer, frame_peer) = gpu_owner(runtime, sink);
    start_cat_peer(&mut owner);
    let pid = owner.instance.child.as_ref().unwrap().id();
    owner.instance.supervisor.bind(pid);
    owner.instance.caps_verified = true;
    owner.instance.startup_deadline_ns = u64::MAX;
    owner.instance.heartbeat = Some(Instant::now());
    resource_counters(&mut owner, false);
    let scope = ScopeDirectory(std::env::temp_dir().join(format!(
        "wlr-web-gpu-views-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )));
    let group = scope.0.join("g");
    std::fs::create_dir_all(&group).unwrap();
    let one =
        sandbox::ScopeProfile::SoftwareComposited.limits(crate::cef_scope_limits::ViewCount::ONE);
    for (name, value) in [
        ("memory.max", one.memory_max.to_string()),
        ("pids.max", one.pids_max.to_string()),
        ("memory.current", "0\n".into()),
        ("pids.current", "0\n".into()),
    ] {
        std::fs::write(group.join(name), value).unwrap();
    }
    owner.instance.owned_scope = Some(sandbox::OwnedScope::Contained(
        crate::cef_contained::Scope::fixture(
            File::open(&scope.0).unwrap(),
            "g",
            (
                resource_counter(b"oom 0\noom_kill 0\n"),
                resource_counter(b"max 0\n"),
            ),
        ),
    ));
    let status = status_pipe(&mut owner);
    (owner, copy_peer, frame_peer, status, scope)
}

/// A copy of `view`, whose viewport is `extent` at `generation`.
fn view_copy(
    view: crate::CefViewId,
    generation: u64,
    extent: [u32; 2],
    sequence: u64,
) -> cef_gpu_frames::Request {
    cef_gpu_frames::Request {
        view,
        extent,
        stride: extent[0] * 4,
        generation,
        sequence,
        ..gpu_copy_request()
    }
}

#[test]
fn created_view_on_the_gpu_path_copies_into_its_own_table() {
    use cef_gpu_frames::CopyOutcome;
    let runtime = Runtime::new();
    let sink = Arc::new(ViewSink::default());
    let (mut owner, copy_peer, _frame_peer, _status, _scope) =
        gpu_views_owner(&runtime, Arc::clone(&sink));
    let second = owner
        .create_view(CefViewport::new([2, 3], 120).unwrap())
        .unwrap();
    assert_eq!(second, crate::CefViewId::FIRST.next().unwrap());
    let generation = owner.views.open[1].generation;
    let source = File::open("/dev/null").unwrap();
    for request in [
        view_copy(second, generation, [2, 3], 1),
        gpu_copy_request(),
        view_copy(second, generation, [2, 3], 2),
    ] {
        assert_eq!(
            cef_gpu_frames::copy(&copy_peer, request, source.as_fd()),
            Ok(CopyOutcome::Copied)
        );
    }
    assert_eq!(
        *sink.copies.lock().unwrap(),
        [
            (second, 0, [2, 3]),
            (crate::CefViewId::FIRST, 0, [1, 1]),
            (second, 0, [2, 3]),
        ]
    );
    let worker = owner.instance.gpu_worker.as_ref().unwrap();
    assert!(worker.protocol_violation().is_none());
    // A copy of the third view, whose `WLVC` was never written, is a violation.
    assert_eq!(
        cef_gpu_frames::copy(
            &copy_peer,
            view_copy(second.next().unwrap(), generation, [2, 3], 1),
            source.as_fd()
        ),
        Err(cef_gpu_frames::CopyFault::ProtocolViolation)
    );
    owner.stop().unwrap();
}

#[test]
fn closed_view_status_releases_its_sink_ring() {
    use cef_gpu_frames::CopyOutcome;
    let runtime = Runtime::new();
    let sink = Arc::new(ViewSink::default());
    let (mut owner, copy_peer, _frame_peer, mut status, _scope) =
        gpu_views_owner(&runtime, Arc::clone(&sink));
    let second = owner
        .create_view(CefViewport::new([2, 3], 120).unwrap())
        .unwrap();
    let generation = owner.views.open[1].generation;
    let source = File::open("/dev/null").unwrap();
    let copy = |request| cef_gpu_frames::copy(&copy_peer, request, source.as_fd());
    assert_eq!(
        copy(view_copy(second, generation, [2, 3], 1)),
        Ok(CopyOutcome::Copied)
    );
    owner.close_view(second).unwrap();
    assert_eq!(
        copy(view_copy(second, generation, [2, 3], 2)),
        Ok(CopyOutcome::SkippedViewport)
    );
    assert!(sink.released.lock().unwrap().is_empty());

    status
        .write_all(&cef_ipc::view_closed_status(second).encode())
        .unwrap();
    // The stand-in helper sends no heartbeats: the time since the launch is not the
    // subject here.
    owner.instance.heartbeat = Some(Instant::now());
    let mut poll_first = || {
        owner
            .view_mut(crate::CefViewId::FIRST)
            .unwrap()
            .poll_frame()
            .unwrap()
    };
    assert!(matches!(poll_first(), CefPoll::Pending));
    assert!(matches!(poll_first(), CefPoll::Pending));
    assert_eq!(*sink.released.lock().unwrap(), [second]);
    assert_eq!(
        copy(view_copy(second, generation, [2, 3], 2)),
        Ok(CopyOutcome::SkippedViewport)
    );
    assert_eq!(copy(gpu_copy_request()), Ok(CopyOutcome::Copied));
    assert_eq!(
        *sink.copies.lock().unwrap(),
        [(second, 0, [2, 3]), (crate::CefViewId::FIRST, 0, [1, 1])]
    );
    assert_eq!(owner.views.ids.state(second), cef_ipc::ViewState::Closed);
    owner.stop().unwrap();
}
