#![cfg(unix)]

use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use wlr_script::{
    Assignment, ClockSnapshot, Limits, PropertyId, PropertyVm, Retirement, ScriptError,
    ScriptWorker, TickInput, TransactionId, Vec3, WorkerError, WorkerEvent, hsv_to_rgb,
};

fn input(sequence: u64, revision: u64, milliseconds: u64) -> TickInput {
    TickInput {
        transaction: TransactionId {
            generation: 7,
            sequence,
            base_revision: revision,
            property: PropertyId {
                object: 43,
                effect: 32,
                pass: 33,
            },
        },
        value: Vec3::new(0.25, 0.5, 0.75).expect("finite fixture"),
        clock: ClockSnapshot::new(milliseconds).expect("exact fixture clock"),
    }
}
fn executable() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_wlr-script-worker"))
}
fn wait(worker: &mut ScriptWorker) -> Result<WorkerEvent, WorkerError> {
    let outer = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = worker.poll()? {
            return Ok(event);
        }
        assert!(Instant::now() < outer, "host polling exceeded test bound");
        thread::sleep(Duration::from_micros(100));
    }
}
fn reap(worker: &mut ScriptWorker) {
    worker.stop();
    let outer = Instant::now() + Duration::from_secs(2);
    loop {
        if worker.poll_retirement() == Retirement::Reaped {
            return;
        }
        assert!(Instant::now() < outer, "owned child cleanup unconfirmed");
        thread::sleep(Duration::from_micros(100));
    }
}
fn prepared(source: &str) -> (ScriptWorker, Assignment) {
    prepared_for(source, input(0, 0, 0))
}
fn prepared_for(source: &str, first: TickInput) -> (ScriptWorker, Assignment) {
    let mut worker = ScriptWorker::spawn(executable(), source, first, Limits::default())
        .expect("spawn retained owner");
    let event = wait(&mut worker);
    let batch = match event {
        Ok(WorkerEvent::Assignment(batch)) => batch,
        other => {
            reap(&mut worker);
            panic!("prepare failed: {other:?}");
        }
    };
    (worker, batch)
}
fn commit(worker: &mut ScriptWorker, batch: Assignment, revision: u64) {
    worker
        .accept(batch.transaction, revision)
        .expect("matching host receipt");
    let result = wait(worker);
    if result != Ok(WorkerEvent::Accepted) {
        reap(worker);
        panic!("receipt failed: {result:?}");
    }
}
fn assert_terminal_without_assignment(worker: &mut ScriptWorker, terminal: WorkerError) {
    assert_eq!(
        worker.poll(),
        Err(terminal),
        "no assignment after terminal decision"
    );
    assert_eq!(worker.tick(input(1, 1, 1)), Err(WorkerError::Retiring));
    assert_eq!(
        worker.accept(input(0, 0, 0).transaction, 1),
        Err(WorkerError::Retiring)
    );
    reap(worker);
    assert_eq!(worker.poll_retirement(), Retirement::Reaped);
    for _ in 0..3 {
        assert_eq!(
            worker.poll(),
            Err(terminal),
            "no late assignment after reap"
        );
    }
    assert_eq!(worker.tick(input(1, 1, 1)), Err(WorkerError::Retiring));
    assert_eq!(
        worker.accept(input(0, 0, 0).transaction, 1),
        Err(WorkerError::Retiring)
    );
}
fn expect_failure(source: &str) -> WorkerError {
    let mut worker = ScriptWorker::spawn(executable(), source, input(0, 0, 0), Limits::default())
        .expect("spawn retained owner");
    let result = wait(&mut worker);
    reap(&mut worker);
    result.expect_err("hostile input must not produce a candidate")
}

#[test]
fn finite_values_and_checked_consumer_conversion() {
    for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_eq!(Vec3::new(1.0, 2.0, n), Err(ScriptError::InvalidResult));
    }
    assert_eq!(
        Vec3::new(0.0, 1.0, f64::MAX).expect("finite").to_f32(),
        Err(ScriptError::InvalidResult)
    );
    assert!(ClockSnapshot::new((1 << 53) - 1).is_ok());
    assert_eq!(ClockSnapshot::new(1 << 53), Err(ScriptError::InvalidClock));
}

