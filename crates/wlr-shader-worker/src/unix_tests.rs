use super::*;
use rustix::process::{Pid, test_kill_process};
#[cfg(target_os = "linux")]
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};

#[test]
fn executable_capability_path_is_preserved_verbatim() {
    let path = Path::new("/proc/12345/fd/67");
    let command = command(path);
    assert_eq!(command.get_program(), path.as_os_str());
    assert_eq!(command.get_args().collect::<Vec<_>>(), [SERVE]);
}

#[test]
fn pool_worker_count_respects_available_parallelism_and_affinity() {
    for (cpus, available, expected) in [
        (None, 2, 2),
        (None, 16, 8),
        (Some(14), 1, 1),
        (Some(6), 16, 6),
        (None, 1, 1),
    ] {
        assert_eq!(
            pool_worker_count(cpus, available),
            expected,
            "affinity CPUs {cpus:?}, available {available}"
        );
    }
}

#[test]
fn macos_pipe_profile_denies_all_file_access() {
    let profile = seatbelt_profile();
    assert!(profile.text().contains("(deny default)"));
    assert!(!profile.text().contains("(allow file"));
}

#[test]
fn frame_limit_and_cancellation_fail_before_child_execution() {
    let mut frame = BoundedFrame::new(|| Ok(()));
    frame.bytes.resize(HEADER_BYTES + IPC_BYTES - 1, 0);
    assert!(frame.write_all(&[0, 1]).is_err());
    assert_eq!(frame.bytes.len(), HEADER_BYTES + IPC_BYTES - 1);

    let mut frame = BoundedFrame::new(|| Err(error("cancelled", "test stop")));
    assert!(frame.write_all(b"request").is_err());
    assert_eq!(frame.bytes.len(), HEADER_BYTES);
}

