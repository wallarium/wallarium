//! Synthetic CPU facts are not a kernel scope receipt. The ignored Linux
//! fixture below is qualified only inside an appointed isolated delegated unit.
use super::*;
use crate::manager_runtime::tests::Fixture;
#[cfg(target_os = "linux")]
use crate::manager_runtime::tests::{
    CPU_CHILD, CPU_CHILD_MODE, accept_offer, apply_request,
    children::{Children, end_with_the_stand, sibling_command},
    dispatch_request, outputs, revision_wait_unobserved, run_accepted, run_until_the_loop_ends,
};
#[cfg(target_os = "linux")]
use wlr_control::protocol::Request;

fn episode(intent: u64) -> Episode {
    Episode::new(intent, true)
}
fn generation(output: &str, request: u64) -> Generation {
    Generation {
        output: output.into(),
        ticket: Ticket {
            request,
            connection: 0,
        },
        intent: 1,
        role: Role::Ordinary,
        web: false,
        scope: None,
        partial: None,
        launch_pending: true,
        authorized: false,
        root_created: false,
        root_reaped: false,
        closed: false,
        proof_committed: false,
        audio: AudioOwnership::None,
        clean: None,
        exit: None,
        failure: None,
        retirement_observation: None,
        force_at: None,
        compositor_lost: false,
        doubt: None,
    }
}
fn facts() -> ExtinctionFacts {
    ExtinctionFacts {
        closed: true,
        launch_pending: false,
        root_reaped: true,
        subtree_empty: true,
        audio_terminal: true,
        all_paths_contained: true,
    }
}

#[test]
fn recovery_contract_every_extinction_barrier_is_required() {
    assert!(facts().complete());
    for missing in 0..6 {
        let mut evidence = facts();
        match missing {
            0 => evidence.closed = false,
            1 => evidence.launch_pending = true,
            2 => evidence.root_reaped = false,
            3 => evidence.subtree_empty = false,
            4 => evidence.audio_terminal = false,
            _ => evidence.all_paths_contained = false,
        }
        assert!(!evidence.complete(), "missing barrier {missing}");
    }
}

#[test]
fn recovery_contract_durable_current_intent_and_minimum_retirement_backoff() {
    let now = Instant::now();
    let mut retry = episode(4);
    retry.retired(now);
    assert!(
        !retry.ready(now + Duration::from_secs(5), 4, true),
        "visible/unsynced is not durable"
    );
    retry.durable = true;
    assert!(!retry.ready(now + Duration::from_millis(999), 4, true));
    assert!(retry.ready(now + Duration::from_secs(1), 4, true));
    assert!(
        !retry.ready(now + Duration::from_secs(2), 5, true),
        "new Apply invalidates old intent"
    );
    assert!(
        !retry.ready(now + Duration::from_secs(2), 4, false),
        "Stop invalidates enabled intent"
    );
    retry.retired(now + Duration::from_secs(2));
    retry.durable = true;
    assert_eq!(retry.budget.failures, 2);
    for failure in 3..=MAX_FAILURES {
        retry.retired(now + Duration::from_secs(u64::from(failure) * 2));
        retry.durable = true;
    }
    assert!(matches!(retry.phase, RetryPhase::Exhausted));
    assert!(!retry.ready(now + Duration::from_secs(60), 4, true));
    let mut owner = Recovery::default();
    owner.intents.insert("A".into(), 4);
    owner.next_intent = 4;
    owner.episodes.insert("A".into(), retry);
    owner.change_intent("A").unwrap();
    assert!(
        !owner.episodes.contains_key("A"),
        "new user generation gets a fresh bounded episode"
    );
}

#[test]
fn recovery_contract_stop_apply_cancel_retry_without_neighbor_damage() {
    let mut owner = Recovery::default();
    owner.intents.extend([("A".into(), 1), ("B".into(), 2)]);
    owner.next_intent = 2;
    owner.episodes.insert("A".into(), episode(1));
    owner.episodes.insert("B".into(), episode(2));
    owner.queued_apply.insert("A".into());
    owner.change_intent("A").unwrap();
    assert!(!owner.queued_apply.contains("A") && !owner.episodes.contains_key("A"));
    assert_eq!(owner.episodes["B"].intent, 2);
    let mut active = generation("A", 10);
    active.launch_pending = false;
    active.authorized = true;
    owner.generations.insert(10, active);
    assert!(
        !owner.can_defer("A"),
        "a healthy old owner cannot be killed to manufacture proof"
    );
    assert!(!owner.restart_ready("A"));
}

#[test]
fn recovery_contract_audio_receipts_match_output_request_and_actor() {
    let mut owner = Recovery::default();
    owner.generations.insert(10, generation("A", 10));
    owner.generations.insert(11, generation("A", 11));
    owner.generations.insert(12, generation("B", 12));
    for (output, request, actor) in [("A", 10, 10), ("A", 11, 10), ("B", 12, 12)] {
        owner.bind_audio(output, request, actor);
        owner.submit_audio(output, request, actor);
    }
    assert!(!owner.audio_terminal("B", 11, 10));
    assert!(!owner.audio_terminal("A", 11, 99));
    assert!(!owner.audio_terminal("A", 99, 10));
    assert!(!owner.generations[&11].audio.terminal());
    assert!(owner.audio_terminal("A", 11, 10));
    assert!(owner.generations[&11].audio.terminal());
    assert!(
        !owner.generations[&10].audio.terminal(),
        "candidate cancellation must preserve old producer/native owner"
    );
    assert!(!owner.generations[&12].audio.terminal());
    owner.actor_terminal("A", 99);
    assert!(
        !owner.generations[&10].audio.terminal(),
        "wrong actor cannot close generation"
    );
    owner.actor_terminal("A", 10);
    assert!(owner.generations[&10].audio.terminal());
    assert!(
        !owner.generations[&12].audio.terminal(),
        "neighbor audio remains owned"
    );
}

#[test]
fn recovery_contract_actual_dispatch_guard_rejects_changed_web_kind() {
    let (stream, peer) = UnixStream::pair().unwrap();
    let (control, wire) = WorkerControl::connect(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Web)
            .is_ok(),
        "explicit legacy path remains unfenced"
    );
    control
        .set_containment(crate::manager::Containment::native(true, None).unwrap())
        .unwrap();
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Scene)
            .is_ok()
    );
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Video)
            .is_ok()
    );
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Web)
            .is_err(),
        "parent Scene metadata does not authorize later Web dispatch"
    );
    drop(peer);
    let _ = wire.join().unwrap();
}