#[test]
fn hsv_wrap_boundaries_and_nonzero_z() {
    for (hue, expected) in [
        (0.0, [1.0, 0.0, 0.0]),
        (0.5, [0.0, 1.0, 1.0]),
        (1.0, [1.0, 0.0, 0.0]),
        (-0.5, [0.0, 1.0, 1.0]),
    ] {
        assert_eq!(
            hsv_to_rgb(Vec3::new(hue, 1.0, 1.0).expect("finite"))
                .expect("HSV")
                .components(),
            expected
        );
    }
    assert!(hsv_to_rgb(Vec3::new(0.0, 1.01, 1.0).expect("finite")).is_err());
    assert_eq!(
        hsv_to_rgb(Vec3::new(0.7, 0.0, 0.4).expect("finite"))
            .expect("HSV")
            .components(),
        [0.4; 3]
    );
}

#[test]
fn real_module_path_fixed_clock_and_transactions() {
    let source = include_str!("fixtures/rainbow.js");
    let (mut worker, initial) = prepared(source);
    assert_eq!(initial.value.components(), [1.0, 0.0, 0.0]);
    assert_eq!(worker.tick(input(1, 1, 5000)), Err(WorkerError::Busy));
    worker.accept(initial.transaction, 1).expect("receipt");
    assert_eq!(wait(&mut worker), Ok(WorkerEvent::Accepted));
    worker.tick(input(1, 1, 5000)).expect("tick admitted");
    let cyan = wait(&mut worker).expect("tick result");
    assert_eq!(
        cyan,
        WorkerEvent::Assignment(Assignment {
            transaction: input(1, 1, 5000).transaction,
            value: Vec3::new(0.0, 1.0, 1.0).expect("finite")
        })
    );
    worker
        .accept(input(1, 1, 5000).transaction, 2)
        .expect("receipt");
    assert_eq!(wait(&mut worker), Ok(WorkerEvent::Accepted));
    worker.tick(input(2, 2, 10000)).expect("tick admitted");
    let result = wait(&mut worker);
    reap(&mut worker);
    assert_eq!(
        result,
        Ok(WorkerEvent::Assignment(Assignment {
            transaction: input(2, 2, 10000).transaction,
            value: Vec3::new(1.0, 0.0, 0.0).expect("finite")
        }))
    );
}

#[test]
fn closure_state_isolation_and_exactly_one_prepare_update() {
    let source = include_str!("fixtures/counter.js");
    let (mut vm, first) =
        PropertyVm::prepare(source, input(0, 0, 123), Limits::default()).expect("prepare");
    assert_eq!(first.value.components(), [1.0, 0.5, 0.75]);
    assert_eq!(vm.tick(input(1, 1, 200)), Err(ScriptError::Busy));
    vm.accept(first.transaction, 1).expect("receipt");
    assert_eq!(
        vm.tick(input(1, 1, 200)).expect("tick").value.components(),
        [2.0, 0.5, 0.75]
    );
    let (_, independent) =
        PropertyVm::prepare(source, input(0, 0, 123), Limits::default()).expect("second instance");
    assert_eq!(independent.value.components(), [1.0, 0.5, 0.75]);
    vm.reject();
    assert_eq!(vm.tick(input(2, 2, 300)), Err(ScriptError::Faulted));
}

#[test]
fn result_schema_rejects_coercion_missing_components_and_getter_fault() {
    for expression in [
        "undefined",
        "null",
        "42",
        "'rgb'",
        "[1,2,3]",
        "{x:1,y:2}",
        "{x:true,y:2,z:3}",
        "{x:'1',y:2,z:3}",
        "{x:1,y:2,z:NaN}",
        "{x:1,y:2,z:Infinity}",
        "{x:1,y:2,z:1e300}",
        "{get x(){throw 1},y:2,z:3}",
        "Object.create({x:1,y:2,z:3})",
        "{x:1,y:2,z:3,extra:4}",
        "(()=>{const a={x:1,y:2,z:3};a.self=a;return a})()",
    ] {
        let source = format!("export function update(v) {{ return ({expression}); }}");
        let error = expect_failure(&source);
        assert!(
            matches!(
                error,
                WorkerError::Script(ScriptError::InvalidResult | ScriptError::Engine)
            ),
            "{expression}: {error:?}"
        );
    }
}

