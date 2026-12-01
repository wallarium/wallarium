//! Bench matrices: spawn one child process per run (per output for the
//! ordinary topology), collect window JSON and write raw data plus summary.
//!
//! `--plan baseline` is the recorded Shared-parity baseline. `--plan b-n1`
//! compares variant B at one output with the independent presenter and the
//! pre-B Shared of a saved binary (`--old-bin`), following the baseline
//! report's recommendation: structural counters, then CPU on the light scene
//! (8 rounds of 20 s) and on the heavy scene (16 rounds of 30 s). `--plan b-n2`
//! does the same for two outputs (baseline recommendation 4) and adds the
//! hotplug scenario: an output joins and leaves the running group.
use super::cell::{OutputArg, Topology};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Plan {
    Baseline,
    VariantBN1,
    VariantBN2,
}

impl Plan {
    pub(crate) fn parse(value: &str) -> Result<Self> {
        match value {
            "baseline" => Ok(Self::Baseline),
            "b-n1" => Ok(Self::VariantBN1),
            "b-n2" => Ok(Self::VariantBN2),
            other => bail!("unknown matrix plan {other:?}"),
        }
    }
}

pub(crate) struct MatrixArgs {
    pub out: PathBuf,
    pub warmup: Duration,
    pub window: Duration,
    pub blocks: usize,
    pub quick: bool,
    pub jitter: Duration,
    pub plan: Plan,
    /// Saved binary with the window topology. The b-n1 and b-n2 plans also
    /// use its `shared` topology as the pre-B Shared reference.
    pub old_bin: Option<PathBuf>,
}

struct Config {
    id: &'static str,
    outputs: Vec<OutputArg>,
    /// Output that joins and leaves mid-window (`bench cell --hotplug`).
    hotplug: Option<usize>,
}

fn output(hz: u32, cap: u32, delay_ms: u64) -> OutputArg {
    OutputArg { hz, cap, delay_ms }
}

fn configs() -> Vec<Config> {
    vec![
        Config {
            id: "1x-cap60@120",
            outputs: vec![output(120, 60, 0)],
            hotplug: None,
        },
        Config {
            id: "1x-cap180@120",
            outputs: vec![output(120, 180, 0)],
            hotplug: None,
        },
        Config {
            id: "2x-cap60@120+144",
            outputs: vec![output(120, 60, 0), output(144, 60, 0)],
            hotplug: None,
        },
        Config {
            id: "2x-cap180@120+144",
            outputs: vec![output(120, 180, 0), output(144, 180, 0)],
            hotplug: None,
        },
        Config {
            id: "2x-cap60@120+144-acq50ms",
            outputs: vec![output(120, 60, 0), output(144, 60, 50)],
            hotplug: None,
        },
        Config {
            id: "2x-cap60@120+144-hotplug",
            outputs: vec![output(120, 60, 0), output(144, 60, 0)],
            hotplug: Some(1),
        },
    ]
}

struct Scene {
    label: &'static str,
    path: PathBuf,
    presentation: &'static str,
}

/// One planned run: which topology, which configuration, which repetition.
struct Run<'plan> {
    phase: &'static str,
    scene: &'plan Scene,
    config: &'plan Config,
    topology: Topology,
    window: Duration,
}

fn abba(blocks: usize) -> Vec<Topology> {
    (0..blocks)
        .flat_map(|_| {
            [
                Topology::Window,
                Topology::Shared,
                Topology::Shared,
                Topology::Window,
            ]
        })
        .collect()
}

fn spawn_cell(
    args: &MatrixArgs,
    run: &Run<'_>,
    outputs: &[OutputArg],
    log: &Path,
) -> Result<std::process::Child> {
    let binary = match run.topology {
        Topology::Shared => std::env::current_exe()?,
        Topology::Window | Topology::SharedOld => {
            let old_bin = args
                .old_bin
                .as_deref()
                .context("bench matrix needs --old-bin PATH")?;
            std::path::absolute(old_bin)?
        }
    };
    let topology = match run.topology {
        Topology::SharedOld => Topology::Shared.name(),
        topology => topology.name(),
    };
    let mut command = Command::new(binary);
    command
        .args(["bench", "cell", "--topology", topology, "--scene"])
        .arg(&run.scene.path)
        .args(["--presentation", run.scene.presentation])
        .args(["--warmup", &args.warmup.as_secs_f64().to_string()])
        .args(["--window", &run.window.as_secs_f64().to_string()])
        .args(["--jitter-us", &args.jitter.as_micros().to_string()]);
    for output in outputs {
        command.args(["--output", &output.arg()]);
    }
    if let Some(index) = run.config.hotplug {
        command.args(["--hotplug", &index.to_string()]);
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    Ok(command
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log))
        .spawn()?)
}

