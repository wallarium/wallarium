use super::super::{FirstStop, Forwarding};
use super::*;
use std::cell::Cell;
use std::io::{self, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::rc::Rc;

fn closing(deadline: u64) -> Record {
    Record {
        pid: 41,
        cause: StopCause::HostLeaseExpired,
        deadline,
        phase: Phase::Closing,
    }
}
const CLEAN: ResourceCounts = ResourceCounts {
    oom: Some(0),
    oom_kill: Some(0),
    pids_max: Some(0),
};

fn finished(cause: StopCause, signal: bool, status: u8, counts: ResourceCounts) -> Record {
    Record {
        pid: 41,
        cause,
        deadline: if matches!(cause, StopCause::ChildExit | StopCause::ChildSignal) {
            0
        } else {
            2_000_000_100
        },
        phase: Phase::Final {
            signal,
            status,
            counts,
        },
    }
}
#[test]
fn strict_wire_roundtrip_rejects_reserved_phase_status_and_pid() {
    let record = closing(2_000_000_100);
    assert_eq!(
        Record::decode(Header::decode(&record.header().encode()).unwrap()).unwrap(),
        record
    );
    for bit in [3, 5, 9, 10, 20, 26, 63] {
        let mut header = record.header();
        header.sequence ^= 1 << bit;
        assert!(Record::decode(header).is_err(), "bit {bit}");
    }
    for offset in [40, 44, 48, 52, 56, 60] {
        let mut bytes = record.header().encode();
        bytes[offset] = 1;
        assert!(Header::decode(&bytes).is_err(), "offset {offset}");
    }
    for pid in [0, u64::from(u32::MAX) + 1] {
        let mut header = record.header();
        header.generation = pid;
        assert!(Record::decode(header).is_err());
    }
    let mut observed = Observed::default();
    observed.bind(42);
    assert!(observed.accept(record.header(), 100, 100).is_err());
}
#[test]
fn final_roundtrips_numeric_counters_and_saturates_each_field() {
    let largest = COUNT_MASK - 1;
    let counts = |[oom, oom_kill, pids_max]: [Option<u64>; 3]| ResourceCounts {
        oom,
        oom_kill,
        pids_max,
    };
    for (raw, expected) in [
        ([None; 3], [None; 3]),
        ([Some(0); 3], [Some(0); 3]),
        (
            [Some(19), Some(largest - 1), Some(largest)],
            [Some(19), Some(largest - 1), Some(largest)],
        ),
        (
            [Some(largest + 1), Some(u64::MAX), Some(largest + 2)],
            [Some(largest); 3],
        ),
    ] {
        let header = finished(StopCause::ChildSignal, true, 64, counts(raw)).header();
        let record = Record::decode(Header::decode(&header.encode()).unwrap()).unwrap();
        assert_eq!(
            record,
            finished(StopCause::ChildSignal, true, 64, counts(expected))
        );
    }
    let mut invalid = finished(StopCause::ChildSignal, true, 65, CLEAN).header();
    assert!(Record::decode(invalid).is_err());
    invalid = finished(StopCause::ChildExit, false, 255, CLEAN).header();
    assert_eq!(
        Record::decode(invalid).unwrap(),
        finished(StopCause::ChildExit, false, 255, CLEAN)
    );
    invalid.sequence |= 1 << 62;
    assert!(Record::decode(invalid).is_err());
}

#[test]
fn terminal_authority_requires_narrow_first_cause() {
    for cause in [
        StopCause::HostEof,
        StopCause::HostReadError,
        StopCause::SandboxInputClosed,
        StopCause::SandboxInputError,
    ] {
        assert_eq!(finished(cause, true, 9, CLEAN).recovery(), None);
    }
    for code in [1, 78, 127, 255] {
        assert_eq!(
            finished(StopCause::ChildExit, false, code, CLEAN).recovery(),
            None
        );
    }
    assert_eq!(
        finished(StopCause::ChildExit, false, 0, CLEAN).recovery(),
        Some(crate::CefRecoveryReason::TransportDisconnected)
    );
    assert_eq!(
        finished(StopCause::ChildSignal, true, 9, CLEAN).recovery(),
        Some(crate::CefRecoveryReason::ProcessExited)
    );
    assert!(!finished(StopCause::ChildSignal, true, 9, CLEAN).crashed());
    for signal in [5, 6, 11] {
        for record in [
            finished(StopCause::ChildSignal, true, signal, CLEAN),
            finished(StopCause::ChildExit, false, 128 + signal, CLEAN),
        ] {
            assert!(record.crashed(), "{record:?}");
            assert_eq!(
                record.recovery(),
                Some(crate::CefRecoveryReason::ProcessExited)
            );
        }
    }
}

#[test]
fn reserved_child_exit_identifies_gpu_failure_without_a_helper_fault_record() {
    let code = crate::cef_gpu_frames::FAILURE_EXIT_CODE;
    let mut observed = Observed::default();
    observed.bind(41);
    observed
        .accept(
            finished(StopCause::ChildExit, false, code, CLEAN).header(),
            100,
            100,
        )
        .unwrap();
    assert!(observed.frame_path_failed());
    assert_eq!(observed.final_reason(), Some(None));
}
#[test]
fn duplicate_closing_cannot_extend_and_old_final_is_not_a_new_wait() {
    let record = closing(2_000_000_100);
    let mut observed = Observed::default();
    observed.bind(41);
    observed.accept(record.header(), 100, 100).unwrap();
    observed
        .accept(record.header(), 1_000_000_100, 1_000_000_100)
        .unwrap();
    assert!(observed.waiting(2_200_000_100));
    assert!(!observed.waiting(2_200_000_101));
    assert!(
        observed
            .accept(
                closing(3_000_000_100).header(),
                1_000_000_100,
                1_000_000_100
            )
            .is_err()
    );
    assert!(
        Observed::default()
            .accept(record.header(), 100, 100)
            .is_err()
    );
    let mut late = Observed::default();
    late.bind(41);
    late.accept(record.header(), 17_000_000_100, 17_000_000_100)
        .unwrap();
    assert!(late.waiting(17_200_000_100));
    assert!(!late.waiting(17_200_000_101));
    late.accept(record.header(), 17_150_000_100, 17_150_000_100)
        .unwrap();
    assert!(!late.waiting(17_200_000_101));
    late.accept(
        finished(StopCause::HostLeaseExpired, true, 9, CLEAN).header(),
        17_200_000_100,
        17_200_000_100,
    )
    .unwrap();
    assert_eq!(
        late.final_reason(),
        Some(Some(crate::CefRecoveryReason::TransportDisconnected))
    );
    assert!(
        late.accept(record.header(), 17_200_000_100, 17_200_000_100)
            .is_err()
    );
    let mut future = Observed::default();
    future.bind(41);
    assert!(
        future
            .accept(closing(2_000_000_101).header(), 100, 100)
            .is_err()
    );
    assert!(
        future
            .accept(closing(u64::MAX).header(), u64::MAX - 100, u64::MAX - 100)
            .is_err()
    );
}
struct Silent;
impl Read for Silent {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}
struct Sink(Rc<Cell<bool>>);
impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        panic!("no flush")
    }
}
impl Drop for Sink {
    fn drop(&mut self) {
        self.0.set(true);
    }
}
#[test]
fn actual_forwarding_emits_closing_before_sink_drop_and_final_after_owned_wait() {
    let (mut reader, writer) = io::pipe().unwrap();
    let read_flags = rustix::fs::fcntl_getfl(&reader).unwrap();
    rustix::fs::fcntl_setfl(&reader, read_flags | rustix::fs::OFlags::NONBLOCK).unwrap();
    let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
    let mut reports = Reports {
        pipe: independent_pipe(&writer),
        closing: None,
    };
    assert!(reports.pipe.is_some());
    assert_eq!(rustix::fs::fcntl_getfl(&writer).unwrap(), flags);
    let now = Instant::now();
    let mut forwarding = Forwarding::new(now - Duration::from_millis(5001));
    let dropped = Rc::new(Cell::new(false));
    let mut sink = Some(Sink(Rc::clone(&dropped)));
    let mut first = None;
    forwarding
        .step_observing_close(
            &mut Silent,
            &mut sink,
            || now,
            &mut |s| first = Some(s),
            &mut |s: FirstStop, since| {
                assert!(!dropped.get());
                reports.closing(s.cause, since);
                let mut bytes = [0; HEADER_BYTES];
                reader.read_exact(&mut bytes).unwrap();
                let record = Record::decode(Header::decode(&bytes).unwrap()).unwrap();
                assert_eq!(record.cause, StopCause::HostLeaseExpired);
                assert_eq!(record.phase, Phase::Closing);
            },
        )
        .unwrap();
    assert!(dropped.get());
    assert!(
        !forwarding
            .step_observing_close(
                &mut Silent,
                &mut sink,
                || now + Duration::from_millis(1999),
                &mut |_| panic!("first changed"),
                &mut |_, _| panic!("close renewed")
            )
            .unwrap()
    );
    assert!(
        forwarding
            .step_observing_close(
                &mut Silent,
                &mut sink,
                || now + Duration::from_secs(2),
                &mut |_| panic!("first changed"),
                &mut |_, _| panic!("close renewed")
            )
            .unwrap()
    );
    // A real owned, bounded /bin/true child supplies actual wait status. No synthetic
    // status is claimed as proof of reaping; no browser/scope is involved here.
    let mut child = std::process::Command::new("/usr/bin/true")
        .env_clear()
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(child.try_wait().unwrap().is_some());
    reports.final_child(
        first.unwrap().cause,
        status,
        ResourceCounts {
            oom: Some(0),
            oom_kill: Some(0),
            pids_max: Some(0),
        },
        &mut None,
    );
    let mut bytes = [0; HEADER_BYTES];
    reader.read_exact(&mut bytes).unwrap();
    assert_eq!(
        Record::decode(Header::decode(&bytes).unwrap())
            .unwrap()
            .recovery(),
        Some(crate::CefRecoveryReason::TransportDisconnected)
    );
}
#[test]
fn full_status_pipe_reports_final_timeout_without_delaying_sink_close() {
    let (_reader, writer) = io::pipe().unwrap();
    let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
    let pipe = independent_pipe(&writer).unwrap();
    assert!(
        rustix::fs::fcntl_getfl(&pipe)
            .unwrap()
            .contains(rustix::fs::OFlags::NONBLOCK)
    );
    let mut filled = 0;
    loop {
        match rustix::io::write(&pipe, &[0; 4096]) {
            Ok(n) => {
                filled += n;
                assert!(filled <= 1024 * 1024);
            }
            Err(rustix::io::Errno::AGAIN) => break,
            other => panic!("unexpected fill {other:?}"),
        }
    }
    let mut reports = Reports {
        pipe: Some(pipe),
        closing: None,
    };
    let now = Instant::now();
    let mut forwarding = Forwarding::new(now - Duration::from_millis(5001));
    let mut sink = Some(Vec::new());
    forwarding
        .step_observing_close(
            &mut Silent,
            &mut sink,
            || now,
            &mut |_| {},
            &mut |s, since| reports.closing(s.cause, since),
        )
        .unwrap();
    assert!(sink.is_none());
    assert!(!emit(
        reports.pipe.as_ref(),
        closing(2_000_000_100).header()
    ));
    let (mut diagnostic_reader, diagnostic_writer) = io::pipe().unwrap();
    let flags_read = rustix::fs::fcntl_getfl(&diagnostic_reader).unwrap();
    rustix::fs::fcntl_setfl(
        &diagnostic_reader,
        flags_read | rustix::fs::OFlags::NONBLOCK,
    )
    .unwrap();
    let mut diagnostics = independent_pipe(&diagnostic_writer);
    assert!(diagnostics.is_some());
    let start = Instant::now();
    reports.final_child(
        StopCause::HostLeaseExpired,
        std::process::ExitStatus::from_raw(9),
        ResourceCounts::default(),
        &mut diagnostics,
    );
    let elapsed = start.elapsed();
    assert!(elapsed >= FINAL_WRITE_BUDGET, "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    let mut line = [0; 512];
    let count = diagnostic_reader.read(&mut line).unwrap();
    let log = std::str::from_utf8(&line[..count]).unwrap();
    assert!(
        log.contains("CEF supervisor Final delivery failed"),
        "{log}"
    );
    assert!(
        forwarding
            .step_observing_close(
                &mut Silent,
                &mut sink,
                || now + Duration::from_secs(2),
                &mut |_| panic!("first changed"),
                &mut |_, _| panic!("renewed")
            )
            .unwrap()
    );
    assert_eq!(rustix::fs::fcntl_getfl(&writer).unwrap(), flags);
}
