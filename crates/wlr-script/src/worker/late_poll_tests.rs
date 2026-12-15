use super::*;
use crate::{ClockSnapshot, PropertyId, Vec3};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::{os::fd::AsFd, process::Stdio, thread, time::Duration};

struct Fixture(ScriptWorker);

impl Drop for Fixture {
    fn drop(&mut self) {
        self.0.stop();
        let end = Instant::now() + Duration::from_secs(2);
        while self.0.poll_retirement() != Retirement::Reaped {
            assert!(Instant::now() < end, "fixture child must be reaped");
            thread::sleep(Duration::from_micros(100));
        }
    }
}

fn id() -> TransactionId {
    TransactionId {
        generation: 7,
        sequence: 2,
        base_revision: 1,
        property: PropertyId {
            object: 3,
            effect: 4,
            pass: 5,
        },
    }
}

fn assignment() -> Assignment {
    Assignment {
        transaction: id(),
        value: Vec3::new(0.25, 0.5, 0.75).unwrap(),
    }
}

// A real pipe write precedes a separate readiness marker. No scheduling guess
// or sleep is used to assert that the entire fixture response is already queued.
fn queued(bytes: &[u8], state: State) -> Fixture {
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let child = Supervised::spawn(
        Command::new("/usr/bin/python3")
            .args(["-I", "-c", "import os,sys; b=bytes.fromhex(sys.argv[1]); assert os.write(1,b)==len(b); os.write(2,b'R'); sys.stdin.buffer.read()", &hex])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        &LIVE_PROFILE,
    )
    .unwrap();
    let mut fixture = Fixture(ScriptWorker {
        child,
        state,
        request: vec![0],
        written: 1,
        response: Vec::new(),
        deadline: Instant::now() + Duration::from_secs(2),
        limits: Limits::default(),
        terminal_error: None,
    });
    let nonblocking = |fd: std::os::fd::BorrowedFd<'_>| {
        let flags = fcntl_getfl(fd).unwrap();
        fcntl_setfl(fd, flags | OFlags::NONBLOCK).unwrap();
    };
    nonblocking(fixture.0.child.stdin_mut().unwrap().as_fd());
    nonblocking(fixture.0.child.stdout_mut().unwrap().as_fd());
    nonblocking(fixture.0.child.stderr_mut().unwrap().as_fd());
    let mut marker = [0];
    loop {
        match fixture.0.child.stderr_mut().unwrap().read(&mut marker) {
            Ok(1) => break,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            other => panic!("fixture readiness: {other:?}"),
        }
        assert!(
            Instant::now() < fixture.0.deadline,
            "bounded fixture readiness"
        );
        thread::sleep(Duration::from_micros(100));
    }
    assert_eq!(marker, [b'R']);
    fixture.0.deadline = Instant::now() + Duration::from_millis(5);
    thread::sleep(Duration::from_millis(10));
    assert!(Instant::now() > fixture.0.deadline);
    fixture
}

#[test]
fn spawn_deadline_covers_process_startup() {
    let input = TickInput {
        transaction: id(),
        value: assignment().value,
        clock: ClockSnapshot::new(0).unwrap(),
    };
    let limits = Limits::default();
    let allowance = limits.init_budget + STARTUP_ALLOWANCE;
    let before = Instant::now();
    let worker =
        Fixture(ScriptWorker::spawn(Path::new("/usr/bin/python3"), "", input, limits).unwrap());
    let after = Instant::now();
    let deadline = worker.0.deadline().unwrap();
    assert!((before + allowance..=after + allowance).contains(&deadline));
}

#[test]
fn tick_and_receipt_deadlines_keep_ipc_allowance() {
    let previous = id();
    let mut tick_worker = queued(
        &[],
        State::Ready {
            previous,
            revision: 1,
        },
    );
    let next = TickInput {
        transaction: TransactionId {
            sequence: previous.sequence + 1,
            base_revision: 1,
            ..previous
        },
        value: assignment().value,
        clock: ClockSnapshot::new(0).unwrap(),
    };
    let allowance = Limits::default().tick_budget + IPC_ALLOWANCE;
    let before = Instant::now();
    tick_worker.0.tick(next).unwrap();
    let after = Instant::now();
    let deadline = tick_worker.0.deadline().unwrap();
    assert!((before + allowance..=after + allowance).contains(&deadline));

    let mut receipt_worker = queued(&[], State::AwaitingReceipt(assignment()));
    let before = Instant::now();
    receipt_worker.0.accept(previous, 2).unwrap();
    let after = Instant::now();
    let deadline = receipt_worker.0.deadline().unwrap();
    assert!((before + allowance..=after + allowance).contains(&deadline));
}

