//! Offscreen bench (feature `bench`): real presenters on synthetic outputs.
//!
//! `wallarium bench matrix --out DIR --old-bin PATH [--quick]
//! [--plan baseline|b-n1|b-n2]` compares Shared with the saved binary's window
//! topology. The b-n1 and b-n2 plans also use the saved binary's pre-B Shared
//! topology. The b-n2 plan adds hotplug.
//! `bench cell ...` is the per-process worker; `--video-hwdec PATH` gives it
//! the VA-API decode helper (decision `video/vaapi-helper-install-binary`),
//! `--shader-worker PATH` with `--script-worker PATH` loads any Workshop scene,
//! `--monitor SOURCE` feeds its spectrum. Its JSON names what was measured:
//! `live_scripts` (the scene ran its SceneScript), `reads_spectrum` (its passes
//! or scripts read the spectrum), `spectrum_source` (what fed it, `null` for
//! silence) and `window_monotonic_s` (the window on `CLOCK_MONOTONIC`, to cut
//! it out of a `perf record -k CLOCK_MONOTONIC`). `bench scene DIR` writes the
//! synthetic heavy scene. `bench summary --out DIR` rebuilds the summary.
use anyhow::{Context, Result, bail};
use std::{path::PathBuf, time::Duration};

pub(crate) mod alloc;
mod cell;
mod matrix;
mod memory;
mod perf;
pub(crate) mod scene;
mod threads;

fn seconds(value: &str) -> Result<Duration> {
    Ok(Duration::from_secs_f64(value.parse()?))
}

