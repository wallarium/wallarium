//! Offscreen bench (feature `bench`): real presenters on synthetic outputs.
//!
//! `wallarium bench matrix --out DIR --old-bin PATH [--quick]
//! [--plan baseline|b-n1|b-n2]` compares Shared with the saved binary's window
//! topology. The b-n1 and b-n2 plans also use the saved binary's pre-B Shared
//! topology. The b-n2 plan adds hotplug.
//! `bench cell ...` is the per-process worker; `--video-hwdec PATH` gives it
//! the VA-API decode helper (decision `video/vaapi-helper-install-binary`). `bench scene DIR` writes the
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
    if video_hwdec.is_some() && command != "cell" {
        bail!("--video-hwdec is only valid for bench cell");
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

    // Allow occasional updates between frame phases within the sample window.
    const NON_FRAME_ITERATIONS_PER_FRAME: f64 = 0.02;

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
            hotplug,
            size: super::cell::SIZE,
            rate: wlr_control::protocol::PlaybackRate::NORMAL,
        })
        .expect("bench cell")
    }

    fn cell_with(
        outputs: Vec<OutputArg>,
        window: Duration,
        hotplug: Option<usize>,
    ) -> super::matrix::Metrics {
        super::matrix::metrics(&[run_cell(outputs, window, hotplug)])
    }

    fn cell(outputs: Vec<OutputArg>) -> super::matrix::Metrics {
        cell_with(outputs, Duration::from_millis(1500), None)
    }

    fn output(hz: u32, cap: u32, delay_ms: u64) -> OutputArg {
        OutputArg { hz, cap, delay_ms }
    }

    fn get(metrics: &super::matrix::Metrics, key: &str) -> f64 {
        metrics.values[key]
    }

    fn output_cadence(value: &serde_json::Value, hz: u32) -> f64 {
        let display = value["displays"]
            .as_array()
            .expect("bench cell displays")
            .iter()
            .find(|display| {
                display["hz"].as_u64() == Some(u64::from(hz))
                    && display["delay_ms"].as_u64() == Some(0)
            })
            .expect("undelayed output in bench cell");
        let interval = display["interval_mean_ms"]
            .as_f64()
            .expect("mean present interval for output");
        assert!(
            interval > 0.0,
            "{hz} Hz: mean present interval {interval} ms"
        );
        1000.0 / interval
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
    fn the_decode_helper_is_a_cell_argument_only() {
        for command in ["matrix", "scene", "summary"] {
            let error = super::cli(
                [command, "--video-hwdec", "/nonexistent/wlr-video-hwdec"]
                    .into_iter()
                    .map(str::to_owned),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("only valid for bench cell"),
                "{command}: {error:#}"
            );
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
    /// timer-only divisor requests the callback with present. Gate work
    /// outside the frame phases separately.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn variant_b_one_output_keeps_the_frame_structure() {
        for (hz, cap, frame_phases) in [(120, 180, 1.0), (60, 60, 1.0), (120, 60, 3.0)] {
            let variant_b = cell(vec![output(hz, cap, 0)]);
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
            let non_frame = get(&variant_b, &format!("non_frame_iter_per_frame_out{hz}"));
            assert!(
                non_frame <= NON_FRAME_ITERATIONS_PER_FRAME,
                "{hz} Hz cap{cap}: {non_frame} iterations without frame work per frame"
            );
            // One production per frame, counted over whole frames: a window
            // edge can fall between a frame's production and its present, so
            // the counts may differ by that one frame, never more.
            let (productions, frames) = (get(&variant_b, "productions"), get(&variant_b, "frames"));
            assert!(
                (productions - frames).abs() <= 1.0,
                "{hz} Hz cap{cap}: {productions} productions for {frames} frames"
            );
            // Five SwiftShader sim runs at 120 Hz cap60 reached 54.67–55.33 FPS
            // with a 25 ms scanout p99. With no presentation feedback, the
            // floor used to start at the previous present's return, adding
            // render time to the nominal frame period.
            let fps = get(&variant_b, "fps_total");
            let min_fps = f64::from(hz.min(cap)) * 0.97;
            assert!(
                fps >= min_fps,
                "{hz} Hz cap{cap}: {fps:.2} FPS, expected at least {min_fps:.2}"
            );
        }
    }

    /// N=2 (research §3): no handoffs on the frame path, productions and
    /// source services at the fastest output's rate, not the sum of both.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn two_outputs_produce_at_the_fastest_rate_without_handoffs() {
        let two = cell(vec![output(120, 180, 0), output(144, 180, 0)]);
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
        let fastest = get(&two, "fps_fastest");
        assert!(
            fastest >= 140.0,
            "the 144 Hz output reaches its rate: {fastest}"
        );
        let productions = get(&two, "productions_per_s");
        assert!(
            productions <= fastest * super::matrix::EXPECT_PRODUCTION_FACTOR,
            "{productions} productions/s for the fastest {fastest} FPS"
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

    /// Two equally fast outputs (2×cap60, 120+144 Hz): the service wakeup
    /// stays with the output whose frames service. Callback requests and
    /// receipts may wake either output before it can present.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn equally_fast_outputs_add_no_service_wakeups() {
        let two = cell_with(
            vec![output(120, 60, 0), output(144, 60, 0)],
            Duration::from_secs(3),
            None,
        );
        for hz in [120, 144] {
            print_output_metrics(&two, hz, 60);
        }
        // Five exclusive SwiftShader sim runs peaked at 2.867 and 2.617
        // iterations per frame. The bounds include window edges and jitter.
        // At 120 Hz the whole divisor now requests with present. At 144 Hz
        // the exact cap still allows a separate callback-request iteration.
        for (hz, third_phase_slack) in [(120, 0.92), (144, 0.67)] {
            let label = format!("out{hz}");
            let iterations = get(&two, &format!("iter_per_frame_{label}"));
            let max_iterations = 2.0 + third_phase_slack;
            assert!(
                iterations <= max_iterations,
                "{hz} Hz cap60: {iterations:.3} iterations per frame, expected at most {max_iterations:.2}"
            );
            let non_frame = get(&two, &format!("non_frame_iter_per_frame_{label}"));
            assert!(
                non_frame <= super::matrix::EXPECT_ITERATION_SLACK / 2.0,
                "{label}: {non_frame} iterations without frame work per frame"
            );
        }
        let non_frame = get(&two, "non_frame_iter_per_frame");
        assert!(
            non_frame <= NON_FRAME_ITERATIONS_PER_FRAME,
            "{non_frame} iterations without frame work per frame across both outputs"
        );
    }

    /// A slow output (acquire +50 ms) neither slows the fast one nor adds
    /// productions.
    #[test]
    #[ignore = "needs a Vulkan GPU; run with --features bench -- --ignored"]
    fn a_slow_output_does_not_slow_the_fast_one() {
        let window = Duration::from_millis(1500);
        let two = run_cell(vec![output(120, 60, 0), output(144, 60, 50)], window, None);
        let one = run_cell(vec![output(120, 60, 0)], window, None);
        // Mean intervals compare cadence without quantizing each window to
        // whole frames. Retain the original tolerance of one frame per window.
        let fast_cadence = output_cadence(&two, 120);
        let alone_cadence = output_cadence(&one, 120);
        let two = super::matrix::metrics(&[two]);
        let one = super::matrix::metrics(&[one]);
        let fast = get(&two, "fps_out120");
        let alone = get(&one, "fps_out120");
        assert!(
            fast_cadence >= alone_cadence - 1.0 / 1.5,
            "the fast output keeps its rate: {fast_cadence:.2} vs {alone_cadence:.2} FPS alone \
             (window counts: {fast:.2} vs {alone:.2} FPS)"
        );
        let slow = get(&two, "fps_out144d50");
        assert!((10.0..=25.0).contains(&slow), "the slow output: {slow}");
        let productions = get(&two, "productions_per_s");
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
        let hotplug = cell_with(
            vec![output(60, 60, 0), output(144, 60, 0)],
            Duration::from_secs(3),
            Some(1),
        );
        let [before, during, after] =
            ["seg0", "seg1", "seg2"].map(|segment| get(&hotplug, &format!("fps_out60_{segment}")));
        assert!(before >= 58.0, "the first output runs alone: {before}");
        assert!(
            during >= before * 0.97 && after >= before * 0.97,
            "the first output keeps its rate: {before} {during} {after}"
        );
        assert_eq!(get(&hotplug, "fps_out144_seg0"), 0.0, "not joined yet");
        assert!(
            get(&hotplug, "fps_out144_seg1") >= 40.0,
            "the joined output presents: {}",
            get(&hotplug, "fps_out144_seg1")
        );
        assert!(
            get(&hotplug, "fps_out144_seg2") <= 2.0,
            "the output left: {}",
            get(&hotplug, "fps_out144_seg2")
        );
        assert_eq!(get(&hotplug, "source_preparations_total"), 1.0);
    }
}