fn collect(child: std::process::Child) -> Result<Value> {
    let output = child.wait_with_output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    ensure!(
        output.status.success(),
        "bench cell failed: {}",
        output.status
    );
    let line = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("BENCH_CELL "))
        .context("bench cell printed no result")?;
    Ok(serde_json::from_str(line)?)
}

/// Runs one planned run; two-output ordinary runs are two concurrent processes.
fn execute(args: &MatrixArgs, run: &Run<'_>, log: &Path) -> Result<Vec<Value>> {
    let children: Vec<_> = match run.topology {
        Topology::Window => run
            .config
            .outputs
            .iter()
            .map(|output| spawn_cell(args, run, &[*output], log))
            .collect::<Result<_>>()?,
        Topology::Shared | Topology::SharedOld => {
            vec![spawn_cell(args, run, &run.config.outputs, log)?]
        }
    };
    children.into_iter().map(collect).collect()
}

/// Aggregated per-run metrics (processes of one run summed).
#[derive(Clone, Debug, Default)]
pub(crate) struct Metrics {
    pub values: BTreeMap<String, f64>,
    /// Why instruction counters are missing (a process reported no perf).
    pub perf_unavailable: Option<String>,
}

fn role(name: &str) -> String {
    if name == "wallarium" {
        return "main".into();
    }
    name.chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect()
}