#[test]
fn async_and_pending_jobs_are_rejected_without_drain() {
    for source in [
        "export async function update(v){return v}",
        "await 0; export function update(v){return v}",
        "Promise.resolve().then(()=>{}); export function update(v){return v}",
        "export function update(v){import('WEColor'); return v}",
        "export function update(v){return Promise.resolve(v)}",
    ] {
        assert_eq!(
            expect_failure(source),
            WorkerError::Script(ScriptError::UnsupportedAsync)
        );
    }
}

#[test]
fn capabilities_fail_closed() {
    for path in [
        "fs",
        "./WEColor",
        "/etc/passwd",
        "https://example.invalid/x",
    ] {
        let source = format!("import * as x from '{path}'; export function update(v){{return v}}");
        assert_eq!(
            expect_failure(&source),
            WorkerError::Script(ScriptError::Engine)
        );
    }
    for expression in [
        "new Date()",
        "Math.random()",
        "fetch('x')",
        "document.body",
        "eval('1')",
        "Function('return 1')()",
        "(function(){}).constructor('return 1')()",
        "(async function(){}).constructor('return 1')()",
    ] {
        let source = format!("export function update(v){{ {expression}; return v; }}");
        assert_eq!(
            expect_failure(&source),
            WorkerError::Script(ScriptError::Engine),
            "{expression}"
        );
    }
}

#[test]
fn execution_loops_and_allocation_are_child_bounded() {
    for source in [
        "while(true){} export function update(v){return v}",
        "export function update(v){while(true){}}",
        "export function update(v){return {get x(){while(true){}},y:2,z:3}}",
    ] {
        let error = expect_failure(source);
        assert!(
            matches!(
                error,
                WorkerError::Script(ScriptError::BudgetExceeded) | WorkerError::Timeout
            ),
            "{error:?}"
        );
    }
    for source in [
        "export function update(v){const a=[]; while(true){a.push(new Array(65536).fill(1))}}",
        "function recurse(){return recurse()+1} export function update(v){recurse();return v}",
    ] {
        let error = expect_failure(source);
        assert!(
            matches!(
                error,
                WorkerError::Script(
                    ScriptError::MemoryLimit | ScriptError::Engine | ScriptError::BudgetExceeded
                ) | WorkerError::Timeout
            ),
            "{error:?}"
        );
    }
}

#[test]
fn committed_tick_update_and_getter_hangs_use_tick_budget_and_retire() {
    let limits = Limits::default();
    assert_eq!(limits.tick_budget, Duration::from_millis(5));
    for (case, source) in [
        (
            "update",
            "let calls=0; export function update(v){calls++; if(calls===1)return v; while(true){}}",
        ),
        (
            "getter",
            "let calls=0; export function update(v){calls++; if(calls===1)return v; return {get x(){while(true){}},y:v.y,z:v.z}}",
        ),
    ] {
        let (mut worker, first) = prepared(source);
        let committed = first.value;
        commit(&mut worker, first, 1);
        let mut next = input(1, 1, 1000);
        next.value = committed;
        let start = Instant::now();
        worker.tick(next).expect("committed second update admitted");
        let admitted = Instant::now();
        let deadline = worker.deadline().expect("tick deadline is active");
        let admission_window = admitted.duration_since(start);
        // VM execution remains 5 ms; IPC has a separate immutable 250 ms allowance.
        let transport_budget = Duration::from_millis(255);
        assert!(
            admission_window < limits.init_budget,
            "scheduling failure: admission window {admission_window:?} cannot distinguish VM and transport budgets"
        );
        assert!(
            deadline >= start + transport_budget && deadline <= admitted + transport_budget,
            "transport deadline must lie inside its immutable admission bracket"
        );
        let result = wait(&mut worker);
        let elapsed = start.elapsed();
        let terminal = match result {
            Err(error) => error,
            Ok(event) => {
                reap(&mut worker);
                panic!("{case} hang produced {event:?}");
            }
        };
        assert_terminal_without_assignment(&mut worker, terminal);
        assert!(
            matches!(
                terminal,
                WorkerError::Script(ScriptError::BudgetExceeded) | WorkerError::Timeout
            ),
            "{case}: {terminal:?}"
        );
        assert_eq!(
            committed, first.value,
            "failed tick cannot mutate host committed value"
        );
        eprintln!(
            "committed tick {case}: {terminal:?}, observed {elapsed:?}; host polling/scheduling applies"
        );
    }
}

