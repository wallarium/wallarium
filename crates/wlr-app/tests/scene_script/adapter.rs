//! Run these ignored tests with explicit trusted helper paths.
use super::*;
use wlr_content::{PropertyIdentity, Vec3Target};

const COUNTER: &str =
    "let calls=0; export function update(v){calls++;return {x:calls,y:Date.now(),z:v.z}}";
fn pin(variable: &str) -> Executable {
    let path = std::env::var_os(variable).expect("ENV supplies explicit trusted helper path");
    Executable::open(std::path::Path::new(&path)).expect("trusted owned ELF pin")
}
#[cfg(target_os = "linux")]
fn only_worker_child(executable: &std::path::Path) -> rustix::process::Pid {
    let exe = std::fs::canonicalize(executable).expect("resolve pinned worker executable");
    let parent_pid = std::process::id();
    let mut children = Vec::new();
    for entry in std::fs::read_dir("/proc").expect("list processes") {
        let entry = entry.expect("read process entry");
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if matches!(crate::service_supervisor::process(pid), Ok(Some((parent, _))) if parent == parent_pid)
            && std::fs::read_link(entry.path().join("exe")).is_ok_and(|path| path == exe)
        {
            children.push(pid);
        }
    }
    assert_eq!(
        children.len(),
        1,
        "expected one worker child, found {children:?}"
    );
    let pid = i32::try_from(children[0]).expect("worker PID fits in i32");
    rustix::process::Pid::from_raw(pid).expect("worker PID is nonzero")
}
#[cfg(target_os = "linux")]
fn stop_child(pid: rustix::process::Pid) {
    rustix::process::kill_process(pid, rustix::process::Signal::STOP).expect("stop owned worker");
    let stat = format!("/proc/{}/stat", pid.as_raw_pid());
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let record = std::fs::read_to_string(&stat).expect("read owned worker stat");
        let (_, fields) = record
            .rsplit_once(") ")
            .expect("worker stat has a state field");
        if fields.starts_with("T ") {
            return;
        }
        assert!(Instant::now() < deadline, "worker {pid:?} did not stop");
        thread::sleep(Duration::from_micros(100));
    }
}
fn spec(source: &str, generation: u64) -> InstanceSpec {
    InstanceSpec {
        module: PropertyModule::tint_color(
            PropertyIdentity {
                object_index: 3,
                effect_index: 1,
                pass_index: 0,
            },
            Vec3Target::TintColor {
                image: 0,
                effect: 0,
            },
            source.to_owned(),
            [0.25, 0.5, 0.75],
        )
        .expect("bounded authored module"),
        generation: NonZeroU64::new(generation).expect("nonzero generation"),
        clock: ClockPolicy::Fixed(ClockSnapshot::new(1234).expect("exact fixture clock")),
        max_fps: 240,
    }
}
fn spawn(source: &str) -> SceneScripts {
    SceneScripts::spawn(pin("WLR_SCRIPT_WORKER_BIN"), spec(source, 71)).expect("spawn supervisor")
}
fn next(client: &mut SceneScripts) -> Event {
    let outer = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(event) = client.poll().expect("nonblocking script event") {
            return event;
        }
        assert!(Instant::now() < outer, "script event outer bound");
        thread::sleep(Duration::from_micros(100));
    }
}
fn assignment(client: &mut SceneScripts) -> Batch {
    match next(client) {
        Event::Assignment(batch) => batch,
        event => panic!("assignment expected: {event:?}"),
    }
}
fn commit_and_ack(client: &mut SceneScripts, batch: Batch, revision: u64) {
    let generation = batch.transaction().generation;
    client
        .commit_receipt(batch, revision)
        .expect("host receipt admitted");
    assert_eq!(
        client.awaiting_ack,
        Some(revision),
        "host mutation/receipt alone is not ACK"
    );
    assert!(
        matches!(next(client), Event::Accepted { generation: actual, revision: current }
        if actual == generation && current == revision),
        "actual worker ACK required"
    );
}
fn retire(client: &mut SceneScripts) -> Retired {
    client.request_stop();
    let outer = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(retired) = client
            .poll_retirement()
            .expect("owned child and thread cleanup")
        {
            return retired;
        }
        assert!(
            Instant::now() < outer,
            "owned script retirement outer bound"
        );
        thread::sleep(Duration::from_micros(100));
    }
}
fn paused_idle(client: &SceneScripts) {
    let outer = Instant::now() + Duration::from_secs(2);
    loop {
        let mut fd = [PollFd::new(&client.controls.wake_read, PollFlags::IN)];
        rustix::event::poll(&mut fd, Some(&Timespec::default())).expect("probe owned control wake");
        if client
            .controls
            .observations
            .idle_waiting
            .load(Ordering::Acquire)
            && fd[0].revents().is_empty()
        {
            // Avoid mistaking the tiny drain→wait-return transition for a new
            // indefinite wait after the last client wake.
            let waits = client.controls.observations.waits.load(Ordering::Acquire);
            thread::sleep(Duration::from_millis(1));
            if waits == client.controls.observations.waits.load(Ordering::Acquire)
                && client
                    .controls
                    .observations
                    .idle_waiting
                    .load(Ordering::Acquire)
            {
                return;
            }
        }
        assert!(
            Instant::now() < outer,
            "supervisor must reach indefinite paused wait"
        );
        thread::sleep(Duration::from_micros(100));
    }
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn initial_prepare_closed_until_actual_ack_and_one_result_slot() {
    let mut client = spawn(COUNTER);
    client.set_admission(Admission::Active);
    let outer = Instant::now() + Duration::from_secs(2);
    while !client.controls.event_pending() {
        assert!(Instant::now() < outer);
        thread::sleep(Duration::from_micros(100));
    }
    // No App polling or receipt: one candidate remains, never a tick backlog.
    thread::sleep(Duration::from_millis(30));
    let batch = assignment(&mut client);
    assert_eq!(batch.transaction().sequence, 1);
    assert_eq!(batch.transaction().base_revision, 0);
    assert_eq!(batch.slot(), client.expected_slot);
    assert_eq!(batch.rgb(), [1.0, 1234.0, 0.75]);
    assert!(client.poll().expect("no ACK before host receipt").is_none());
    client.set_admission(Admission::Paused);
    commit_and_ack(&mut client, batch, 1);
    let retired = retire(&mut client);
    assert!(!retired.module.source.is_empty());
    assert!(
        client
            .poll_retirement()
            .expect("idempotent retirement")
            .is_none()
    );
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn pause_idle_blocks_then_resume_advances_once_without_catchup() {
    let mut client = spawn(COUNTER);
    let first = assignment(&mut client);
    commit_and_ack(&mut client, first, 1);
    paused_idle(&client);
    let waits = client.controls.observations.waits.load(Ordering::Acquire);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        client.controls.observations.waits.load(Ordering::Acquire),
        waits,
        "paused idle must not poll FPS/1ms timers"
    );
    client.set_admission(Admission::Active);
    let second = assignment(&mut client);
    assert_eq!(second.rgb()[0], 2.0);
    assert_eq!(second.transaction().sequence, 2);
    client.set_admission(Admission::Paused);
    commit_and_ack(&mut client, second, 2);
    paused_idle(&client);
    thread::sleep(Duration::from_millis(50));
    client.set_admission(Admission::Active);
    let third = assignment(&mut client);
    assert_eq!(
        third.rgb()[0],
        3.0,
        "closures persist; missed cadence is not replayed"
    );
    assert_eq!(third.transaction().base_revision, 2);
    retire(&mut client);
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn signal_stop_fd_wakes_paused_owner_without_render_or_client_polling() {
    let mut client = spawn(COUNTER);
    let first = assignment(&mut client);
    commit_and_ack(&mut client, first, 1);
    paused_idle(&client);
    let endpoint = client
        .signal_stop_fd()
        .expect("dedicated Stop write endpoint");
    assert_eq!(
        rustix::io::write(&endpoint, &[0]).expect("any byte means Stop"),
        1
    );
    thread::sleep(Duration::from_millis(30));
    assert!(
        client.controls.stopped(),
        "Stop must be observed without a render callback"
    );
    let returned = retire(&mut client);
    assert!(returned.executable.path().is_absolute());
    assert!(client.poll().expect("terminal event filter").is_none());
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn blocked_render_does_not_delay_init_or_tick_supervision_and_reap() {
    for (source, active_tick, render_delay) in [
        (
            "export function update(v){while(true){}}",
            false,
            Duration::from_millis(180),
        ),
        (
            "let n=0; export function update(v){if(++n===1)return v;while(true){}}",
            true,
            Duration::from_millis(40),
        ),
    ] {
        let mut client = spawn(source);
        if active_tick {
            let first = assignment(&mut client);
            commit_and_ack(&mut client, first, 1);
            client.set_admission(Admission::Active);
        }
        // Deliberately no client/update/render activity while the supervisor runs.
        thread::sleep(render_delay);
        let finished_without_poll = client
            .thread
            .as_ref()
            .expect("retained handle")
            .is_finished();
        let fault = next(&mut client);
        let returned = retire(&mut client);
        assert!(
            matches!(
                fault,
                Event::Fault(
                    WorkerError::Timeout
                        | WorkerError::Script(wlr_script::ScriptError::BudgetExceeded)
                )
            ),
            "{fault:?}"
        );
        assert!(
            finished_without_poll,
            "supervisor must reap without render/client polling; scheduling failure is not a wider budget"
        );
        assert!(!returned.module.source.is_empty());
        eprintln!(
            "blocked render tick={active_tick}: {fault:?}; host polling/scheduling caveat retained"
        );
    }
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn fixed_and_wall_clock_snapshots_are_operation_immutable() {
    let source = "export function update(v){return {x:Date.now(),y:Date.now()-Date.now(),z:v.z}}";
    let mut fixed = spawn(source);
    let value = assignment(&mut fixed);
    assert_eq!(value.rgb(), [1234.0, 0.0, 0.75]);
    retire(&mut fixed);
    let before = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall epoch")
        .as_millis() as f64;
    let mut wall_spec = spec(source, 72);
    wall_spec.clock = ClockPolicy::Wall;
    let mut wall =
        SceneScripts::spawn(pin("WLR_SCRIPT_WORKER_BIN"), wall_spec).expect("wall instance");
    let value = assignment(&mut wall);
    let after = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall epoch")
        .as_millis() as f64;
    let [sample, delta, z] = value.assignment.value.components();
    retire(&mut wall);
    assert!(sample >= before && sample <= after);
    assert_eq!([delta, z], [0.0, 0.75]);
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn stale_receipts_and_busy_slot_fault_after_host_commit_without_rollback() {
    for field in ["generation", "sequence", "revision", "property"] {
        let mut client = spawn(COUNTER);
        let mut candidate = assignment(&mut client);
        let committed_rgb = candidate.rgb(); // App already mutated its checked slot.
        match field {
            "generation" => candidate.assignment.transaction.generation += 1,
            "sequence" => candidate.assignment.transaction.sequence += 1,
            "revision" => candidate.assignment.transaction.base_revision += 1,
            "property" => candidate.assignment.transaction.property.object += 1,
            _ => unreachable!("fixed control list"),
        }
        assert!(client.commit_receipt(candidate, 10).is_err());
        assert!(matches!(
            next(&mut client),
            Event::Fault(WorkerError::StaleTransaction)
        ));
        retire(&mut client);
        assert_eq!(committed_rgb, [1.0, 1234.0, 0.75]);
    }
    let mut client = spawn(COUNTER);
    let candidate = assignment(&mut client);
    // Hold only the test's extra resource witness to keep the supervisor from
    // consuming this deliberately occupied mailbox before the refusal check.
    let resources = Arc::clone(&client.resources);
    let held_resources = resources.lock().expect("controlled supervisor boundary");
    *client.controls.receipt.lock().unwrap() = Some(Receipt {
        batch: Delivery::from(&candidate),
        revision: 1,
    });
    assert!(client.commit_receipt(candidate, 1).is_err());
    drop(held_resources);
    assert!(matches!(next(&mut client), Event::Fault(WorkerError::Busy)));
    retire(&mut client);
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn reject_terminal_and_reconnect_return_exact_original_source_and_pin() {
    let first_spec = spec(COUNTER, 80);
    let source_pointer = first_spec.module.source.as_ptr() as usize;
    let executable = pin("WLR_SCRIPT_WORKER_BIN");
    let pin_path = executable.path().to_path_buf(); // Metadata only; no executable reopen.
    let mut client = SceneScripts::spawn(executable, first_spec).expect("first instance");
    let rejected = assignment(&mut client);
    client.request_stop(); // Host rejects the whole candidate; heap is never reused.
    assert!(client.commit_receipt(rejected, 1).is_err());
    let returned = retire(&mut client);
    assert_eq!(returned.module.source.as_ptr() as usize, source_pointer);
    assert_eq!(returned.executable.path(), pin_path);
    assert!(client.poll().expect("no late assignment").is_none());
    let mut recreated = SceneScripts::spawn(
        returned.executable,
        InstanceSpec {
            module: returned.module,
            generation: NonZeroU64::new(81).expect("fresh generation"),
            clock: ClockPolicy::Fixed(ClockSnapshot::new(1234).expect("fixed")),
            max_fps: 240,
        },
    )
    .expect("fresh heap from returned recipe");
    let value = assignment(&mut recreated);
    assert_eq!(value.transaction().generation, 81);
    assert_eq!(value.transaction().sequence, 1);
    assert_eq!(value.rgb()[0], 1.0);
    let returned = retire(&mut recreated);
    assert_eq!(returned.module.source.as_ptr() as usize, source_pointer);
    assert_eq!(returned.executable.path(), pin_path);
}

// SIGSTOP models a worker whose input pipe receives Accept without a worker ACK.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; external timeout5s, serial"]
fn receipt_admission_does_not_fake_vm_ack_or_open_publication() {
    let executable = pin("WLR_SCRIPT_WORKER_BIN");
    let executable_path = executable.path().to_path_buf();
    let mut client =
        SceneScripts::spawn(executable, spec(COUNTER, 90)).expect("protocol control owner");
    let candidate = assignment(&mut client);
    let worker = only_worker_child(&executable_path);
    stop_child(worker);
    let committed_rgb = candidate.rgb();
    client
        .commit_receipt(candidate, 1)
        .expect("host receipt enqueued");
    assert_eq!(client.awaiting_ack, Some(1));
    let event = next(&mut client);
    retire(&mut client);
    let proc_path = format!("/proc/{}", worker.as_raw_pid());
    assert!(
        !std::path::Path::new(&proc_path)
            .try_exists()
            .expect("check that the worker PID was reaped"),
        "retirement must reap worker {worker:?}"
    );
    assert!(
        matches!(event, Event::Fault(WorkerError::Timeout)),
        "must await real worker ACK: {event:?}"
    );
    assert_eq!(
        committed_rgb,
        [1.0, 1234.0, 0.75],
        "host commit remains after ACK failure"
    );
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; own process envelope; expected cleanup-unconfirmed"]
fn panic_after_child_start_retains_poisoned_recovery_owner_and_pin() {
    let executable = pin("WLR_SCRIPT_WORKER_BIN");
    let pin_path = executable.path().to_path_buf();
    let mut client = SceneScripts::spawn_inner(
        executable,
        spec(COUNTER, 91),
        Hooks {
            panic_after_spawn: true,
            ..Hooks::default()
        },
    )
    .expect("supervisor thread created");
    let outer = Instant::now() + Duration::from_secs(2);
    while !client
        .thread
        .as_ref()
        .expect("retained thread")
        .is_finished()
    {
        assert!(Instant::now() < outer);
        thread::sleep(Duration::from_micros(100));
    }
    assert!(
        client.controls.observations.started.load(Ordering::Acquire),
        "actual ScriptWorker child existed before panic"
    );
    assert!(client.resources.is_poisoned());
    assert!(
        !client
            .controls
            .observations
            .resources_dropped
            .load(Ordering::Acquire),
        "Child/module/pin container survives unwind"
    );
    assert!(
        std::fs::metadata(&pin_path)
            .expect("original owned pin still held")
            .is_file()
    );
    assert!(
        client
            .poll()
            .expect_err("panic must be explicit")
            .to_string()
            .contains("cleanup unconfirmed")
    );
    assert!(
        client
            .poll_retirement()
            .expect_err("join-finished is not reap")
            .to_string()
            .contains("cleanup unconfirmed")
    );
    assert!(
        client.thread.is_some(),
        "unjoined handle retained with poisoned Store"
    );
    assert!(!client.retired);
    // No poison recovery and no clean receipt. The outer test runner handles
    // process shutdown and checks descendants. Ordinary Drop is best effort.
}

#[test]
#[ignore = "requires ENV-bound WLR_SCRIPT_WORKER_BIN ELF, CPU only, bounded outer runner"]
fn failed_supervisor_creation_returns_original_source_and_executable_pin() {
    use std::os::unix::fs::MetadataExt;
    let executable = pin("WLR_SCRIPT_WORKER_BIN");
    let inode = std::fs::metadata(executable.path()).unwrap().ino();
    let failure = SceneScripts::spawn_preserving_inner(
        executable,
        spec(COUNTER, 91),
        Hooks {
            fail_thread_spawn: true,
            ..Hooks::default()
        },
    )
    .unwrap_err();
    assert!(format!("{:#}", failure.error).contains("controlled thread creation refusal"));
    assert_eq!(failure.recipe.module.source, COUNTER);
    assert_eq!(failure.recipe.generation, 91);
    assert_eq!(
        std::fs::metadata(failure.recipe.executable.path())
            .unwrap()
            .ino(),
        inode
    );
    let mut client = SceneScripts::spawn_preserving(
        failure.recipe.executable,
        InstanceSpec {
            module: failure.recipe.module,
            generation: NonZeroU64::new(92).unwrap(),
            clock: ClockPolicy::Fixed(ClockSnapshot::new(1234).unwrap()),
            max_fps: 240,
        },
    )
    .unwrap();
    let first = assignment(&mut client);
    assert_eq!(first.transaction().generation, 92);
    client.request_stop();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(recipe) = client.poll_retirement().unwrap() {
            assert_eq!(recipe.module.source, COUNTER);
            assert_eq!(
                std::fs::metadata(recipe.executable.path()).unwrap().ino(),
                inode
            );
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "ENV supplies WLR_SCRIPT_WORKER_BIN; CPU only, bounded outer runner"]
fn contended_empty_receipt_mailbox_defers_without_recommit_and_stop_cancels_flush() {
    for stopped in [false, true] {
        let mut client = spawn(COUNTER);
        let candidate = assignment(&mut client);
        let committed = candidate.rgb();
        let controls = Arc::clone(&client.controls);
        let held = controls.receipt.lock().unwrap();
        assert!(held.is_none());
        client.commit_receipt(candidate, 1).unwrap();
        assert!(client.pending_receipt.is_some());
        assert_eq!(client.awaiting_ack, Some(1));
        for _ in 0..4 {
            assert!(client.poll().unwrap().is_none());
        }
        assert_eq!(committed, [1., 1234., 0.75]);
        if stopped {
            client.request_stop();
        }
        drop(held);
        if stopped {
            assert!(client.poll().unwrap().is_none());
            assert!(client.pending_receipt.is_none());
            assert!(controls.receipt.lock().unwrap().is_none());
        } else {
            assert!(matches!(
                next(&mut client),
                Event::Accepted {
                    generation: 71,
                    revision: 1
                }
            ));
            assert!(client.pending_receipt.is_none());
            assert!(client.awaiting_ack.is_none());
            assert!(
                client.poll().unwrap().is_none(),
                "no duplicate ACK or new assignment while paused"
            );
            assert_eq!(committed, [1., 1234., 0.75]);
        }
        retire(&mut client);
    }
}

/// Hands every wake to the test thread.
struct EventWakes(std::sync::mpsc::SyncSender<()>);

impl std::task::Wake for EventWakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        let _ = self.0.try_send(());
    }
}

fn event_waker() -> (Waker, std::sync::mpsc::Receiver<()>) {
    let (sender, woken) = std::sync::mpsc::sync_channel(4);
    (Waker::from(Arc::new(EventWakes(sender))), woken)
}

/// A paused owner does not poll its scripts: every published event wakes
/// it, and an event published before registration wakes it at registration.
#[test]
fn published_events_wake_the_owner() {
    let module = PropertyModule::tint_color(
        PropertyIdentity {
            object_index: 0,
            effect_index: 0,
            pass_index: 0,
        },
        Vec3Target::TintColor {
            image: 0,
            effect: 0,
        },
        "export function update(value) { return value; }".into(),
        [1.; 3],
    )
    .expect("CPU property fixture");
    let (scripts, _dropped) =
        SceneScripts::without_supervisor_for_test(module, 7).expect("test script owner");
    let (waker, woken) = event_waker();
    scripts.set_event_waker(&waker);
    assert!(woken.try_recv().is_err(), "no event, no wake");
    scripts.controls.publish(Event::Fault(WorkerError::Busy));
    woken.try_recv().expect("the event wakes the owner");
    assert!(woken.try_recv().is_err(), "once");
    let (late, late_woken) = event_waker();
    scripts.set_event_waker(&late);
    late_woken
        .try_recv()
        .expect("the waiting event wakes a late waker at once");
}