pub(crate) fn metrics(processes: &[Value]) -> Metrics {
    let mut values = BTreeMap::new();
    let mut put = |key: &str, value: f64| {
        *values.entry(key.to_owned()).or_insert(0.0) += value;
    };
    let mut window_s = 0.0_f64;
    let mut presents = 0.0;
    let mut age = (0.0, 0.0);
    let mut interval_p99: f64 = 0.0;
    let mut age_p99: f64 = 0.0;
    let mut scanout_p99: f64 = 0.0;
    let mut per_output: BTreeMap<String, f64> = BTreeMap::new();
    let mut roles: BTreeMap<String, f64> = BTreeMap::new();
    let mut segments: BTreeMap<String, f64> = BTreeMap::new();
    let mut preparations: f64 = 0.0;
    // Instructions are summed over processes and kept only if all have them.
    let mut perf_unavailable = None;
    let mut perf_processes = 0;
    let mut perf_coverage: f64 = 1.0;
    for process in processes {
        if let Some(reason) = process["perf_unavailable"].as_str() {
            perf_unavailable.get_or_insert_with(|| reason.to_owned());
        } else if process.get("instructions").is_some() {
            perf_processes += 1;
            put(
                "instructions",
                process["instructions"].as_f64().unwrap_or(0.0),
            );
            put("cycles", process["cycles"].as_f64().unwrap_or(0.0));
            for (pmu, counts) in process["perf_by_pmu"].as_object().into_iter().flatten() {
                for kind in ["instructions", "cycles"] {
                    put(
                        &format!("pmu_{kind}[{pmu}]"),
                        counts[kind].as_f64().unwrap_or(0.0),
                    );
                }
            }
            perf_coverage = perf_coverage.min(process["perf_coverage"].as_f64().unwrap_or(1.0));
        }
        window_s = window_s.max(process["window_s"].as_f64().unwrap_or(0.0));
        preparations =
            preparations.max(process["source_preparations_total"].as_f64().unwrap_or(0.0));
        let window = process["window_s"].as_f64().unwrap_or(0.0);
        for (segment, presents) in process["segments"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            for (count, display) in presents
                .as_array()
                .into_iter()
                .flatten()
                .zip(process["displays"].as_array().into_iter().flatten())
            {
                let label = format!(
                    "fps_out{}_seg{segment}",
                    display["hz"].as_u64().unwrap_or(0)
                );
                // Thirds of the window, as `bench cell --hotplug` takes them.
                *segments.entry(label).or_default() +=
                    count.as_f64().unwrap_or(0.0) / (window / 3.0).max(1e-9);
            }
        }
        for thread in process["threads"].as_array().into_iter().flatten() {
            let cpu = thread["cpu_ns"].as_f64().unwrap_or(0.0);
            put("cpu_ns", cpu);
            put("timeslices", thread["timeslices"].as_f64().unwrap_or(0.0));
            put("user_ticks", thread["user_ticks"].as_f64().unwrap_or(0.0));
            put(
                "system_ticks",
                thread["system_ticks"].as_f64().unwrap_or(0.0),
            );
            put(
                "ctx_switches",
                thread["voluntary"].as_f64().unwrap_or(0.0)
                    + thread["involuntary"].as_f64().unwrap_or(0.0),
            );
            *roles
                .entry(role(thread["name"].as_str().unwrap_or("?")))
                .or_default() += cpu;
        }
        for (name, value) in process["counters"].as_object().into_iter().flatten() {
            put(name, value.as_f64().unwrap_or(0.0));
        }
        put(
            "allocations",
            process["allocations"].as_f64().unwrap_or(0.0),
        );
        for (index, display) in process["displays"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let count = display["presents"].as_f64().unwrap_or(0.0);
            presents += count;
            let hz = display["hz"].as_u64().unwrap_or(0);
            let delay = display["delay_ms"].as_u64().unwrap_or(0);
            let label = if delay > 0 {
                format!("out{hz}d{delay}")
            } else {
                format!("out{hz}")
            };
            let _ = index;
            put(&format!("{label}_presents"), count);
            // Per-output smoothness: the worst output decides the cell, but
            // which output it is matters for the diagnosis.
            for key in ["interval_p99_ms", "scanout_p99_ms"] {
                if let Some(value) = display[key].as_f64() {
                    let name = format!("{key}_{label}");
                    let slot = per_output.entry(name).or_default();
                    *slot = slot.max(value);
                }
            }
            put(
                &format!("{label}_iterations"),
                display["loop_iterations"].as_f64().unwrap_or(0.0),
            );
            if let Some(iterations) = display["non_frame_iterations"].as_f64() {
                put(&format!("{label}_non_frame_iterations"), iterations);
                put("non_frame_iterations_sim", iterations);
            }
            put(
                "loop_iterations_sim",
                display["loop_iterations"].as_f64().unwrap_or(0.0),
            );
            put(
                "idle_timeout_dispatches",
                display["idle_timeout_dispatches"].as_f64().unwrap_or(0.0),
            );
            put(
                "timeout_dispatches",
                display["timeout_dispatches"].as_f64().unwrap_or(0.0),
            );
            if let Some(mean) = display["age_mean_ms"].as_f64() {
                age.0 += mean * count;
                age.1 += count;
            }
            interval_p99 = interval_p99.max(display["interval_p99_ms"].as_f64().unwrap_or(0.0));
            age_p99 = age_p99.max(display["age_p99_ms"].as_f64().unwrap_or(0.0));
            scanout_p99 = scanout_p99.max(display["scanout_p99_ms"].as_f64().unwrap_or(0.0));
        }
    }
    let frames = presents.max(1.0);
    let window_s = window_s.max(1e-9);
    let raw = values.clone();
    let get = |key: &str| raw.get(key).copied().unwrap_or(0.0);
    let mut out = BTreeMap::new();
    out.insert("fps_total".into(), presents / window_s);
    out.insert("frames".into(), presents);
    out.insert("productions".into(), get("productions"));
    let mut fastest: f64 = 0.0;
    for (key, value) in &raw {
        if let Some(label) = key.strip_suffix("_presents") {
            fastest = fastest.max(value / window_s);
            out.insert(format!("fps_{label}"), value / window_s);
            out.insert(
                format!("iter_per_frame_{label}"),
                get(&format!("{label}_iterations")) / value.max(1.0),
            );
            if let Some(iterations) = raw.get(&format!("{label}_non_frame_iterations")) {
                out.insert(
                    format!("non_frame_iter_per_frame_{label}"),
                    iterations / value.max(1.0),
                );
            }
        }
    }
    out.insert("cpu_pct_core".into(), get("cpu_ns") / window_s / 1e7);
    out.insert("cpu_us_per_frame".into(), get("cpu_ns") / frames / 1e3);
    for (role, cpu) in roles {
        out.insert(format!("cpu_us_per_frame[{role}]"), cpu / frames / 1e3);
    }
    out.insert("handoffs_per_frame".into(), get("handoffs") / frames);
    out.insert(
        "control_wakes_per_frame".into(),
        get("control_wakes") / frames,
    );
    out.insert("iter_per_frame".into(), get("loop_iterations_sim") / frames);
    if let Some(iterations) = raw.get("non_frame_iterations_sim") {
        out.insert("non_frame_iter_per_frame".into(), iterations / frames);
    }
    out.insert(
        "poll_timeouts_per_frame".into(),
        get("idle_timeout_wakes") / frames,
    );
    out.insert(
        "platform_idle_timeouts_per_frame".into(),
        get("idle_timeout_dispatches") / frames,
    );
    out.insert("wakeups_per_frame".into(), get("timeslices") / frames);
    out.insert(
        "ctx_switches_per_frame".into(),
        get("ctx_switches") / frames,
    );
    out.insert("allocs_per_frame".into(), get("allocations") / frames);
    out.insert("fps_fastest".into(), fastest);
    out.insert("productions_per_s".into(), get("productions") / window_s);
    out.insert("services_per_s".into(), get("source_services") / window_s);
    out.insert(
        "renderer_lock_waits_per_frame".into(),
        get("renderer_lock_waits") / frames,
    );
    if preparations > 0.0 {
        out.insert("source_preparations_total".into(), preparations);
    }
    out.extend(segments);
    out.insert("productions_per_frame".into(), get("productions") / frames);
    out.insert(
        "compositions_per_frame".into(),
        get("compositions") / frames,
    );
    out.insert(
        "renderer_lock_wait_us_per_frame".into(),
        get("renderer_lock_wait_ns") / frames / 1e3,
    );
    if age.1 > 0.0 {
        out.insert("production_age_mean_ms".into(), age.0 / age.1);
    }
    out.insert("production_age_p99_ms".into(), age_p99);
    out.insert("present_interval_p99_ms".into(), interval_p99);
    // Raw data recorded before the scanout histogram has none; keep it absent.
    if scanout_p99 > 0.0 {
        out.insert("scanout_p99_ms".into(), scanout_p99);
    }
    out.insert(
        "renderer_lock_wait_produce_us_per_frame".into(),
        get("renderer_lock_wait_produce_ns") / frames / 1e3,
    );
    out.insert(
        "renderer_lock_wait_compose_us_per_frame".into(),
        get("renderer_lock_wait_compose_ns") / frames / 1e3,
    );
    out.extend(per_output);
    if perf_unavailable.is_none() && perf_processes == processes.len() && perf_processes > 0 {
        out.insert(
            "instructions_per_frame".into(),
            get("instructions") / frames,
        );
        out.insert("cycles_per_frame".into(), get("cycles") / frames);
        out.insert("ipc".into(), get("instructions") / get("cycles").max(1.0));
        out.insert("perf_coverage".into(), perf_coverage);
        // Where the work ran on a hybrid CPU: shares of instructions and
        // cycles per core PMU (cycles ≈ time on that core type).
        for (key, value) in &raw {
            for kind in ["instructions", "cycles"] {
                if let Some(pmu) = key
                    .strip_prefix(&format!("pmu_{kind}["))
                    .and_then(|rest| rest.strip_suffix(']'))
                {
                    out.insert(format!("{kind}_share[{pmu}]"), value / get(kind).max(1.0));
                }
            }
        }
    }
    // Kernel share of CPU time (stat ticks); instructions count user space only.
    let ticks = get("user_ticks") + get("system_ticks");
    if ticks > 0.0 {
        out.insert("cpu_kernel_share".into(), get("system_ticks") / ticks);
    }
    Metrics {
        values: out,
        perf_unavailable,
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

/// Median [min–max] of `key` over runs.
fn spread(runs: &[&Metrics], key: &str) -> Option<String> {
    let mut values: Vec<f64> = runs
        .iter()
        .filter_map(|run| run.values.get(key).copied())
        .collect();
    if values.is_empty() {
        return None;
    }
    let (min, max) = values
        .iter()
        .fold((f64::MAX, f64::MIN), |(a, b), v| (a.min(*v), b.max(*v)));
    let med = median(&mut values);
    Some(if (max - min).abs() < 1e-9 * med.abs().max(1.0) {
        format!("{med:.3}")
    } else {
        format!("{med:.3} [{min:.3}–{max:.3}]")
    })
}

const HEADLINE: [&str; 21] = [
    "fps_total",
    "fps_fastest",
    "cpu_pct_core",
    "cpu_us_per_frame",
    "instructions_per_frame",
    "handoffs_per_frame",
    "control_wakes_per_frame",
    "iter_per_frame",
    "platform_idle_timeouts_per_frame",
    "poll_timeouts_per_frame",
    "wakeups_per_frame",
    "ctx_switches_per_frame",
    "allocs_per_frame",
    "productions_per_s",
    "productions_per_frame",
    "renderer_lock_wait_us_per_frame",
    "compositions_per_frame",
    "production_age_mean_ms",
    "production_age_p99_ms",
    "present_interval_p99_ms",
    "scanout_p99_ms",
];

struct Record {
    phase: String,
    scene: String,
    config: String,
    topology: String,
    metrics: Metrics,
}

/// Paired `b`/`a` ratios of `key`: the i-th run of `b` against the i-th run
/// of `a` in run order (one ABBA block or one rotation round per pair).
fn paired_ratios(records: &[&Record], a: &str, b: &str, key: &str) -> Vec<f64> {
    let first: Vec<_> = records.iter().filter(|r| r.topology == a).collect();
    let second: Vec<_> = records.iter().filter(|r| r.topology == b).collect();
    first
        .iter()
        .zip(&second)
        .filter_map(|(a, b)| Some(b.metrics.values.get(key)? / a.metrics.values.get(key)?))
        .collect()
}

/// Metrics compared pairwise: CPU time, and user-space instructions that do
/// not depend on frequency (решение `shared/bench-instructions-per-frame`).
const RATIO_KEYS: [(&str, &str); 2] = [
    ("cpu_us_per_frame", "CPU per frame"),
    ("instructions_per_frame", "instructions per frame"),
];

/// Comparisons printed for a group, when both topologies ran in it.
/// `shared-b` names variant B in raw data recorded before it became `shared`.
const PAIRS: [(&str, &str); 4] = [
    ("window", "shared"),
    ("shared-old", "shared"),
    ("window", "shared-b"),
    ("shared-old", "shared-b"),
];

/// Structural parity expectations for Shared variant B, relative to the
/// ordinary presenter measured in the same group (research §3).
pub(crate) const EXPECT_HANDOFFS_PER_FRAME: f64 = 0.0;
pub(crate) const EXPECT_ITERATION_SLACK: f64 = 0.1;

fn group_median(group: &[&Record], topology: &str, key: &str) -> Option<f64> {
    let mut values: Vec<f64> = group
        .iter()
        .filter(|record| record.topology == topology)
        .filter_map(|record| record.metrics.values.get(key).copied())
        .collect();
    (!values.is_empty()).then(|| median(&mut values))
}

/// Production bound for N≥2 (research §3): productions per second at most
/// this factor of the fastest output's FPS.
pub(crate) const EXPECT_PRODUCTION_FACTOR: f64 = 1.05;

fn expectation_check(group: &[&Record]) -> Option<String> {
    let shared = ["shared-b", "shared"]
        .into_iter()
        .find(|topology| group.iter().any(|record| record.topology == *topology))?;
    let verdict = |ok: bool| if ok { "met" } else { "NOT met" };
    let median = |topology: &str, key: &str| group_median(group, topology, key);
    if let Some(preparations) = median(shared, "source_preparations_total")
        && let (Some(before), Some(during)) = (
            median(shared, "fps_out120_seg0"),
            median(shared, "fps_out120_seg1"),
        )
    {
        let added = median(shared, "fps_out144_seg1").unwrap_or(0.0);
        return Some(format!(
            "Hotplug ({shared}): the 120 Hz output {before:.2} FPS before the join, {during:.2} while \
             the 144 Hz output ({added:.2} FPS) was joined — {}; source preparations {preparations:.0} — {}.",
            verdict(during >= before * 0.99),
            verdict(preparations == 1.0),
        ));
    }
    let handoffs = median(shared, "handoffs_per_frame")?;
    let iterations = median(shared, "iter_per_frame")?;
    let window_iterations = median("window", "iter_per_frame")?;
    let allocs = median(shared, "allocs_per_frame")?;
    let window_allocs = median("window", "allocs_per_frame")?;
    let mut text = format!(
        "Variant-B expectations ({shared}): handoffs/frame {handoffs:.2} vs {EXPECT_HANDOFFS_PER_FRAME} — {}; \
         iterations/frame {iterations:.2} vs window {window_iterations:.2}+{EXPECT_ITERATION_SLACK} — {}; \
         allocations/frame {allocs:.1} vs window {window_allocs:.1} — {}.",
        verdict(handoffs <= EXPECT_HANDOFFS_PER_FRAME + 0.01),
        verdict(iterations <= window_iterations + EXPECT_ITERATION_SLACK),
        verdict(allocs <= window_allocs * 1.01),
    );
    let outputs = group
        .iter()
        .find(|record| record.topology == shared)
        .map_or(0, |record| {
            record
                .metrics
                .values
                .keys()
                .filter(|key| key.starts_with("iter_per_frame_"))
                .count()
        });
    if outputs >= 2
        && let (Some(productions), Some(fastest)) = (
            median(shared, "productions_per_s"),
            median(shared, "fps_fastest"),
        )
    {
        let wait = median(shared, "renderer_lock_wait_us_per_frame").unwrap_or(0.0);
        let _ = write!(
            text,
            " Productions/s {productions:.1} vs {EXPECT_PRODUCTION_FACTOR} × fastest FPS {fastest:.1} — {}; \
             renderer lock wait {wait:.1} µs/frame.",
            verdict(productions <= fastest * EXPECT_PRODUCTION_FACTOR),
        );
        // A slow output (acquire delay) must not slow the fast one.
        for key in ["fps_out120", "fps_out144"] {
            if let (Some(shared_fps), Some(window_fps)) =
                (median(shared, key), median("window", key))
            {
                let _ = write!(
                    text,
                    " {key} {shared_fps:.2} vs window {window_fps:.2} — {}.",
                    verdict(shared_fps >= window_fps * 0.99),
                );
            }
        }
    }
    Some(text)
}

fn summary(records: &[Record], args: &MatrixArgs) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Offscreen bench summary\n\nwarmup {:.0} s, window {:.0} s (b-n1: per phase), ABBA blocks {}, vblank jitter {} µs.\nValues: median [min–max] over runs. CPU = sum of all process threads (schedstat), bench monitor thread excluded. Instructions and cycles = user space only (perf_event_open, all threads but the monitor, summed over processes and core PMUs); perf_coverage < 1 means multiplexing.\n",
        args.warmup.as_secs_f64(),
        args.window.as_secs_f64(),
        args.blocks,
        args.jitter.as_micros()
    );
    let mut groups: BTreeMap<(String, String, String), Vec<&Record>> = BTreeMap::new();
    for record in records {
        groups
            .entry((
                record.phase.clone(),
                record.scene.clone(),
                record.config.clone(),
            ))
            .or_default()
            .push(record);
    }
    for ((phase, scene, config), group) in &groups {
        let _ = writeln!(out, "## {phase}: {scene} / {config}\n");
        let topologies: Vec<String> = {
            let mut names: Vec<_> = group.iter().map(|r| r.topology.clone()).collect();
            names.dedup();
            names.sort();
            names.dedup();
            names
        };
        let _ = writeln!(
            out,
            "| metric | {} |\n|---|{}",
            topologies
                .iter()
                .map(|t| format!(
                    "{t} (n={})",
                    group.iter().filter(|r| &r.topology == t).count()
                ))
                .collect::<Vec<_>>()
                .join(" | "),
            "---|".repeat(topologies.len())
        );
        let mut keys: Vec<String> = HEADLINE.iter().map(|k| (*k).to_owned()).collect();
        for record in group {
            for key in record.metrics.values.keys() {
                if !keys.contains(key) {
                    keys.push(key.clone());
                }
            }
        }
        for key in keys {
            let cells: Vec<String> = topologies
                .iter()
                .map(|topology| {
                    let runs: Vec<_> = group
                        .iter()
                        .filter(|r| &r.topology == topology)
                        .map(|r| &r.metrics)
                        .collect();
                    spread(&runs, &key).unwrap_or_else(|| "—".into())
                })
                .collect();
            let _ = writeln!(out, "| {key} | {} |", cells.join(" | "));
        }
        if let Some(check) = expectation_check(group) {
            let _ = writeln!(out, "\n{check}");
        }
        if let Some(reason) = group
            .iter()
            .find_map(|record| record.metrics.perf_unavailable.as_deref())
        {
            let _ = writeln!(out, "\ninstructions_per_frame unavailable: {reason}");
        }
        let rounded = |ratios: &[f64]| {
            ratios
                .iter()
                .map(|r| (r * 1000.0).round() / 1000.0)
                .collect::<Vec<_>>()
        };
        for (key, label) in RATIO_KEYS {
            for (a, b) in PAIRS {
                let ratios = paired_ratios(group, a, b, key);
                if ratios.is_empty() {
                    continue;
                }
                let mut sorted = ratios.clone();
                let med = median(&mut sorted);
                let _ = writeln!(
                    out,
                    "\nPaired {b}/{a} {label}: median {med:.3}, pairs {:?}",
                    rounded(&ratios)
                );
            }
            if topologies.len() == 1 && group.len() >= 2 {
                let ratios: Vec<f64> = group
                    .windows(2)
                    .filter_map(|pair| {
                        Some(pair[1].metrics.values.get(key)? / pair[0].metrics.values.get(key)?)
                    })
                    .collect();
                if !ratios.is_empty() {
                    let _ = writeln!(
                        out,
                        "\nA/A consecutive {label} ratios: {:?}",
                        rounded(&ratios)
                    );
                }
            }
        }
        out.push('\n');
    }
    out
}