#[test]
fn stale_receipt_stop_and_restart_retire_exact_owned_children() {
    // Each worker first commits two successful values. The third update hangs;
    // Stop then retires that dispatched in-flight tick before the next generation.
    // Dispatch is observed through the pipe poll, not an instruction-level VM marker.
    let source = "let calls=0; export function update(v){calls++; if(calls>2){while(true){}} return {x:calls,y:v.y,z:v.z}}";
    for generation in 100..120 {
        let mut first_input = input(0, 0, 0);
        first_input.transaction.generation = generation;
        let (mut worker, first) = prepared_for(source, first_input);
        assert_eq!(first.transaction.generation, generation);
        assert_eq!(
            first.value.components(),
            [1.0, 0.5, 0.75],
            "fresh heap each generation"
        );
        commit(&mut worker, first, 1);
        let mut second_input = input(1, 1, 1);
        second_input.transaction.generation = generation;
        second_input.value = first.value;
        worker.tick(second_input).expect("committed tick admitted");
        let second = match wait(&mut worker) {
            Ok(WorkerEvent::Assignment(batch)) => batch,
            other => {
                reap(&mut worker);
                panic!("committed tick failed: {other:?}");
            }
        };
        assert_eq!(second.value.components(), [2.0, 0.5, 0.75]);
        let committed = second.value;
        commit(&mut worker, second, 2);
        let mut hanging_input = input(2, 2, 2);
        hanging_input.transaction.generation = generation;
        hanging_input.value = committed;
        worker.tick(hanging_input).expect("hanging tick admitted");
        let dispatched = worker.poll();
        worker.stop();
        assert_terminal_without_assignment(&mut worker, WorkerError::Retiring);
        assert_eq!(
            dispatched,
            Ok(None),
            "Stop must be exercised while tick remains in flight"
        );
        assert_eq!(committed.components(), [2.0, 0.5, 0.75]);
    }
    let mut next_generation = input(0, 0, 0);
    next_generation.transaction.generation = 120;
    let (mut fresh, first) = prepared_for(source, next_generation);
    let value = first.value.components();
    fresh.stop();
    assert_terminal_without_assignment(&mut fresh, WorkerError::Retiring);
    assert_eq!(first.transaction.generation, 120);
    assert_eq!(value, [1.0, 0.5, 0.75], "last stopped heap is not reused");
}

#[test]
fn stale_generation_revision_sequence_and_property_tick_controls_are_terminal() {
    for field in ["generation", "revision", "sequence", "property"] {
        let (mut worker, first) = prepared(include_str!("fixtures/counter.js"));
        let committed = first.value;
        commit(&mut worker, first, 1);
        let mut stale = input(1, 1, 1);
        match field {
            "generation" => stale.transaction.generation += 1,
            "revision" => stale.transaction.base_revision += 1,
            "sequence" => stale.transaction.sequence += 1,
            "property" => stale.transaction.property.pass += 1,
            _ => unreachable!("fixed control list"),
        }
        let result = worker.tick(stale);
        assert_terminal_without_assignment(&mut worker, WorkerError::StaleTransaction);
        assert_eq!(result, Err(WorkerError::StaleTransaction), "stale {field}");
        assert_eq!(
            committed, first.value,
            "stale {field} cannot change host state"
        );
    }
}

#[test]
fn stale_generation_revision_sequence_and_property_receipts_are_terminal() {
    for field in [
        "generation",
        "revision",
        "sequence",
        "property",
        "committed_revision",
    ] {
        let (mut worker, first) = prepared(include_str!("fixtures/counter.js"));
        let mut stale = first.transaction;
        let mut revision = 10;
        match field {
            "generation" => stale.generation += 1,
            "revision" => stale.base_revision += 1,
            "sequence" => stale.sequence += 1,
            "property" => stale.property.pass += 1,
            "committed_revision" => revision = first.transaction.base_revision,
            _ => unreachable!("fixed control list"),
        }
        let result = worker.accept(stale, revision);
        assert_terminal_without_assignment(&mut worker, WorkerError::StaleTransaction);
        assert_eq!(result, Err(WorkerError::StaleTransaction), "stale {field}");
    }
}

