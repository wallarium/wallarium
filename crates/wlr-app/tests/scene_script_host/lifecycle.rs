//! CPU-only App glue controls. Tests using a real worker require an explicit executable.
//! The commit closure substitutes only GPU Params; no compositor/GPU/audio opens.

use super::*;
use std::{os::unix::fs::MetadataExt, sync::atomic::Ordering};
use wlr_content::{PropertyIdentity, PropertyModule, Vec3Target};

const SOURCE: &str =
    "let calls=0; export function update(value) { calls++; return {x:calls,y:0,z:0}; }";
fn scene() -> Scene {
    Scene {
        draw_order: None,
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        bloom: None,
        parallax: None,
        shake: None,
        images: Vec::new(),
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: vec![
            PropertyModule::tint_color(
                PropertyIdentity {
                    object_index: 0,
                    effect_index: 0,
                    pass_index: 0,
                },
                Vec3Target::TintColor {
                    image: 0,
                    effect: 0,
                },
                SOURCE.into(),
                [0.; 3],
            )
            .unwrap(),
        ],
    }
}
fn factory() -> Factory {
    let path =
        std::env::var_os("WLR_APP_SCRIPT_WORKER").expect("ENV must supply exact CPU worker ELF");
    Factory::new(Some(Path::new(&path)), 30, Some(0)).unwrap()
}

/// A stopped session with missing retirement proof reaches its deadline,
/// reports to the manager, and retains its resources (не запускался).
#[test]
fn unconfirmed_retirement_ends_the_wait_reported_and_retained() {
    let mut session = measurement_binding_tests::observed_session();
    let module = scene().property_modules.pop().expect("test script module");
    let (scripts, dropped) = SceneScripts::without_supervisor_for_test(module, session.generation)
        .expect("test script owner");
    let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let generation = session.generation;
    control
        .register_script_stop(
            generation,
            scripts.signal_stop_fd().expect("script Stop fd"),
        )
        .expect("register script Stop");
    let stop_fd = scripts.signal_stop_fd().expect("duplicate script Stop fd");
    session.scripts = Some(scripts);
    session.control = Some(control.clone());
    session.registered_control = true;
    session.stop.stop();

    let wait = Duration::from_millis(200);
    let (done, outcome) = mpsc::channel();
    let retirement = thread::spawn(move || {
        let began = Instant::now();
        let result = session.stop_and_retire_with_wait(wait);
        let elapsed = began.elapsed();
        let repeated = session.stop_and_retire_with_wait(wait);
        drop(session);
        let _ = done.send((result, elapsed, repeated));
    });
    let (result, elapsed, repeated) = outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("unconfirmed retirement returns within the bound");
    retirement.join().expect("join retirement caller");

    let error = result.expect_err("retirement proof is missing").to_string();
    assert!(error.contains("cleanup unconfirmed"), "{error}");
    assert!(error.contains("owner retained"), "{error}");
    assert!(error.contains("script thread owner missing"), "{error}");
    assert!(elapsed >= wait, "an already set Stop must allow the wait");
    assert!(
        repeated.is_err(),
        "a repeated stop cannot confirm retirement"
    );

    let event = events
        .try_recv()
        .expect("the manager is told by the deadline");
    assert_eq!(event["event"], "cleanup-unconfirmed");
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert!(
        control.register_script_stop(generation, stop_fd).is_err(),
        "control keeps the Stop registration for the unconfirmed owner"
    );
    assert!(
        !dropped.load(Ordering::Acquire),
        "script resources outlive the session after unconfirmed retirement"
    );
}