fn baseline_plan<'plan>(
    args: &MatrixArgs,
    scenes: &'plan [Scene; 2],
    configs: &'plan [Config],
) -> Vec<Run<'plan>> {
    let mut plan = Vec::new();
    let window = args.window;
    if args.quick {
        for topology in [Topology::Window, Topology::Shared] {
            for config in [&configs[0], &configs[3]] {
                plan.push(Run {
                    phase: "smoke",
                    scene: &scenes[0],
                    config,
                    topology,
                    window,
                });
            }
        }
        return plan;
    }
    for topology in [Topology::Window; 4]
        .into_iter()
        .chain([Topology::Shared; 4])
    {
        plan.push(Run {
            phase: "aa",
            scene: &scenes[0],
            config: &configs[0],
            topology,
            window,
        });
    }
    for config in configs.iter().filter(|config| config.hotplug.is_none()) {
        for topology in abba(args.blocks) {
            plan.push(Run {
                phase: "abba",
                scene: &scenes[0],
                config,
                topology,
                window,
            });
        }
    }
    for config in [&configs[0], &configs[3]] {
        for topology in abba(1) {
            plan.push(Run {
                phase: "abba",
                scene: &scenes[1],
                config,
                topology,
                window,
            });
        }
    }
    plan
}

/// Rotation rounds over the three topologies. Alternating direction keeps
/// each topology's mean position equal (ABC CBA ...), like ABBA for two.
fn rotations(rounds: usize) -> Vec<Topology> {
    const ORDER: [Topology; 3] = [Topology::Window, Topology::Shared, Topology::SharedOld];
    (0..rounds)
        .flat_map(|round| {
            let mut order = ORDER;
            if round % 2 == 1 {
                order.reverse();
            }
            order
        })
        .collect()
}

