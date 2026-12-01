#![cfg(unix)]

use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use wlr_script::{
    ClockSnapshot, Limits, PropertyId, Retirement, Scalar, ScalarAssignment, ScalarTickInput,
    ScalarVm, ScalarWorker, ScalarWorkerEvent, ScriptError, TransactionId, WorkerError,
};

fn input(sequence: u64, revision: u64) -> ScalarTickInput {
    ScalarTickInput {
        transaction: TransactionId {
            generation: 7,
            sequence,
            base_revision: revision,
            property: PropertyId {
                object: 0,
                effect: 0,
                pass: 0,
            },
        },
        value: Scalar::new(1.0).unwrap(),
        clock: ClockSnapshot::new(1000).unwrap(),
    }
}
fn wait(worker: &mut ScalarWorker) -> Result<ScalarWorkerEvent, WorkerError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = worker.poll()? {
            return Ok(event);
        }
        assert!(Instant::now() < deadline, "bounded scalar worker delivery");
        thread::sleep(Duration::from_micros(100));
    }
}
fn reap(worker: &mut ScalarWorker) {
    worker.stop();
    let deadline = Instant::now() + Duration::from_secs(2);
    while worker.poll_retirement() != Retirement::Reaped {
        assert!(
            Instant::now() < deadline,
            "scalar worker retirement unconfirmed"
        );
        thread::sleep(Duration::from_micros(100));
    }
}
fn child(source: &str) -> ScalarWorker {
    ScalarWorker::spawn(
        Path::new(env!("CARGO_BIN_EXE_wlr-script-worker")),
        source,
        input(1, 0),
        Limits::default(),
    )
    .unwrap()
}

#[test]
fn scalar_vm_delivers_primitive_numbers_and_requires_exact_commit() {
    let source = "let count=0; export function update(v) { if (typeof v !== 'number') throw 0; return v + ++count; }";
    let (mut vm, first) = ScalarVm::prepare(source, input(1, 0), Limits::default()).unwrap();
    assert_eq!(first.value.value(), 2.0);
    assert_eq!(vm.tick(input(2, 1)), Err(ScriptError::Busy));
    vm.accept(first.transaction, 5).unwrap();
    let next = vm.tick(input(2, 5)).unwrap();
    assert_eq!(next.value.value(), 3.0);
    assert_eq!(
        vm.accept(next.transaction, 5),
        Err(ScriptError::StaleTransaction)
    );
    assert_eq!(vm.tick(input(3, 6)), Err(ScriptError::Faulted));
}

#[test]
fn scalar_result_shape_range_async_and_rejection_are_terminal() {
    for result in [
        "({x:1,y:0,z:0})",
        "'1'",
        "null",
        "true",
        "NaN",
        "Infinity",
        "1e40",
        "[1]",
        "undefined",
    ] {
        let source = format!("export function update(v) {{ return {result}; }}");
        assert!(
            matches!(
                ScalarVm::prepare(&source, input(1, 0), Limits::default()),
                Err(ScriptError::InvalidResult)
            ),
            "result: {result}"
        );
    }
    assert!(matches!(
        ScalarVm::prepare(
            "export async function update(v){return v}",
            input(1, 0),
            Limits::default()
        ),
        Err(ScriptError::UnsupportedAsync)
    ));
    let (mut vm, first) = ScalarVm::prepare(
        "export function update(v){return v}",
        input(1, 0),
        Limits::default(),
    )
    .unwrap();
    vm.reject();
    assert_eq!(vm.accept(first.transaction, 1), Err(ScriptError::Faulted));
    assert_eq!(vm.tick(input(2, 1)), Err(ScriptError::Faulted));
    assert!(Scalar::new(f64::NAN).is_err());
    assert!(Scalar::new(f64::INFINITY).is_err());
    assert!(Scalar::new(f64::MAX).unwrap().to_f32().is_err());
}

#[test]
fn scalar_child_commits_before_ack_and_preserves_module_state() {
    let mut worker = child(
        "let n=0; export function update(v) { if(typeof v!=='number') throw 0; return v + n++; }",
    );
    let first = wait(&mut worker);
    assert!(
        matches!(first, Ok(ScalarWorkerEvent::Assignment(ScalarAssignment { value, .. })) if value.value()==1.0)
    );
    assert_eq!(worker.tick(input(2, 1)), Err(WorkerError::Busy));
    worker.accept(input(1, 0).transaction, 1).unwrap();
    assert_eq!(wait(&mut worker), Ok(ScalarWorkerEvent::Accepted));
    worker.tick(input(2, 1)).unwrap();
    assert!(
        matches!(wait(&mut worker), Ok(ScalarWorkerEvent::Assignment(ScalarAssignment { value, .. })) if value.value()==2.0)
    );
    reap(&mut worker);
}

#[test]
fn scalar_child_invalid_result_faults_without_assignment() {
    let mut worker = child("let n=0; export function update(v){return n++ ? ({x:1,y:0,z:0}) : v;}");
    assert!(matches!(
        wait(&mut worker),
        Ok(ScalarWorkerEvent::Assignment(_))
    ));
    worker.accept(input(1, 0).transaction, 1).unwrap();
    assert_eq!(wait(&mut worker), Ok(ScalarWorkerEvent::Accepted));
    worker.tick(input(2, 1)).unwrap();
    assert_eq!(
        wait(&mut worker),
        Err(WorkerError::Script(ScriptError::InvalidResult))
    );
    assert_eq!(worker.tick(input(3, 2)), Err(WorkerError::Retiring));
    reap(&mut worker);
}

#[test]
#[ignore = "operator supplies private exact corpus source; supervised child only"]
fn scalar_real_jojo_audioexponent_identity_module() {
    use sha2::{Digest, Sha256};
    let path = std::env::var_os("WLR_SCALAR_REAL_SOURCE").expect("private extracted source path");
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(
        format!("{:x}", Sha256::digest(&bytes)),
        "741a860b1da439855d7a976ae42085a039f88fbfd2b2b0dd39d19e70414eb979"
    );
    let mut worker = child(std::str::from_utf8(&bytes).unwrap());
    assert_eq!(
        wait(&mut worker),
        Ok(ScalarWorkerEvent::Assignment(ScalarAssignment {
            transaction: input(1, 0).transaction,
            value: Scalar::new(1.0).unwrap()
        }))
    );
    worker.accept(input(1, 0).transaction, 1).unwrap();
    assert_eq!(wait(&mut worker), Ok(ScalarWorkerEvent::Accepted));
    reap(&mut worker);
}
