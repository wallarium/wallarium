//! The launcher confines a script child before exec: a stand-in executable
//! (it does not apply any limit itself) proves the budget is the host's.
//! Linux only: address-space limit and `/proc`.
use super::*;
use crate::{ClockSnapshot, PropertyId, Vec3};
use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf, thread};

struct StandIn(PathBuf);

impl StandIn {
    fn new(name: &str, body: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-script-{name}-{}-{:?}",
            std::process::id(),
            Instant::now()
        ));
        fs::write(&path, body).expect("write stand-in worker");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod stand-in");
        Self(path)
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn input() -> TickInput {
    TickInput {
        transaction: TransactionId {
            generation: 1,
            sequence: 1,
            base_revision: 0,
            property: PropertyId {
                object: 1,
                effect: 2,
                pass: 3,
            },
        },
        value: Vec3::new(0.25, 0.5, 0.75).expect("finite fixture"),
        clock: ClockSnapshot::new(0).expect("exact fixture clock"),
    }
}

fn reap(worker: &mut ScriptWorker) {
    worker.stop();
    let end = Instant::now() + Duration::from_secs(2);
    while worker.poll_retirement() != Retirement::Reaped {
        assert!(Instant::now() < end, "stand-in child must be reaped");
        thread::sleep(Duration::from_millis(1));
    }
}

/// A child that reserves 3 GiB (lazily, no RSS without the limit) and then
/// hangs: confined, the kernel refuses the mapping and the child dies on its
/// own; the supervisor reports a dead child, not a timeout, and keeps running.
#[test]
fn memory_exhausting_child_dies_under_address_space_limit_and_supervisor_sees_it() {
    let stand_in = StandIn::new(
        "oom",
        "#!/usr/bin/python3 -I\nimport mmap, time\nmmap.mmap(-1, 3 << 30, flags=mmap.MAP_PRIVATE)\ntime.sleep(30)\n",
    );
    let mut worker =
        ScriptWorker::spawn(&stand_in.0, "", input(), Limits::default()).expect("spawn stand-in");
    // Only the kernel limit may end this child: no delivery deadline interferes.
    worker.deadline = Instant::now() + Duration::from_secs(60);
    let end = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = worker.child.try_reap().expect("wait stand-in") {
            break status;
        }
        if Instant::now() >= end {
            reap(&mut worker);
            panic!("a child past its address-space budget must die, not linger");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(1), "refused allocation, {status}");
    let error = loop {
        match worker.poll() {
            Ok(None) => thread::sleep(Duration::from_millis(1)),
            Ok(Some(event)) => panic!("dead child produced {event:?}"),
            Err(error) => break error,
        }
    };
    assert!(
        matches!(error, WorkerError::Exited | WorkerError::Pipe),
        "{error:?}"
    );
    reap(&mut worker);
}

#[test]
fn child_runs_in_its_own_group_without_new_privileges_and_bounded() {
    let stand_in = StandIn::new("idle", "#!/bin/sh\nexec sleep 30\n");
    let mut worker =
        ScriptWorker::spawn(&stand_in.0, "", input(), Limits::default()).expect("spawn stand-in");
    let pid = worker.child.id();
    let status = fs::read_to_string(format!("/proc/{pid}/status")).expect("child status");
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).expect("child limits");
    let pgid = rustix::process::getpgid(rustix::process::Pid::from_raw(pid.cast_signed()))
        .expect("child group");
    reap(&mut worker);
    assert!(
        status.lines().any(|line| line == "NoNewPrivs:\t1"),
        "{status}"
    );
    assert_eq!(pgid.as_raw_nonzero().get().cast_unsigned(), pid);
    let row = |name: &str| {
        limits
            .lines()
            .find(|line| line.starts_with(name))
            .unwrap_or_else(|| panic!("{name} in {limits}"))
            .split_whitespace()
            .rev()
            .skip(1)
            .take(2)
            .collect::<Vec<_>>()
    };
    assert_eq!(row("Max address space"), ["1073741824", "1073741824"]);
    assert_eq!(row("Max file size"), ["67108864", "67108864"]);
    assert_eq!(row("Max core file size"), ["0", "0"]);
    assert_eq!(row("Max open files"), ["64", "64"]);
}