/// One phase of a variant-B plan: rounds of the rotation (or of `only`) over
/// the given configurations.
struct Phase<'scene> {
    name: &'static str,
    scene: &'scene Scene,
    configs: &'static [usize],
    rounds: (usize, Duration),
    /// A single topology instead of the window/B/old rotation.
    only: Option<Topology>,
}

fn phases_plan<'plan>(phases: Vec<Phase<'plan>>, configs: &'plan [Config]) -> Vec<Run<'plan>> {
    let mut plan = Vec::new();
    for Phase {
        name: phase,
        scene,
        configs: config_indices,
        rounds: (rounds, window),
        only,
    } in phases
    {
        for &config in config_indices {
            let topologies = match only {
                Some(topology) => vec![topology; rounds],
                None => rotations(rounds),
            };
            for topology in topologies {
                plan.push(Run {
                    phase,
                    scene,
                    config: &configs[config],
                    topology,
                    window,
                });
            }
        }
    }
    plan
}

/// Variant B at one output against the ordinary presenter and the saved
/// pre-B Shared (baseline report, conclusion 7): structural counters
/// (2 runs × 10 s on heavy 1×cap60 and 1×cap180), CPU on the light scene
/// (8 rounds × 20 s on 1×cap60 and 1×cap180) and on the heavy scene
/// (16 rounds × 30 s on 1×cap60). `--quick` keeps one 3 s round per phase.
fn variant_b_plan<'plan>(
    args: &MatrixArgs,
    scenes: &'plan [Scene; 2],
    configs: &'plan [Config],
) -> Vec<Run<'plan>> {
    let quick = |rounds: usize, seconds: u64| {
        if args.quick {
            (1, Duration::from_secs(3))
        } else {
            (rounds, Duration::from_secs(seconds))
        }
    };
    let phase = |name, scene, configs, rounds| Phase {
        name,
        scene,
        configs,
        rounds,
        only: None,
    };
    phases_plan(
        vec![
            phase("structural", &scenes[0], &[0, 1], quick(2, 10)),
            phase("cpu-light", &scenes[1], &[0, 1], quick(8, 20)),
            phase("cpu-heavy", &scenes[0], &[0], quick(16, 30)),
        ],
        configs,
    )
}