#[test]
fn source_cap_checked_before_spawn_and_compile_external_deadline_is_distinct() {
    let source = " ".repeat(4 * 1024 * 1024 + 1);
    assert!(matches!(
        ScriptWorker::spawn(executable(), &source, input(0, 0, 0), Limits::default()),
        Err(WorkerError::Script(ScriptError::SourceLimit))
    ));
    let limits = Limits {
        init_budget: Duration::from_nanos(1),
        ..Limits::default()
    };
    let mut worker = ScriptWorker::spawn(
        executable(),
        "export function update(v){return v}",
        input(0, 0, 0),
        limits,
    )
    .expect("spawn owner");
    assert_eq!(
        wait(&mut worker),
        Err(WorkerError::Script(ScriptError::BudgetExceeded))
    );
    reap(&mut worker);
}

#[test]
fn finite_compiler_controls_stay_inside_supervised_process() {
    let valid = format!(
        "{}export function update(v){{return v}}",
        "/* first-party bounded compiler padding */\n".repeat(60_000)
    );
    let invalid = format!("{}!", "let x".repeat(60_000));
    let nested = format!(
        "export function update(v){{return {}v{}}}",
        "(".repeat(30_000),
        ")".repeat(30_000)
    );
    for source in [&valid, &invalid, &nested] {
        let mut worker =
            ScriptWorker::spawn(executable(), source, input(0, 0, 0), Limits::default())
                .expect("source inside cap");
        let result = wait(&mut worker);
        reap(&mut worker);
        assert!(
            matches!(
                result,
                Ok(WorkerEvent::Assignment(_))
                    | Err(WorkerError::Timeout)
                    | Err(WorkerError::Script(
                        ScriptError::Engine
                            | ScriptError::BudgetExceeded
                            | ScriptError::MemoryLimit
                    ))
            ),
            "{result:?}"
        );
    }
}

#[test]
#[ignore = "ENV supplies the existing local 336-byte script file; Steam content is never committed"]
fn local_c01_exact_source_fixed_clock_oracle() {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let path =
        std::env::var_os("WLR_SCRIPT_LOCAL_C01").expect("ENV supplies extracted local script path");
    let mut bytes = Vec::with_capacity(337);
    std::fs::File::open(path)
        .expect("local script")
        .take(337)
        .read_to_end(&mut bytes)
        .expect("bounded local script read");
    assert_eq!(bytes.len(), 336);
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        "c9b180f232c284ec6e24c9aadd406525834da159d550565ab59194daea8d7069"
    );
    let source = std::str::from_utf8(&bytes).expect("UTF-8 local script");
    for (ms, expected) in [
        (0, [1.0, 0.0, 0.0]),
        (5000, [0.0, 1.0, 1.0]),
        (10000, [1.0, 0.0, 0.0]),
    ] {
        let mut worker =
            ScriptWorker::spawn(executable(), source, input(0, 0, ms), Limits::default())
                .expect("spawn local script owner");
        let result = wait(&mut worker);
        reap(&mut worker);
        let Ok(WorkerEvent::Assignment(batch)) = result else {
            panic!("local C01 failed: {result:?}");
        };
        assert_eq!(batch.value.components(), expected, "local fixed clock {ms}");
        eprintln!("C01 {ms} ms: {:?}", batch.value.components());
    }
}

#[test]
fn large_valid_source_has_bounded_transport_without_relaxing_vm_budget() {
    let source = format!(
        "/*{}*/ export function update(v){{return v}}",
        " ".repeat(256 * 1024)
    );
    let mut worker =
        ScriptWorker::spawn(executable(), &source, input(0, 0, 0), Limits::default()).unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    let result = loop {
        match worker.poll() {
            Ok(Some(event)) => break Ok(event),
            Err(error) => break Err(error),
            Ok(None) => {}
        }
        if Instant::now() >= end {
            break Err(WorkerError::Timeout);
        }
        thread::sleep(Duration::from_millis(1));
    };
    reap(&mut worker);
    assert!(
        matches!(result, Ok(WorkerEvent::Assignment(_))),
        "valid source: {result:?}"
    );
}
