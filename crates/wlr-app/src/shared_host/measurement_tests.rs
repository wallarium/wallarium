//! The measured run on synthetic endpoints and clocks: windows, identities,
//! continuity and export; no GPU, no compositor.
use super::*;

fn domain() -> ClockDomain {
    ClockDomain {
        boot_id: [1; 16],
        namespace_dev: 2,
        namespace_ino: 3,
        monotonic_offset_ns: 0,
        boottime_offset_ns: 0,
    }
}
fn stamp(ns: u64) -> MonotonicStamp {
    MonotonicStamp::from_clock_monotonic_ns(domain(), ns)
}

/// An independent output's probe reports nothing before the surface
/// is bound and the source known; then a submission bound to the visual
/// and source identity, and an endpoint carrying the source's uploads that
/// refuses a source whose identity changed since the presented frame.
#[test]
fn probe_answers_the_measured_run_like_the_window_presenter() {
    let mut probe = Probe::new(Clock::synthetic(domain()));
    let renderer = probe.renderer_generation().expect("no overflow");
    let scene = SourceIdentity::Scene {
        session: renderer,
        revision: 0,
    };
    let native = NativeCounters {
        attempts: 3,
        successful_submissions: 2,
        source_uploads: 0,
        updates: 4,
    };
    let current = |identity: SourceIdentity| move |_: u64| Ok::<_, Fault>((identity, 7_u64));
    probe.submitted();
    assert!(probe.submission().is_none(), "no visual, no source yet");
    assert!(matches!(
        probe.endpoint(native, current(scene)),
        Err(Fault::CaptureFailed)
    ));
    let visual = VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: 1,
        size: wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 640,
                height: 480,
            },
            css_size: [640, 480],
            scale120: 120,
        },
    };
    probe.visual(visual);
    probe.observed(Ok(scene));
    probe.submitted();
    let submission = probe.submission().expect("submitted frame");
    assert_eq!(submission.identity.visual, visual);
    assert_eq!(submission.identity.source, scene);
    assert_eq!(submission.identity.renderer_generation, renderer);
    let endpoint = probe
        .endpoint(native, current(scene))
        .expect("endpoint of the presented source");
    assert_eq!(
        endpoint.counters(),
        NativeCounters {
            source_uploads: 7,
            ..native
        }
    );
    let changed = SourceIdentity::Scene {
        session: renderer,
        revision: 1,
    };
    assert!(matches!(
        probe.endpoint(native, current(changed)),
        Err(Fault::IdentityChanged)
    ));
    // A source that cannot claim an identity (scripts) clears it.
    probe.observed(Err(Fault::CaptureFailed));
    probe.submitted();
    assert!(probe.submission().is_none());
}
fn scene(session: u64) -> Source {
    Source::Scene {
        renderer: 9,
        identity: Some(SourceIdentity::Scene {
            session,
            revision: 0,
        }),
        script: Some(Script {
            generation: session,
            configuration_revision: 0,
            transaction_revision: 1,
            ready: true,
            degraded: false,
            published: false,
        }),
    }
}
fn source() -> Source {
    scene(5)
}
fn web(viewport_generation: u64, document_revision: u64) -> Source {
    Source::Web(SourceIdentity::Web {
        instance: 1,
        epoch: 1,
        viewport_generation,
        document_revision,
        property_revision: 0,
    })
}
/// An endpoint read over `[before, before + 1]` whose output `i` shows
/// `sources[i]` and has presented `presented[i]` frames, the last of
/// them showing that source.
fn endpoint_of(sources: &[Source], presented: &[u64], before: u64) -> Endpoint {
    let visual = VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: 1,
        size: wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: 640,
                height: 480,
            },
            css_size: [640, 480],
            scale120: 120,
        },
    };
    let mut outputs = [Snapshot::default(); 4];
    let mut shown = [None; 4];
    for (index, (source, presented)) in sources.iter().zip(presented).enumerate() {
        let present = Present {
            stamp: stamp(9),
            source: *source,
            visual,
            lifetime: 1,
            generation: 1,
            render_sample: [9, 1],
        };
        shown[index] = Some(*source);
        outputs[index] = Snapshot {
            counters: Counters {
                acquire_attempts: *presented,
                queue_submissions: *presented,
                presented: *presented,
                ..Counters::default()
            },
            visual: Some(visual),
            first_present: Some(present),
            last_present: Some(present),
            lifetime: 1,
            generation: 1,
            ..Snapshot::default()
        };
    }
    Endpoint {
        bracket: ReadBracket::new(stamp(before), stamp(before + 1))
            .expect("synthetic read bracket"),
        sources: shown,
        totals: Totals::default(),
        uploads: Some(1),
        outputs,
    }
}
fn endpoint(source: Source) -> Endpoint {
    endpoint_of(&[source], &[1], 10)
}
/// A run over `count` outputs on the synthetic clock.
fn run(count: usize, requested: [u64; 2]) -> Run {
    let clock = Clock::synthetic(domain());
    Run {
        clock,
        binding: "0".repeat(64),
        deadline: Duration::from_secs(60),
        outputs: (0..count)
            .map(|_| Output::new(clock).expect("timestamp storage"))
            .collect(),
        window: Window::new(requested),
        baseline: None,
        retained: Vec::new(),
        loss: Loss::default(),
        next_poll: Instant::now(),
        latest: None,
        stages: std::array::from_fn(|_| StageDuration::default()),
    }
}