/// Variant B at two outputs (120 + 144 Hz) against two ordinary processes
/// and the saved pre-B Shared (baseline report, recommendation 4):
/// structural counters, productions and renderer lock wait (2 rounds × 10 s
/// on heavy 2×cap60, 2×cap180 and 2×cap60 with acquire +50 ms on the 144 Hz
/// output), CPU (4 rounds × 20 s on heavy 2×cap60 and 2×cap180; 8 rounds ×
/// 20 s on light 2×cap60 and 2×cap180, where the old Shared lost to two
/// processes), then the hotplug scenario on B alone (2 runs × 15 s: the 144 Hz
/// output joins after a third of the window and leaves after two thirds).
/// `--quick` keeps one round per phase with 3 s windows (6 s for hotplug).
fn variant_b_two_plan<'plan>(
    args: &MatrixArgs,
    scenes: &'plan [Scene; 2],
    configs: &'plan [Config],
) -> Vec<Run<'plan>> {
    let rounds = |rounds: usize, seconds: u64, quick_seconds: u64| {
        if args.quick {
            (1, Duration::from_secs(quick_seconds))
        } else {
            (rounds, Duration::from_secs(seconds))
        }
    };
    let phase = |name, scene, configs, rounds| Phase {
        name,
        scene,
        configs,
        rounds,
        only: None,
    };
    phases_plan(
        vec![
            phase("structural", &scenes[0], &[2, 3, 4], rounds(2, 10, 3)),
            phase("cpu-heavy", &scenes[0], &[2, 3], rounds(4, 20, 3)),
            phase("cpu-light", &scenes[1], &[2, 3], rounds(8, 20, 3)),
            Phase {
                only: Some(Topology::Shared),
                ..phase("hotplug", &scenes[0], &[5], rounds(2, 15, 6))
            },
        ],
        configs,
    )
}

