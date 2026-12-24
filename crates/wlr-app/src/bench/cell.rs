//! One measured run of one topology in this process.
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use wlr_platform::sim::{SimConfig, SimDisplay, SimStats};

/// Presenter topology under test.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Topology {
    /// Independent Scene/Video on a saved binary (one output per process).
    Window,
    /// Production Shared: variant B for any number of outputs.
    Shared,
    /// The pre-B Shared (local executor at N=1, lane/group at N≥2) of a saved
    /// release binary; only `bench matrix --old-bin` runs it, as
    /// `--topology shared` there.
    SharedOld,
}

impl Topology {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "window" => Ok(Self::Window),
            "shared" => Ok(Self::Shared),
            "shared-old" => Ok(Self::SharedOld),
            other => bail!("unknown topology {other:?}"),
        }
    }
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Shared => "shared",
            Self::SharedOld => "shared-old",
        }
    }
}

/// One synthetic output: refresh, cap and injected acquire delay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OutputArg {
    pub hz: u32,
    pub cap: u32,
    pub delay_ms: u64,
}

impl OutputArg {
    /// Parses `HZ:CAP[:DELAY_MS]`.
    pub(crate) fn parse(value: &str) -> Result<Self> {
        let parts: Vec<_> = value.split(':').collect();
        ensure!(
            (2..=3).contains(&parts.len()),
            "output must be HZ:CAP[:DELAY_MS]"
        );
        Ok(Self {
            hz: parts[0].parse()?,
            cap: parts[1].parse()?,
            delay_ms: parts.get(2).map_or(Ok(0), |delay| delay.parse())?,
        })
    }
    pub(crate) fn arg(self) -> String {
        format!("{}:{}:{}", self.hz, self.cap, self.delay_ms)
    }
}

pub(crate) struct CellArgs {
    pub scene: PathBuf,
    pub outputs: Vec<OutputArg>,
    pub warmup: Duration,
    pub window: Duration,
    pub jitter: Duration,
    pub presentation: crate::presentation::Mode,
    /// Present every N-th refresh instead of capping at the output's cap.
    pub divisor: Option<u32>,
    /// Shared assets directory (Workshop scenes need it).
    pub assets: Option<PathBuf>,
    /// SceneScript worker (Workshop scenes with scripts need it).
    pub script_worker: Option<PathBuf>,
    /// Shader worker: the scene loads as for a display process, with its live
    /// SceneScript. Without it only scenes that need neither load.
    pub shader_worker: Option<PathBuf>,
    /// Audio source of the scene spectrum (`--monitor`); silent without it.
    pub monitor: Option<String>,
    /// Output that joins the running group after the first third of the
    /// window and leaves it after the second (Shared only).
    pub hotplug: Option<usize>,
    /// Physical size of every synthetic output (`--size WxH`, default 1920x1080).
    pub size: wlr_platform::PhysicalSize,
    /// Requested media playback rate (`--rate`, default 1).
    pub rate: wlr_control::protocol::PlaybackRate,
}

/// Parses `WxH` for `--size`.
pub(crate) fn parse_size(value: &str) -> Result<wlr_platform::PhysicalSize> {
    let (width, height) = value.split_once('x').context("size must be WxH")?;
    let size = wlr_platform::PhysicalSize {
        width: width.parse()?,
        height: height.parse()?,
    };
    ensure!(size.width > 0 && size.height > 0, "size must be nonzero");
    Ok(size)
}

pub(crate) const SIZE: wlr_platform::PhysicalSize = wlr_platform::PhysicalSize {
    width: 1920,
    height: 1080,
};

struct Snapshot {
    threads: std::collections::BTreeMap<u32, super::threads::ThreadSample>,
    counters: [u64; wlr_platform::bench::Counter::ALL.len()],
    allocations: (u64, u64),
    displays: Vec<SimStats>,
    /// Process and monitor-thread instruction counters, when perf works.
    perf: Option<(super::perf::Reading, super::perf::Reading)>,
    /// DRM clients of this process (fdinfo).
    drm: super::memory::Drm,
}

/// Instruction counters of the cell: the process-wide (inherited) set and the
/// monitor thread's own set, subtracted so the monitor's /proc reads do not
/// count. `Err` is the reason perf is unavailable.
type Perf = Result<(super::perf::Counters, super::perf::Counters), String>;