fn stage_start(before: u64, source: Option<Source>) -> StageStart {
    StageStart {
        before: Ok(stamp(before)),
        context: StageContext {
            source_before_call: source,
            render_sample: Some([9, before]),
            lane_lifetime: Some(7),
            surface_generation: Some(3),
        },
    }
}

#[test]
fn stage_duration_keeps_max_call_context_and_reports_clock_and_overflow_loss() {
    let mut duration = StageDuration::default();
    duration.record(stage_start(10, Some(source())), Ok(stamp(20)));
    let next = scene(42);
    duration.record(stage_start(30, Some(next)), Ok(stamp(100)));
    assert_eq!(
        (
            duration.calls,
            duration.samples,
            duration.sum_ns,
            duration.max_ns
        ),
        (2, 2, 80, 70)
    );
    let slowest = duration.slowest.expect("longest returned call retained");
    assert_eq!(
        (slowest.bracket.before().ns(), slowest.bracket.after().ns()),
        (30, 100)
    );
    assert_eq!(slowest.context.source_before_call, Some(next));
    assert_eq!(slowest.context.render_sample, Some([9, 30]));
    assert_eq!(slowest.context.lane_lifetime, Some(7));
    assert_eq!(slowest.context.surface_generation, Some(3));

    let mut other_domain = domain();
    other_domain.namespace_ino += 1;
    duration.record(
        stage_start(110, None),
        Ok(MonotonicStamp::from_clock_monotonic_ns(other_domain, 120)),
    );
    assert_eq!(duration.loss.first_fault, Some(Fault::ClockDomain));
    assert_eq!(
        (duration.calls, duration.samples, duration.sum_ns),
        (3, 2, 80)
    );
    duration.record(stage_start(130, None), Err(Fault::CaptureFailed));
    assert_eq!(
        (duration.calls, duration.samples, duration.loss.fault_count),
        (4, 2, 2)
    );
    assert_eq!(duration.json()["status"], "UNKNOWN");

    let mut overflow = StageDuration {
        sum_ns: u64::MAX - 5,
        ..StageDuration::default()
    };
    overflow.record(stage_start(10, None), Ok(stamp(20)));
    assert_eq!(overflow.loss.first_fault, Some(Fault::CounterOverflow));
    assert_eq!(
        (overflow.calls, overflow.samples, overflow.sum_ns),
        (1, 0, u64::MAX - 5)
    );
    assert!(
        overflow.slowest.is_none(),
        "overflow cannot publish a partial valid aggregate"
    );
    overflow.calls = u64::MAX;
    overflow.record(stage_start(30, None), Ok(stamp(31)));
    assert_eq!(overflow.calls, u64::MAX, "call counts never wrap");
    assert_eq!(overflow.loss.fault_count, 2);
}