pub(crate) fn run(args: &MatrixArgs) -> Result<()> {
    ensure!(
        args.old_bin.as_deref().is_some_and(Path::is_file),
        "bench matrix needs --old-bin PATH to a saved binary with the window topology"
    );
    std::fs::create_dir_all(&args.out)?;
    let heavy = args.out.join("scene-heavy");
    super::scene::write_heavy(&heavy)?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes");
    let scenes = [
        Scene {
            label: "heavy",
            path: heavy,
            presentation: "source",
        },
        Scene {
            label: "layered-anchors",
            path: fixtures.join("layered-anchors"),
            presentation: "fixed",
        },
    ];
    let configs = configs();
    let plan = match args.plan {
        Plan::Baseline => baseline_plan(args, &scenes, &configs),
        Plan::VariantBN1 => variant_b_plan(args, &scenes, &configs),
        Plan::VariantBN2 => variant_b_two_plan(args, &scenes, &configs),
    };
    let raw_path = args.out.join("raw.jsonl");
    let mut raw = std::fs::File::create(&raw_path)?;
    let log = args.out.join("cells.log");
    let mut records = Vec::new();
    let started = Instant::now();
    for (index, run) in plan.iter().enumerate() {
        eprintln!(
            "[{}/{}] {:>5.0}s {} {} {} {}",
            index + 1,
            plan.len(),
            started.elapsed().as_secs_f64(),
            run.phase,
            run.scene.label,
            run.config.id,
            run.topology.name()
        );
        let processes = execute(args, run, &log).with_context(|| {
            format!(
                "run {} {} {}",
                run.scene.label,
                run.config.id,
                run.topology.name()
            )
        })?;
        let metrics = metrics(&processes);
        writeln!(
            raw,
            "{}",
            json!({
                "order": index,
                "phase": run.phase,
                "scene": run.scene.label,
                "config": run.config.id,
                "topology": run.topology.name(),
                "processes": processes,
                "metrics": metrics.values,
            })
        )?;
        raw.flush()?;
        records.push(Record {
            phase: run.phase.into(),
            scene: run.scene.label.into(),
            config: run.config.id.into(),
            topology: run.topology.name().into(),
            metrics,
        });
    }
    let text = summary(&records, args);
    std::fs::write(args.out.join("summary.md"), &text)?;
    println!("{text}");
    eprintln!(
        "matrix finished in {:.0} s; raw data {}",
        started.elapsed().as_secs_f64(),
        raw_path.display()
    );
    if records.is_empty() {
        bail!("empty plan");
    }
    Ok(())
}