#[test]
fn complete_assignment_and_ack_queued_before_late_host_poll_survive() {
    let batch = assignment();
    let mut worker = queued(
        &protocol::response(Response::Assignment(batch)),
        State::Running(id()),
    );
    assert_eq!(worker.0.poll(), Ok(Some(WorkerEvent::Assignment(batch))));
    let mut worker = queued(
        &protocol::response(Response::Accepted),
        State::Accepting {
            transaction: id(),
            revision: 2,
        },
    );
    assert_eq!(worker.0.poll(), Ok(Some(WorkerEvent::Accepted)));
}

#[test]
fn late_complete_fault_preserves_typed_error_and_protocol_refusals() {
    let mut worker = queued(
        &protocol::response(Response::Fault(ScriptError::BudgetExceeded)),
        State::Running(id()),
    );
    assert_eq!(
        worker.0.poll(),
        Err(WorkerError::Script(ScriptError::BudgetExceeded))
    );
    let mut wrong = assignment();
    wrong.transaction.sequence += 1;
    let mut worker = queued(
        &protocol::response(Response::Assignment(wrong)),
        State::Running(id()),
    );
    assert_eq!(worker.0.poll(), Err(WorkerError::Protocol));
    let mut worker = queued(
        &protocol::response(Response::Accepted),
        State::Running(id()),
    );
    assert_eq!(worker.0.poll(), Err(WorkerError::Protocol));
    for bytes in [
        vec![255, 255, 255, 255],
        vec![1, 0, 0, 0, 255],
        [protocol::response(Response::Accepted), vec![0]].concat(),
    ] {
        let mut worker = queued(&bytes, State::Running(id()));
        assert_eq!(worker.0.poll(), Err(WorkerError::Protocol));
    }
}

#[test]
fn overdue_missing_partial_reply_and_unsent_request_never_refresh_or_dispatch() {
    for bytes in [Vec::new(), vec![12, 0, 0, 0, 1]] {
        let mut worker = queued(&bytes, State::Running(id()));
        let deadline = worker.0.deadline;
        assert_eq!(worker.0.poll(), Err(WorkerError::Timeout));
        assert_eq!(worker.0.deadline, deadline);
        assert_eq!(worker.0.poll(), Err(WorkerError::Timeout));
    }
    for written in [0, 1] {
        let mut worker = queued(&[], State::Running(id()));
        worker.0.request = vec![0, 1];
        worker.0.written = written;
        assert_eq!(worker.0.poll(), Err(WorkerError::Timeout));
        assert_eq!(
            worker.0.written, written,
            "expired bytes must not be written"
        );
    }
}

#[test]
fn stopped_owner_cannot_resurrect_from_queued_valid_reply() {
    let mut worker = queued(
        &protocol::response(Response::Assignment(assignment())),
        State::Running(id()),
    );
    worker.0.stop();
    assert_eq!(worker.0.poll(), Err(WorkerError::Retiring));
}

#[test]
fn runtime_execution_budget_remains_independent_of_ipc_allowance() {
    let first = crate::TickInput {
        transaction: id(),
        value: assignment().value,
        clock: ClockSnapshot::new(0).unwrap(),
    };
    let (mut vm, batch) = PropertyVm::prepare(
        "let n=0; export function update(v){if(n++ === 0)return v; while(true){}}",
        first,
        Limits::default(),
    )
    .unwrap();
    vm.accept(batch.transaction, 2).unwrap();
    let mut next = first;
    next.transaction.sequence += 1;
    next.transaction.base_revision = 2;
    assert_eq!(vm.tick(next), Err(ScriptError::BudgetExceeded));
    assert_eq!(Limits::default().tick_budget, Duration::from_millis(5));
}