#[test]
fn lifetime_stage_diagnostics_remain_available_without_start_or_end() {
    let clock = Clock::synthetic(domain());
    let mut trace = Trace {
        snapshot: Snapshot::default(),
        stamps: Vec::new(),
        stages: std::array::from_fn(|_| StageDuration::default()),
    };
    for (index, stage) in trace.stages.iter_mut().enumerate() {
        // Acquisition has no prepared source; null must survive export.
        let source = (index != OutputStage::Acquire as usize).then(source);
        stage.record(stage_start(10, source), Ok(stamp(30 + index as u64)));
    }
    let mut run = run(0, [0, 1]);
    run.outputs = vec![Output {
        clock,
        trace: Arc::new(Mutex::new(trace)),
    }];
    for stage in &mut run.stages {
        stage.record(stage_start(1, Some(source())), Ok(stamp(6)));
    }
    // Missing observation endpoints remain a measurement failure, while
    // returned-call diagnostics retain their independently valid evidence.
    lose(&mut run.loss, Fault::MissingStart);
    lose(&mut run.loss, Fault::MissingEnd);
    let diagnostics = run.stage_diagnostics();
    for name in ["update", "prepare_layers"] {
        assert_eq!(diagnostics[name]["returned_calls"], 1);
        assert_eq!(diagnostics[name]["status"], "LIFETIME_DIAGNOSTIC_ONLY");
    }
    for name in ["compose", "acquire", "present"] {
        assert_eq!(diagnostics["outputs"][0][name]["returned_calls"], 1);
        assert_eq!(
            diagnostics["outputs"][0][name]["status"],
            "LIFETIME_DIAGNOSTIC_ONLY"
        );
    }
    assert_eq!(diagnostics["outputs"][0]["output_index"], 0);
    assert!(diagnostics["outputs"][0]["acquire"]["max_call"]["source_before_call"].is_null());
    assert!(run.window.start.is_none() && run.window.end.is_none());
    assert_eq!(run.loss.first_fault, Some(Fault::MissingStart));
    assert_eq!(run.loss.fault_count, 2);
}

const MS: u64 = 1_000_000;
const START: u64 = 10_000 * MS;
const END: u64 = 12_000 * MS;

#[test]
fn requested_window_opens_and_closes_at_its_monotonic_bounds() {
    let mut window = Window::new([START, END]);
    assert_eq!(window.due(stamp(START - 1), true), None);
    assert_eq!(
        window.due(stamp(START), false),
        None,
        "an unready source does not open the window"
    );
    assert_eq!(window.due(stamp(START), true), Some(Phase::Start));
    window.start = Some(endpoint_of(&[source()], &[1], START));
    assert_eq!(window.due(stamp(END - 1), true), None);
    assert_eq!(window.due(stamp(END), false), Some(Phase::End));
    window.end = Some(endpoint_of(&[source()], &[1], END));
    assert_eq!(
        window.due(stamp(END + 1), true),
        None,
        "completed windows never restart"
    );

    // Through the run: reads before START capture nothing.
    let mut run = run(1, [START, END]);
    assert!(run.due(), "the first read is due at once");
    run.observe(endpoint_of(&[source()], &[1], START - MS));
    assert!(run.baseline.is_some() && run.window.start.is_none());
    run.observe(endpoint_of(&[source()], &[1], START));
    assert!(run.window.start.is_some() && run.window.end.is_none());
    run.observe(endpoint_of(&[source()], &[1], END - MS));
    assert!(run.window.end.is_none());
    run.observe(endpoint_of(&[source()], &[1], END));
    assert!(run.window.end.is_some());
    assert_eq!(run.loss.first_fault, None);
    assert!(!run.due(), "nothing is read after the window ended");
}

#[test]
fn late_window_endpoints_are_short_or_exceeded_spans() {
    for (start_late, end_late, fault) in [
        (250, 250, None),
        (251, 0, Some(Fault::ShortSpan)),
        (0, 251, Some(Fault::SpanExceeded)),
    ] {
        let mut run = run(1, [START, END]);
        run.observe(endpoint_of(&[source()], &[1], START + start_late * MS));
        assert!(run.window.start.is_some());
        run.observe(endpoint_of(&[source()], &[1], END + end_late * MS));
        assert!(run.window.end.is_some());
        assert_eq!(
            run.loss.first_fault, fault,
            "start {start_late} ms and end {end_late} ms late"
        );
    }
}

#[test]
fn end_phase_reports_each_output_over_the_actual_span() {
    let mut run = run(2, [START, END]);
    for (output, count) in run.outputs.iter().zip([3_u64, 6]) {
        let mut trace = output.trace.lock().expect("measurement counters");
        trace
            .stamps
            .extend((1..=count).map(|offset| START + offset * MS));
    }
    let sources = [web(1, 1), web(2, 1)];
    run.observe(endpoint_of(&sources, &[1, 1], START));
    // The end read begins exactly two seconds after the start read ended.
    run.observe(endpoint_of(&sources, &[4, 7], END + 1));
    assert_eq!(run.loss.first_fault, None);
    let value = run.phase_json(Phase::End);
    assert_eq!(value["status"], "UNVERIFIED_REQUIRE_EXTERNAL_BINDING");
    assert_eq!(value["requested_window_ns"], json!([START, END]));
    let window = &value["window"];
    assert_eq!(window["start_ns"], START + 1);
    assert_eq!(window["end_ns"], END + 1);
    assert_eq!(window["span_ns"], 2_000 * MS);
    assert_eq!(
        window["outputs"],
        json!([
            {"index":0,"presented":3,"per_s":1.5},
            {"index":1,"presented":6,"per_s":3.0},
        ])
    );
    assert!(run.phase_json(Phase::Start)["window"].is_null());
}