/// Rebuilds summary.md from an existing raw.jsonl.
pub(crate) fn resummarize(out: &Path, args: &MatrixArgs) -> Result<()> {
    let text = std::fs::read_to_string(out.join("raw.jsonl"))?;
    let records: Vec<Record> = text
        .lines()
        .map(|line| -> Result<Record> {
            let value: Value = serde_json::from_str(line)?;
            let processes: Vec<Value> = value["processes"].as_array().cloned().unwrap_or_default();
            Ok(Record {
                phase: value["phase"].as_str().unwrap_or("?").into(),
                scene: value["scene"].as_str().unwrap_or("?").into(),
                config: value["config"].as_str().unwrap_or("?").into(),
                topology: value["topology"].as_str().unwrap_or("?").into(),
                metrics: metrics(&processes),
            })
        })
        .collect::<Result<_>>()?;
    let text = summary(&records, args);
    std::fs::write(out.join("summary.md"), &text)?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    fn process(presents: u64, perf: serde_json::Value) -> serde_json::Value {
        let mut value = json!({
            "window_s": 1.0,
            "displays": [{"hz": 120, "delay_ms": 0, "presents": presents}],
        });
        value
            .as_object_mut()
            .expect("an object literal")
            .extend(perf.as_object().expect("an object literal").clone());
        value
    }

    /// Two-process runs sum instructions over processes; one process without
    /// perf drops the metric and keeps the reason.
    #[test]
    fn instructions_sum_over_processes_or_report_why_not() {
        let both = super::metrics(&[
            process(
                100,
                json!({"instructions": 1000, "cycles": 4000, "perf_coverage": 1.0}),
            ),
            process(
                100,
                json!({"instructions": 3000, "cycles": 4000, "perf_coverage": 0.9}),
            ),
        ]);
        assert_eq!(both.values["instructions_per_frame"], 20.0);
        assert_eq!(both.values["cycles_per_frame"], 40.0);
        assert_eq!(both.values["ipc"], 0.5);
        assert_eq!(both.values["perf_coverage"], 0.9);
        assert_eq!(both.perf_unavailable, None);

        let partial = super::metrics(&[
            process(100, json!({"instructions": 1000, "cycles": 4000})),
            process(100, json!({"perf_unavailable": "denied"})),
        ]);
        assert!(!partial.values.contains_key("instructions_per_frame"));
        assert_eq!(partial.perf_unavailable.as_deref(), Some("denied"));

        // Raw data recorded before the metric: absent, no reason.
        let old = super::metrics(&[process(100, json!({}))]);
        assert!(!old.values.contains_key("instructions_per_frame"));
        assert_eq!(old.perf_unavailable, None);
    }
}