#[test]
fn clean_eof_is_distinct_from_truncated_and_oversized_frames() {
    let mut bytes = Vec::new();
    assert_eq!(read_frame(&mut &b""[..], &mut bytes).unwrap(), None);
    for mut input in [
        &b"\x01"[..],
        &b"\x01\x00\x00\x00"[..],
        &b"\x01\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00"[..],
    ] {
        let error = read_frame(&mut input, &mut bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }
    let oversized = (IPC_BYTES as u32 + 1).to_le_bytes();
    let error = read_frame(&mut oversized.as_slice(), &mut bytes).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn frame_round_trip_encodes_the_length_and_request_id_as_little_endian() {
    let mut frame = BoundedFrame::new(|| Ok(()));
    frame.write_all(b"{}").unwrap();
    let mut wire = Vec::new();
    let id = 0x0807_0605_0403_0201;
    write_frame(&mut wire, &mut frame.finish(), id).unwrap();
    assert_eq!(wire, b"\x02\x00\x00\x00\x01\x02\x03\x04\x05\x06\x07\x08{}");
    let mut bytes = Vec::new();
    assert_eq!(
        read_frame(&mut wire.as_slice(), &mut bytes).unwrap(),
        Some(id)
    );
    assert_eq!(bytes, b"{}");
}

fn owned_worker(child: Supervised) -> Worker {
    let capacity = Arc::new(Capacity {
        occupied: AtomicUsize::new(1),
        available: Condvar::new(),
    });
    Worker {
        child: Some(child),
        slot: Some(Slot {
            capacity,
            release_on_drop: true,
        }),
        requests: 0,
        recycle_at: Instant::now() + Duration::from_secs(60),
    }
}

fn sleeping_worker() -> Worker {
    let child = Supervised::spawn_piped(Command::new("/bin/sleep").arg("30"), &PROFILE)
        .expect("owned CPU child fixture");
    owned_worker(child)
}

#[test]
fn drop_of_pending_cleanup_kills_and_reaps_every_owned_child() {
    let workers = vec![sleeping_worker(), sleeping_worker()];
    let pids: Vec<_> = workers
        .iter()
        .map(|worker| Pid::from_raw(worker.child.as_ref().unwrap().id() as i32).unwrap())
        .collect();
    let owner: Box<dyn ShaderWorkerCleanup> = Box::new(PendingCleanup(workers));
    for &pid in &pids {
        test_kill_process(pid).expect("fixture is alive before drop");
    }
    drop(owner);
    for pid in pids {
        assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn pending_cleanup_drop_releases_its_slot_only_after_the_background_reap() {
    use rustix::process::{WaitId, WaitIdOptions, waitid};

    let mut child = Supervised::spawn_piped(
        Command::new("/bin/sh").args(["-c", "read -r line || exit 0"]),
        &PROFILE,
    )
    .expect("spawn child that waits for stdin EOF");
    child.skip_group_kill_for_test();
    let stdin = child.take_stdin().expect("test controls EOF");
    let pid = Pid::from_raw(child.id() as i32).unwrap();
    let worker = owned_worker(child);
    let capacity = Arc::clone(&worker.slot.as_ref().unwrap().capacity);
    let mut owner: Box<dyn ShaderWorkerCleanup> = Box::new(PendingCleanup(vec![worker]));
    let wait_options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;

    assert!(owner.retry_retire(Instant::now()).is_err());
    drop(owner);
    assert_eq!(capacity.occupied.load(Ordering::Relaxed), 1);
    assert!(waitid(WaitId::Pid(pid), wait_options).unwrap().is_none());
    drop(stdin);

    let end = Instant::now() + Duration::from_secs(5);
    while capacity.occupied.load(Ordering::Relaxed) != 0 {
        assert!(
            Instant::now() < end,
            "reaped worker did not release its slot"
        );
        std::thread::sleep(POLL_SLICE);
    }
    assert_eq!(
        waitid(WaitId::Pid(pid), wait_options).unwrap_err(),
        rustix::io::Errno::CHILD,
    );
}

#[cfg(target_os = "linux")]
fn occupied_after_worker_drop_with_echild(signal_error: Option<&str>) -> usize {
    use rustix::process::{WaitOptions, waitpid};

    let mut child = Supervised::spawn_piped(&mut Command::new("/bin/true"), &PROFILE)
        .expect("spawn worker that exits immediately");
    if let Some(reason) = signal_error {
        child.simulate_group_signal_failure(reason);
    } else {
        child.skip_group_kill_for_test();
    }
    let pid = Pid::from_raw(child.id() as i32).expect("fixture has a valid PID");
    waitpid(Some(pid), WaitOptions::empty())
        .expect("wait directly before the supervisor retires the child")
        .expect("direct wait returned an exit status");

    let worker = owned_worker(child);
    let mut capacity = Arc::clone(&worker.slot.as_ref().expect("worker owns its slot").capacity);
    assert_eq!(capacity.occupied.load(Ordering::Relaxed), 1);
    drop(worker);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // The slot drops its reference after applying the callback result.
        if let Some(capacity) = Arc::get_mut(&mut capacity) {
            return *capacity.occupied.get_mut();
        }
        assert!(
            Instant::now() < deadline,
            "background callback did not finish"
        );
        std::thread::sleep(POLL_SLICE);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn worker_drop_releases_its_slot_when_the_child_was_already_waited_for() {
    assert_eq!(occupied_after_worker_drop_with_echild(None), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn worker_drop_keeps_its_slot_charged_on_echild_after_a_group_signal_failure() {
    assert_eq!(
        occupied_after_worker_drop_with_echild(Some("simulated group signal failure")),
        1
    );
}

#[test]
fn terminal_uncertainty_keeps_the_slot_charged_and_never_resignals_a_reaped_group() {
    let mut worker = sleeping_worker();
    let capacity = Arc::clone(&worker.slot.as_ref().unwrap().capacity);
    let status = worker
        .child_mut()
        .retire_until(Instant::now() + RETIRE_WAIT)
        .unwrap();
    worker
        .child_mut()
        .simulate_terminal_uncertainty("simulated group signal failure after direct reap");
    let mut pending = PendingCleanup(vec![worker]);
    for _ in 0..2 {
        assert!(pending.retry_retire(Instant::now() + POLL_SLICE).is_err());
        let child = pending.0[0].child_mut();
        assert_eq!(child.reaped(), Some(status));
        assert!(!child.group_signal_sent());
    }
    drop(pending);
    assert_eq!(capacity.occupied.load(Ordering::Relaxed), 1);
}

#[cfg(target_os = "linux")]
pub(super) const CPU_LIMIT_REQUEST: &str = "spin until the soft CPU limit";

#[cfg(target_os = "linux")]
#[test]
#[ignore = "subprocess helper for worker_main tests; its parent runs it"]
fn cpu_limit_worker_fixture() {
    // libtest runs this fixture on a test thread. Report the TID whose
    // affinity worker_main may change.
    {
        let mut stdout = io::stdout().lock();
        let tid = rustix::thread::gettid().as_raw_pid();
        stdout
            .write_all(&tid.to_le_bytes())
            .expect("send worker TID");
        stdout.flush().expect("flush worker TID");
    }
    worker_main(&[SERVE.to_owned()]).expect("serve the CPU limit fixture");
}

#[cfg(target_os = "linux")]
fn cpu_limit_worker_command() -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command
        .args([
            "--exact",
            "unix::tests::cpu_limit_worker_fixture",
            "--ignored",
            "--format=terse",
        ])
        .env_remove("RUST_TEST_SHUFFLE")
        .env_remove("RUST_TEST_SHUFFLE_SEED");
    command
}

#[cfg(target_os = "linux")]
#[test]
fn shader_worker_respects_inherited_affinity() {
    std::thread::spawn(|| {
        let inherited = sched_getaffinity(None).expect("read inherited affinity");
        if inherited.count() == 0 {
            return;
        }
        let inherited_cpus = (0..CpuSet::MAX_CPU).filter(|&cpu| inherited.is_set(cpu));
        let mixed_pair = wlr_cpu::worker_set(1).cpus.and_then(|eligible| {
            let &selected = eligible.first()?;
            let excluded = inherited_cpus.clone().find(|cpu| !eligible.contains(cpu))?;
            Some((selected, excluded))
        });
        let mut narrowed = CpuSet::new();
        let expected = if let Some((selected, excluded)) = mixed_pair {
            narrowed.set(selected);
            let expected = narrowed;
            narrowed.set(excluded);
            expected
        } else {
            for cpu in inherited_cpus.take(2) {
                narrowed.set(cpu);
            }
            narrowed
        };
        sched_setaffinity(None, &narrowed).expect("narrow the parent thread affinity");
        assert_eq!(
            sched_getaffinity(None).expect("read the narrowed parent affinity"),
            narrowed
        );

        let (_worker, tid) = start_serving_worker();
        assert_eq!(
            sched_getaffinity(Some(tid)).expect("read the serving thread's affinity"),
            expected,
            "worker inherited {narrowed:?}"
        );
    })
    .join()
    .unwrap();
}

#[cfg(target_os = "linux")]
fn start_serving_worker() -> (Worker, Pid) {
    const HARNESS_BANNER: &[u8] = b"\nrunning 1 test\n";
    let child = Supervised::spawn_piped(&mut cpu_limit_worker_command(), &PROFILE)
        .expect("spawn worker with the production limits");
    let mut worker = owned_worker(child);
    worker
        .child_mut()
        .set_pipes_nonblocking()
        .expect("nonblocking worker pipes");
    let budget = Budget {
        end: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
        stopped: Cell::new(None),
    };

    // The libtest banner and the serving TID precede any protocol traffic.
    let mut banner = [0; HARNESS_BANNER.len()];
    let mut tid = [0; size_of::<i32>()];
    let mut output = Pipe {
        fd: worker.child_mut().stdout_mut().expect("piped stdout"),
        budget: &budget,
    };
    output
        .read_exact(&mut banner)
        .expect("read the fixture's test harness banner");
    assert_eq!(&banner, HARNESS_BANNER);
    output.read_exact(&mut tid).expect("read the serving TID");
    let tid = Pid::from_raw(i32::from_le_bytes(tid)).expect("positive serving TID");

    let request = CompileRequest::Prepare(fixture_source());
    let mut frame = BoundedFrame::new(|| budget.check());
    serde_json::to_writer(&mut frame, &request).expect("encode the prepare request");
    let response = worker
        .exchange(&request, &mut frame.finish(), &budget)
        .expect("receive the worker's response");
    assert!(
        matches!(response, CompileResponse::Prepared(Ok(_))),
        "{response:?}"
    );
    (worker, tid)
}

#[cfg(target_os = "linux")]
#[test]
fn serving_worker_has_a_bounded_hard_cpu_limit_after_a_request() {
    let inherited = getrlimit(rustix::process::Resource::Cpu);
    let expected_hard = cap_inherited(
        30,
        Inherited {
            soft: inherited.current,
            hard: inherited.maximum,
        },
    );
    let (mut worker, _) = start_serving_worker();

    let pid = worker.child_mut().id();
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits"))
        .expect("read the running worker's limits");
    let mut cpu_limits = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max cpu time"))
        .expect("find the CPU limit row")
        .split_whitespace();
    let soft: u64 = cpu_limits
        .next()
        .expect("soft limit")
        .parse()
        .expect("finite soft limit");
    let hard: u64 = cpu_limits
        .next()
        .expect("hard limit")
        .parse()
        .expect("finite hard limit");
    assert_eq!(hard, expected_hard, "worker hard CPU limit");
    assert!(
        soft <= hard,
        "soft CPU limit {soft} exceeds hard limit {hard}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn serving_worker_dies_from_sigxcpu_even_if_inherited_blocked_and_ignored() {
    const CPU_TEST_PROFILE: Profile = Profile {
        limits: &[(Resource::CpuSeconds, 6)],
        no_new_privs: true,
    };
    let mut command = cpu_limit_worker_command();
    wlr_process::limits::inherit_ignored_cpu_signal_for_test(&mut command);
    let mut child = Supervised::spawn_piped(&mut command, &CPU_TEST_PROFILE).expect("spawn worker");
    child
        .set_pipes_nonblocking()
        .expect("nonblocking worker pipes");

    let mut source = fixture_source();
    source.label = CPU_LIMIT_REQUEST.into();
    let mut request = BoundedFrame::new(|| Ok(()));
    serde_json::to_writer(&mut request, &CompileRequest::Prepare(source)).unwrap();
    let budget = Budget {
        end: Instant::now() + Duration::from_secs(30),
        cancel: &|| false,
        stopped: Cell::new(None),
    };
    write_frame(
        &mut Pipe {
            fd: child.stdin_mut().unwrap(),
            budget: &budget,
        },
        &mut request.finish(),
        1,
    )
    .expect("send the busy request");

    assert!(wait_for_exit(
        &mut child,
        budget.end - Duration::from_secs(10)
    ));
    let status = child
        .retire_until(Instant::now() + RETIRE_WAIT)
        .expect("reap the exited worker");
    assert_eq!(status.signal(), Some(Signal::XCPU.as_raw()), "{status}");
}

#[test]
fn launcher_refuses_cancelled_expired_and_relative_requests_before_spawn() {
    let request = CompileRequest::Prepare(fixture_source());
    let future = Instant::now() + Duration::from_secs(30);
    for (executable, end, cancelled, needle) in [
        (
            "/must-not-execute",
            future,
            true,
            "worker: cancelled: host requested stop",
        ),
        (
            "/must-not-execute",
            Instant::now(),
            false,
            "worker: program_timeout: host/program deadline",
        ),
        ("must-not-execute", future, false, "absolute executable"),
    ] {
        let pool = Pool::default();
        let Err(ShaderHostError::Failed(reason)) =
            pool.transact(Path::new(executable), &request, end, &|| cancelled)
        else {
            panic!("refusal must be ordinary and spawn nothing")
        };
        assert!(reason.contains(needle), "{reason}");
        assert_eq!(pool.capacity.occupied.load(Ordering::Relaxed), 0);
    }
}

pub(super) fn fixture_source() -> wlr_content::shader::model::SourceProgram {
    wlr_content::shader::model::SourceProgram {
        label: "first-party CPU control".into(),
        vertex: "attribute vec3 a_Position; attribute vec2 a_TexCoord; varying vec2 uv;void main(){gl_Position=vec4(a_Position,1.0);uv=a_TexCoord;}".into(),
        fragment: "varying vec2 uv;void main(){gl_FragColor=vec4(uv,0.5,1.0);}".into(),
        material_constants: Default::default(),
        override_constants: Default::default(),
        material_combos: Default::default(),
        override_combos: Default::default(),
        material_textures: Default::default(),
        override_textures: Default::default(),
        closure: Vec::new(),
        scripted_constants: Default::default(),
    }
}