#[test]
fn conflicting_restore_preserves_the_unique_return_slot() {
    let mut scene = scene();
    let mut factory = Factory::new(None, 30, None).unwrap();
    let (_sender, receiver) = mpsc::sync_channel(1);
    factory.returned = Some(receiver);
    let error = factory.restore(&mut scene).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("conflicts with an existing recipe")
    );
    assert!(factory.returned.is_some());
    assert_eq!(scene.property_modules[0].source, SOURCE);
    scene.property_modules.clear();
    assert!(factory.restore(&mut scene).is_err());
    assert!(factory.returned.is_some(), "an empty return stays pending");
}
fn ready(session: &mut Session) -> [f32; 3] {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut rgb = [0.; 3];
    let mut committed_before_ack = false;
    while !session.ready() {
        let mut committed = false;
        session
            .update_with(false, |_, value| {
                rgb = value;
                committed = true;
                Ok(())
            })
            .unwrap();
        if committed {
            assert!(
                !session.ready(),
                "host commit alone must not open publication before VM ACK"
            );
            committed_before_ack = true;
        }
        assert!(Instant::now() < deadline, "App initial commit/ACK deadline");
        thread::sleep(Duration::from_millis(1));
    }
    assert!(committed_before_ack);
    rgb
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn actual_cpu_initial_ready_publishes_only_accepted_owned_generation() {
    use std::io::BufRead;
    use std::os::unix::net::UnixStream;

    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let (control, wire) = crate::manager::WorkerControl::connect(
        stream,
        crate::manager::Ticket {
            request: 41,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let mut reader = std::io::BufReader::new(peer);
    let receive = |reader: &mut std::io::BufReader<UnixStream>| {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    let no_event = |reader: &std::io::BufReader<UnixStream>| {
        let mut byte = [0];
        assert_eq!(
            rustix::net::recv(
                reader.get_ref(),
                &mut byte,
                rustix::net::RecvFlags::DONTWAIT | rustix::net::RecvFlags::PEEK,
            )
            .unwrap_err(),
            rustix::io::Errno::AGAIN
        );
    };
    control.shared_profile_prepared().unwrap();
    assert_eq!(receive(&mut reader)["event"], "shared-profile-prepared");
    let mut scene = scene();
    let mut factory = factory();
    let mut session = factory
        .launch(
            &mut scene,
            Some(&control),
            &wlr_platform::StopToken::default(),
        )
        .unwrap()
        .unwrap();
    assert!(!session.ready());
    no_event(&reader); // Real child/Stop registration is not ready.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut committed = false;
    while !session.ready() {
        let mut this_commit = false;
        session
            .update_with(false, |_, _| {
                no_event(&reader); // Even the renderer commit precedes VM acceptance.
                this_commit = true;
                Ok(())
            })
            .unwrap();
        if this_commit {
            committed = true;
            assert!(!session.ready());
        }
        assert!(
            Instant::now() < deadline,
            "actual initial Accepted deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(committed);
    let event = receive(&mut reader);
    assert_eq!(event["event"], "script-lifecycle");
    assert_eq!(event["phase"], "ready");
    assert_eq!(event["request"], 41);
    assert_eq!(event["sequence"], 1);
    assert_eq!(event["generation"], session.generation);
    assert!(session.generation > 0);
    assert!(
        control
            .script_lifecycle("ready", session.generation + 1, 0)
            .is_err()
    );
    session.update_with(false, |_, _| Ok(())).unwrap();
    no_event(&reader); // Later healthy ticks do not republish initial readiness.
    session.stop_and_retire().unwrap();
    assert!(
        control
            .script_lifecycle("ready", session.generation, 0)
            .is_err()
    );
    no_event(&reader); // A cleared/reaped owner cannot publish readiness.
    control.finish(&Ok(())).unwrap();
    assert_eq!(receive(&mut reader)["event"], "retired");
    wire.join().unwrap().unwrap();
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn actual_cpu_ack_opens_gate_and_reaped_recipe_returns_for_fresh_reconnect() {
    let mut scene = scene();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let inode = std::fs::metadata(factory.executable.as_ref().unwrap().path())
        .unwrap()
        .ino();
    let mut first = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    assert!(!first.ready());
    assert!(scene.property_modules.is_empty());
    assert!(
        factory.restore(&mut scene).is_err(),
        "no replacement before old owned return"
    );
    assert_eq!(ready(&mut first), [1., 0., 0.]);
    first.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
    assert_eq!(scene.property_modules[0].source, SOURCE);
    assert_eq!(
        std::fs::metadata(factory.executable.as_ref().unwrap().path())
            .unwrap()
            .ino(),
        inode
    );
    let mut second = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    assert_eq!(second.generation, 2);
    assert_eq!(
        ready(&mut second),
        [1., 0., 0.],
        "new heap must reset closure state"
    );
    second.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
}

/// не запускался: решение «без сборок» 2026-11-23
#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn lost_recipe_return_keeps_confirmed_retirement_failed() {
    let mut scene = scene();
    let mut factory = factory();
    let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let mut session = factory
        .launch(
            &mut scene,
            Some(&control),
            &wlr_platform::StopToken::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(ready(&mut session), [1., 0., 0.]);
    assert_eq!(events.try_recv().unwrap()["phase"], "ready");
    drop(factory.returned.take().expect("factory recipe receiver"));

    let error = session
        .stop_and_retire()
        .expect_err("a reaped recipe without a receiver must fail retirement")
        .to_string();
    assert!(
        error.contains("reaped script recipe could not return to its factory"),
        "{error}"
    );
    assert!(session.scripts.is_none(), "the script owner was reaped");
    assert!(!session.retirement_unconfirmed);
    assert_eq!(
        session
            .poll_retirement()
            .expect_err("recipe loss persists")
            .to_string(),
        error
    );
    assert!(session.stop_and_retire().is_err());
    for event in events.try_iter() {
        assert_ne!(event["event"], "retired", "{event}");
    }
}

/// не запускался: решение «без сборок» 2026-11-23
#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn failed_retired_diagnostic_still_attempts_recipe_return() {
    for drop_recipe_receiver in [false, true] {
        let mut scene = scene();
        let mut factory = factory();
        let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
            request: 1,
            connection: 1,
        });
        let mut session = factory
            .launch(
                &mut scene,
                Some(&control),
                &wlr_platform::StopToken::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(ready(&mut session), [1., 0., 0.]);
        session.presented();
        session.transport_fault(WorkerError::Timeout).unwrap();
        assert!(
            session.retry_at.is_some(),
            "retirement has a diagnostic to send"
        );
        drop(events);
        if drop_recipe_receiver {
            drop(factory.returned.take().expect("factory recipe receiver"));
        }

        let error = session
            .stop_and_retire()
            .expect_err("failed retirement diagnostic must survive recipe return")
            .to_string();
        assert!(
            error.starts_with("sending retired scene script diagnostic"),
            "{error}"
        );
        assert!(session.scripts.is_none(), "the script owner was reaped");
        assert!(!session.retirement_unconfirmed);
        if drop_recipe_receiver {
            assert!(
                error.contains("reaped script recipe could not return to its factory"),
                "{error}"
            );
        } else {
            factory.restore(&mut scene).unwrap();
            assert_eq!(scene.property_modules[0].source, SOURCE);
        }
    }
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn published_cpu_setter_failure_retains_rgb_and_explicitly_retires() {
    let mut scene = scene();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let mut session = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    let rgb = ready(&mut session);
    assert_eq!(rgb, [1., 0., 0.]);
    session.presented(); // Controlled host publication; this is not a native frame proof.
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.fault.is_none() {
        session
            .update_with(true, |_, _| bail!("controlled checked-setter refusal"))
            .unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert!(
        session.ready(),
        "active source keeps its committed image admission"
    );
    assert_eq!(rgb, [1., 0., 0.]);
    session.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
    assert_eq!(scene.property_modules.len(), 1);
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn prestopped_standalone_token_retires_without_event_or_render_polling() {
    let mut scene = scene();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let inode = std::fs::metadata(factory.executable.as_ref().unwrap().path())
        .unwrap()
        .ino();
    let stop = wlr_platform::StopToken::default();
    stop.stop(); // Historical Stop, before this generation installs its endpoints.
    let mut session = factory.launch(&mut scene, None, &stop).unwrap().unwrap();
    assert!(!session.ready());
    let deadline = Instant::now() + Duration::from_secs(3);
    // Do not request Stop again, poll script events, call update, or render. The
    // launch-time historical-token check must wake/stop the independent owner.
    // Depending on scheduling the adapter proves NoChild or actual reap, and in
    // either case its retirement API also proves supervisor exit and join.
    while !session.poll_retirement().unwrap() {
        assert!(
            Instant::now() < deadline,
            "historical Stop retirement deadline"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert!(session.scripts.is_none());
    assert!(session.signals.is_none());
    assert!(
        !session.ready(),
        "historical Stop must not publish initial pixels"
    );
    factory.restore(&mut scene).unwrap();
    assert_eq!(scene.property_modules[0].source, SOURCE);
    assert_eq!(
        std::fs::metadata(factory.executable.as_ref().unwrap().path())
            .unwrap()
            .ino(),
        inode,
        "retirement must return the original ELF pin"
    );
}

fn retired_recipe(session: &mut Session) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !session.poll_retirement().unwrap() {
        assert!(
            Instant::now() < deadline,
            "old child reap and supervisor join"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn published_transport_recovery_keeps_rgb_waits_one_second_and_advances_generation() {
    published_recovery(WorkerError::Timeout);
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn published_budget_recovery_keeps_rgb_waits_one_second_and_advances_generation() {
    published_recovery(WorkerError::Script(wlr_script::ScriptError::BudgetExceeded));
}

fn published_recovery(error: WorkerError) {
    let mut scene = scene();
    scene.property_modules[0].source =
        "let calls=0; export function update(v){calls++; return {x:v.x+1,y:calls,z:0};}".into();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let inode = std::fs::metadata(factory.executable.as_ref().unwrap().path())
        .unwrap()
        .ino();
    let mut session = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    assert_eq!(ready(&mut session), [1., 1., 0.]);
    session.presented();
    session.transport_fault(error).unwrap();
    let fault_at = session.retry_at.unwrap() - RETRY_INTERVAL;
    assert!(session.ready());
    assert_eq!(session.last_rgb, [1., 1., 0.]);
    // Paused updates still perform exact old-owner cleanup.
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.scripts.is_some() {
        session
            .update_at(false, fault_at, |_, _| panic!("no commit while faulted"))
            .unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    let recipe = session.recipe.as_ref().unwrap();
    assert_eq!(
        std::fs::metadata(recipe.executable.path()).unwrap().ino(),
        inode
    );
    assert!(recipe.module.source.contains("let calls=0"));
    assert!(
        factory.restore(&mut scene).is_err(),
        "recipe remains uniquely session-owned during backoff"
    );
    for (active, now) in [
        (true, fault_at + Duration::from_millis(999)),
        (false, fault_at + Duration::from_secs(2)),
    ] {
        session
            .update_at(active, now, |_, _| panic!("no early/paused commit"))
            .unwrap();
        assert_eq!(session.generation, 1);
        assert!(session.scripts.is_none());
        assert_eq!(session.retry_at, Some(fault_at + RETRY_INTERVAL));
    }
    let mut rgb = session.last_rgb;
    session
        .update_at(true, fault_at + RETRY_INTERVAL, |_, v| {
            rgb = v;
            Ok(())
        })
        .unwrap();
    assert_eq!(session.generation, 2);
    assert!(session.ready(), "last-good publication gate must stay open");
    assert!(session.recovering, "spawn alone is not recovery");
    assert!(session.recipe.is_none());
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.recovering {
        session
            .update_with(false, |_, v| {
                rgb = v;
                Ok(())
            })
            .unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        rgb,
        [2., 1., 0.],
        "new heap resets calls and receives last committed RGB"
    );
    assert_eq!((session.revision, session.sequence), (1, 2));
    let second_fault = Instant::now();
    session
        .fail(WorkerError::Pipe.to_string(), true, second_fault)
        .unwrap();
    retired_recipe(&mut session);
    session
        .update_at(true, second_fault + Duration::from_millis(999), |_, _| {
            panic!("retry burst")
        })
        .unwrap();
    assert_eq!(session.generation, 2);
    session.request_stop();
    session
        .update_at(true, second_fault + Duration::from_secs(2), |_, _| {
            panic!("Stop must prevent respawn")
        })
        .unwrap();
    session.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
    assert_eq!(
        scene.property_modules[0].initial_vec3, [0.; 3],
        "reconstruction retains authored defaults"
    );
    let mut next = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    assert_eq!(
        next.generation, 3,
        "factory high-water must include internal retries"
    );
    assert_eq!(ready(&mut next), [1., 1., 0.]);
    next.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn terminal_script_protocol_and_initial_faults_do_not_retry() {
    for error in [
        WorkerError::Script(wlr_script::ScriptError::MemoryLimit),
        WorkerError::Protocol,
    ] {
        let mut scene = scene();
        let mut factory = factory();
        factory.restore(&mut scene).unwrap();
        let mut session = factory
            .launch(&mut scene, None, &wlr_platform::StopToken::default())
            .unwrap()
            .unwrap();
        let rgb = ready(&mut session);
        session.presented();
        session.transport_fault(error).unwrap();
        assert!(session.retry_at.is_none());
        retired_recipe(&mut session);
        session
            .update_at(true, Instant::now() + Duration::from_secs(2), |_, _| {
                panic!("terminal fault must not retry")
            })
            .unwrap();
        assert_eq!(session.generation, 1);
        assert_eq!(session.last_rgb, rgb);
        assert!(session.ready());
        session.stop_and_retire().unwrap();
        factory.restore(&mut scene).unwrap();
    }
    let mut scene = scene();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let mut session = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    assert!(session.transport_fault(WorkerError::Timeout).is_err());
    assert!(session.retry_at.is_none());
    assert!(!session.ready());
    session.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER ELF, CPU only, bounded outer runner"]
fn common_stop_during_backoff_never_spawns_another_generation() {
    let mut scene = scene();
    let mut factory = factory();
    factory.restore(&mut scene).unwrap();
    let stop = wlr_platform::StopToken::default();
    let mut session = factory.launch(&mut scene, None, &stop).unwrap().unwrap();
    ready(&mut session);
    session.presented();
    session.transport_fault(WorkerError::Exited).unwrap();
    retired_recipe(&mut session);
    stop.stop();
    session
        .update_at(true, Instant::now() + Duration::from_secs(2), |_, _| {
            panic!("common Stop must prevent respawn")
        })
        .unwrap();
    assert_eq!(session.generation, 1);
    assert!(session.scripts.is_none());
    assert!(session.recipe.is_none());
    session.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
}

#[test]
#[ignore = "requires ENV-bound WLR_APP_SCRIPT_WORKER and fresh WLR_SCRIPT_SPAWN_FAILURE_OUT, CPU only"]
fn actual_command_spawn_failure_preserves_owned_recipe_and_retries_at_next_interval() {
    use std::os::unix::fs::PermissionsExt;
    let out = std::path::PathBuf::from(
        std::env::var_os("WLR_SCRIPT_SPAWN_FAILURE_OUT").expect("fresh absolute output directory"),
    );
    assert!(out.is_absolute());
    std::fs::create_dir(&out).unwrap();
    let path = out.join("worker.elf");
    std::fs::copy(std::env::var_os("WLR_APP_SCRIPT_WORKER").unwrap(), &path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut factory = Factory::new(Some(&path), 30, Some(0)).unwrap();
    let mut scene = scene();
    factory.restore(&mut scene).unwrap();
    let inode = std::fs::metadata(&path).unwrap().ino();
    let mut session = factory
        .launch(&mut scene, None, &wlr_platform::StopToken::default())
        .unwrap()
        .unwrap();
    let rgb = ready(&mut session);
    session.presented();
    session.transport_fault(WorkerError::Timeout).unwrap();
    retired_recipe(&mut session);
    // Only this fresh first-party fixture inode changes. The production pin,
    // source and executable validation are untouched; exec now returns EACCES.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    let first_retry = session.retry_at.unwrap();
    session
        .update_at(true, first_retry, |_, _| {
            panic!("failed exec cannot commit")
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.fault.is_none() {
        session
            .update_with(false, |_, _| panic!("failed exec cannot commit"))
            .unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(session.fault.as_deref(), Some("script worker Spawn"));
    assert_eq!(session.generation, 2);
    assert!(session.ready());
    assert_eq!(session.last_rgb, rgb);
    let next_retry = session.retry_at.expect("typed Spawn must remain retryable");
    retired_recipe(&mut session);
    assert_eq!(
        std::fs::metadata(session.recipe.as_ref().unwrap().executable.path())
            .unwrap()
            .ino(),
        inode
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
    session
        .update_at(true, next_retry - Duration::from_millis(1), |_, _| {
            panic!("no retry burst")
        })
        .unwrap();
    assert_eq!(session.generation, 2);
    session.update_at(true, next_retry, |_, _| Ok(())).unwrap();
    assert_eq!(session.generation, 3);
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.recovering {
        session.update_with(false, |_, _| Ok(())).unwrap();
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(1));
    }
    session.stop_and_retire().unwrap();
    factory.restore(&mut scene).unwrap();
    drop(factory);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(out).unwrap();
}