pub(crate) fn cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args
        .next()
        .context("bench command: matrix|cell|scene|summary")?;
    let mut topology = cell::Topology::Shared;
    let mut scene_path = None;
    let mut outputs = Vec::new();
    let mut warmup = Duration::from_secs(5);
    let mut window = Duration::from_secs(20);
    let mut jitter = Duration::from_micros(200);
    let mut out = None;
    let mut quick = false;
    let mut blocks = 2;
    let mut presentation = crate::presentation::Mode::Source;
    let mut plan = matrix::Plan::Baseline;
    let mut old_bin = None;
    let mut hotplug = None;
    let mut size = cell::SIZE;
    let mut divisor = None;
    let mut assets = None;
    let mut script_worker = None;
    let mut shader_worker = None;
    let mut monitor = None;
    let mut video_hwdec = None;
    let mut rate = wlr_control::protocol::PlaybackRate::NORMAL;
    while let Some(arg) = args.next() {
        if arg == "--quick" {
            quick = true;
            continue;
        }
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--topology" => topology = cell::Topology::parse(&value)?,
            "--scene" => scene_path = Some(PathBuf::from(value)),
            "--output" => outputs.push(cell::OutputArg::parse(&value)?),
            "--warmup" => warmup = seconds(&value)?,
            "--window" => window = seconds(&value)?,
            "--jitter-us" => jitter = Duration::from_micros(value.parse()?),
            "--out" => out = Some(PathBuf::from(value)),
            "--blocks" => blocks = value.parse()?,
            "--plan" => plan = matrix::Plan::parse(&value)?,
            "--old-bin" => old_bin = Some(PathBuf::from(value)),
            "--hotplug" => hotplug = Some(value.parse()?),
            "--size" => size = cell::parse_size(&value)?,
            "--divisor" => divisor = Some(value.parse()?),
            "--assets" => assets = Some(PathBuf::from(value)),
            "--script-worker" => script_worker = Some(PathBuf::from(value)),
            "--shader-worker" => shader_worker = Some(PathBuf::from(value)),
            "--monitor" => monitor = Some(value),
            "--video-hwdec" => video_hwdec = Some(PathBuf::from(value)),
            "--rate" => {
                rate = wlr_control::protocol::PlaybackRate::from_f64(value.parse()?)
                    .map_err(|error| anyhow::anyhow!("--rate: {error}"))?;
            }
            "--presentation" => {
                presentation = crate::presentation::Mode::parse(&value)
                    .map_err(|error| anyhow::anyhow!(error))?;
            }
            other => bail!("unknown bench argument {other:?}"),
        }
    }
    for (key, given) in [
        ("--video-hwdec", video_hwdec.is_some()),
        ("--shader-worker", shader_worker.is_some()),
        ("--monitor", monitor.is_some()),
    ] {
        if given && command != "cell" {
            bail!("{key} is only valid for bench cell");
        }
    }
    match command.as_str() {
        "cell" => {
            // The installed service's decode path: VA-API through the
            // installation's helper, as `--video-hwdec` in `main`.
            if let Some(helper) = &video_hwdec {
                crate::video::use_hwdec_helper(helper);
            }
            match topology {
                cell::Topology::Window | cell::Topology::SharedOld => bail!(
                    "{} topology is available only in the old binary. Run it through `bench matrix --old-bin PATH`",
                    topology.name()
                ),
                cell::Topology::Shared => {}
            }
            let value = cell::run(&cell::CellArgs {
                scene: scene_path.context("--scene required")?,
                outputs,
                warmup,
                window,
                jitter,
                presentation,
                divisor,
                assets,
                script_worker,
                shader_worker,
                monitor,
                hotplug,
                size,
                rate,
            })?;
            println!("BENCH_CELL {value}");
            Ok(())
        }
        "scene" => scene::write_heavy(&scene_path.or(out).context("--out DIR required")?),
        "matrix" | "summary" => {
            let (warmup, window) = if quick && command == "matrix" {
                (Duration::from_secs(1), Duration::from_secs(3))
            } else {
                (warmup, window)
            };
            let args = matrix::MatrixArgs {
                out: out.context("--out DIR required")?,
                warmup,
                window,
                blocks,
                quick,
                jitter,
                plan,
                old_bin,
            };
            if command == "matrix" {
                matrix::run(&args)
            } else {
                matrix::resummarize(&args.out.clone(), &args)
            }
        }
        other => bail!("unknown bench command {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::cell::{CellArgs, OutputArg, run};
    use std::time::Duration;

    const WINDOW: Duration = Duration::from_millis(1500);

    fn run_cell(
        outputs: Vec<OutputArg>,
        window: Duration,
        hotplug: Option<usize>,
    ) -> serde_json::Value {
        let scene = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/scenes/layered-anchors");
        run(&CellArgs {
            scene,
            outputs,
            warmup: Duration::from_millis(300),
            window,
            jitter: Duration::ZERO,
            presentation: crate::presentation::Mode::Fixed,
            divisor: None,
            assets: None,
            script_worker: None,
            shader_worker: None,
            monitor: None,
            hotplug,
            size: super::cell::SIZE,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        })
        .expect("bench cell")
    }

    fn output(hz: u32, cap: u32, delay_ms: u64) -> OutputArg {
        OutputArg { hz, cap, delay_ms }
    }

    fn get(metrics: &super::matrix::Metrics, key: &str) -> f64 {
        metrics.values[key]
    }

    /// The facts of the output of `hz` in a cell.
    fn display(cell: &serde_json::Value, hz: u32) -> &serde_json::Value {
        cell["displays"]
            .as_array()
            .expect("bench cell displays")
            .iter()
            .find(|display| display["hz"].as_u64() == Some(u64::from(hz)))
            .expect("the output in the bench cell")
    }

    fn fact(facts: &serde_json::Value, key: &str) -> f64 {
        facts[key]
            .as_f64()
            .unwrap_or_else(|| panic!("{key} in {facts}"))
    }

    /// Outside frames only the source's service and the rate meter wake the loop
    /// of an output. Returns the wakes for a service.
    fn service_wakes(facts: &serde_json::Value, label: &str) -> f64 {
        let service = fact(facts, "service_iterations");
        assert_eq!(
            fact(facts, "non_frame_iterations"),
            service,
            "{label}: only a service wakes the loop outside frames"
        );
        service
    }

    /// The loop of an output asks for its frames at `fps` or more. A busy machine
    /// shows fewer, which says nothing of the pacing.
    fn assert_paces(facts: &serde_json::Value, fps: f64, label: &str) {
        let (planned, frames) = (fact(facts, "planned_fps"), fact(facts, "planned_frames"));
        eprintln!("{label}: paces {frames} frames at {planned:.2} FPS");
        assert!(frames >= 20.0, "{label}: only {frames} frames to judge by");
        assert!(
            planned >= fps,
            "{label}: paces frames at {planned:.2} FPS, expected at least {fps:.2}"
        );
    }

    fn print_output_metrics(metrics: &super::matrix::Metrics, hz: u32, cap: u32) {
        let label = format!("out{hz}");
        let scanout = metrics
            .values
            .get(&format!("scanout_p99_ms_{label}"))
            .map_or_else(|| "n/a".to_owned(), |p99| format!("{p99:.3} ms"));
        eprintln!(
            "{hz} Hz cap{cap}: {:.2} FPS, {:.3} iterations/frame, \
             {:.3} non-frame iterations/frame, scanout p99 {scanout}",
            get(metrics, &format!("fps_{label}")),
            get(metrics, &format!("iter_per_frame_{label}")),
            get(metrics, &format!("non_frame_iter_per_frame_{label}")),
        );
    }

    #[test]
    fn cell_only_keys_are_refused_elsewhere() {
        for command in ["matrix", "scene", "summary"] {
            for key in ["--video-hwdec", "--shader-worker", "--monitor"] {
                let error = super::cli(
                    [command, key, "/nonexistent"]
                        .map(str::to_owned)
                        .into_iter(),
                )
                .unwrap_err()
                .to_string();
                assert_eq!(
                    error,
                    format!("{key} is only valid for bench cell"),
                    "{command}"
                );
            }
        }
    }

    #[test]
    fn a_missing_worker_is_refused_with_its_key_and_path() {
        for key in ["--shader-worker", "--script-worker"] {
            let scene = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/scenes/layered-anchors"
            );
            let args = [
                "cell",
                "--scene",
                scene,
                "--output",
                "60:60",
                key,
                "/nonexistent/worker",
            ];
            let error = super::cli(args.map(str::to_owned).into_iter()).unwrap_err();
            assert_eq!(error.to_string(), format!("{key} /nonexistent/worker"));
        }
    }

    #[test]
    fn window_cell_requires_the_old_binary() {
        let error = super::cli(
            ["cell", "--topology", "window"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("only in the old binary"),
            "{error:#}"
        );
    }

    /// The synchronous path can combine callback receipt and present. The
    /// timer-only divisor requests the callback with present. Work outside the
    /// frame phases is gated separately. A loaded machine loses frames and leaves
    /// services to a wake; `one_output_adds_no_service_wakeups` and
    /// `a_cap_without_feedback_takes_few_wakeups_a_frame` hold the exact counts
    /// and the whole rate on model time.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn variant_b_one_output_keeps_the_frame_structure() {
        for (hz, cap, frame_phases) in [(120, 180, 1.0), (60, 60, 1.0), (120, 60, 3.0)] {
            let label = format!("{hz} Hz cap{cap}");
            let run = run_cell(vec![output(hz, cap, 0)], WINDOW, None);
            let variant_b = super::matrix::metrics(std::slice::from_ref(&run));
            print_output_metrics(&variant_b, hz, cap);
            assert_eq!(
                get(&variant_b, "handoffs_per_frame"),
                super::matrix::EXPECT_HANDOFFS_PER_FRAME,
                "{hz} Hz cap{cap}"
            );
            let iterations = get(&variant_b, "iter_per_frame");
            assert!(
                iterations <= frame_phases + super::matrix::EXPECT_ITERATION_SLACK,
                "{hz} Hz cap{cap}: {iterations} iterations per frame"
            );
            assert_eq!(get(&variant_b, "poll_timeouts_per_frame"), 0.0);
            let facts = display(&run, hz);
            let wakes = service_wakes(facts, &label);
            let services = fact(&run["counters"], "source_services");
            // The window's edge may part a wake from its service.
            assert!(
                wakes <= services + 1.0,
                "{label}: {wakes} wakes for {services} services"
            );
            // One production per frame, counted over whole frames: a window
            // edge can fall between a frame's production and its present, so
            // the counts may differ by that one frame, never more.
            let (productions, frames) = (get(&variant_b, "productions"), get(&variant_b, "frames"));
            assert!(
                (productions - frames).abs() <= 1.0,
                "{hz} Hz cap{cap}: {productions} productions for {frames} frames"
            );
            assert_paces(facts, f64::from(hz.min(cap)) * 0.97, &label);
        }
    }

    /// N=2 (research §3): no handoffs on the frame path, productions and
    /// source services at the fastest output's rate, not the sum of both.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn two_outputs_produce_at_the_fastest_rate_without_handoffs() {
        let run = run_cell(vec![output(120, 180, 0), output(144, 180, 0)], WINDOW, None);
        let two = super::matrix::metrics(std::slice::from_ref(&run));
        for hz in [120, 144] {
            print_output_metrics(&two, hz, 180);
        }
        for hz in [120, 144] {
            let iterations = get(&two, &format!("iter_per_frame_out{hz}"));
            assert!(
                iterations <= 2.0,
                "{hz} Hz cap180: {iterations:.3} iterations per frame, expected at most 2"
            );
        }
        assert_eq!(get(&two, "handoffs_per_frame"), 0.0);
        assert_paces(display(&run, 144), 140.0, "144 Hz cap180");
        let fastest = get(&two, "fps_fastest");
        let productions = get(&two, "productions_per_s");
        // At the rate of the faster one 144 of 264 frames are produced. Late
        // frames meet less often: a loaded machine came to 62 %.
        // `two_outputs_produce_at_the_rate_of_the_faster_one` holds the exact
        // rate on model time.
        let share = productions / get(&two, "fps_total");
        assert!(
            share <= 0.75,
            "{share:.2} of the frames of both outputs are produced"
        );
        let services = get(&two, "services_per_s");
        assert!(
            services <= fastest * super::matrix::EXPECT_PRODUCTION_FACTOR,
            "{services} services/s for the fastest {fastest} FPS"
        );
        assert_eq!(get(&two, "poll_timeouts_per_frame"), 0.0);
        eprintln!(
            "N=2 cap180: {productions:.1} productions/s, fastest {fastest:.1} FPS, \
             {:.2} iterations/frame, renderer lock wait {:.1} µs/frame",
            get(&two, "iter_per_frame"),
            get(&two, "renderer_lock_wait_us_per_frame")
        );
    }

    /// Two equally fast outputs (2×cap60, 120+144 Hz) on the real loops: apart
    /// from frames and the rate meter they wake only for the source's service,
    /// and one of them for each. On a loaded machine a late frame leaves its
    /// service to a wake; `service_wakeups` shows on model time that punctual
    /// frames do not. The iterations a frame itself takes depend on when the
    /// machine runs them; `a_cap_without_feedback_takes_few_wakeups_a_frame` of
    /// the schedule bounds them on model time.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn equally_fast_outputs_wake_once_for_a_service() {
        let cell = run_cell(
            vec![output(120, 60, 0), output(144, 60, 0)],
            Duration::from_secs(3),
            None,
        );
        let mut wakes = 0.0;
        for hz in [120, 144] {
            let facts = display(&cell, hz);
            let non_frame = fact(facts, "non_frame_iterations");
            let service = fact(facts, "service_iterations");
            let ticks = fact(facts, "rate_tick_iterations");
            let iterations = (fact(facts, "loop_iterations") - non_frame - ticks)
                / fact(facts, "presents").max(1.0);
            eprintln!(
                "{hz} Hz cap60: {iterations:.3} frame iterations/frame, \
                 {non_frame} without frame work, {service} of them for a service, {ticks} rate ticks"
            );
            wakes += service_wakes(facts, &format!("{hz} Hz cap60"));
        }
        let services = fact(&cell["counters"], "source_services");
        // The window's edges may part a wake from its service on each output.
        assert!(
            wakes <= services + 2.0,
            "{wakes} wakes for {services} services"
        );
    }

    /// A slow output (acquire +50 ms) neither slows the fast one nor adds
    /// productions.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_slow_output_does_not_slow_the_fast_one() {
        let cell = run_cell(
            vec![output(120, 60, 0), output(144, 60, 50)],
            Duration::from_millis(1500),
            None,
        );
        // Waiting for the slow output would stretch an interval of the fast one
        // for each of its frames, a quarter of them. A busy machine delays a
        // few frames, which moves a mean or a count but neither quantile.
        let fast = display(&cell, 120);
        let frame = 1000.0 / 60.0;
        let (median, p90) = (fact(fast, "interval_p50_ms"), fact(fast, "interval_p90_ms"));
        eprintln!("the fast output: interval p50 {median:.1} ms, p90 {p90:.1} ms");
        assert!(
            median <= frame * 1.1 && p90 <= frame * 1.5,
            "the fast output keeps its rate: interval p50 {median:.1} ms, p90 {p90:.1} ms"
        );
        let two = super::matrix::metrics(&[cell]);
        let slow = get(&two, "fps_out144d50");
        assert!((10.0..=25.0).contains(&slow), "the slow output: {slow}");
        let productions = get(&two, "productions_per_s");
        let fast = get(&two, "fps_out120");
        assert!(
            productions <= fast * super::matrix::EXPECT_PRODUCTION_FACTOR,
            "{productions} productions/s for the fast {fast} FPS"
        );
    }

    /// Hotplug: an output joins the running group after a third of the window
    /// and leaves after two thirds. The other output's rate does not drop and
    /// the source is prepared once for the whole run.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn an_output_joins_and_leaves_without_restarting_the_source() {
        // At 60:60 there is no multi-refresh floor to reduce the solo rate.
        // The joining 144 Hz output uses the exact-cap grid.
        let cell = run_cell(
            vec![output(60, 60, 0), output(144, 60, 0)],
            Duration::from_secs(3),
            Some(1),
        );
        let paces = &cell["segment_paces"];
        for (segment, label) in ["runs alone", "keeps its rate", "keeps it after"]
            .into_iter()
            .enumerate()
        {
            let label = format!("the first output {label}");
            assert_paces(&paces[segment][0], 58.2, &label);
        }
        assert_paces(&paces[1][1], 40.0, "the joined output presents");
        let hotplug = super::matrix::metrics(&[cell]);
        assert_eq!(get(&hotplug, "fps_out144_seg0"), 0.0, "not joined yet");
        assert!(
            get(&hotplug, "fps_out144_seg2") <= 2.0,
            "the output left: {}",
            get(&hotplug, "fps_out144_seg2")
        );
        assert_eq!(get(&hotplug, "source_preparations_total"), 1.0);
    }
}