fn snapshot(displays: &[Arc<SimDisplay>], allocations_last: bool, perf: &Perf) -> Snapshot {
    // Allocations are read innermost so the monitor's own /proc reads and
    // vectors fall outside the measured window.
    let mut allocations = (!allocations_last).then(super::alloc::snapshot);
    let counters = wlr_platform::bench::snapshot();
    let perf = perf
        .as_ref()
        .ok()
        .and_then(|(process, monitor)| Some((process.read()?, monitor.read()?)));
    let displays = displays.iter().map(|display| display.stats()).collect();
    let drm = super::memory::drm();
    let threads = super::threads::sample();
    let allocations = allocations.take().unwrap_or_else(super::alloc::snapshot);
    Snapshot {
        threads,
        counters,
        allocations,
        displays,
        perf,
        drm,
    }
}

/// Window instructions and cycles of every thread but the monitor, **with the
/// child processes** (script worker, FFmpeg). `threads` lists this process only,
/// so the two do not divide by each other.
fn perf_json(start: &Snapshot, end: &Snapshot, perf: &Perf) -> Value {
    let (process, _) = match perf {
        Ok(counters) => counters,
        Err(reason) => return json!({"perf_unavailable": reason}),
    };
    let (Some((process_start, monitor_start)), Some((process_end, monitor_end))) =
        (&start.perf, &end.perf)
    else {
        return json!({"perf_unavailable": "reading perf counters failed"});
    };
    let total = process_end.since(process_start);
    let monitor = monitor_end.since(monitor_start);
    // Per core type, monitor included (its share is negligible).
    let by_pmu: serde_json::Map<_, _> = process
        .pmu_names()
        .iter()
        .zip(total.by_pmu)
        .map(|(name, (instructions, cycles))| {
            (
                name.clone(),
                json!({"instructions": instructions, "cycles": cycles}),
            )
        })
        .collect();
    json!({
        "instructions": total.instructions.saturating_sub(monitor.instructions),
        "cycles": total.cycles.saturating_sub(monitor.cycles),
        "perf_coverage": total.coverage(process.pmus()),
        "perf_by_pmu": by_pmu,
    })
}

fn window_json(start: &Snapshot, end: &Snapshot, outputs: &[OutputArg], window: Duration) -> Value {
    let threads: Vec<_> = super::threads::delta(&start.threads, &end.threads)
        .into_iter()
        .filter(|thread| thread.name != "bench-monitor")
        .map(|thread| {
            json!({"name":thread.name,"cpu_ns":thread.cpu_ns,"timeslices":thread.timeslices,
                "voluntary":thread.voluntary,"involuntary":thread.involuntary,
                "user_ticks":thread.user_ticks,"system_ticks":thread.system_ticks})
        })
        .collect();
    let counters: serde_json::Map<_, _> = wlr_platform::bench::Counter::ALL
        .iter()
        .map(|counter| {
            let index = *counter as usize;
            (
                counter.name().to_owned(),
                json!(end.counters[index] - start.counters[index]),
            )
        })
        .collect();
    let displays: Vec<_> = end
        .displays
        .iter()
        .zip(&start.displays)
        .zip(outputs)
        .map(|((end, start), output)| {
            let stats = end.since(start);
            json!({
                "hz": output.hz, "cap": output.cap, "delay_ms": output.delay_ms,
                "presents": stats.presents, "released": stats.released,
                "acquire_timeouts": stats.acquire_timeouts,
                "callbacks": stats.callbacks, "attempts": stats.attempts,
                "loop_iterations": stats.loop_iterations,
                "non_frame_iterations": stats.non_frame_iterations,
                "service_iterations": stats.service_iterations,
                "rate_tick_iterations": stats.rate_tick_iterations,
                "wake_dispatches": stats.wake_dispatches,
                "callback_dispatches": stats.callback_dispatches,
                "timeout_dispatches": stats.timeout_dispatches,
                "idle_timeout_dispatches": stats.idle_timeout_dispatches,
                "interval_mean_ms": stats.present_interval.mean_ms(),
                "interval_p50_ms": stats.present_interval.quantile_ms(0.5),
                "interval_p90_ms": stats.present_interval.quantile_ms(0.9),
                "interval_p99_ms": stats.present_interval.quantile_ms(0.99),
                "age_mean_ms": stats.production_age.mean_ms(),
                "age_p50_ms": stats.production_age.quantile_ms(0.5),
                "age_p99_ms": stats.production_age.quantile_ms(0.99),
                "acquire_wait_mean_ms": stats.acquire_wait.mean_ms(),
                "planned_frames": stats.planned_frames,
                "planned_fps": planned_fps(&stats, *output),
                "scanout_mean_ms": stats.scanout_interval.mean_ms(),
                "scanout_p99_ms": stats.scanout_interval.quantile_ms(0.99),
                "scanout_p999_ms": stats.scanout_interval.quantile_ms(0.999),
            })
        })
        .collect();
    let engine_ns: serde_json::Map<_, _> = end
        .drm
        .engine_ns
        .iter()
        .map(|(engine, ns)| {
            let before = start.drm.engine_ns.get(engine).copied().unwrap_or(0);
            (engine.clone(), json!(ns.saturating_sub(before)))
        })
        .collect();
    let (pss_kib, rss_kib) =
        super::memory::pss_rss_kib().map_or((None, None), |(p, r)| (Some(p), Some(r)));
    json!({
        "window_s": window.as_secs_f64(),
        "pss_kib": pss_kib,
        "rss_kib": rss_kib,
        "drm_clients": end.drm.clients,
        "drm_engine_ns": engine_ns,
        "drm_resident_kib": end.drm.resident_kib,
        "drm_total_kib": end.drm.total_kib,
        "threads": threads,
        "counters": counters,
        "allocations": end.allocations.0 - start.allocations.0,
        "alloc_bytes": end.allocations.1 - start.allocations.1,
        "displays": displays,
    })
}