#[test]
fn web_outputs_bind_the_identity_of_their_own_view() {
    let (left, right) = (web(1, 1), web(2, 1));
    let before = endpoint_of(&[left, right], &[1, 1], 10);
    assert!(ready(before, 2, domain()));
    let after = endpoint_of(&[left, right], &[2, 2], 20);
    assert!(ready(after, 2, domain()));
    assert_eq!(validate_continuity(before, after, 2), Ok(()));
    let mut swapped = after;
    swapped.sources.swap(0, 1);
    assert!(
        !ready(swapped, 2, domain()),
        "an output's last present binds its own view, not another output's"
    );
    assert_eq!(
        validate_continuity(before, swapped, 2),
        Err(Fault::IdentityChanged)
    );
    let reloaded = endpoint_of(&[left, web(2, 2)], &[2, 2], 20);
    assert_eq!(
        validate_continuity(before, reloaded, 2),
        Err(Fault::IdentityChanged)
    );
    assert!(!web(1, 1).matches(source()), "kinds never match");
}

#[test]
fn window_must_fit_one_hour_and_the_run_deadline() {
    let now = crate::measurement::kernel_clock()
        .expect("kernel clock")
        .read()
        .expect("clock read")
        .ns();
    let binding = "a".repeat(64);
    let start = now + 1_000 * MS;
    let hours = Duration::from_secs(7200);
    for window in [
        [start, start],
        [start + 1, start],
        [start, start + 999 * MS],
        [start, start + 3_600_000 * MS + 1],
    ] {
        let error = Run::new(&binding, 1, window, hours)
            .err()
            .expect("window outside 1..=3600 seconds");
        assert!(error.to_string().contains("1..=3600"), "{error}");
    }
    Run::new(&binding, 1, [start, start + 3_600_000 * MS], hours).expect("an hour");
    let error = Run::new(
        &binding,
        1,
        [start, start + 10_000 * MS],
        Duration::from_secs(5),
    )
    .err()
    .expect("end after the deadline");
    assert!(error.to_string().contains("deadline"), "{error}");
    Run::new(
        &binding,
        1,
        [start, start + 2_000 * MS],
        Duration::from_secs(60),
    )
    .expect("window within the deadline");
}

#[test]
fn healthy_observed_generation_cannot_substitute_for_last_actual_frame_binding() {
    let original = source();
    assert!(
        ready(endpoint(original), 1, domain()),
        "matching current and actually presented bindings may arm the window"
    );
    let mut animated = original;
    if let Source::Scene {
        script: Some(script),
        ..
    } = &mut animated
    {
        script.transaction_revision = 999;
        script.published = true;
    }
    assert!(
        original.matches(animated),
        "animation transactions and historical publication are not configuration revisions"
    );
    let future = scene(6);
    let mut observed = endpoint(original);
    observed.sources[0] = Some(future);
    assert!(future.healthy());
    assert!(
        !ready(observed, 1, domain()),
        "current ready getter does not bind a retained old-generation frame"
    );
    assert_eq!(
        validate_continuity(endpoint(original), observed, 1),
        Err(Fault::IdentityChanged)
    );
    let mut changed_visual = endpoint(original);
    changed_visual.outputs[0].generation = 2;
    assert!(
        !ready(changed_visual, 1, domain()),
        "unpresented surface generation is not steady state"
    );
}

#[test]
fn full_timestamp_storage_reports_loss_without_growing_or_truncating() {
    let mut stamps = vec![1; MAX_SUBMISSION_STAMPS];
    let fault = retain_stamp(&mut stamps, 2).expect_err("bounded storage rejects one more event");
    assert_eq!(fault, Fault::TimestampOverflow);
    assert_eq!(stamps.len(), MAX_SUBMISSION_STAMPS);
    assert!(stamps.iter().all(|stamp| *stamp == 1));
    let mut loss = Loss::default();
    lose(&mut loss, fault);
    assert_eq!(loss.first_fault, Some(Fault::TimestampOverflow));
    assert_eq!(loss.fault_count, 1);
}

#[test]
fn gap_statistics_use_exact_retained_gaps_and_reject_invalid_time_order() {
    let value = quantiles_json(&[100, 110, 130, 160]);
    assert_eq!(value["gap_count"], 3);
    assert_eq!(value["p50_ns"], 20);
    assert_eq!(value["p95_ns"], 30);
    assert_eq!(value["p99_ns"], 30);
    assert_eq!(quantiles_json(&[110, 100])["status"], "UNKNOWN");
}
