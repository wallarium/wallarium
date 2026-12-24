use super::super::Forwarding;
use super::*;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::time::Duration;

const CLEAN: ResourceCounts = ResourceCounts {
    oom: Some(0),
    oom_kill: Some(0),
    pids_max: Some(0),
};

fn finished(cause: StopCause, signal: bool, status: u8, counts: ResourceCounts) -> Record {
    Record {
        pid: 41,
        cause,
        signal,
        status,
        counts,
    }
}
#[test]
fn strict_wire_roundtrip_rejects_reserved_phase_status_and_pid() {
    let record = finished(StopCause::HostLeaseExpired, true, 9, CLEAN);
    assert_eq!(
        Record::decode(Header::decode(&record.header().encode()).unwrap()).unwrap(),
        record
    );
    for bit in [0, 3, 4, 5, 9, 10, 11, 18, 63] {
        let mut header = record.header();
        header.sequence ^= 1 << bit;
        assert!(Record::decode(header).is_err(), "bit {bit}");
    }
    let mut timed = record.header();
    timed.nanos = 1;
    assert!(Record::decode(timed).is_err());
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
    assert!(observed.accept(record.header()).is_err());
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
        StopCause::SandboxNotEnding,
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
        .accept(finished(StopCause::ChildExit, false, code, CLEAN).header())
        .unwrap();
    assert!(observed.frame_path_failed());
    assert_eq!(observed.final_reason(), Some(None));
}
#[test]
fn the_outcome_comes_once_and_only_from_the_owned_supervisor() {
    let record = finished(StopCause::HostLeaseExpired, true, 9, CLEAN);
    assert!(Observed::default().accept(record.header()).is_err());
    let mut observed = Observed::default();
    observed.bind(41);
    observed.accept(record.header()).unwrap();
    assert_eq!(
        observed.final_reason(),
        Some(Some(crate::CefRecoveryReason::TransportDisconnected))
    );
    assert!(observed.accept(record.header()).is_err());
}
struct Silent;
impl Read for Silent {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::ErrorKind::WouldBlock.into())
    }
}
#[test]
fn a_silent_host_ends_the_browser_and_the_final_follows_the_owned_wait() {
    let (mut reader, writer) = io::pipe().unwrap();
    let flags = rustix::fs::fcntl_getfl(&writer).unwrap();
    let reports = Reports {
        pipe: independent_pipe(&writer),
    };
    assert!(reports.pipe.is_some());
    assert_eq!(rustix::fs::fcntl_getfl(&writer).unwrap(), flags);
    let now = Instant::now();
    let mut forwarding = Forwarding::new(now - Duration::from_millis(5001));
    let mut first = None;
    assert!(
        forwarding.step(&mut Silent, &mut Some(Vec::new()), || now, &mut |s| first =
            Some(s)),
        "nobody needs this browser: it is killed at once"
    );
    // A real owned, bounded /bin/true child supplies actual wait status. No synthetic
    // status is claimed as proof of reaping; no browser/scope is involved here.
    let mut child = std::process::Command::new("/usr/bin/true")
        .env_clear()
        .spawn()
        .unwrap();
    let status = child.wait().unwrap();
    reports.final_child(first.unwrap().cause, status, CLEAN, &mut None);
    let mut bytes = [0; HEADER_BYTES];
    reader.read_exact(&mut bytes).unwrap();
    assert_eq!(
        Record::decode(Header::decode(&bytes).unwrap())
            .unwrap()
            .recovery(),
        Some(crate::CefRecoveryReason::TransportDisconnected)
    );
}
/// A busy host reads its full status pipe late, and still learns the outcome.
#[test]
fn the_final_waits_for_room_in_the_status_pipe() {
    let (mut reader, writer) = io::pipe().unwrap();
    let pipe = independent_pipe(&writer).unwrap();
    let mut filled = 0;
    loop {
        match rustix::io::write(&pipe, &[0; 4096]) {
            Ok(n) => filled += n,
            Err(rustix::io::Errno::AGAIN) => break,
            other => panic!("unexpected fill {other:?}"),
        }
    }
    let host = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        reader.read_exact(&mut vec![0; filled]).unwrap();
        let mut bytes = [0; HEADER_BYTES];
        reader.read_exact(&mut bytes).unwrap();
        Record::decode(Header::decode(&bytes).unwrap()).unwrap()
    });
    Reports { pipe: Some(pipe) }.final_child(
        StopCause::ChildSignal,
        std::process::ExitStatus::from_raw(9),
        CLEAN,
        &mut None,
    );
    assert_eq!(
        host.join().unwrap(),
        Record {
            pid: std::process::id(),
            ..finished(StopCause::ChildSignal, true, 9, CLEAN)
        }
    );
}