/// Presents per display in each part of a hotplug window.
fn segment_json(start: &Snapshot, end: &Snapshot) -> Value {
    json!(
        end.displays
            .iter()
            .zip(&start.displays)
            .map(|(end, start)| end.since(start).presents)
            .collect::<Vec<_>>()
    )
}

/// The rate at which the loop of `output` asked for its frames.
fn planned_fps(stats: &SimStats, output: OutputArg) -> f64 {
    f64::from(output.hz) * stats.planned_frames as f64 / stats.planned_refreshes.max(1) as f64
}

/// The pace of every display in each part of a hotplug window.
fn segment_paces_json(start: &Snapshot, end: &Snapshot, outputs: &[OutputArg]) -> Value {
    json!(
        end.displays
            .iter()
            .zip(&start.displays)
            .zip(outputs)
            .map(|((end, start), output)| {
                let stats = end.since(start);
                json!({
                    "planned_frames": stats.planned_frames,
                    "planned_fps": planned_fps(&stats, *output),
                })
            })
            .collect::<Vec<_>>()
    )
}

/// The hotplugged output's join and leave signals.
#[derive(Clone)]
struct Hotplug {
    index: usize,
    join: wlr_platform::StopToken,
    leave: wlr_platform::StopToken,
}

/// Refuses a source that gives no sound: the wallpaper would run on with a zero
/// spectrum, and the cell would measure silence under the source's name.
fn ensure_captured(source: &str) -> Result<()> {
    let mut capture = wlr_audio::SceneMonitorCapture::new(crate::audio::monitor_target(source))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let captured = loop {
        if capture.snapshot(Instant::now()).state == wlr_audio::SpectrumState::Fresh {
            break Ok(());
        }
        if let Some(failure) = capture.failure() {
            break Err(anyhow::anyhow!("--monitor {source}: {}", failure.reason));
        }
        if Instant::now() >= deadline {
            break Err(anyhow::anyhow!("--monitor {source}: no sound within 5 s"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    capture.stop()?;
    captured
}

/// `CLOCK_MONOTONIC` in seconds: cuts the measured window out of a profile
/// recorded with `perf record -k CLOCK_MONOTONIC` (`perf script --time`).
fn monotonic_s() -> f64 {
    let now = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    now.tv_sec as f64 + now.tv_nsec as f64 * 1e-9
}

/// Runs Shared until the measured window closes and returns the window JSON.
pub(crate) fn run(args: &CellArgs) -> Result<Value> {
    // The inherited counter covers only threads spawned after it.
    let process_perf = super::perf::Counters::open(super::perf::Scope::Process);
    ensure!(
        !args.outputs.is_empty() && args.outputs.len() <= 4,
        "1..4 outputs"
    );
    ensure!(
        args.hotplug
            .is_none_or(|index| (1..args.outputs.len()).contains(&index)),
        "hotplug needs an output index after the first"
    );
    ensure!(
        args.rate == wlr_control::protocol::PlaybackRate::NORMAL,
        "non-default --rate needs the old window binary"
    );
    let hotplug = args.hotplug.map(|index| Hotplug {
        index,
        join: wlr_platform::StopToken::default(),
        leave: wlr_platform::StopToken::default(),
    });
    let resolved = crate::project_selection::resolve(&args.scene, &Default::default())?;
    // A Video project uses one decoder per Shared group (production NV12 preference).
    let video = resolved.project().kind() == wlr_content::ProjectKind::Video;
    let open_video = || -> Result<std::fs::File> {
        Ok(wlr_content::open_project_file(
            resolved.base_root(),
            resolved.project().file(),
        )?)
    };
    for (key, path) in [
        ("--shader-worker", &args.shader_worker),
        ("--script-worker", &args.script_worker),
    ] {
        if let Some(path) = path {
            crate::trusted_worker::Executable::open(path)
                .with_context(|| format!("{key} {}", path.display()))?;
        }
    }
    if video {
        for (key, given) in [
            ("--shader-worker", args.shader_worker.is_some()),
            ("--monitor", args.monitor.is_some()),
        ] {
            ensure!(!given, "{key} is only valid for a scene");
        }
    }
    let stop = wlr_platform::StopToken::default();
    let max_cap = args
        .outputs
        .iter()
        .map(|output| output.cap)
        .max()
        .unwrap_or(60);
    let mut live_scripts = None;
    let mut scene = if video {
        None
    } else if let Some(path) = &args.shader_worker {
        let worker = crate::shader_host::ShaderWorker::uncached(path);
        let live = crate::scene_script_live::load(
            &resolved,
            args.assets.as_deref(),
            args.script_worker.as_deref(),
            crate::scene_script_live::Clock::Wall,
            max_cap,
            wlr_content::SceneCpuBudget::default(),
            Some(worker),
            &stop,
            None,
        )?
        .context("the scene load was stopped")?;
        match live {
            Some((scene, live)) => {
                live_scripts = Some(live);
                Some(scene)
            }
            None => Some(
                crate::shader_host::load_scene_indexed(
                    &resolved,
                    args.assets.as_deref(),
                    worker,
                    &stop,
                    None,
                    &mut Vec::new(),
                )?
                .context("the scene load was stopped")?,
            ),
        }
    } else {
        Some(
            wlr_content::load_scene_from_resolved(&resolved, args.assets.as_deref())
                .context("loading bench scene")?,
        )
    };
    let mut scripts =
        crate::scene_script_host::Factory::new(args.script_worker.as_deref(), max_cap, None)?;
    let has_live = live_scripts.is_some();
    // As for a display process: passes of the scene or its scripts read it.
    let reads_spectrum = scene.as_ref().is_some_and(crate::scene_audio::has_consumer)
        || live_scripts
            .as_ref()
            .is_some_and(crate::scene_script_live::LiveScripts::reads_audio);
    if let Some(live) = live_scripts.take() {
        scripts.set_live(live);
    }
    let spectrum_source = args.monitor.as_deref().filter(|_| reads_spectrum);
    if let Some(source) = spectrum_source {
        ensure_captured(source)?;
    }
    let displays: Vec<_> = args
        .outputs
        .iter()
        .map(|output| {
            SimDisplay::new(SimConfig {
                refresh_hz: f64::from(output.hz),
                jitter: args.jitter,
                acquire_delay: Duration::from_millis(output.delay_ms),
                idle_callback: None,
                callback_jitter: Duration::ZERO,
                size: args.size,
            })
        })
        .collect();
    // Counters are process-wide; this cell's preparations are counted from here.
    let preparations_before =
        wlr_platform::bench::snapshot()[wlr_platform::bench::Counter::SourcePreparations as usize];
    let monitor = {
        let displays = displays.clone();
        let stop = stop.clone();
        let outputs = args.outputs.clone();
        let (warmup, window) = (args.warmup, args.window);
        let hotplug = hotplug.clone();
        std::thread::Builder::new()
            .name("bench-monitor".into())
            .spawn(move || -> Result<Value> {
                let perf: Perf = process_perf.and_then(|process| {
                    Ok((
                        process,
                        super::perf::Counters::open(super::perf::Scope::Thread)?,
                    ))
                });
                let began = Instant::now();
                let present_from_start = |index: usize| {
                    hotplug
                        .as_ref()
                        .is_none_or(|hotplug| hotplug.index != index)
                };
                while displays.iter().enumerate().any(|(index, display)| {
                    present_from_start(index) && display.stats().presents == 0
                }) {
                    if began.elapsed() > Duration::from_secs(60) {
                        stop.stop();
                        bail!("no presentation within 60 s");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::thread::sleep(warmup);
                let from = monotonic_s();
                let start = snapshot(&displays, true, &perf);
                let mut segments = Vec::new();
                let mut paces = Vec::new();
                let end = if let Some(hotplug) = &hotplug {
                    // Thirds: before the join, while joined, after the leave.
                    std::thread::sleep(window / 3);
                    let joined = snapshot(&displays, false, &perf);
                    hotplug.join.stop();
                    std::thread::sleep(window / 3);
                    let left = snapshot(&displays, false, &perf);
                    hotplug.leave.stop();
                    std::thread::sleep(window - window / 3 * 2);
                    let end = snapshot(&displays, false, &perf);
                    segments = vec![
                        segment_json(&start, &joined),
                        segment_json(&joined, &left),
                        segment_json(&left, &end),
                    ];
                    paces = vec![
                        segment_paces_json(&start, &joined, &outputs),
                        segment_paces_json(&joined, &left, &outputs),
                        segment_paces_json(&left, &end, &outputs),
                    ];
                    end
                } else {
                    std::thread::sleep(window);
                    snapshot(&displays, false, &perf)
                };
                let to = monotonic_s();
                stop.stop();
                let mut value = window_json(&start, &end, &outputs, window);
                if let (Value::Object(value), Value::Object(perf)) =
                    (&mut value, perf_json(&start, &end, &perf))
                {
                    value.extend(perf);
                }
                value["source_preparations_total"] = json!(
                    end.counters[wlr_platform::bench::Counter::SourcePreparations as usize]
                        - preparations_before
                );
                value["window_monotonic_s"] = json!([from, to]);
                if !segments.is_empty() {
                    value["segments"] = json!(segments);
                    value["segment_paces"] = json!(paces);
                }
                Ok(value)
            })?
    };
    let limit = Duration::from_secs(600);
    let mode = args.presentation;
    let fps_mode = match args.divisor {
        Some(divisor) => wlr_platform::FpsMode::RefreshDivisor(
            wlr_platform::RefreshDivisor::new(divisor).context("bad --divisor")?,
        ),
        None => wlr_platform::FpsMode::Cap,
    };
    let result = crate::shared_host::run_sim(
        match scene.as_mut() {
            Some(scene) => crate::shared_host::GroupStart::Scene(crate::scene_producer::Start {
                scene,
                scripts: &mut scripts,
                management: None,
                stop: &stop,
                monitor: spectrum_source,
                sound: None,
                placement: wlr_render::Placement::default(),
                images: None,
            }),
            None => crate::shared_host::GroupStart::Video(crate::shared_host::VideoStart {
                input: open_video()?,
                output: wlr_video::VideoOutput::Yuv420 { p010: true },
                sound: None,
                management: None,
                stop: &stop,
                placement: wlr_render::Placement::default(),
            }),
        },
        args.outputs
            .iter()
            .zip(&displays)
            .enumerate()
            .map(|(index, (output, display))| crate::shared_host::SimOutput {
                max_fps: output.cap,
                fps_mode,
                display: Arc::clone(display),
                hotplug: hotplug
                    .as_ref()
                    .filter(|hotplug| hotplug.index == index)
                    .map(|hotplug| (hotplug.join.clone(), hotplug.leave.clone())),
            })
            .collect(),
        limit,
        mode,
    );
    stop.stop();
    let measured = monitor
        .join()
        .map_err(|_| anyhow::anyhow!("bench monitor panicked"))?;
    result?;
    let mut value = measured?;
    value["live_scripts"] = json!(has_live);
    value["reads_spectrum"] = json!(reads_spectrum);
    value["spectrum_source"] = json!(spectrum_source);
    value["topology"] = json!(Topology::Shared.name());
    value["rate"] = json!(args.rate.as_f64());
    value["scene"] = json!(
        args.scene
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
    );
    Ok(value)
}