#[test]
fn recovery_contract_visible_unsynced_history_cannot_authorize_retry() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let mut retry = episode(1);
    retry
        .history
        .push(json!({"CPU":"synthetic history, not a kernel capability"}));
    retry.retired(Instant::now() - Duration::from_secs(2));
    fixture.server.recovery.episodes.insert("A".into(), retry);
    fixture
        .server
        .state
        .failed(
            "A",
            wlr_control::protocol::ProblemCode::ProcessExited,
            "original unclean episode",
        )
        .unwrap();
    fixture.server.store.fail_next_directory_sync();
    assert!(fixture.server.persist(None, true).is_err());
    assert!(fixture.server.uncertain);
    assert!(!fixture.server.recovery.episodes["A"].ready(Instant::now(), 1, true));
    let restored = Recovery::default();
    assert!(
        !restored.restart_ready("A"),
        "saved history is not held kernel authority in a new manager"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn launch_refused_before_spawn_when_scope_procs_cannot_open() {
    let mut fixture = Fixture::new();
    let mut registered = generation("A", 1);
    registered.scope = Some(stand_in_scope(&fixture.root));
    let ticket = registered.ticket;
    fixture.server.recovery.generations.insert(1, registered);
    let mut command = fixture.children.command(CPU_CHILD);
    command.env(CPU_CHILD_MODE, "cpu");
    let mut spawned = false;
    let error = fixture
        .server
        .recovery
        .spawn_root(ticket, &mut command, |command| {
            spawned = true;
            command.spawn()
        })
        .map(|root| fixture.server.recovery.retain_failed_root(ticket, root))
        .expect_err("missing cgroup.procs must refuse launch");
    assert!(
        error
            .to_string()
            .contains("exact child generation membership not confirmed"),
        "{error:#}"
    );
    assert!(!spawned, "missing cgroup.procs must fail before spawn");
    let owned = &fixture.server.recovery.generations[&1];
    assert!(!owned.root_created);
    assert!(owned.partial.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn launch_with_scope_admits_on_exec_then_confirm_failure_retires_pinned_child() {
    let mut fixture = Fixture::new();
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let mut registered = generation("A", 1);
    registered.scope = Some(stand_in_child_scope(&scopes, "worker-1", true));
    let procs = scopes.join("worker-1/cgroup.procs");
    fs::write(&procs, "").unwrap();
    let ticket = registered.ticket;
    fixture.server.recovery.generations.insert(1, registered);
    let mut command = fixture.children.command(CPU_CHILD);
    command.env(CPU_CHILD_MODE, "cpu");
    let mut spawned = None;
    let launch = fixture
        .server
        .recovery
        .spawn_root(ticket, &mut command, |command| {
            let mut child = command.spawn()?;
            fixture.children.adopt(&mut child);
            spawned = Some((child.id(), fs::read_to_string(&procs)));
            Ok(child)
        })
        .map(|root| fixture.server.recovery.retain_failed_root(ticket, root));
    let (pid, procs_at_spawn) = spawned.expect("worker was spawned");
    assert_eq!(
        procs_at_spawn.unwrap(),
        "0",
        "pre-exec admission must write to the held group before spawn returns"
    );
    let error = launch.expect_err("the fixture lists 0 in place of the child PID");
    assert!(
        error
            .to_string()
            .contains("exact child generation membership not confirmed"),
        "{error:#}"
    );
    assert!(matches!(
        error.downcast_ref::<wlr_process::cgroup::CgroupError>(),
        Some(wlr_process::cgroup::CgroupError::Membership)
    ));
    assert_eq!(fs::read_to_string(&procs).unwrap(), "0");

    let owned = fixture.server.recovery.generations.get_mut(&1).unwrap();
    assert!(owned.root_created);
    assert!(owned.launch_pending && !owned.authorized);
    let partial = owned.partial.as_mut().expect("failed launch retained");
    let PartialRoot::Pinned(root) = partial else {
        panic!("exact child pidfd owner lost");
    };
    assert_eq!(root.id(), pid);
    let deadline = Instant::now() + Duration::from_secs(2);
    while partial.retire(true).unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    owned.partial = None;
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "owned helper of the isolated delegated Linux fixture"]
fn linux_scope_tree_helper() {
    use std::io::Write;
    assert_eq!(std::env::var("WLR_MANAGER_SCOPE_TREE").unwrap(), "1");
    end_with_the_stand();
    let mut permission = String::new();
    std::io::stdin().read_line(&mut permission).unwrap();
    assert_eq!(permission, "admit\n");
    // Test-only inheritance of an already-held parent domain; production never
    // takes a scope path from caller/config/environment.
    let directory = File::open(std::env::var("WLR_MANAGER_SCOPE_PARENT_FD").unwrap()).unwrap();
    assert_eq!(
        rustix::fs::fstatfs(&directory).unwrap().f_type as u32,
        0x6367_7270,
        "inherited parent is a cgroup2 directory"
    );
    let capability = Capability {
        delegation: cgroup::ServiceDelegation::fixture(directory.try_clone().unwrap(), directory),
        epoch: "appointed-linux-fixture".into(),
    };
    let nested = capability.create_scope(303, true).unwrap();
    // It outlives this root, and belongs to the same test.
    let mut command = sibling_command(CPU_CHILD);
    command.env(CPU_CHILD_MODE, "cpu").stdout(Stdio::null());
    nested.admit_root_on_exec(&mut command).unwrap();
    let mut child = pinned_test_child(command.spawn().unwrap());
    nested.confirm_root(&child).unwrap();
    println!("TREE {}", nested.group.name());
    std::io::stdout().flush().unwrap();
    loop {
        assert!(child.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(target_os = "linux")]
struct KernelFixture {
    scopes: Vec<Scope>,
    roots: Vec<OwnedProcess>,
    children: Children,
}
#[cfg(target_os = "linux")]
impl KernelFixture {
    fn finish(&mut self) -> Result<()> {
        for scope in self.scopes.iter().rev() {
            scope.kill()?;
        }
        for root in &mut self.roots {
            root.force_stop_for_test();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let roots = self
                .roots
                .iter_mut()
                .all(|root| root.try_wait().ok().flatten().is_some());
            let empty = self
                .scopes
                .iter()
                .all(|scope| scope.empty().unwrap_or(false));
            if roots && empty {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "fixture owned retirement timed out"
            );
            thread::sleep(Duration::from_millis(5));
        }
        for scope in self.scopes.iter_mut().rev() {
            scope.remove()?;
        }
        self.scopes.clear();
        self.roots.clear();
        Ok(())
    }
}
#[cfg(target_os = "linux")]
impl Drop for KernelFixture {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(target_os = "linux")]
fn pinned_test_child(child: Child) -> OwnedProcess {
    match OwnedProcess::new_unreaped(child) {
        Ok(root) => root,
        Err((mut child, error)) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{error:#}")
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "sole operator: isolated delegated *.service/manager only; never the live service"]
fn linux_scope_root_exit_nested_descendant_and_independent_candidate() {
    use std::io::{BufRead, BufReader, Write};
    assert_eq!(std::env::var("WLR_MANAGER_SCOPE_FIXTURE").unwrap(), "1");
    let own = cgroup::own_path().unwrap();
    let service = own.parent().unwrap();
    assert!(
        own.ends_with("manager")
            && service
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("wlr-owned-scope-test-"),
        "fixture refuses production/non-appointed service"
    );
    let capability = Capability::probe().expect("operator must qualify an isolated delegated unit");
    let mut fixture = KernelFixture {
        scopes: vec![
            capability.create_scope(301, true).unwrap(),
            capability.create_scope(302, true).unwrap(),
        ],
        roots: Vec::new(),
        children: Children::new(),
    };
    let held = service.join(fixture.scopes[1].group.name());
    let held_directory =
        File::open(Path::new("/sys/fs/cgroup").join(held.strip_prefix("/").unwrap())).unwrap();
    let mut active = fixture.children.command(CPU_CHILD);
    active.env(CPU_CHILD_MODE, "cpu").stdout(Stdio::null());
    fixture.scopes[0].admit_root_on_exec(&mut active).unwrap();
    let active = pinned_test_child(active.spawn().unwrap());
    fixture.roots.push(active);
    fixture.scopes[0].confirm_root(&fixture.roots[0]).unwrap();
    let mut command = fixture
        .children
        .command("manager_runtime::owned_scope::tests::linux_scope_tree_helper");
    command
        .arg("--ignored")
        .env("WLR_MANAGER_SCOPE_TREE", "1")
        .env(
            "WLR_MANAGER_SCOPE_PARENT_FD",
            format!(
                "/proc/{}/fd/{}",
                std::process::id(),
                std::os::fd::AsRawFd::as_raw_fd(&held_directory)
            ),
        )
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit());
    fixture.scopes[1].admit_root_on_exec(&mut command).unwrap();
    let mut child = command.spawn().unwrap();
    let mut permission = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    fixture.roots.push(pinned_test_child(child));
    fixture.scopes[1].confirm_root(&fixture.roots[1]).unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if sender.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    writeln!(permission, "admit").unwrap();
    drop(permission);
    let deadline = Instant::now() + Duration::from_secs(3);
    let name = loop {
        let line = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        if let Some(name) = line.strip_prefix("TREE ") {
            break name.to_owned();
        }
    };
    assert!(name.starts_with("worker-303-") && !name.contains('/'));
    let nested_scope = Scope {
        group: cgroup::Group::open(held.join(&name).to_str().unwrap()).unwrap(),
        epoch: "appointed-linux-fixture".into(),
        holds_root: true,
    };
    fixture.roots[1].force_stop_for_test();
    let deadline = Instant::now() + Duration::from_secs(3);
    let exit = loop {
        if let Some(exit) = fixture.roots[1].try_wait().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(
        WorkerExit::observed(exit),
        WorkerExit::Signal {
            number: 9,
            core_dumped: false
        }
    );
    assert!(
        !fixture.scopes[1].empty().unwrap(),
        "root reap does not prove its nested descendant extinct"
    );
    assert!(!nested_scope.empty().unwrap());
    assert!(fixture.roots[0].try_wait().unwrap().is_none());
    fixture.scopes[1].kill().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !fixture.scopes[1].empty().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        fixture.roots[0].try_wait().unwrap().is_none(),
        "candidate kill must not kill active root"
    );
    assert!(!fixture.scopes[0].empty().unwrap());
    let mut evidence = facts();
    evidence.subtree_empty = fixture.scopes[1].empty().unwrap();
    assert!(evidence.complete());
    // Scope proof does not manufacture a backend clean ACK or claim waits for
    // orphan grandchildren; this helper owns no graphics/audio resources.
    let receipt = ScopeExtinct {
        request: 302,
        output: "CPU".into(),
        identity: fixture.scopes[1].identity(),
        clean: None,
        root_created: true,
        exit: Some(WorkerExit::observed(exit).value()),
        failure: "appointed controlled root SIGKILL".into(),
    };
    assert!(receipt.value()["clean_receipt"].is_null());
    reader.join().unwrap();
    fixture.finish().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_contract_one_plan_uses_current_desired_preserves_history_and_barriers() {
    let mut fixture = Fixture::new();
    let confirmed = fixture.assignment("A");
    fixture.install(vec![confirmed.clone()]);
    let mut desired = confirmed;
    desired.fps = 15;
    fixture.server.desired.insert("A".into(), desired.clone());
    fixture.server.enabled.insert("A".into());
    // CPU transition input only. Kernel qualification is exercised exclusively
    // by the appointed ignored fixture; no positive cgroup claim is made here.
    fixture.server.recovery.capability = Some(Capability {
        delegation: cgroup::ServiceDelegation::fixture(
            File::open(&fixture.root).unwrap(),
            File::open(&fixture.root).unwrap(),
        ),
        epoch: "CPU planning input".into(),
    });
    fixture.server.recovery.intents.insert("A".into(), 7);
    let now = Instant::now();
    let mut retry = episode(7);
    retry
        .history
        .push(json!({"clean_receipt":null,"CPU":"typed proof transition input"}));
    retry.retired(now);
    retry.durable = true;
    fixture.server.recovery.episodes.insert("A".into(), retry);
    assert!(
        fixture
            .server
            .recovery_assignments(now + Duration::from_millis(999))
            .is_empty()
    );
    let planned = fixture
        .server
        .recovery_assignments(now + Duration::from_secs(1));
    assert_eq!(planned, vec![desired]);
    fixture.server.uncertain = true;
    assert!(
        fixture
            .server
            .recovery_assignments(now + Duration::from_secs(1))
            .is_empty()
    );
    fixture.server.uncertain = false;
    let (worker, _peer) = fixture.cpu_worker("A");
    fixture.server.quarantine.push(worker);
    assert!(
        fixture
            .server
            .recovery_assignments(now + Duration::from_secs(1))
            .is_empty(),
        "unverified old owner including Web blocks plan"
    );
    assert!(!fixture.server.recovery.episodes["A"].history[0]["clean_receipt"].is_boolean());
    fixture.server.quarantine[0].owned.request_stop().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while fixture.server.quarantine[0]
        .owned
        .try_wait()
        .unwrap()
        .is_none()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    fixture.server.quarantine.clear();
    let mut old_web = generation("A", 99);
    old_web.web = true;
    old_web.root_created = true;
    old_web.root_reaped = true;
    old_web.authorized = true;
    old_web.close(Some("old unfenced Web has no external-scope proof"), now);
    fixture.server.recovery.generations.insert(99, old_web);
    assert!(
        fixture.server.validate_recovery(&planned).is_ok(),
        "only an explicit recover releases an end nothing can prove"
    );
    assert!(
        fixture
            .server
            .recovery_assignments(now + Duration::from_secs(1))
            .is_empty()
    );
    // CPU-only planning fixture teardown, not a production scope-extinction path.
    fixture.server.recovery.generations.remove(&99);
    assert!(
        fixture
            .server
            .recovery
            .consume_retry("A", now + Duration::from_secs(1), true)
    );
    assert!(
        !fixture
            .server
            .recovery
            .consume_retry("A", now + Duration::from_secs(2), true)
    );
    assert!(
        fixture
            .server
            .recovery_assignments(now + Duration::from_secs(2))
            .is_empty()
    );
    assert_eq!(fixture.server.recovery.episodes["A"].history.len(), 1);
    assert!(fixture.server.enabled.contains("A"));
    assert_eq!(fixture.server.desired["A"].fps, 15);
}

#[test]
fn recovery_contract_broken_control_still_reaps_and_audio_ack_is_separate() {
    use std::io::Write;
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    let (mut worker, mut peer) = fixture.cpu_worker("A");
    let request = worker.ticket.request;
    let mut owner = generation("A", request);
    owner.ticket = worker.ticket;
    owner.root_created = true;
    owner.authorized = true;
    owner.audio = AudioOwnership::Submitted(42);
    owner.close(Some("first actual failure"), Instant::now());
    fixture.server.recovery.generations.insert(request, owner);
    // Malformed transport input prevents events() from reaching try_wait().
    peer.write_all(b"not-json\n").unwrap();
    worker.owned.force_stop_for_test();
    fixture.server.quarantine.push(worker);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        fixture.server.poll_owned_recovery().unwrap();
        if fixture.server.recovery.generations[&request].root_reaped {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let owner = &fixture.server.recovery.generations[&request];
    assert_eq!(owner.failure.as_deref(), Some("first actual failure"));
    assert!(owner.clean.is_none());
    assert!(fixture.server.quarantine[0].error.is_some());
    assert!(owner.exit.is_some());
    // Synthetic clean visual receipt remains insufficient while the separate
    // exact hosted actor generation has no actual terminal receipt.
    fixture.server.quarantine[0].clean = Some(true);
    fixture.server.poll_owned_recovery().unwrap();
    assert!(fixture.server.recovery.generations.contains_key(&request));
    assert!(!fixture.server.recovery.audio_terminal("A", request, 43));
    assert!(fixture.server.recovery.audio_terminal("A", request, 42));
    fixture.server.poll_owned_recovery().unwrap();
    assert!(!fixture.server.recovery.generations.contains_key(&request));
    assert!(fixture.server.quarantine.is_empty());
}

/// For an independent worker without a scope, a clean receipt and reap prove
/// cleanup. A primary failure remains visible after the certificate save.
#[test]
fn unscoped_nonzero_exit_during_quiesce_certifies_with_clean_receipt() {
    for failing in [true, false] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        let (worker, mut peer) = if failing {
            fixture.failing_worker("A")
        } else {
            fixture.cpu_worker("A")
        };
        let request = worker.ticket.request;
        let mut owner = generation("A", request);
        owner.ticket = worker.ticket;
        owner.launch_pending = false;
        owner.authorized = true;
        owner.root_created = true;
        fixture.server.recovery.generations.insert(request, owner);
        send(
            &mut peer,
            &json!({"event":"retired","request":request,"clean":true,"ok":!failing}),
        )
        .unwrap();
        drop(peer);
        fixture.server.active.insert("A".into(), worker);
        fixture.server.persist(None, true).unwrap();
        let saved: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        let (stream, _client) = UnixStream::pair().unwrap();
        fixture.server.quiesce = Some(Quiesce {
            id: 1,
            stream,
            saved: Some(saved.clone()),
            from_revision: fixture.server.revision,
        });
        fixture
            .server
            .terminate(None, &wlr_platform::StopToken::default())
            .unwrap();
        let actual: Value =
            serde_json::from_slice(&fixture.server.store.read().unwrap().unwrap()).unwrap();
        assert_eq!(actual["runtime_active"], false);
        assert_eq!(actual["revision"], saved["revision"].as_u64().unwrap() + 1);
        assert_eq!(actual["failures"]["A"].is_object(), failing);
        if failing {
            assert_eq!(actual["failures"]["A"]["code"], "process-exited");
        }
    }
}

#[cfg(target_os = "linux")]
fn showing_web(fixture: &mut Fixture, scoped: bool) -> (Assignment, Ticket, UnixStream) {
    let assignment = fixture.web_assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    if scoped {
        fixture.server.recovery.test_capability(&fixture.root);
    }
    let (worker, peer) = fixture.failing_worker("A");
    let ticket = worker.ticket;
    fixture
        .server
        .recovery
        .test_launch_generation(&assignment, ticket, &fixture.root)
        .unwrap();
    assert_eq!(fixture.server.recovery.proves_extinction(ticket), scoped);
    fixture.server.active.insert("A".into(), worker);
    (assignment, ticket, peer)
}

#[cfg(target_os = "linux")]
fn web_retry_due(server: &Server, assignment: &Assignment, ticket: Ticket) -> Instant {
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(!server.recovery.fenced(ticket));
    assert!(server.quarantine.is_empty());
    let episode = &server.recovery.episodes["A"];
    assert!(episode.durable && episode.auto_retry);
    assert_eq!(episode.history[0]["clean_receipt"], Value::Null);
    assert_eq!(episode.history[0]["scope"]["holds_root"], false);
    let RetryPhase::Backoff(due) = &episode.phase else {
        panic!("extinction should start the restart backoff");
    };
    assert!(
        server
            .recovery_assignments(*due - Duration::from_millis(1))
            .is_empty()
    );
    assert_eq!(
        server.recovery_assignments(*due),
        std::slice::from_ref(assignment)
    );
    *due
}

/// A showing Web worker crashes after its browser is gone, releasing its
/// generation and making its desired assignment ready after the normal backoff.
#[cfg(target_os = "linux")]
#[test]
fn web_crash_with_empty_browser_scope_enters_restart_backoff() {
    let mut fixture = Fixture::new();
    let (assignment, ticket, _peer) = showing_web(&mut fixture, true);
    let scope = fixture.root.join(format!("web-{}", ticket.request));
    let server = &mut fixture.server;
    assert!(!server.recovery.fenced(ticket));
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    let due = web_retry_due(server, &assignment, ticket);
    assert!(!scope.exists());

    // Take the planned retry and stand in for its successful presentation.
    assert!(server.recovery.consume_retry("A", due, true));
    server.state.recovered("A").unwrap();
    server.state.outputs.get_mut("A").unwrap().running = true;
    let (mut fresh, _fresh_peer) = fixture.cpu_worker("A");
    fresh.ticket.request += 1;
    let server = &mut fixture.server;
    server
        .recovery
        .test_launch_generation(&assignment, fresh.ticket, &fixture.root)
        .unwrap();
    assert!(!server.recovery.fenced(fresh.ticket));
    server.active.insert("A".into(), fresh);
    server.persist(None, true).unwrap();
    assert!(server.quiesce_state().is_ok());
}

/// The last allowed crash: the output now waits for the user, and the saved
/// requirement says so. It named the end of the last process before, which a
/// new service settles by itself, so the limit was lost with a restart.
#[cfg(target_os = "linux")]
#[test]
fn a_crash_at_the_restart_limit_requires_recovery_for_the_limit() {
    use wlr_control::protocol::ProblemCode;

    let mut fixture = Fixture::new();
    let (_, _, _peer) = showing_web(&mut fixture, true);
    let server = &mut fixture.server;
    let intent = server.recovery.intents.get("A").copied().unwrap_or(0);
    let mut running = episode(intent);
    running.phase = RetryPhase::Monitoring;
    running.budget.failures = MAX_FAILURES - 1;
    server.recovery.episodes.insert("A".into(), running);
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();

    assert!(server.recovery.exhausted("A"));
    let output = &server.state.outputs["A"];
    let required = output.recovery_required.as_ref().unwrap();
    assert_eq!(required.code, ProblemCode::RestartExhausted);
    assert!(
        required
            .message
            .as_deref()
            .unwrap()
            .contains("failed again")
    );
    let failure = output.last_failure.as_ref().unwrap();
    assert_ne!(failure.code, ProblemCode::RestartExhausted);
    server.persist(None, false).unwrap();
    server.snapshot_stop_output_recovery();
    let saved = server.saved_output_failures(false);
    assert_eq!(saved["A"]["recovery_required"]["code"], "restart-exhausted");
}

/// The process whose end was in doubt is gone and its restart is blocked: the
/// output waits for the user. An earlier stop of its launches names the reason.
#[test]
fn a_blocked_restart_leaves_an_earlier_stop_as_it_is() {
    use wlr_control::protocol::ProblemCode;

    for (earlier, expected) in [
        (None, ProblemCode::RestartBlocked),
        (Some(ProblemCode::AudioFailed), ProblemCode::AudioFailed),
    ] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment]);
        let server = &mut fixture.server;
        server.enabled.insert("A".into());
        let intent = server.recovery.intents.get("A").copied().unwrap_or(0);
        let mut blocked = episode(intent);
        blocked.phase = RetryPhase::Blocked("test".into());
        server.recovery.episodes.insert("A".into(), blocked);
        if let Some(code) = earlier {
            server.state.cleanup_refused("A", code, "stopped").unwrap();
        }
        server.refuse_blocked_restart("A").unwrap();
        assert_eq!(server.recovery_requirement("A").unwrap().code, expected);
    }
}

/// A surviving browser is killed only after root reap and the force deadline.
/// The kill write alone does not release the generation.
#[cfg(target_os = "linux")]
#[test]
fn web_browser_force_kill_waits_for_reap_and_release_waits_for_empty_scope() {
    let mut fixture = Fixture::new();
    let (assignment, ticket, _peer) = showing_web(&mut fixture, true);
    let scope = fixture.root.join(format!("web-{}", ticket.request));
    let events = scope.join("cgroup.events");
    let kill = scope.join("cgroup.kill");
    fs::write(&events, "populated 1\n").unwrap();
    let server = &mut fixture.server;
    let request = ticket.request;
    assert!(!server.recovery.fenced(ticket));
    server
        .recovery
        .close(ticket, "test retirement", Instant::now());
    server
        .recovery
        .generations
        .get_mut(&request)
        .unwrap()
        .force_at = Some(Instant::now());
    server.poll_owned_recovery().unwrap();
    assert!(!server.recovery.generations[&request].root_reaped);
    assert_eq!(fs::read_to_string(&kill).unwrap(), "");

    server
        .recovery
        .generations
        .get_mut(&request)
        .unwrap()
        .force_at = Some(Instant::now() + Duration::from_secs(60));
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    assert!(server.recovery.generations[&request].root_reaped);
    assert!(matches!(
        server.recovery.episodes["A"].phase,
        RetryPhase::Retiring
    ));
    assert_eq!(fs::read_to_string(&kill).unwrap(), "");

    let now = Instant::now();
    server
        .recovery
        .generations
        .get_mut(&request)
        .unwrap()
        .force_at = Some(now - Duration::from_secs(1));
    server.poll_owned_recovery().unwrap();
    assert_eq!(fs::read_to_string(&kill).unwrap(), "1");
    assert!(server.recovery.generations[&request].force_at.unwrap() >= now + RETRY_DELAY);
    assert!(server.recovery_assignments(Instant::now()).is_empty());
    assert!(!server.recovery.fenced(ticket));

    fs::write(&events, "populated 0\n").unwrap();
    server.poll_owned_recovery().unwrap();
    web_retry_due(server, &assignment, ticket);
    assert!(!scope.exists());
}

/// An unscoped Web crash stays a doubt past the grace period, without a
/// restart of its own: only a command releases it.
#[cfg(target_os = "linux")]
#[test]
fn unscoped_web_crash_is_held_until_a_command_answers_it() {
    let mut fixture = Fixture::new();
    let (assignment, ticket, _peer) = showing_web(&mut fixture, false);
    let server = &mut fixture.server;
    server
        .recovery
        .close(ticket, "test retirement", Instant::now());
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    assert!(
        server
            .validate_recovery(std::slice::from_ref(&assignment))
            .is_err(),
        "its root was not reaped yet"
    );
    let worker = server.active.get_mut("A").unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    assert!(server.recovery.generations[&ticket.request].root_reaped);
    let later = Instant::now() + 2 * FORCE_DELAY;
    server.poll_owned_recovery_at(later).unwrap();
    assert!(server.recovery.has_generation(ticket.request));
    assert!(server.output_requires_recovery("A"));
    assert!(server.recovery.episodes.is_empty());
    assert!(server.recovery_assignments(later).is_empty());
    // A later quiesce cannot certify clean cleanup: the browser was never
    // proven gone.
    assert!(!server.recovery.shutdown_started());
    assert!(server.recovery.shutdown_unclean());

    assert!(server.validate_recovery(&[assignment]).is_ok());
    server.answer_recovery("A").unwrap();
    server.poll_owned_recovery_at(later).unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(server.quarantine.is_empty());
    assert!(server.recovery.shutdown_unclean());
}

/// Quiesce waits to account for the unconfirmed browser and refuses a clean
/// certificate after releasing the generation.
#[cfg(target_os = "linux")]
#[test]
fn unscoped_web_crash_during_quiesce_marks_shutdown_unclean() {
    let mut fixture = Fixture::new();
    let (_, ticket, _peer) = showing_web(&mut fixture, false);
    let server = &mut fixture.server;
    server.recovery.stop_all(Shutdown::Quiesce);
    server
        .recovery
        .generations
        .get_mut(&ticket.request)
        .unwrap()
        .force_at = Some(Instant::now() + Duration::from_secs(60));
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll_owned_recovery().unwrap();
    assert!(server.recovery.generations[&ticket.request].root_reaped);
    assert!(!server.recovery.shutdown_unclean());
    assert!(!server.owned_processes_reaped().unwrap());

    server
        .recovery
        .generations
        .get_mut(&ticket.request)
        .unwrap()
        .force_at = Some(Instant::now());
    server.poll_owned_recovery().unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(server.recovery.shutdown_unclean());
    assert!(server.owned_processes_reaped().unwrap());
}

/// Decision `web/browser-scope-at-registration`: a Web generation holds no
/// scope without delegation; with it, registration makes a browser scope
/// beside the worker root, whose removal proves the browser's end. A Scene
/// generation's scope still holds its root.
#[cfg(target_os = "linux")]
#[test]
fn independent_web_registration_holds_a_browser_scope_and_leaves_the_root_unfenced() {
    let fixture = Fixture::new();
    let assignment = fixture.web_assignment("A");
    let scene = fixture.scene_assignment("B");
    let ticket = |request| Ticket {
        request,
        connection: 0,
    };
    let mut recovery = Recovery::default();
    recovery.register(&assignment, ticket(17)).unwrap();
    assert!(recovery.generations[&17].web);
    assert!(recovery.generations[&17].scope.is_none());
    assert_eq!(recovery.hold(ticket(17)), Hold::None);
    assert!(!recovery.proves_extinction(ticket(17)));

    recovery.test_capability(&fixture.root);
    let name = "web-18-0011223344556677";
    recovery
        .register_role(
            &assignment,
            ticket(18),
            Role::Ordinary,
            |_, request, holds_root| {
                assert_eq!(request, 18);
                assert!(!holds_root);
                assert_eq!(scope_name(request, holds_root), "web-18");
                Ok(stand_in_child_scope(&fixture.root, name, holds_root))
            },
        )
        .unwrap();
    let scope = recovery.generations[&18].scope.as_ref().unwrap();
    assert!(!scope.holds_root);
    assert_eq!(scope.identity()["holds_root"], false);
    assert!(!recovery.fenced(ticket(18)));
    assert!(recovery.proves_extinction(ticket(18)));
    assert_eq!(recovery.hold(ticket(18)), Hold::Browser(name.into()));

    recovery
        .register_role(
            &scene,
            ticket(19),
            Role::Ordinary,
            stand_in_create(&fixture.root),
        )
        .unwrap();
    assert!(fixture.root.join("worker-19").is_dir());
    assert!(recovery.fenced(ticket(19)));
    assert_eq!(recovery.hold(ticket(19)), Hold::Root);
}

/// A failed browser scope create at registration withdraws the capability
/// and refuses the generation before a root or a browser can be authorized.
#[cfg(target_os = "linux")]
#[test]
fn web_browser_scope_create_error_withdraws_capability() {
    let fixture = Fixture::new();
    let assignment = fixture.web_assignment("A");
    let ticket = Ticket {
        request: 17,
        connection: 0,
    };
    let mut recovery = Recovery::default();
    recovery.test_capability(&fixture.root);
    let error = recovery.register(&assignment, ticket).unwrap_err();
    assert!(recovery.capability.is_none());
    assert_eq!(
        recovery.unavailable.as_deref(),
        Some(bounded(&error).as_str())
    );
    assert!(!recovery.has_generation(ticket.request));
}

/// A browser child can enter its group from pre_exec after the manager read
/// populated 0 (its worker died between fork and exec). The stand-in models
/// the late member as a nested group that reports populated while the top
/// reads empty: removal refuses, so no proof is taken and no error is
/// recorded. Once the nested group is gone, removal proves the extinction.
#[cfg(target_os = "linux")]
#[test]
fn web_browser_scope_is_proven_only_by_its_removal() {
    let mut fixture = Fixture::new();
    let (assignment, ticket, _peer) = showing_web(&mut fixture, true);
    let scope = fixture.root.join(format!("web-{}", ticket.request));
    let late = scope.join("wlr-web-0123456789abcdef0123456789abcdef.scope");
    fs::create_dir(&late).unwrap();
    fs::write(late.join("cgroup.events"), "populated 1\n").unwrap();
    let server = &mut fixture.server;
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    let generation = &server.recovery.generations[&ticket.request];
    assert!(generation.root_reaped && generation.closed);
    assert!(!generation.scope.as_ref().unwrap().group.removed());
    assert!(matches!(
        server.recovery.episodes["A"].phase,
        RetryPhase::Retiring
    ));
    assert!(server.last_error.is_none());
    assert!(scope.exists());

    fs::remove_dir_all(&late).unwrap();
    server.poll_owned_recovery().unwrap();
    web_retry_due(server, &assignment, ticket);
    assert!(!scope.exists());
    assert!(server.last_error.is_none());
}

/// The bootstrap kind, not the kind read at registration, marks a Web
/// generation: only a Web bootstrap carries the browser helper paths.
#[cfg(target_os = "linux")]
#[test]
fn dispatch_kind_marks_web_generations() {
    let fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    let mut recovery = Recovery::default();
    let scene = Ticket {
        request: 21,
        connection: 0,
    };
    recovery.register(&assignment, scene).unwrap();
    assert!(!recovery.generations[&scene.request].web);
    recovery.set_dispatch_kind(scene, Some(wlr_content::ProjectKind::Web));
    let generation = recovery.generations.get_mut(&scene.request).unwrap();
    assert!(generation.web);
    generation.authorized = true;
    assert!(
        generation.unconfirmed_web(),
        "an unclean exit without scope is released after force_at, not held"
    );

    fs::write(
        assignment.project.join("project.json"),
        br#"{"type":"web","file":"index.html"}"#,
    )
    .unwrap();
    fs::write(assignment.project.join("index.html"), b"<html></html>").unwrap();
    let web = Ticket {
        request: 22,
        connection: 0,
    };
    recovery.register(&assignment, web).unwrap();
    assert!(recovery.generations[&web.request].web);
    recovery.set_dispatch_kind(web, Some(wlr_content::ProjectKind::Scene));
    assert!(!recovery.generations[&web.request].web);
}

/// An Apply deferred behind a retiring generation that lost its compositor
/// is launched once that generation is proven gone, without a failure.
#[cfg(target_os = "linux")]
#[test]
fn deferred_apply_after_compositor_loss_is_launched() {
    let mut fixture = Fixture::new();
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.recovery.test_capability(&fixture.root);
    let ticket = Ticket {
        request: 31,
        connection: 0,
    };
    let server = &mut fixture.server;
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &fixture.root);
    let generation = server
        .recovery
        .generations
        .get_mut(&ticket.request)
        .unwrap();
    generation.compositor_lost = true;
    generation.root_reaped = true;
    server.recovery.defer_apply("A");
    assert!(server.recovery.apply_queued("A"));
    // "A" is not enabled here, so the pass does not spawn the launch itself.
    server.poll_owned_recovery().unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(!server.recovery.apply_queued("A"));
    assert_eq!(server.recovery.episodes["A"].budget.failures, 0);
    assert!(server.recovery.retry_due("A", Instant::now(), true));
    // The launch did not run in this pass; a Start or Apply that comes first
    // retargets the episode instead of failing on a missing retirement time.
    assert!(server.recovery.episodes["A"].retired_at.is_some());
    assert!(server.recovery.restart_ready("A"));
    server.recovery.retarget_closed("A").unwrap();
    assert!(server.recovery.episodes["A"].auto_retry);
}

/// During quiesce an orphaned browser of a reaped worker root is killed at
/// the generation's own deadline; a root scope still waits for escalation.
#[cfg(target_os = "linux")]
#[test]
fn quiesce_kills_an_orphaned_browser_without_escalation() {
    let mut fixture = Fixture::new();
    let web_project = fixture.web_assignment("A");
    let scene_project = fixture.scene_assignment("B");
    fixture.install(vec![web_project.clone(), scene_project]);
    fixture.server.recovery.test_capability(&fixture.root);
    let web = Ticket {
        request: 41,
        connection: 0,
    };
    let scene = Ticket {
        request: 42,
        connection: 0,
    };
    let browser = fixture.root.join(format!("web-{}", web.request));
    let root_scope = fixture.root.join(format!("worker-{}", scene.request));
    let server = &mut fixture.server;
    server
        .recovery
        .test_launch_generation(&web_project, web, &fixture.root)
        .unwrap();
    server
        .recovery
        .test_hold_removable_generation("B", scene, &fixture.root);
    server.recovery.stop_all(Shutdown::Quiesce);
    let past = Instant::now() - Duration::from_secs(1);
    for request in [web.request, scene.request] {
        let generation = server.recovery.generations.get_mut(&request).unwrap();
        generation.root_reaped = true;
        generation.force_at = Some(past);
    }
    for scope in [&browser, &root_scope] {
        fs::write(scope.join("cgroup.events"), "populated 1\n").unwrap();
    }
    server.poll_owned_recovery().unwrap();
    assert_eq!(
        fs::read_to_string(browser.join("cgroup.kill")).unwrap(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(root_scope.join("cgroup.kill")).unwrap(),
        ""
    );
    assert!(!server.recovery.shutdown_escalated);
}

/// A browser scope exists only as the Web containment of the bootstrap and
/// binds dispatch to Web.
#[test]
fn bootstrap_containment_permits_only_its_dispatch_kind() {
    use crate::manager::containment::WebContainment;
    let ticket = Ticket {
        request: 1,
        connection: 0,
    };
    let (control, _events) =
        WorkerControl::channel(ticket, wlr_platform::StopToken::default()).unwrap();
    let scope = "web-1-0011223344556677";
    let result =
        super::super::prepare_worker_launch(&control, &json!({"web":{"beneath":scope}}), ticket);
    assert_eq!(
        result.err().unwrap().to_string(),
        "worker bootstrap without its containment"
    );
    assert_eq!(control.containment().web(), None);

    let containment =
        crate::manager::Containment::parse(&json!({"containment":{"web":{"beneath":scope}}}))
            .unwrap();
    control.set_containment(containment).unwrap();
    assert_eq!(
        control.containment().web(),
        Some(&WebContainment::Beneath(scope.into()))
    );
    assert!(
        control
            .validate_project_kind(wlr_content::ProjectKind::Web)
            .is_ok()
    );
    for kind in [
        wlr_content::ProjectKind::Scene,
        wlr_content::ProjectKind::Video,
    ] {
        assert!(control.validate_project_kind(kind).is_err());
    }
}

// The old opt-in refused independent launches after a failed fence probe
// and reported the legacy policy when the flag was absent.
#[test]
fn failed_fence_probe_allows_independent_workers_but_no_sharing_or_retry() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let mut neighbor = assignment.clone();
    neighbor.output = "B".into();
    fixture.install(vec![assignment.clone(), neighbor]);
    fixture.server.enabled.extend(["A".into(), "B".into()]);
    fixture
        .server
        .recovery
        .set_capability(Err(anyhow::anyhow!("forced probe failure")));
    let status = fixture.server.recovery.status();
    assert_eq!(status["policy"], "unsupported");
    assert_eq!(status["unsupported_reason"], "forced probe failure");
    assert_eq!(
        fixture.server.separate_reasons(),
        BTreeMap::from([
            (
                "A".into(),
                wlr_control::protocol::SeparateReason::NoDelegation
            ),
            (
                "B".into(),
                wlr_control::protocol::SeparateReason::NoDelegation
            ),
        ]),
    );

    fixture.server.engine = super::super::control_tests::recording_engine(&fixture.root);
    let ticket = Ticket {
        request: 11,
        connection: 0,
    };
    let worker = fixture.server.spawn(&assignment, ticket).unwrap();
    fixture.server.candidates.insert("A".into(), worker);
    assert!(fixture.server.recovery.generations[&11].scope.is_none());

    // An otherwise due retry on B cannot launch, even without another owner.
    let now = Instant::now();
    fixture.server.recovery.test_retired("B", now);
    let due = now + Duration::from_secs(1);
    assert!(fixture.server.recovery.retry_due("B", due, true));
    assert!(fixture.server.recovery_assignments(due).is_empty());
}

// A scope create error used to make the service refuse every subsequent
// independent launch even though an unfenced launch is possible.
#[cfg(target_os = "linux")]
#[test]
fn scope_create_error_leaves_later_independent_launches_unfenced() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.recovery.test_capability(&fixture.root);
    let status = fixture.server.recovery.status();
    assert_eq!(status["policy"], "delegated-v1");
    assert!(status["unsupported_reason"].is_null());

    // The stand-in capability cannot create a kernel scope.
    let ticket = Ticket {
        request: 11,
        connection: 0,
    };
    let error = fixture.server.spawn(&assignment, ticket).err().unwrap();
    assert!(fixture.server.recovery.generations.is_empty());
    let status = fixture.server.recovery.status();
    assert_eq!(status["policy"], "unsupported");
    assert_eq!(status["unsupported_reason"], bounded(&error));

    fixture.server.engine = super::super::control_tests::recording_engine(&fixture.root);
    let worker = fixture.server.spawn(&assignment, ticket).unwrap();
    fixture.server.candidates.insert("A".into(), worker);
    assert!(fixture.server.recovery.generations[&11].scope.is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_revision_r2_fast_old_exit_is_recorded_before_replacement_drops_child() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    let (mut old, mut old_peer) = fixture.cpu_worker("A");
    old.ticket.request = 100;
    let mut owner = generation("A", 100);
    owner.ticket = old.ticket;
    owner.root_created = true;
    owner.authorized = true;
    owner.launch_pending = false;
    fixture.server.recovery.generations.insert(100, owner);
    fixture.server.recovery.note(&old);
    assert!(!fixture.server.recovery.generations[&100].root_reaped);
    send(
        &mut old_peer,
        &json!({"event":"retired","request":100,"clean":true}),
    )
    .unwrap();
    old.owned.request_stop().unwrap();
    revision_wait_unobserved(&mut old);
    fixture.server.active.insert("A".into(), old);

    let now = Instant::now();
    let first = fixture.server.state.begin(assignment, now).unwrap();
    let ticket = fixture
        .server
        .state
        .observed_connection(
            "A",
            first.request,
            1,
            Some(now + crate::manager::worker_prepare_limit(None)),
        )
        .unwrap();
    fixture
        .server
        .state
        .ready(
            "A",
            RenderReceipt {
                ticket,
                width: 1,
                height: 1,
                rgba_bytes: 4,
            },
            now,
        )
        .unwrap();
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("A");
    candidate.ticket = ticket;
    candidate.stage = Stage::Prepared;
    send(
        &mut candidate_peer,
        &json!({"event":"first-present-submitted","request":ticket.request,"sequence":1}),
    )
    .unwrap();
    fixture.server.advance("A", &mut candidate).unwrap();
    fixture.server.candidates.insert("A".into(), candidate);
    assert!(!fixture.server.active.contains_key("A"));
    let owner = &fixture.server.recovery.generations[&100];
    assert!(owner.root_reaped && owner.closed);
    assert_eq!(owner.clean, Some(true));
    assert_eq!(owner.exit, Some(WorkerExit::Code(0).value()));
    // Unfenced CPU owner has actual wait + synthetic clean transport receipt;
    // this exercises ledger consumption without claiming kernel scope proof.
    fixture.server.poll_owned_recovery().unwrap();
    assert!(!fixture.server.recovery.generations.contains_key(&100));
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_revision_r3_real_start_and_rejected_apply_keep_active_recovery_intent() {
    for rejected_apply in [false, true] {
        let mut fixture = Fixture::new();
        let assignment = fixture.assignment("A");
        fixture.install(vec![assignment.clone()]);
        fixture.server.enabled.insert("A".into());
        fixture.server.recovery.change_intent("A").unwrap();
        let intent = fixture.server.recovery.intents["A"];
        let (worker, _peer) = fixture.cpu_worker("A");
        let mut owner = generation("A", worker.ticket.request);
        owner.ticket = worker.ticket;
        owner.intent = intent;
        owner.root_created = true;
        owner.authorized = true;
        owner.launch_pending = false;
        // Eligibility input only: missing events cannot prove positive extinction.
        owner.scope = Some(stand_in_scope(&fixture.root));
        fixture
            .server
            .recovery
            .generations
            .insert(worker.ticket.request, owner);
        fixture.server.active.insert("A".into(), worker);
        let mut previous = episode(intent);
        previous.phase = RetryPhase::Monitoring;
        previous
            .history
            .push(json!({"previous":"retained bounded history"}));
        previous.durable = true;
        fixture
            .server
            .recovery
            .episodes
            .insert("A".into(), previous);
        let before_revision = fixture.server.revision;
        let before_desired = fixture.server.desired.clone();
        let state_path = fixture.root.join("state/manager.json");
        let before_bytes = fs::read(&state_path).unwrap();
        if rejected_apply {
            fs::set_permissions(&state_path, fs::Permissions::from_mode(0o644)).unwrap();
            let mut replacement = assignment.clone();
            replacement.fps = 15;
            assert!(
                run_accepted(
                    &mut fixture.server,
                    apply_request(&[replacement], Some("A"), None)
                )
                .is_err()
            );
            fs::set_permissions(&state_path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(fs::read(&state_path).unwrap(), before_bytes);
            assert_eq!(fixture.server.revision, before_revision);
            assert_eq!(fixture.server.desired, before_desired);
        } else {
            run_accepted(
                &mut fixture.server,
                Request::Start {
                    outputs: outputs(Some("A")),
                },
            )
            .unwrap();
            run_accepted(
                &mut fixture.server,
                Request::Start {
                    outputs: outputs(Some("A")),
                },
            )
            .unwrap();
        }
        assert_eq!(fixture.server.recovery.intents["A"], intent);
        assert_eq!(fixture.server.recovery.episodes["A"].history.len(), 1);
        assert!(fixture.server.enabled.contains("A"));
        assert!(
            fixture
                .server
                .active
                .get_mut("A")
                .unwrap()
                .owned
                .try_wait()
                .unwrap()
                .is_none()
        );
        fixture
            .server
            .active
            .get_mut("A")
            .unwrap()
            .owned
            .force_stop_for_test();
        revision_wait_unobserved(fixture.server.active.get_mut("A").unwrap());
        // Actual poll drives failed_active before the deliberately unsupported
        // synthetic scope interface refuses any positive retirement proof.
        assert!(fixture.server.poll().is_err());
        let episode = &fixture.server.recovery.episodes["A"];
        assert!(episode.auto_retry && matches!(episode.phase, RetryPhase::Retiring));
        assert_eq!(episode.intent, intent);
        assert!(fixture.server.recovery.has_output("A"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn recovery_revision_r4_quiesce_commits_both_scope_receipts_in_one_revision() {
    let mut fixture = Fixture::new();
    let a = fixture.assignment("A");
    let b = fixture.assignment("B");
    fixture.install(vec![a, b]);
    let mut peers = Vec::new();
    for (name, request) in [("A", 101), ("B", 102)] {
        let (mut worker, peer) = fixture.cpu_worker(name);
        worker.ticket.request = request;
        fixture
            .server
            .recovery
            .test_hold_removable_generation(name, worker.ticket, &fixture.root);
        fixture.server.active.insert(name.into(), worker);
        fixture.server.enabled.insert(name.into());
        peers.push(peer);
    }
    fixture.server.persist(None, true).unwrap();
    let (controller, mut peer) = UnixStream::pair().unwrap();
    let client = thread::spawn(move || accept_offer(&mut peer));
    dispatch_request(&mut fixture.server, &controller, Request::Quiesce {}).unwrap();
    client.join().unwrap();
    let accepted_revision = fixture.server.quiesce.as_ref().unwrap().from_revision;
    for name in ["A", "B"] {
        let worker = fixture.server.active.get_mut(name).unwrap();
        worker.owned.force_stop_for_test();
        revision_wait_unobserved(worker);
        assert!(worker.clean.is_none() && worker.exit.is_none());
    }
    fixture.server.shutdown().unwrap();
    assert_eq!(fixture.server.revision, accepted_revision + 1);
    let durable = fixture.server.store.read().unwrap().unwrap();
    let document: Value = serde_json::from_slice(&durable).unwrap();
    assert_eq!(document["runtime_active"], false);
    for name in ["A", "B"] {
        assert!(document["failures"][name]["message"].is_string());
        let receipt = &fixture.server.recovery.episodes[name].history[0];
        assert!(receipt["clean_receipt"].is_null());
        assert_eq!(receipt["root_exit"]["kind"], "signal");
    }
    drop(peers);
}

#[test]
fn restart_backoff_doubles_from_one_to_eight_seconds_and_ends_at_the_limit() {
    let now = Instant::now();
    let mut retry = episode(1);
    let mut at = now;
    for (failure, delay) in [(1, 1), (2, 2), (3, 4), (4, 8)] {
        retry.retired(at);
        retry.durable = true;
        assert_eq!(retry.budget.failures, failure);
        let due = at + Duration::from_secs(delay);
        assert!(
            !retry.ready(due - Duration::from_millis(1), 1, true),
            "failure {failure}: retry before {delay} s"
        );
        assert!(retry.ready(due, 1, true), "failure {failure}");
        retry.phase = RetryPhase::Monitoring;
        at = due + Duration::from_secs(1);
    }
    retry.retired(at);
    retry.durable = true;
    assert_eq!(retry.budget.failures, MAX_FAILURES);
    assert!(matches!(retry.phase, RetryPhase::Exhausted));
    assert!(!retry.ready(at + Duration::from_secs(3600), 1, true));
    assert_eq!(retry_delay(9), MAX_RETRY_DELAY, "the delay stays capped");
}

#[test]
fn restart_stable_run_resets_failures_in_a_row_but_not_the_window() {
    let now = Instant::now();
    let mut retry = episode(1);
    retry.retired(now);
    retry.retired(now + Duration::from_secs(2));
    retry.phase = RetryPhase::Monitoring;
    let start = now + Duration::from_secs(10);
    retry.observe_running(true, start);
    retry.observe_running(true, start + STABLE_RUN - Duration::from_millis(1));
    assert_eq!(retry.budget.failures, 2, "not yet stable");
    retry.observe_running(false, start + STABLE_RUN - Duration::from_millis(1));
    retry.observe_running(true, start + STABLE_RUN);
    assert_eq!(retry.budget.failures, 2, "an interrupted run starts over");
    retry.observe_running(true, start + STABLE_RUN * 2);
    assert_eq!(retry.budget.failures, 0, "a stable run resets the ladder");
    assert_eq!(
        retry.budget.recent.len(),
        2,
        "the window keeps both failures"
    );
    retry.retired(start + STABLE_RUN * 2 + Duration::from_secs(1));
    assert_eq!(retry.budget.failures, 1);
    assert!(
        matches!(retry.phase, RetryPhase::Backoff(at) if at == start + STABLE_RUN * 2 + Duration::from_secs(2)),
        "backoff starts again at one second"
    );
}

#[test]
fn restart_window_ends_a_periodic_crash_even_after_stable_runs() {
    let now = Instant::now();
    let mut retry = episode(1);
    let mut at = now;
    for _ in 0..MAX_WINDOW_FAILURES - 1 {
        retry.retired(at);
        assert!(matches!(retry.phase, RetryPhase::Backoff(_)));
        retry.phase = RetryPhase::Monitoring;
        retry.observe_running(true, at + Duration::from_secs(1));
        retry.observe_running(true, at + Duration::from_secs(1) + STABLE_RUN);
        assert_eq!(retry.budget.failures, 0);
        at += Duration::from_secs(5 * 60);
    }
    retry.retired(at);
    assert!(
        matches!(retry.phase, RetryPhase::Exhausted),
        "{MAX_WINDOW_FAILURES} failures within an hour"
    );
    // Failures older than the window no longer count.
    let mut spaced = episode(1);
    for hour in 0..(MAX_WINDOW_FAILURES as u64 + 2) {
        spaced.retired(now + Duration::from_secs(hour * 3601));
        spaced.budget.failures = 0;
        assert!(
            matches!(spaced.phase, RetryPhase::Backoff(_)),
            "hour {hour}"
        );
    }
}

// Two live generations of one Shared group (decision
// `shared/group-candidate-generation-scope`): the running one and its
// make-before-break candidate. Stand-in scopes are regular directories under
// the fixture; their `cgroup.events` is the synthetic kernel input.

#[cfg(target_os = "linux")]
const GROUP_KEY: &str = "@shared:desk";
#[cfg(target_os = "linux")]
const RUNNING: Ticket = Ticket {
    request: 900,
    connection: 0,
};
#[cfg(target_os = "linux")]
const CANDIDATE: Ticket = Ticket {
    request: 901,
    connection: 0,
};

#[cfg(target_os = "linux")]
struct GroupPair {
    fixture: Fixture,
    scopes: PathBuf,
    owner: Assignment,
}
#[cfg(target_os = "linux")]
impl GroupPair {
    /// The running generation of `@shared:desk`, launched and authorized,
    /// with a delegated capability; no candidate yet.
    fn running() -> Self {
        let mut fixture = Fixture::new();
        let scopes = fixture.root.join("scopes");
        fs::create_dir(&scopes).unwrap();
        fixture.server.recovery.test_capability(&scopes);
        let mut owner = fixture.assignment("A");
        owner.output = GROUP_KEY.into();
        let recovery = &mut fixture.server.recovery;
        recovery.change_intent(GROUP_KEY).unwrap();
        let intent = recovery.intents[GROUP_KEY];
        let mut running = generation(GROUP_KEY, RUNNING.request);
        running.intent = intent;
        running.scope = Some(stand_in_child_scope(&scopes, "worker-900", true));
        running.launch_pending = false;
        running.authorized = true;
        running.root_created = true;
        recovery.generations.insert(RUNNING.request, running);
        Self {
            fixture,
            scopes,
            owner,
        }
    }
    /// [`Self::running`] plus a registered, launched candidate.
    fn with_candidate() -> Self {
        let mut pair = Self::running();
        pair.register()
            .expect("candidate next to the running generation");
        let recovery = pair.recovery();
        recovery
            .generations
            .get_mut(&CANDIDATE.request)
            .unwrap()
            .root_created = true;
        recovery.launch_finished(CANDIDATE);
        pair
    }
    fn register(&mut self) -> Result<()> {
        let (owner, scopes) = (self.owner.clone(), self.scopes.clone());
        self.recovery()
            .test_register_group_candidate(&owner, CANDIDATE, &scopes)
    }
    fn recovery(&mut self) -> &mut Recovery {
        &mut self.fixture.server.recovery
    }
    fn populated(&self, request: u64, populated: bool) {
        fs::write(
            self.scopes.join(format!("worker-{request}/cgroup.events")),
            if populated {
                "populated 1\n"
            } else {
                "populated 0\n"
            },
        )
        .unwrap();
    }
    /// The root of `request` was reaped with `exit`; `clean` is its receipt.
    fn reaped(&mut self, request: u64, clean: Option<bool>, exit: Value) {
        let generation = self.recovery().generations.get_mut(&request).unwrap();
        generation.root_reaped = true;
        generation.clean = clean;
        generation.exit = Some(exit);
    }
}
#[cfg(target_os = "linux")]
fn killed() -> Value {
    json!({"kind":"signal","signal":9})
}
#[cfg(target_os = "linux")]
fn exited_zero() -> Value {
    json!({"kind":"exit-code","code":0})
}

/// The running generation of a Web group `@shared:desk`, registered through
/// [`Recovery::register_group`] on stand-in scopes and launched.
#[cfg(target_os = "linux")]
fn running_web_group() -> GroupPair {
    let mut fixture = Fixture::new();
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let mut owner = fixture.web_assignment("A");
    owner.output = GROUP_KEY.into();
    let recovery = &mut fixture.server.recovery;
    recovery.test_capability(&scopes);
    recovery.change_intent(GROUP_KEY).unwrap();
    recovery
        .register_group_with(&owner, RUNNING, stand_in_create(&scopes))
        .unwrap();
    recovery.test_launched(RUNNING);
    GroupPair {
        fixture,
        scopes,
        owner,
    }
}

/// Decision `web/browser-scope-at-registration`: a Web group generation holds
/// a browser scope from registration, its root outside; after close and the
/// root's reap only the removal of the empty subtree proves the browser's
/// end, and a late member nested in it holds that proof back.
#[cfg(target_os = "linux")]
#[test]
fn web_group_generation_holds_browser_scope_and_proves_extinction() {
    let mut pair = running_web_group();
    let browser = pair.scopes.join(format!("web-{}", RUNNING.request));
    let late = browser.join("wlr-web-0123456789abcdef0123456789abcdef.scope");
    let recovery = pair.recovery();
    assert_eq!(
        recovery.hold(RUNNING),
        Hold::Browser(format!("web-{}", RUNNING.request))
    );
    assert!(!recovery.fenced(RUNNING));
    assert!(recovery.proves_extinction(RUNNING));
    assert!(browser.is_dir());

    fs::create_dir(&late).unwrap();
    fs::write(late.join("cgroup.events"), "populated 1\n").unwrap();
    recovery.close(RUNNING, "test retirement", Instant::now());
    pair.reaped(RUNNING.request, None, killed());
    let generation = pair
        .recovery()
        .generations
        .get_mut(&RUNNING.request)
        .unwrap();
    assert!(!generation.scope.as_mut().unwrap().settle_empty().unwrap());
    assert!(generation.extinct().unwrap().is_none());
    assert!(browser.exists());

    fs::remove_dir_all(&late).unwrap();
    assert!(generation.scope.as_mut().unwrap().settle_empty().unwrap());
    let proof = generation.extinct().unwrap().expect("browser end proven");
    assert_eq!(proof.request, RUNNING.request);
    assert_eq!(proof.identity["holds_root"], false);
    assert!(!generation.unconfirmed_web());
    assert!(!browser.exists());
}

/// A make-before-break candidate of a running Web group holds its own
/// browser scope, not the running generation's.
#[cfg(target_os = "linux")]
#[test]
fn web_group_candidate_holds_its_own_browser_scope() {
    let mut pair = running_web_group();
    pair.register().unwrap();
    let scopes = pair.scopes.clone();
    let recovery = pair.recovery();
    assert_eq!(
        recovery.hold(CANDIDATE),
        Hold::Browser(format!("web-{}", CANDIDATE.request))
    );
    assert_ne!(recovery.hold(CANDIDATE), recovery.hold(RUNNING));
    assert!(!recovery.fenced(CANDIDATE));
    assert!(recovery.proves_extinction(CANDIDATE));
    assert!(scopes.join(format!("web-{}", CANDIDATE.request)).is_dir());
    assert_eq!(
        recovery.generations[&CANDIDATE.request].role,
        Role::Candidate
    );
}

#[cfg(target_os = "linux")]
#[test]
fn group_candidate_is_a_second_held_generation_in_the_group_scope() {
    let mut pair = GroupPair::running();
    pair.register().unwrap();
    let scopes = pair.scopes.clone();
    let recovery = pair.recovery();
    assert_eq!(
        recovery.group_generations(GROUP_KEY).collect::<Vec<_>>(),
        [RUNNING.request, CANDIDATE.request],
        "oldest first"
    );
    // Both are held scopes of the same delegated root: the service census
    // and the shutdown barriers see both.
    assert!(recovery.fenced(RUNNING) && recovery.fenced(CANDIDATE));
    assert!(scopes.join("worker-901").is_dir());
    assert!(recovery.has_generation(CANDIDATE.request));
    assert!(recovery.has_output(GROUP_KEY));
    let candidate = &recovery.generations[&CANDIDATE.request];
    assert_eq!(candidate.role, Role::Candidate);
    assert!(candidate.launch_pending && !candidate.closed);
    assert_eq!(
        candidate.intent,
        recovery.generations[&RUNNING.request].intent
    );
    let status = recovery.status();
    let roles: Vec<_> = status["generations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|generation| generation["role"].clone())
        .collect();
    assert_eq!(roles, [json!("ordinary"), json!("candidate")]);
}

#[cfg(target_os = "linux")]
#[test]
fn group_candidate_needs_one_settled_running_generation_of_its_group() {
    let refused = |pair: &mut GroupPair, case: &str| {
        let before: Vec<_> = pair.recovery().generations.keys().copied().collect();
        assert!(pair.register().is_err(), "{case} must refuse");
        let recovery = pair.recovery();
        assert_eq!(
            recovery.generations.keys().copied().collect::<Vec<_>>(),
            before,
            "{case} registers nothing"
        );
        assert!(
            recovery.capability.is_some(),
            "{case} is not a kernel failure"
        );
        assert!(!pair.scopes.join("worker-901").exists(), "{case}");
    };
    // No running generation: an ordinary launch, not a candidate.
    let mut pair = GroupPair::running();
    pair.recovery().generations.clear();
    refused(&mut pair, "no running generation");
    // Not a Shared group key.
    let mut pair = GroupPair::running();
    pair.owner.output = "A".into();
    refused(&mut pair, "independent output");
    // The running generation is still launching or already retiring.
    let mut pair = GroupPair::running();
    pair.recovery()
        .generations
        .get_mut(&RUNNING.request)
        .unwrap()
        .launch_pending = true;
    refused(&mut pair, "launching generation");
    let mut pair = GroupPair::running();
    pair.recovery()
        .close(RUNNING, "running root failed", Instant::now());
    refused(&mut pair, "retiring generation");
    // Shutdown has begun.
    let mut pair = GroupPair::running();
    pair.recovery().shutdown = Some(Shutdown::Quiesce);
    refused(&mut pair, "shutdown");
    // At most one candidate per group.
    let mut pair = GroupPair::with_candidate();
    let before = pair.recovery().generations.len();
    let (owner, scopes) = (pair.owner.clone(), pair.scopes.clone());
    let third = Ticket {
        request: 902,
        connection: 0,
    };
    assert!(
        pair.recovery()
            .test_register_group_candidate(&owner, third, &scopes)
            .is_err()
    );
    assert_eq!(pair.recovery().generations.len(), before);
    // No delegated capability: refused before any scope.
    let mut pair = GroupPair::running();
    pair.recovery().capability = None;
    assert!(pair.register().is_err());
    assert_eq!(pair.recovery().generations.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn group_candidate_failure_stays_out_of_the_group_restart_episode() {
    let mut pair = GroupPair::with_candidate();
    // The candidate's root fails before Activate: a rejected assignment.
    let (mut worker, peer) = pair.fixture.cpu_worker(GROUP_KEY);
    worker.ticket = CANDIDATE;
    worker.error = Some("candidate failed before Activate".into());
    pair.recovery().failed_active(&worker);
    let recovery = pair.recovery();
    assert!(recovery.generations[&CANDIDATE.request].closed);
    assert!(!recovery.generations[&RUNNING.request].closed);
    assert!(
        !recovery.episodes.contains_key(GROUP_KEY),
        "a candidate failure is not the group's failure"
    );
    // Extinction still needs every barrier of the candidate's own scope.
    pair.populated(CANDIDATE.request, true);
    pair.reaped(CANDIDATE.request, None, killed());
    pair.fixture.server.poll_owned_recovery().unwrap();
    assert!(pair.recovery().has_generation(CANDIDATE.request));
    pair.populated(CANDIDATE.request, false);
    pair.recovery()
        .generations
        .get_mut(&CANDIDATE.request)
        .unwrap()
        .root_reaped = false;
    pair.fixture.server.poll_owned_recovery().unwrap();
    assert!(pair.recovery().has_generation(CANDIDATE.request));
    pair.reaped(CANDIDATE.request, None, killed());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_generation(CANDIDATE.request));
    assert!(recovery.has_generation(RUNNING.request));
    assert!(!pair.scopes.join("worker-901").exists());
    let recovery = pair.recovery();
    assert!(!recovery.episodes.contains_key(GROUP_KEY));
    assert!(recovery.last_failure(GROUP_KEY).is_none());
    assert!(recovery.restart_status(GROUP_KEY, "p".into()).is_none());
    // Its receipt is history of that generation.
    let receipt = recovery
        .generation_history(CANDIDATE.request)
        .expect("candidate receipt")
        .clone();
    assert_eq!(receipt["kind"], "scope-extinct");
    assert_eq!(receipt["request"], CANDIDATE.request);
    assert_eq!(receipt["output"], GROUP_KEY);
    assert!(receipt["clean_receipt"].is_null());
    assert!(recovery.generation_history(RUNNING.request).is_none());
    // Nothing was written to the Store: no durable group failure.
    assert!(pair.fixture.server.store.read().unwrap().is_none());
    drop(peer);
}

#[cfg(target_os = "linux")]
#[test]
fn group_candidate_clean_retirement_does_not_wait_for_the_group_episode() {
    let mut pair = GroupPair::with_candidate();
    // The running generation's restart episode is still retiring; that is
    // its own business and does not hold the aborted candidate's scope.
    let intent = pair.recovery().intents[GROUP_KEY];
    pair.recovery()
        .episodes
        .insert(GROUP_KEY.into(), Episode::new(intent, true));
    pair.recovery()
        .close(CANDIDATE, "candidate aborted", Instant::now());
    pair.reaped(CANDIDATE.request, Some(true), exited_zero());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_generation(CANDIDATE.request));
    assert_eq!(
        recovery.generation_history(CANDIDATE.request).unwrap()["kind"],
        "clean-scope-retired"
    );
    assert!(matches!(
        recovery.episodes[GROUP_KEY].phase,
        RetryPhase::Retiring
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn group_takeover_hands_the_episode_to_the_candidate_and_retires_the_old_as_history() {
    let mut pair = GroupPair::with_candidate();
    let before = pair.recovery().intents[GROUP_KEY];
    pair.recovery().take_over_group(CANDIDATE.request).unwrap();
    let recovery = pair.recovery();
    let intent = recovery.intents[GROUP_KEY];
    assert!(intent > before, "the switch is a fresh user intent");
    let candidate = &recovery.generations[&CANDIDATE.request];
    assert_eq!((candidate.role, candidate.intent), (Role::Ordinary, intent));
    assert_eq!(
        recovery.generations[&RUNNING.request].role,
        Role::Superseded
    );
    assert!(
        recovery.take_over_group(CANDIDATE.request).is_err(),
        "no candidate left"
    );
    assert!(recovery.take_over_group(RUNNING.request).is_err());
    // The old root dies while retiring: history of that generation only.
    pair.recovery()
        .close(RUNNING, "old root killed while retiring", Instant::now());
    pair.reaped(RUNNING.request, None, killed());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_generation(RUNNING.request));
    assert!(!recovery.episodes.contains_key(GROUP_KEY));
    assert_eq!(
        recovery.generation_history(RUNNING.request).unwrap()["kind"],
        "scope-extinct"
    );
    // The new generation owns the group's restart episode now.
    assert!(!recovery.restart_ready_generation(GROUP_KEY, CANDIDATE.request));
    let (mut worker, peer) = pair.fixture.cpu_worker(GROUP_KEY);
    worker.ticket = CANDIDATE;
    worker.error = Some("new generation crashed".into());
    pair.recovery().failed_active(&worker);
    assert!(matches!(
        pair.recovery().episodes[GROUP_KEY].phase,
        RetryPhase::Retiring
    ));
    pair.reaped(CANDIDATE.request, None, killed());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_generation(CANDIDATE.request));
    assert!(recovery.restart_ready_generation(GROUP_KEY, CANDIDATE.request));
    assert_eq!(
        recovery.last_failure(GROUP_KEY).as_deref(),
        Some("new generation crashed")
    );
    assert_eq!(
        recovery.episodes[GROUP_KEY].history[0]["request"],
        CANDIDATE.request
    );
    drop(peer);
}

#[cfg(target_os = "linux")]
#[test]
fn group_generation_restart_readiness_is_per_generation() {
    // The running generation crashed while its candidate prepares: its own
    // retirement is durable and complete although the group still holds a
    // generation, so `restart_ready` of the key stays false.
    let mut pair = GroupPair::with_candidate();
    let (mut worker, peer) = pair.fixture.cpu_worker(GROUP_KEY);
    worker.ticket = RUNNING;
    worker.error = Some("running root crashed".into());
    pair.recovery().failed_active(&worker);
    pair.reaped(RUNNING.request, None, killed());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_generation(RUNNING.request));
    assert!(recovery.has_generation(CANDIDATE.request));
    assert!(!recovery.restart_ready(GROUP_KEY), "a generation is held");
    assert!(recovery.restart_ready_generation(GROUP_KEY, RUNNING.request));
    assert!(!recovery.restart_ready_generation(GROUP_KEY, CANDIDATE.request));
    assert_eq!(
        recovery.episodes[GROUP_KEY].history[0]["request"],
        RUNNING.request
    );
    drop(peer);
}

#[cfg(target_os = "linux")]
#[test]
fn quiesce_and_shutdown_census_cover_both_generations() {
    let mut pair = GroupPair::with_candidate();
    let roots = [RUNNING.request, CANDIDATE.request].into();
    assert!(
        !pair.recovery().groups_settled(&roots, &[]),
        "a group switch in progress is not a settled quiesce"
    );
    pair.recovery().stop_all(Shutdown::Quiesce);
    let recovery = pair.recovery();
    assert!(
        recovery
            .generations
            .values()
            .all(|generation| generation.closed)
    );
    assert!(!recovery.processes_extinct().unwrap());
    // Escalation kills both held scopes.
    recovery.force_extinction().unwrap();
    pair.populated(RUNNING.request, true);
    pair.populated(CANDIDATE.request, true);
    pair.fixture.server.poll_owned_recovery().unwrap();
    for request in [RUNNING.request, CANDIDATE.request] {
        assert_eq!(
            fs::read_to_string(pair.scopes.join(format!("worker-{request}/cgroup.kill"))).unwrap(),
            "1",
            "scope of {request} killed"
        );
    }
    // The running root is reaped and its scope empty: the candidate still
    // holds the census open.
    pair.populated(RUNNING.request, false);
    pair.reaped(RUNNING.request, Some(true), exited_zero());
    assert!(!pair.recovery().processes_extinct().unwrap());
    pair.reaped(CANDIDATE.request, None, killed());
    assert!(!pair.recovery().processes_extinct().unwrap());
    pair.populated(CANDIDATE.request, false);
    assert!(pair.recovery().processes_extinct().unwrap());
    pair.fixture.server.poll_owned_recovery().unwrap();
    let recovery = pair.recovery();
    assert!(!recovery.has_owners());
    assert!(
        recovery.shutdown_unclean(),
        "the candidate's unclean end is the shutdown's"
    );
}

// Rules of `wlr_process::cgroup` that the manager's former private copy did
// not apply (F4): the adapter's rule is the product's.

/// A generation scope is not created once the delegated service already
/// holds the adapter's group bound of directories: refused before `mkdir`.
#[cfg(target_os = "linux")]
#[test]
fn scope_creation_refuses_a_full_service_before_making_a_directory() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    let service = fixture.root.join("service");
    fs::create_dir(&service).unwrap();
    for index in 0..wlr_process::cgroup::MAX_GROUPS {
        fs::create_dir(service.join(format!("g{index}"))).unwrap();
    }
    fixture.server.recovery.test_capability(&service);
    let error = fixture
        .server
        .recovery
        .register(
            &assignment,
            Ticket {
                request: 12,
                connection: 0,
            },
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("cgroup bound exceeded"),
        "{error:#}"
    );
    assert_eq!(
        fs::read_dir(&service).unwrap().count(),
        wlr_process::cgroup::MAX_GROUPS,
        "no generation directory was made"
    );
    assert!(fixture.server.recovery.capability.is_none());
}

/// Root membership requires the scope name to still refer to the held
/// group, even if a substituted directory lists the child's PID.
#[cfg(target_os = "linux")]
#[test]
fn admission_refuses_a_scope_name_that_no_longer_names_the_held_group() {
    let mut fixture = Fixture::new();
    let scopes = fixture.root.join("scopes");
    fs::create_dir(&scopes).unwrap();
    let mut registered = generation("A", 1);
    registered.scope = Some(stand_in_child_scope(&scopes, "worker-1", true));
    let procs = scopes.join("worker-1/cgroup.procs");
    fs::write(&procs, "").unwrap();
    let ticket = registered.ticket;
    fixture.server.recovery.generations.insert(1, registered);
    fs::rename(scopes.join("worker-1"), scopes.join("moved")).unwrap();
    fs::create_dir(scopes.join("worker-1")).unwrap();
    let mut command = fixture.children.command(CPU_CHILD);
    command.env(CPU_CHILD_MODE, "cpu");
    let mut substitute = None;
    let launch = fixture
        .server
        .recovery
        .spawn_root(ticket, &mut command, |command| {
            let mut child = command.spawn()?;
            fixture.children.adopt(&mut child);
            substitute = Some(fs::write(&procs, format!("{}\n", child.id())));
            Ok(child)
        })
        .map(|root| fixture.server.recovery.retain_failed_root(ticket, root));
    substitute.expect("worker was spawned").unwrap();
    let error = launch.expect_err("substituted scope name refused");
    assert!(
        format!("{error:#}").contains("identity changed"),
        "{error:#}"
    );
    let owned = fixture.server.recovery.generations.get_mut(&1).unwrap();
    let Some(PartialRoot::Pinned(root)) = &mut owned.partial else {
        panic!("exact child pidfd owner lost");
    };
    root.force_stop_for_test();
    let deadline = Instant::now() + Duration::from_secs(2);
    while root.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

/// Accepts one `set-assignment`: the user picks `assignment` for its output.
#[cfg(target_os = "linux")]
fn choose(server: &mut Server, assignment: &Assignment) {
    run_accepted(
        server,
        Request::SetAssignment {
            assignments: wlr_control::protocol::OutputAssignments::new(vec![assignment.to_wire()])
                .unwrap(),
            wallpapers: Default::default(),
            expected_assignment: None,
        },
    )
    .expect("the user's choice is accepted");
}

/// A series of crashes stopped the wallpaper. The user picks the same one
/// again: that is the explicit action, and it starts once more. An unchanged
/// desired document is not a choice and still leaves it to `recover`.
#[cfg(target_os = "linux")]
#[test]
fn choosing_the_same_wallpaper_after_its_crashes_starts_it_again() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut fixture = Fixture::new();
    let (assignment, _, _peer) = showing_web(&mut fixture, true);
    let (again, _again_peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let intent = server.recovery.intents.get("A").copied().unwrap_or(0);
    let mut running = episode(intent);
    running.phase = RetryPhase::Monitoring;
    running.budget.failures = MAX_FAILURES - 1;
    server.recovery.episodes.insert("A".into(), running);
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    server.poll().unwrap();
    assert_eq!(
        server.state.outputs["A"]
            .recovery_required
            .as_ref()
            .unwrap()
            .code,
        ProblemCode::RestartExhausted
    );
    run_accepted(
        server,
        apply_request(std::slice::from_ref(&assignment), None, None),
    )
    .expect_err("an unchanged document still needs recover");

    seam::hand_in_output_candidate(again);
    choose(server, &assignment);
    server
        .poll_owned_recovery_at(Instant::now() + 2 * RETRY_DELAY)
        .unwrap();
    assert_eq!(server.state.outputs["A"].recovery_required, None);
    assert!(server.candidates.contains_key("A"), "it starts once more");
    assert_eq!(server.desired["A"], assignment);
}

/// How a process without a scope ended.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
enum UnprovenEnd {
    Silent,
    LostDisplay,
}

/// `A` shows in a process without a scope, which ends as `end` says and
/// confirms no cleanup.
#[cfg(target_os = "linux")]
fn unproven_end(fixture: &mut Fixture, end: UnprovenEnd) -> (Assignment, Ticket) {
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.enabled.insert("A".into());
    fixture.server.state.outputs.get_mut("A").unwrap().running = true;
    let (mut worker, mut peer) = fixture.failing_worker("A");
    let server = &mut fixture.server;
    let ticket = server.state.reserve_group_root().unwrap();
    worker.ticket = ticket;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.active.insert("A".into(), worker);
    if matches!(end, UnprovenEnd::LostDisplay) {
        crate::manager_runtime::send(
            &mut peer,
            &json!({"event":"retired","request":ticket.request,"clean":false,"ok":false,
                "cause":"compositor-lost","error":"Wayland connection lost"}),
        )
        .unwrap();
    }
    let worker = server.active.get_mut("A").unwrap();
    worker.owned.request_stop().unwrap();
    revision_wait_unobserved(worker);
    for _ in 0..3 {
        server.poll().unwrap();
    }
    assert!(server.active.is_empty());
    (assignment, ticket)
}

/// The stage of `A` in the typed status.
#[cfg(target_os = "linux")]
fn stage_of_a(server: &Server) -> wlr_control::protocol::Stage {
    server
        .wire_status(&mut crate::manager_runtime::control::WireCache::default())
        .outputs
        .iter()
        .find(|output| output.name == "A")
        .unwrap()
        .stage
}

/// Without a scope the receipt was the only proof. Its absence needs the user
/// whatever ended the process, also the loss of its display, and `recover` or
/// another wallpaper then starts the output again.
#[cfg(target_os = "linux")]
#[test]
fn a_command_releases_a_process_whose_end_nothing_can_prove() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    for end in [UnprovenEnd::Silent, UnprovenEnd::LostDisplay] {
        for recover in [true, false] {
            let what = format!("{end:?}, recover: {recover}");
            let mut fixture = Fixture::new();
            let (assignment, ended) = unproven_end(&mut fixture, end);
            let (next, _peer) = fixture.cpu_worker("A");
            let another = Assignment {
                output: "A".into(),
                ..fixture.assignment("next")
            };
            let server = &mut fixture.server;
            assert_eq!(
                stage_of_a(server),
                wlr_control::protocol::Stage::RecoveryRequired,
                "{what}"
            );
            assert!(server.recovery.has_generation(ended.request), "{what}");

            seam::hand_in_output_candidate(next);
            if recover {
                let outputs = outputs(Some("A"));
                run_accepted(server, Request::Recover { outputs }).expect(&what);
            } else {
                choose(server, &another);
            }
            server
                .poll_owned_recovery_at(Instant::now() + 2 * FORCE_DELAY)
                .unwrap();
            assert!(!server.recovery.has_generation(ended.request), "{what}");
            assert!(server.quarantine.is_empty(), "{what}");
            assert_ne!(server.candidates["A"].ticket.request, ended.request);
            let shown = if recover { &assignment } else { &another };
            assert_eq!(&server.desired["A"], shown, "{what}");
            // The lost proof is not forgotten: no clean certificate later.
            assert!(server.recovery.shutdown_unclean(), "{what}");
        }
    }
}

/// While the root of such a process lives, another wallpaper waits for it and
/// `recover` is refused.
#[cfg(target_os = "linux")]
#[test]
fn a_command_waits_for_the_live_root_of_a_process_without_a_scope() {
    let mut fixture = Fixture::new();
    let old = fixture.assignment("A");
    fixture.install(vec![old]);
    fixture.server.enabled.insert("A".into());
    let (mut held, _peer) = fixture.hung_worker("A");
    let ticket = held.ticket;
    held.stage = Stage::CleanupUnconfirmed;
    let next = Assignment {
        output: "A".into(),
        ..fixture.assignment("next")
    };
    let server = &mut fixture.server;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.recovery.close(ticket, "test", Instant::now());
    server.quarantine.push(held);
    let doubt = |server: &mut Server| {
        server.doubt_end(
            ticket.request,
            ProblemCode::CleanupUnconfirmed,
            "cleanup unconfirmed",
        );
    };
    doubt(server);
    let recover = Request::Recover {
        outputs: outputs(Some("A")),
    };
    run_accepted(server, recover).expect_err("its root still runs");
    choose(server, &next);
    server
        .poll_owned_recovery_at(Instant::now() + 2 * FORCE_DELAY)
        .unwrap();
    assert!(server.recovery.has_generation(ticket.request));
    assert!(server.candidates.is_empty());
    assert!(server.launch_owed_for("A"), "the launch waits for the root");
    assert!(server.rejections.owes("A"));
    assert!(!server.output_requires_recovery("A"));
    // The wait has an end: then the doubt needs the user again.
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    assert!(!server.launch_owed_for("A"));
    assert!(!server.rejections.owes("A"));
    assert!(server.output_requires_recovery("A"));
}

/// The Store keeps a doubt nobody has answered: the next service needs
/// `recover` for it, or the census of the service's processes answers it.
#[cfg(target_os = "linux")]
#[test]
fn a_saved_doubt_needs_an_answer_in_the_next_service() {
    let mut fixture = Fixture::new();
    unproven_end(&mut fixture, UnprovenEnd::Silent);
    let server = &mut fixture.server;
    // The crash itself is a stop with its own key; only the doubt is left.
    server.state.outputs.get_mut("A").unwrap().recovery_required = None;
    server.persist(None, false).unwrap();
    let saved: Value = serde_json::from_slice(&server.store.read().unwrap().unwrap()).unwrap();
    assert_eq!(
        saved["failures"]["A"]["cleanup_unconfirmed"]["code"],
        "cleanup-unconfirmed"
    );
    let mut next = crate::manager_runtime::tests::next_service(&mut fixture, false);
    assert!(next.output_requires_recovery("A"));
    next.answer_recovery("A").unwrap();
    assert!(!next.output_requires_recovery("A"));
    assert!(next.previous_doubts.is_empty());

    let mut fixture = Fixture::new();
    unproven_end(&mut fixture, UnprovenEnd::Silent);
    fixture
        .server
        .state
        .outputs
        .get_mut("A")
        .unwrap()
        .recovery_required = None;
    fixture.server.persist(None, false).unwrap();
    let next = crate::manager_runtime::tests::next_service(&mut fixture, true);
    assert!(!next.output_requires_recovery("A"));
}

/// `A` is held by a process without a scope whose root still runs: its end is
/// in doubt and needs `recover`.
#[cfg(target_os = "linux")]
fn held_by_a_live_root(fixture: &mut Fixture) -> Ticket {
    let old = fixture.assignment("A");
    fixture.install(vec![old]);
    fixture.server.enabled.insert("A".into());
    let (mut held, peer) = fixture.hung_worker("A");
    std::mem::forget(peer);
    held.stage = Stage::CleanupUnconfirmed;
    let server = &mut fixture.server;
    let ticket = server.state.reserve_group_root().unwrap();
    held.ticket = ticket;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.recovery.close(ticket, "test", Instant::now());
    server.quarantine.push(held);
    server.doubt_end(
        ticket.request,
        ProblemCode::CleanupUnconfirmed,
        "cleanup unconfirmed",
    );
    ticket
}

/// How the change that answered a doubt stopped waiting.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
enum WaitEnd {
    Stopped,
    NoDisplay,
    LaunchFailed,
    Superseded,
    ChosenAgain,
    SettingsChanged,
    /// The one end that is about the process itself.
    RanOut,
}

/// The user's choice answers the doubt itself. However the change that made it
/// ends, the process stays answered for and a later command is accepted. Only
/// a wait for the process that ran out asks again.
#[cfg(target_os = "linux")]
#[test]
fn the_answer_to_a_doubt_outlives_the_change_that_gave_it() {
    use wlr_control::protocol::RejectedCode;

    for end in [
        WaitEnd::Stopped,
        WaitEnd::NoDisplay,
        WaitEnd::LaunchFailed,
        WaitEnd::Superseded,
        WaitEnd::ChosenAgain,
        WaitEnd::SettingsChanged,
        WaitEnd::RanOut,
    ] {
        let mut fixture = Fixture::new();
        let ticket = held_by_a_live_root(&mut fixture);
        let [next, other] = ["next", "other"].map(|project| Assignment {
            output: "A".into(),
            ..fixture.assignment(project)
        });
        let server = &mut fixture.server;
        assert!(server.output_requires_recovery("A"), "{end:?}");
        choose(server, &next);
        assert!(!server.output_requires_recovery("A"), "{end:?}");
        server.poll().unwrap();
        assert!(server.launch_owed_for("A"), "{end:?}: it waits");

        match end {
            WaitEnd::Stopped => {
                let outputs = outputs(Some("A"));
                run_accepted(server, Request::Stop { outputs }).unwrap();
            }
            WaitEnd::NoDisplay => server.fail_waiting_transactions("no display answers"),
            WaitEnd::LaunchFailed => {
                server.launches.clear();
                let failed = RejectedCode::ActivationFailed;
                server.fail_outputs(&["A".to_owned()], failed, "test: launch failed");
            }
            WaitEnd::Superseded => choose(server, &other),
            WaitEnd::ChosenAgain => choose(server, &next),
            WaitEnd::SettingsChanged => {
                let manager = wlr_control::protocol::ManagerSettings {
                    pointer: Some(false),
                    ..Default::default()
                };
                run_accepted(server, Request::SetSettings { manager }).unwrap();
            }
            WaitEnd::RanOut => {
                let later = Instant::now() + Duration::from_secs(60);
                server.poll_owned_recovery_at(later).unwrap();
                assert!(!server.launch_owed_for("A"));
            }
        }
        server.poll().unwrap();
        assert!(server.recovery.has_generation(ticket.request), "{end:?}");
        let ran_out = matches!(end, WaitEnd::RanOut);
        assert_eq!(server.output_requires_recovery("A"), ran_out, "{end:?}");
        let start = Request::Start {
            outputs: outputs(Some("A")),
        };
        assert_eq!(run_accepted(server, start).is_err(), ran_out, "{end:?}");
        if ran_out {
            // Another choice answers it again, for one more wait.
            choose(server, &other);
            assert!(!server.output_requires_recovery("A"));
        }
        server.poll().unwrap();
        assert!(server.launch_owed_for("A"), "{end:?}: it waits again");
    }
}

/// `recover` accepted without a display ends `failed`, and still releases the
/// process: the next session needs no second `recover`.
#[cfg(target_os = "linux")]
#[test]
fn a_recover_without_a_display_still_answers() {
    for end in [UnprovenEnd::Silent, UnprovenEnd::LostDisplay] {
        let mut fixture = Fixture::new();
        let (_, ended) = unproven_end(&mut fixture, end);
        let server = &mut fixture.server;
        let recover = Request::Recover {
            outputs: outputs(Some("A")),
        };
        run_accepted(server, recover).unwrap();
        server.fail_waiting_transactions("no display answers");
        server
            .poll_owned_recovery_at(Instant::now() + 2 * FORCE_DELAY)
            .unwrap();
        assert!(!server.recovery.has_generation(ended.request), "{end:?}");
        assert!(!server.output_requires_recovery("A"), "{end:?}");
    }
}

/// A superseded candidate without a scope whose root has ended: nothing can
/// prove more, so the change that gave way to it fails once, and `recover`
/// starts the output instead of meeting the same doubt again.
#[cfg(target_os = "linux")]
#[test]
fn recover_releases_a_superseded_candidate_nothing_can_prove_ended() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut fixture = Fixture::new();
    let shown = fixture.assignment("A");
    fixture.install(vec![shown.clone()]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, _peer) = fixture.failing_worker("A");
    let (again, _again_peer) = fixture.cpu_worker("A");
    let next = Assignment {
        output: "A".into(),
        ..fixture.assignment("next")
    };
    let server = &mut fixture.server;
    worker.ticket = server.state.begin(shown, Instant::now()).unwrap();
    worker.stage = Stage::Preparing;
    let ticket = worker.ticket;
    server.recovery.test_hold_unfenced_generation("A", ticket);
    server.candidates.insert("A".into(), worker);
    choose(server, &next);
    let held = server
        .candidates
        .get_mut("A")
        .filter(|worker| worker.ticket == ticket)
        .expect("the superseded candidate retires");
    held.owned.request_stop().unwrap();
    revision_wait_unobserved(held);
    for _ in 0..3 {
        server.poll().unwrap();
    }
    // Its stop deadline passes as well: every deadline is behind it.
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    assert!(server.output_requires_recovery("A"));
    assert!(!server.rejections.owes("A"), "its change has failed");

    seam::hand_in_output_candidate(again);
    let recover = Request::Recover {
        outputs: outputs(Some("A")),
    };
    run_accepted(server, recover).unwrap();
    server
        .poll_owned_recovery_at(Instant::now() + 2 * FORCE_DELAY)
        .unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert!(!server.output_requires_recovery("A"));
    assert!(server.candidates.contains_key("A"), "it starts");
}

/// The process a command answered for ends after it, uncleanly and proven.
/// That end is no blocked restart of the wallpaper the command chose.
#[cfg(target_os = "linux")]
#[test]
fn the_proven_end_of_an_answered_process_does_not_stop_the_next_wallpaper() {
    for answered in [true, false] {
        let mut fixture = Fixture::new();
        let (_, ticket, _peer) = showing_web(&mut fixture, true);
        let next = Assignment {
            output: "A".into(),
            ..fixture.assignment("next")
        };
        let server = &mut fixture.server;
        let mut held = server.active.remove("A").unwrap();
        held.stage = Stage::CleanupUnconfirmed;
        held.owned.request_stop().unwrap();
        revision_wait_unobserved(&mut held);
        server.recovery.close(ticket, "test", Instant::now());
        server.quarantine.push(held);
        let intent = server.recovery.intents.get("A").copied().unwrap_or(0);
        let mut blocked = episode(intent);
        blocked.auto_retry = false;
        server.recovery.episodes.insert("A".into(), blocked);
        server.doubt_end(ticket.request, ProblemCode::CleanupUnconfirmed, "doubt");
        if answered {
            choose(server, &next);
        }
        server.poll_owned_recovery().unwrap();
        server.poll_owned_recovery().unwrap();
        assert!(!server.recovery.has_generation(ticket.request));
        assert_eq!(server.output_requires_recovery("A"), !answered);
        if answered {
            assert_eq!(server.state.outputs["A"].recovery_required, None);
        }
    }
}

/// What of `A` still ends when its next launch is accepted.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug)]
enum Leaving {
    Shown,
    Doubted,
    Preparing,
}

/// `A` runs in a scope that is not empty yet.
#[cfg(target_os = "linux")]
fn in_a_held_scope(fixture: &mut Fixture, leaving: Leaving) -> (Assignment, Ticket, UnixStream) {
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment.clone()]);
    fixture.server.recovery.test_capability(&fixture.root);
    fixture.server.enabled.insert("A".into());
    let (mut worker, peer) = fixture.cpu_worker("A");
    let root = fixture.root.clone();
    let server = &mut fixture.server;
    let preparing = matches!(leaving, Leaving::Preparing);
    worker.ticket = if preparing {
        worker.stage = Stage::Preparing;
        let now = Instant::now();
        server.state.begin(assignment.clone(), now).unwrap()
    } else {
        server.state.outputs.get_mut("A").unwrap().running = true;
        server.state.reserve_group_root().unwrap()
    };
    let ticket = worker.ticket;
    server
        .recovery
        .test_hold_removable_generation("A", ticket, &root);
    fill_scope(fixture, ticket, true);
    let workers = if preparing {
        &mut fixture.server.candidates
    } else {
        &mut fixture.server.active
    };
    workers.insert("A".into(), worker);
    (assignment, ticket, peer)
}

#[cfg(target_os = "linux")]
fn fill_scope(fixture: &Fixture, ticket: Ticket, populated: bool) {
    let scope = fixture.root.join(format!("worker-{}", ticket.request));
    let events = format!("populated {}\n", u8::from(populated));
    std::fs::write(scope.join("cgroup.events"), events).unwrap();
}

/// `stop`, then `start` while the old process still ends: the start is a debt
/// and its launch follows the proof of that end, whatever was ending and
/// whether the manager had seen it yet.
#[cfg(target_os = "linux")]
#[test]
fn a_start_right_after_a_stop_launches_once_the_old_process_is_gone() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    for leaving in [Leaving::Shown, Leaving::Doubted, Leaving::Preparing] {
        for polled in [false, true] {
            let what = format!("{leaving:?}, polled: {polled}");
            let mut fixture = Fixture::new();
            let (assignment, ticket, mut old) = in_a_held_scope(&mut fixture, leaving);
            let (next, _peer) = fixture.cpu_worker("A");
            let server = &mut fixture.server;
            if matches!(leaving, Leaving::Doubted) {
                let mut held = server.active.remove("A").unwrap();
                held.stage = Stage::CleanupUnconfirmed;
                server.recovery.close(ticket, "test", Instant::now());
                server.quarantine.push(held);
                server.doubt_end(ticket.request, ProblemCode::CleanupUnconfirmed, "doubt");
                choose(server, &assignment);
            } else {
                let receipt = json!({"event":"retired","request":ticket.request,
                    "clean":true,"ok":true});
                crate::manager_runtime::send(&mut old, &receipt).unwrap();
            }
            run_accepted(
                server,
                Request::Stop {
                    outputs: outputs(Some("A")),
                },
            )
            .expect(&what);
            if polled {
                let deadline = Instant::now() + Duration::from_secs(5);
                while server.active.contains_key("A") || server.candidates.contains_key("A") {
                    assert!(Instant::now() < deadline, "{what}");
                    server.poll().unwrap();
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            run_accepted(
                server,
                Request::Start {
                    outputs: outputs(Some("A")),
                },
            )
            .expect(&what);
            let started = server.rejections.owed("A").expect(&what);
            assert!(server.recovery.has_generation(ticket.request), "{what}");

            seam::hand_in_output_candidate(next);
            fill_scope(&fixture, ticket, false);
            let server = &mut fixture.server;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !server
                .candidates
                .get("A")
                .is_some_and(|worker| worker.ticket != ticket)
            {
                assert!(Instant::now() < deadline, "{what}: it never starts");
                server.poll().unwrap();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!server.output_requires_recovery("A"), "{what}");
            assert_eq!(server.rejections.owed("A"), Some(started), "{what}");
        }
    }
}

/// The session ends while a start waits for the previous process: the change
/// gets its event and is never launched, not even once that process is gone.
/// The next service shows it.
#[cfg(target_os = "linux")]
#[test]
fn a_start_that_waits_when_the_session_ends_is_left_to_the_next_service() {
    use crate::manager_runtime::group_runtime::transitions::seam;
    use crate::manager_runtime::output_registry::server_tests::played::report_later;

    for leaving in [Leaving::Shown, Leaving::Preparing] {
        let what = format!("{leaving:?}");
        let mut fixture = Fixture::new();
        let (_, ticket, mut old) = in_a_held_scope(&mut fixture, leaving);
        let server = &mut fixture.server;
        let receipt = json!({"event":"retired","request":ticket.request,"clean":true,"ok":true});
        crate::manager_runtime::send(&mut old, &receipt).unwrap();
        for request in [
            Request::Stop {
                outputs: outputs(Some("A")),
            },
            Request::Start {
                outputs: outputs(Some("A")),
            },
        ] {
            run_accepted(server, request).expect(&what);
        }
        assert!(server.launch_owed_for("A"), "{what}");
        assert!(server.rejections.owes("A"), "{what}");

        report_later(server, wlr_platform::WatchedOutputs::SessionOver);
        run_until_the_loop_ends(server);
        assert!(!server.rejections.owes("A"), "{what}: it has got its event");

        fill_scope(&fixture, ticket, false);
        let server = &mut fixture.server;
        let deadline = Instant::now() + Duration::from_secs(5);
        let urgent = wlr_platform::StopToken::default();
        let cleanup = server.retire_until(None, &urgent, deadline);
        server.finish_stop(cleanup).expect(&what);
        assert!(seam::separate_starts().is_empty(), "{what}");
        let saved = server.store.read().unwrap().unwrap();
        let saved: Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(saved["runtime_active"], false, "{what}");
        assert_eq!(saved["enabled"], json!(["A"]), "{what}");
    }
}

/// One late pass finds the old process gone and the wait for it overdue: the
/// process is gone, so the change that waited goes on.
#[cfg(target_os = "linux")]
#[test]
fn a_late_pass_reads_the_proof_before_the_deadline_of_its_wait() {
    use crate::manager_runtime::group_runtime::transitions::seam;

    let mut fixture = Fixture::new();
    let (_, ticket, _old) = in_a_held_scope(&mut fixture, Leaving::Shown);
    let next = Assignment {
        output: "A".into(),
        ..fixture.assignment("next")
    };
    let (started, _peer) = fixture.cpu_worker("A");
    let server = &mut fixture.server;
    let mut held = server.active.remove("A").unwrap();
    held.stage = Stage::CleanupUnconfirmed;
    held.owned.request_stop().unwrap();
    revision_wait_unobserved(&mut held);
    server.recovery.close(ticket, "test", Instant::now());
    server.quarantine.push(held);
    server.doubt_end(ticket.request, ProblemCode::CleanupUnconfirmed, "doubt");
    choose(server, &next);
    server.poll_owned_recovery().unwrap();
    assert!(server.output_waits("A"));
    let chosen = server.rejections.owed("A").unwrap();

    fill_scope(&fixture, ticket, false);
    let server = &mut fixture.server;
    seam::hand_in_output_candidate(started);
    server
        .poll_owned_recovery_at(Instant::now() + Duration::from_secs(60))
        .unwrap();
    assert!(!server.recovery.has_generation(ticket.request));
    assert_eq!(server.rejections.owed("A"), Some(chosen));
    assert!(!server.output_requires_recovery("A"));
}

/// Nobody is left to answer for an output whose wallpaper was removed: the
/// record of its process goes by itself once the root ended.
#[cfg(target_os = "linux")]
#[test]
fn an_unprovable_end_without_an_assignment_asks_nobody() {
    let mut fixture = Fixture::new();
    let assignment = fixture.assignment("A");
    fixture.install(vec![assignment]);
    fixture.server.enabled.insert("A".into());
    let (mut worker, _peer) = fixture.failing_worker("A");
    let server = &mut fixture.server;
    let ended = server.state.reserve_group_root().unwrap();
    worker.ticket = ended;
    server.recovery.test_hold_unfenced_generation("A", ended);
    server.active.insert("A".into(), worker);
    run_accepted(
        server,
        Request::RemoveAssignment {
            outputs: wlr_control::protocol::OutputSet::one("A").unwrap(),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while server.active.contains_key("A") {
        assert!(Instant::now() < deadline);
        server.poll().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    server
        .poll_owned_recovery_at(Instant::now() + 2 * FORCE_DELAY)
        .unwrap();
    assert!(!server.recovery.has_generation(ended.request));
    assert!(server.quarantine.is_empty());
    assert!(server.recovery.shutdown_unclean(), "no clean certificate");
}
