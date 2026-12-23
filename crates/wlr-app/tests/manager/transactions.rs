use crate::config::{Assignment, Config};
use crate::manager::{Manager, PREPARE_LIMIT, Phase, RenderReceipt, Ticket, WorkerControl};
use std::time::{Duration, Instant};

fn assignment(output: &str, project: &str) -> Assignment {
    Config::parse(
        &serde_json::to_vec(&serde_json::json!({"version":11,"assignments":[{
            "output":output,"project":format!("/wallpaper-manager-fixture/{project}")
        }]}))
        .unwrap(),
    )
    .unwrap()
    .assignments
    .remove(0)
}
fn receipt(ticket: Ticket) -> RenderReceipt {
    RenderReceipt {
        ticket,
        width: 8,
        height: 4,
        rgba_bytes: 128,
    }
}

/// Opens the ticket of `assignment`, whose process then reports its output,
/// as an independent launch does.
fn begin_connected(manager: &mut Manager, assignment: Assignment, now: Instant) -> Ticket {
    let output = assignment.output.clone();
    let begun = manager.begin(assignment, now).unwrap();
    manager
        .observed_connection(&output, begun.request, 1, Some(now + PREPARE_LIMIT))
        .unwrap()
}

#[test]
fn commit_requires_source_render_activation_retirement_and_durable_config() {
    let now = Instant::now();
    let old = assignment("eDP-1", "old");
    let second = assignment("HDMI-A-1", "second");
    let mut manager = Manager::restore(Config {
        assignments: vec![old.clone(), second.clone()],
    });
    let candidate = assignment("eDP-1", "new");
    let ticket = begin_connected(&mut manager, candidate.clone(), now);
    assert!(manager.next_config("eDP-1", ticket).is_err());
    assert!(manager.activated("eDP-1", ticket, now).is_err());
    assert!(manager.ready("eDP-1", receipt(ticket), now).unwrap());
    manager.activated("eDP-1", ticket, now).unwrap();
    assert!(
        manager.next_config("eDP-1", ticket).is_err(),
        "no retirement ACK"
    );
    manager.retired_old("eDP-1", ticket).unwrap();
    let next = manager.next_config("eDP-1", ticket).unwrap();
    assert!(next.assignments.contains(&candidate));
    assert_eq!(manager.outputs["eDP-1"].confirmed.as_ref(), Some(&old));
    // The production store must return Durable before this acknowledgement.
    manager.committed("eDP-1", ticket).unwrap();
    assert_eq!(
        manager.outputs["eDP-1"].confirmed.as_ref(),
        Some(&candidate)
    );
    assert_eq!(
        manager.outputs["HDMI-A-1"].confirmed.as_ref(),
        Some(&second)
    );
}

#[test]
fn alive_without_render_result_times_out_and_never_replaces_confirmed() {
    let now = Instant::now();
    let old = assignment("eDP-1", "old");
    let mut manager = Manager::restore(Config {
        assignments: vec![old.clone()],
    });
    let ticket = begin_connected(&mut manager, assignment("eDP-1", "new"), now);
    assert!(
        manager
            .ready("eDP-1", receipt(ticket), now + Duration::from_secs(30))
            .is_err()
    );
    assert!(manager.activated("eDP-1", ticket, now).is_err());
    assert_eq!(manager.outputs["eDP-1"].confirmed.as_ref(), Some(&old));
    let cancelled = manager.cancel("eDP-1").unwrap();
    assert_eq!(cancelled.ticket, ticket);
    assert!(!manager.ready("eDP-1", receipt(ticket), now).unwrap());
}

#[test]
fn web_candidate_has_time_for_both_cef_startup_attempts() {
    let now = Instant::now();
    let mut manager = Manager::default();
    let output = "eDP-1";
    let ticket = manager.begin(assignment(output, "web"), now).unwrap();
    let limit = crate::manager::worker_prepare_limit(Some(wlr_content::ProjectKind::Web));
    let ticket = manager
        .observed_connection(output, ticket.request, 1, Some(now + limit))
        .unwrap();

    let after_cpu_fallback = now + Duration::from_secs(62);
    assert!(
        manager
            .ready(output, receipt(ticket), after_cpu_fallback)
            .unwrap()
    );
    manager
        .activated(output, ticket, after_cpu_fallback)
        .unwrap();
}

#[test]
fn output_reconnect_invalidates_readiness_and_waiting_is_not_success() {
    let now = Instant::now();
    let limit = Some(now + PREPARE_LIMIT);
    let mut manager = Manager::default();
    let output = "HDMI-A-1";
    let request = manager
        .begin(assignment(output, "new"), now)
        .unwrap()
        .request;
    let first = manager
        .observed_connection(output, request, 0, None)
        .unwrap();
    assert_eq!(
        manager.outputs[output].pending.as_ref().unwrap().phase,
        Phase::WaitingForOutput
    );
    assert!(!manager.ready(output, receipt(first), now).unwrap());
    let second = manager
        .observed_connection(output, request, 1, limit)
        .unwrap();
    assert_ne!(first, second);
    assert!(!manager.ready(output, receipt(first), now).unwrap());
    assert!(manager.ready(output, receipt(second), now).unwrap());
    let third = manager
        .observed_connection(output, request, 2, None)
        .unwrap();
    assert!(manager.activated(output, second, now).is_err());
    assert!(manager.activated(output, third, now).is_err());
    assert!(!manager.outputs[output].running);
    manager.cancel(output);
    manager.stopped(output).unwrap();
}

#[test]
fn pending_candidate_prepares_without_changing_the_running_slot() {
    let now = Instant::now();
    let output = "eDP-1";
    // The running slot holds a prepared ticket; the candidate opens next to it.
    let opened = || {
        let mut manager = Manager::default();
        let running = begin_connected(&mut manager, assignment(output, "running"), now);
        assert!(manager.ready(output, receipt(running), now).unwrap());
        let next = assignment(output, "next");
        let candidate = manager.begin_candidate(next, now).unwrap();
        (manager, running, candidate)
    };
    let (mut manager, running, candidate) = opened();
    let phase = |manager: &Manager, ticket| manager.outputs[output].slot(ticket).unwrap().phase;
    let ready = phase(&manager, running);
    assert!(matches!(
        phase(&manager, candidate),
        Phase::Preparing { .. }
    ));
    let third = assignment(output, "third");
    assert!(manager.begin_candidate(third, now).is_err());
    let in_time = now + PREPARE_LIMIT - Duration::from_millis(1);
    assert!(manager.ready(output, receipt(candidate), in_time).unwrap());
    assert!(matches!(phase(&manager, candidate), Phase::Ready { .. }));
    assert_eq!(phase(&manager, running), ready);
    let slots = &manager.outputs[output];
    assert_eq!(slots.pending.as_ref().unwrap().ticket, running);
    assert_eq!(slots.candidate.as_ref().unwrap().ticket, candidate);

    let (mut late, _, candidate) = opened();
    let expired = now + PREPARE_LIMIT;
    assert!(late.ready(output, receipt(candidate), expired).is_err());
}

#[test]
fn pending_candidate_waits_without_a_deadline() {
    let now = Instant::now();
    let output = "eDP-1";
    let mut manager = Manager::default();
    let next = assignment(output, "next");
    let candidate = manager.begin_candidate(next, now).unwrap();
    let slot = |manager: &Manager| manager.outputs[output].slot(candidate).unwrap().phase;
    let late = now + PREPARE_LIMIT * 2;
    assert!(
        manager.outputs[output]
            .slot(candidate)
            .unwrap()
            .awaits_output()
    );
    assert!(!manager.ready(output, receipt(candidate), late).unwrap());

    manager.group_member_bound(output, candidate, late).unwrap();
    let deadline = late + PREPARE_LIMIT;
    assert_eq!(slot(&manager), Phase::Preparing { deadline });
    assert!(manager.ready(output, receipt(candidate), late).unwrap());
}

/// The commit needs the retirement acknowledged for this very binding.
#[test]
fn a_binding_after_the_old_process_left_starts_the_ticket_over() {
    let now = Instant::now();
    let output = "eDP-1";
    let mut manager = Manager::default();
    let ticket = begin_connected(&mut manager, assignment(output, "new"), now);
    let show = |manager: &mut Manager| {
        assert!(manager.ready(output, receipt(ticket), now).unwrap());
        manager.activated(output, ticket, now).unwrap();
        assert!(manager.next_config(output, ticket).is_err());
    };
    show(&mut manager);
    manager.retired_old(output, ticket).unwrap();
    manager.retired_old(output, ticket).unwrap();
    assert!(manager.next_config(output, ticket).is_ok());
    manager.group_member_bound(output, ticket, now).unwrap();
    assert!(manager.next_config(output, ticket).is_err());
    show(&mut manager);
    manager.retired_old(output, ticket).unwrap();
    manager.committed(output, ticket).unwrap();
}

#[test]
fn cancelled_or_superseded_request_cannot_activate_late() {
    let now = Instant::now();
    let mut manager = Manager::default();
    let old = begin_connected(&mut manager, assignment("eDP-1", "first"), now);
    assert!(manager.begin(assignment("eDP-1", "second"), now).is_err());
    manager.cancel("eDP-1").unwrap(); // caller retires this exact candidate first
    let new = begin_connected(&mut manager, assignment("eDP-1", "second"), now);
    assert!(!manager.ready("eDP-1", receipt(old), now).unwrap());
    assert!(manager.activated("eDP-1", old, now).is_err());
    assert!(manager.ready("eDP-1", receipt(new), now).unwrap());
}

#[test]
fn cleanup_refusal_blocks_commit_and_preserves_recovery_parameters() {
    let now = Instant::now();
    let old = assignment("eDP-1", "old");
    let mut manager = Manager::restore(Config {
        assignments: vec![old.clone()],
    });
    let ticket = begin_connected(&mut manager, assignment("eDP-1", "new"), now);
    assert!(manager.ready("eDP-1", receipt(ticket), now).unwrap());
    manager.activated("eDP-1", ticket, now).unwrap();
    let rejected = manager
        .cleanup_refused(
            "eDP-1",
            wlr_control::protocol::ProblemCode::AudioFailed,
            "audio cleanup refused",
        )
        .unwrap()
        .unwrap();
    assert_eq!(rejected.ticket, ticket);
    assert!(manager.next_config("eDP-1", ticket).is_err());
    assert_eq!(manager.outputs["eDP-1"].confirmed.as_ref(), Some(&old));
    assert!(manager.begin(assignment("eDP-1", "third"), now).is_err());
    assert!(!manager.ready("eDP-1", receipt(ticket), now).unwrap());
}

#[test]
fn invalid_renderer_receipt_never_becomes_ready() {
    let now = Instant::now();
    let mut manager = Manager::default();
    let ticket = begin_connected(&mut manager, assignment("eDP-1", "candidate"), now);
    for (width, height, rgba_bytes) in [(0, 1, 0), (8, 4, 127), (16_384, 16_384, 1 << 30)] {
        assert!(
            manager
                .ready(
                    "eDP-1",
                    RenderReceipt {
                        ticket,
                        width,
                        height,
                        rgba_bytes
                    },
                    now
                )
                .is_err()
        );
    }
    assert!(matches!(
        manager.outputs["eDP-1"].pending.as_ref().unwrap().phase,
        Phase::Preparing { .. }
    ));
}

struct ControlFixture {
    control: crate::manager::WorkerControl,
    peer: std::os::unix::net::UnixStream,
    thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

#[test]
fn cpu_content_work_is_dirty_before_spawn_and_unknown_cleanup_is_not_terminal() {
    let (control, events) = crate::manager::WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control
        .content_preparing(crate::manager::ContentPreparation::Scene)
        .unwrap();
    let event = events.try_recv().unwrap();
    assert_eq!(event["event"], "preparing-content");
    assert_eq!(event["preparation"], "scene");
    assert!(
        !control
            .0
            .cleanup_clean
            .load(std::sync::atomic::Ordering::Acquire)
    );
    control.cleanup_unconfirmed(&"\0".repeat(2000)).unwrap();
    let pending = events.try_recv().unwrap();
    assert_eq!(pending["event"], "cleanup-unconfirmed");
    assert!(serde_json::to_vec(&pending).unwrap().len() < 4096);
    assert!(
        !control
            .0
            .finished
            .load(std::sync::atomic::Ordering::Acquire)
    );
    control.content_retired();
    control
        .finish(&Err(anyhow::anyhow!("original content failure")))
        .unwrap();
    let final_event = events.try_recv().unwrap();
    assert_eq!(final_event["event"], "retired");
    assert_eq!(final_event["clean"], true);
    assert_eq!(final_event["ok"], false);
}

#[test]
fn retired_receipt_maps_the_typed_wayland_compositor_loss() {
    let (control, events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 0,
    });
    let error = wlr_platform::PlatformError::Cleanup {
        primary: Box::new(wlr_platform::PlatformError::WaylandCompositorLost {
            stage: "dispatch",
            message: "socket closed".into(),
        }),
        cleanup: "presenter failed to stop".into(),
    };
    control.finish(&Err(error.into())).unwrap();
    let receipt = events.try_recv().unwrap();
    assert_eq!(receipt["event"], "retired");
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["cause"], "compositor-lost");

    let (other, events) = WorkerControl::for_test(Ticket {
        request: 8,
        connection: 0,
    });
    other
        .finish(&Err(anyhow::anyhow!("Wayland connection lost")))
        .unwrap();
    assert!(events.try_recv().unwrap().get("cause").is_none());
}

#[test]
fn retired_receipt_keeps_memory_exhaustion_through_a_later_error() {
    let ticket = Ticket {
        request: 7,
        connection: 0,
    };
    let (control, events) = WorkerControl::for_test(ticket);
    control.resource_exhausted(crate::manager::ResourceLimit::Memory);
    let result = Err(anyhow::anyhow!("browser cleanup failed"));
    control.finish(&result).unwrap();
    let receipt = events.try_recv().unwrap();
    assert_eq!(receipt["event"], "retired");
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["error"], "browser cleanup failed");
    assert_eq!(receipt["exhausted"], "memory");

    let (other, events) = WorkerControl::for_test(ticket);
    other.finish(&result).unwrap();
    assert!(events.try_recv().unwrap().get("exhausted").is_none());
}

#[test]
fn unfinished_cpu_content_scope_cannot_emit_clean_even_without_a_gpu() {
    let (control, events) = crate::manager::WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control
        .content_preparing(crate::manager::ContentPreparation::Scene)
        .unwrap();
    events.try_recv().unwrap();
    control
        .finish(&Err(anyhow::anyhow!("unreconciled CPU owner")))
        .unwrap();
    assert_eq!(events.try_recv().unwrap()["clean"], false);
}
impl ControlFixture {
    fn new() -> Self {
        let (peer, owned) = std::os::unix::net::UnixStream::pair().unwrap();
        let (control, thread) = crate::manager::WorkerControl::connect(
            owned,
            Ticket {
                request: 7,
                connection: 0,
            },
            wlr_platform::StopToken::default(),
        )
        .unwrap();
        Self {
            control,
            peer,
            thread: Some(thread),
        }
    }
}
impl Drop for ControlFixture {
    fn drop(&mut self) {
        self.control.stop_token().stop();
        let _ = self.control.finish(&Ok(()));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn worker_generation_rejects_stale_activation_and_old_inflight_submission() {
    // CPU state/control only: the fabricated size is not a GPU-readiness proof.
    let fixture = ControlFixture::new();
    let control = &fixture.control;
    assert_eq!(control.geometry_changed(None).unwrap(), 1);
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command":"activate","sequence":1}))
        .unwrap();
    let before_resize = control.submission_identity();
    control.geometry_changed(None).unwrap();
    assert!(!control.presentation_allowed());
    assert!(
        control
            .command(&serde_json::json!({"command":"activate","sequence":1}))
            .is_err()
    );
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command":"activate","sequence":2}))
        .unwrap();
    control.first_present_submitted(before_resize).unwrap();
    assert!(
        !control
            .0
            .transaction()
            .presented
            .load(std::sync::atomic::Ordering::Acquire)
    );
    assert!(
        !control
            .audio_permission()
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

#[test]
fn pre_retirement_frame_cannot_be_relabelled_as_post_retirement_confirmation() {
    let fixture = ControlFixture::new();
    let control = &fixture.control;
    control.geometry_changed(None).unwrap();
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command":"activate","sequence":1}))
        .unwrap();
    let initial = control.submission_identity();
    assert!(control.first_present_submitted(initial).unwrap());
    assert!(
        control
            .command(&serde_json::json!({"command":"permit-audio","sequence":1}))
            .is_err()
    );
    control
        .command(&serde_json::json!({"command":"confirm-active","sequence":1,"confirmation":1}))
        .unwrap();
    assert!(control.presentation_allowed());
    assert!(
        !control.first_present_submitted(initial).unwrap(),
        "a stale confirmation cannot release the qualifying GPU upload pin",
    );
    assert!(
        control
            .command(&serde_json::json!({"command":"permit-audio","sequence":1}))
            .is_err()
    );
    assert!(
        control
            .first_present_submitted(control.submission_identity())
            .unwrap(),
    );
    control
        .command(&serde_json::json!({"command":"permit-audio","sequence":1}))
        .unwrap();
    assert!(
        control
            .audio_permission()
            .load(std::sync::atomic::Ordering::Acquire)
    );
    // Reconciliation retry is idempotent and does not demand another frame.
    control
        .command(&serde_json::json!({"command":"confirm-active","sequence":1,"confirmation":1}))
        .unwrap();
    assert!(
        control
            .0
            .transaction()
            .presented
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

#[test]
fn retirement_boundary_rejects_late_audio_permit_before_next_source_prepares() {
    let fixture = ControlFixture::new();
    let control = &fixture.control;
    control.geometry_changed(None).unwrap();
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command":"activate","sequence":1}))
        .unwrap();
    control
        .first_present_submitted(control.submission_identity())
        .unwrap();
    control
        .command(&serde_json::json!({"command":"confirm-active","sequence":1,"confirmation":1}))
        .unwrap();
    control
        .first_present_submitted(control.submission_identity())
        .unwrap();
    // Actual teardown would run here. Its start is already an admission barrier.
    control.native_retiring();
    assert!(
        control
            .command(&serde_json::json!({"command":"permit-audio","sequence":1}))
            .is_err()
    );
    assert!(
        !control
            .audio_permission()
            .load(std::sync::atomic::Ordering::Acquire)
    );
    control.native_retired(true).unwrap();
    control.geometry_changed(None).unwrap();
    control.prepared(8, 4, 128).unwrap();
    assert!(
        !control.presentation_allowed(),
        "late permit must not mark the next source committed"
    );
    assert!(
        !control
            .audio_permission()
            .load(std::sync::atomic::Ordering::Acquire)
    );
}

#[test]
fn worker_controller_disconnect_and_oversize_input_stop_only_owned_token() {
    use std::io::Write;
    for oversize in [false, true] {
        let mut fixture = ControlFixture::new();
        let unrelated = wlr_platform::StopToken::default();
        if oversize {
            fixture.peer.write_all(&vec![b'x'; 5000]).unwrap();
        } else {
            fixture.peer.shutdown(std::net::Shutdown::Both).unwrap();
        }
        let result = fixture.thread.take().unwrap().join().unwrap();
        assert_eq!(result.is_err(), oversize);
        assert!(fixture.control.stop_token().is_stopped());
        assert!(!unrelated.is_stopped());
        assert!(
            !fixture
                .control
                .audio_permission()
                .load(std::sync::atomic::Ordering::Acquire)
        );
    }
}

#[test]
fn bounded_error_cuts_bytes_on_a_utf8_boundary() {
    let message = format!("log{}", "é\"\\".repeat(2000));
    let bounded = super::bounded_error(&anyhow::anyhow!("{message}"));

    assert!((1020..=1024).contains(&bounded.len()), "{}", bounded.len());
    assert!(
        message.starts_with(bounded.strip_suffix('…').expect("the cut is marked")),
        "expected the original prefix"
    );
}

#[test]
fn bounded_error_accounts_for_worst_case_json_escaping() {
    let message = "\u{1}".repeat(1024);
    let bounded = super::bounded_error(&anyhow::anyhow!("{message}"));
    let encoded = serde_json::to_vec(&bounded).unwrap();

    assert!(
        message.starts_with(bounded.strip_suffix('…').expect("the cut is marked")),
        "expected the original prefix"
    );
    assert!(bounded.len() <= 1024, "error exceeds its UTF-8 byte budget");
    assert!((2030..=2048).contains(&encoded.len()), "{}", encoded.len());
}

#[test]
fn final_full_queue_error_does_not_leave_the_control_thread_waiting_forever() {
    let (_peer, owned) = std::os::unix::net::UnixStream::pair().unwrap();
    let (control, receiver) = crate::manager::WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    for _ in 0..16 {
        control.geometry_changed(None).unwrap();
    }
    assert!(control.geometry_changed(None).is_err());
    // No native resources exist; this tests final-notification failure/lifetime only.
    let notification = control.finish(&Err(anyhow::anyhow!("controlled failure")));
    assert!(
        notification.is_err(),
        "final notification must see the deliberately full queue"
    );
    let owner = control.clone();
    let (done, finished) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::spawn(move || {
        let result = super::worker_wire(owned, &owner, receiver);
        let _ = done.send(result);
    });
    let joined = match finished.recv_timeout(Duration::from_secs(2)) {
        Ok(result) => result,
        Err(error) => {
            // Test cleanup must not itself hang if the original regression returns.
            control
                .0
                .finished
                .store(true, std::sync::atomic::Ordering::Release);
            thread.join().unwrap();
            panic!("control owner did not finish: {error}");
        }
    };
    thread.join().unwrap();
    assert!(
        joined.is_ok(),
        "wire owner must drain/finish even if notification could not enqueue"
    );
    assert!(
        notification
            .unwrap_err()
            .to_string()
            .contains("control queue")
    );
}

#[test]
fn full_event_queue_stop_and_controller_eof_wake_exact_registered_script() {
    use std::io::Read;
    for disconnected in [false, true] {
        let mut fixture = ControlFixture::new();
        let (mut read, write) = std::os::unix::net::UnixStream::pair().unwrap();
        read.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        fixture
            .control
            .register_script_stop(8, write.into())
            .unwrap();
        if disconnected {
            fixture.peer.shutdown(std::net::Shutdown::Both).unwrap();
            assert!(fixture.thread.take().unwrap().join().unwrap().is_ok());
        } else {
            // No worker resources exist. Stop wakes through the independent fd
            // even when regular protocol-event credit is deliberately exhausted.
            let (control, _receiver) = super::WorkerControl::channel(
                Ticket {
                    request: 99,
                    connection: 0,
                },
                wlr_platform::StopToken::default(),
            )
            .unwrap();
            let (mut queue_read, queue_write) = std::os::unix::net::UnixStream::pair().unwrap();
            queue_read
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            control.register_script_stop(8, queue_write.into()).unwrap();
            for _ in 0..16 {
                control.geometry_changed(None).unwrap();
            }
            control
                .command(&serde_json::json!({"command":"stop"}))
                .unwrap();
            let mut byte = [0];
            queue_read.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"S");
            control.clear_script_stop(7); // A stale generation cannot close the live endpoint.
            control
                .command(&serde_json::json!({"command":"stop"}))
                .unwrap();
            queue_read.read_exact(&mut byte).unwrap();
            assert_eq!(byte, *b"S");
            control.clear_script_stop(8);
            assert_eq!(queue_read.read(&mut byte).unwrap(), 0);
            // Drive the connected fixture through the ordinary command too.
            fixture
                .control
                .command(&serde_json::json!({"command":"stop"}))
                .unwrap();
        }
        let mut byte = [0];
        read.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"S");
        assert!(fixture.control.stop_token().is_stopped());
        fixture.control.clear_script_stop(8);
    }
}

#[test]
fn a_restated_binding_after_withdrawal_intent_is_not_a_change() {
    let binding = |css: [u32; 2], revision| wlr_platform::VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: revision,
        size: wlr_platform::SurfaceSize {
            physical: wlr_platform::PhysicalSize {
                width: css[0],
                height: css[1],
            },
            css_size: css,
            scale120: 120,
        },
    };
    let (control, events) = crate::manager::WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let first = binding([1280, 800], 1);
    control.geometry_changed(None).unwrap();
    control.visual_state(first, true).unwrap();
    control
        .0
        .visual
        .lock()
        .unwrap()
        .accept(wlr_platform::VisualWithdrawalRequest {
            sequence: 1,
            expected: first,
        })
        .unwrap();
    // Decision `manager/worker-visual-state-per-configure`: a reconfigure restates the unchanged binding even now.
    control.geometry_changed(Some((first, true))).unwrap();
    let kinds: Vec<_> = events
        .try_iter()
        .map(|event| event["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        kinds,
        ["configuring", "visual-state", "configuring", "visual-state"]
    );
    assert!(
        control
            .visual_state(binding([1920, 1080], 2), true)
            .is_err(),
        "a changed binding after withdrawal intent stays refused"
    );
}

/// A Shared group candidate's root holds its sound analysis capture until
/// `permit-audio`, when the group's one capture moves to it (decision
/// `audio/group-generation-handoff`); an ordinary root opens it with its source.
#[test]
fn a_held_analysis_capture_opens_with_the_audio_permit() {
    let fixture = ControlFixture::new();
    let control = &fixture.control;
    assert!(control.analysis_gate().is_none(), "ordinary root: no gate");
    control.hold_analysis(true);
    let gate = control
        .analysis_gate()
        .expect("candidate root: held capture");
    control.geometry_changed(None).unwrap();
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command":"activate","sequence":1}))
        .unwrap();
    let initial = control.submission_identity();
    assert!(control.first_present_submitted(initial).unwrap());
    control
        .command(&serde_json::json!({"command":"confirm-active","sequence":1,"confirmation":1}))
        .unwrap();
    assert!(
        control
            .first_present_submitted(control.submission_identity())
            .unwrap()
    );
    assert!(
        !gate.load(std::sync::atomic::Ordering::Acquire),
        "first frames alone do not open it"
    );
    control
        .command(&serde_json::json!({"command":"permit-audio","sequence":1}))
        .unwrap();
    assert!(gate.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn empty_hosted_audio_recipe_after_shared_presentation_detaches_the_clock() {
    let (control, _events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 0,
    });
    control.set_controller_audio(true);
    control.shared_profile_prepared().unwrap();
    control.shared_presented(1);
    assert_eq!(control.hosted_media_time(), Some(Duration::ZERO));

    control
        .command(&serde_json::json!({"command":"audio-none","empty":true}))
        .expect("an empty recipe can arrive after the first Shared frames");
    assert!(!control.controller_audio());
    assert_eq!(control.hosted_media_time(), None);

    control
        .command(&serde_json::json!({
            "command": "audio-cut",
            "sequence": 1,
            "cut": {"request":7,"generation":1,"output_frame":1,"epoch":1,"origin":48_000,"ordinal":1},
        }))
        .expect("detached audio ignores a late clock command");
    assert_eq!(control.controller_media_time().unwrap(), Duration::ZERO);
}

#[test]
fn empty_hosted_audio_recipe_before_presentation_clears_hosting() {
    let (control, _events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 0,
    });
    control.set_controller_audio(true);
    control.shared_profile_prepared().unwrap();
    let notice = serde_json::json!({"command":"audio-none","empty":true});

    control.command(&notice).unwrap();
    assert!(!control.controller_audio());
    assert_eq!(control.hosted_media_time(), None);
    assert!(
        control.command(&notice).is_err(),
        "early audio-none clears hosting without detaching the clock"
    );
}

#[test]
fn empty_hosted_audio_recipe_is_ignored_after_audio_detach() {
    let (control, _events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 0,
    });
    control.set_controller_audio(true);
    control
        .command(&serde_json::json!({"command":"audio-detach"}))
        .unwrap();

    assert!(
        control
            .command(&serde_json::json!({"command":"audio-none","empty":false}))
            .is_err(),
        "a detached root still validates the notice"
    );
    control
        .command(&serde_json::json!({"command":"audio-none","empty":true}))
        .expect("an empty recipe is harmless after the clock was detached");
    assert!(!control.controller_audio());
    assert_eq!(control.hosted_media_time(), None);
}

#[test]
fn empty_hosted_audio_recipe_rejects_unhosted_roots_and_false_empty_flags() {
    let (control, _events) = WorkerControl::for_test(Ticket {
        request: 7,
        connection: 0,
    });
    assert!(
        control
            .command(&serde_json::json!({"command":"audio-none","empty":true}))
            .is_err(),
        "a root that never hosted sound rejects the notice"
    );

    control.set_controller_audio(true);
    assert!(
        control
            .command(&serde_json::json!({"command":"audio-none","empty":false}))
            .is_err(),
        "a hosted root requires empty: true"
    );
    assert!(control.controller_audio());
}

fn assert_wire_event_without_input(
    control: WorkerControl,
    receiver: std::sync::mpsc::Receiver<serde_json::Value>,
    setup_events: &[&str],
    expected_event: &str,
    submit: impl FnOnce(&WorkerControl),
) {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixStream;
    use std::sync::{atomic::Ordering, mpsc};

    const LATENCY_LIMIT: Duration = Duration::from_millis(20);
    let (peer, owned) = UnixStream::pair().expect("create worker wire socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set peer read timeout");
    let mut peer = BufReader::new(peer);
    let (probe, waiting) = mpsc::sync_channel(1);
    control
        .0
        .wire_wait_probe
        .set(probe)
        .expect("install worker wire wait probe before starting the thread");
    let (done, finished) = mpsc::sync_channel(1);
    let owner = control.clone();
    let thread = std::thread::spawn(move || {
        let result = super::worker_wire(owned, &owner, receiver);
        let _ = done.send(result);
    });

    let assert_event = |line: &str, expected: &str| {
        assert!(line.ends_with('\n'), "missing complete {expected} event");
        let event: serde_json::Value =
            serde_json::from_str(line).expect("worker wire event must be JSON");
        assert_eq!(
            event["event"].as_str(),
            Some(expected),
            "wire event {event}"
        );
    };
    let mut event = String::new();
    for &kind in setup_events {
        peer.read_line(&mut event).expect("read setup event");
        assert_event(&event, kind);
        event.clear();
    }
    // All setup events were queued before the thread started, so its first
    // wait follows the drain of that entire queue.
    waiting
        .recv_timeout(Duration::from_secs(5))
        .expect("worker wire did not enter its poll wait");
    let started = Instant::now();
    submit(&control);
    let delivery = peer.read_line(&mut event);
    let elapsed = started.elapsed();

    let retirement = control.finish(&Ok(()));
    let mut retired = String::new();
    let retired_delivery = peer.read_line(&mut retired);
    let wire_result = match finished.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(error) => {
            control.0.finished.store(true, Ordering::Release);
            drop(peer);
            panic!("worker wire did not finish after retirement ({error})");
        }
    };
    thread.join().expect("join worker wire thread");
    wire_result.expect("worker wire must exit cleanly");
    retirement.expect("enqueue retirement receipt");
    retired_delivery.expect("read retirement receipt");
    assert_event(&retired, "retired");
    assert_eq!(
        peer.read(&mut [0]).expect("read after retirement"),
        0,
        "expected EOF after retired"
    );

    delivery.expect("read timed worker event");
    assert_event(&event, expected_event);
    assert!(
        elapsed <= LATENCY_LIMIT,
        "{expected_event} took {elapsed:?} to reach a read-only peer (limit {LATENCY_LIMIT:?})"
    );
}

#[test]
fn idle_wire_waits_without_turns_and_still_delivers_event_and_retirement() {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, RecvTimeoutError};

    // The old 100 ms poll period re-entered the wait about three times here.
    const IDLE: Duration = Duration::from_millis(350);
    let (control, receiver) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let (peer, owned) = UnixStream::pair().expect("create worker wire socket pair");
    peer.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set peer read timeout");
    let mut peer = BufReader::new(peer);
    let (probe, waits) = mpsc::sync_channel(64);
    control
        .0
        .wire_wait_probe
        .set(probe)
        .expect("install worker wire wait probe before starting the thread");
    let owner = control.clone();
    let thread = std::thread::spawn(move || super::worker_wire(owned, &owner, receiver));

    waits
        .recv_timeout(Duration::from_secs(5))
        .expect("worker wire did not enter its wait");
    assert_eq!(
        waits.recv_timeout(IDLE),
        Err(RecvTimeoutError::Timeout),
        "an idle worker wire must not wake without work"
    );

    control
        .0
        .events
        .try_send(serde_json::json!({"event":"idle-probe"}))
        .expect("queue an event");
    let mut line = String::new();
    peer.read_line(&mut line).expect("read the queued event");
    let event: serde_json::Value = serde_json::from_str(&line).expect("event is JSON");
    assert_eq!(event["event"], "idle-probe");
    waits
        .recv_timeout(Duration::from_secs(5))
        .expect("worker wire must wait again after delivering the event");

    control.finish(&Ok(())).expect("queue retirement receipt");
    line.clear();
    peer.read_line(&mut line).expect("read retirement receipt");
    let retired: serde_json::Value = serde_json::from_str(&line).expect("receipt is JSON");
    assert_eq!(retired["event"], "retired");
    assert_eq!(
        peer.read(&mut [0]).expect("read after retirement"),
        0,
        "expected EOF after retired"
    );
    thread
        .join()
        .expect("join worker wire thread")
        .expect("worker wire must exit cleanly");
}

#[test]
fn wire_delivers_visual_withdrawn_without_waiting_for_input() {
    use wlr_platform::{
        PhysicalSize, SurfaceSize, VisualBinding, VisualWithdrawalReceipt, VisualWithdrawalRequest,
    };

    let (control, receiver) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let binding = VisualBinding {
        connection_generation: 1,
        surface_generation: 1,
        geometry_revision: 1,
        size: SurfaceSize {
            physical: PhysicalSize {
                width: 8,
                height: 4,
            },
            css_size: [8, 4],
            scale120: 120,
        },
    };
    let sequence = control.geometry_changed(None).unwrap();
    control.visual_state(binding, true).unwrap();
    control.prepared(8, 4, 128).unwrap();
    let request = VisualWithdrawalRequest {
        sequence: 1,
        expected: binding,
    };
    control
        .command(&serde_json::json!({
            "command": "withdraw-visual",
            "sequence": sequence,
            "withdrawal": crate::manager_visual::request_value(request),
        }))
        .unwrap();
    assert_eq!(control.take_visual_withdrawal(), Some(request));
    control.visual_fenced(request).unwrap();
    let receipt = VisualWithdrawalReceipt { request, binding };

    assert_wire_event_without_input(
        control,
        receiver,
        &["configuring", "visual-state", "prepared"],
        "visual-withdrawn",
        |control| control.visual_withdrawn(receipt).unwrap(),
    );
}

#[test]
fn wire_delivers_first_present_without_waiting_for_input() {
    let (control, receiver) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let sequence = control.geometry_changed(None).unwrap();
    control.prepared(8, 4, 128).unwrap();
    control
        .command(&serde_json::json!({"command": "activate", "sequence": sequence}))
        .unwrap();
    assert!(
        control
            .first_present_submitted(control.submission_identity())
            .unwrap(),
        "activation must admit the initial submission"
    );
    control
        .command(&serde_json::json!({
            "command": "confirm-active",
            "sequence": sequence,
            "confirmation": 1,
        }))
        .unwrap();

    assert_wire_event_without_input(
        control,
        receiver,
        &["configuring", "prepared", "first-present-submitted"],
        "first-present-submitted",
        |control| {
            assert!(
                control
                    .first_present_submitted(control.submission_identity())
                    .unwrap(),
                "confirmation must admit the new submission"
            );
        },
    );
}

/// A descriptor on the first byte of a frame not declared for descriptors (any
/// command but `show`) never reaches the worker: the wire reads the command
/// and closes the descriptor unread.
#[test]
fn wire_discards_a_descriptor_on_an_undeclared_frame() {
    use std::io::{BufRead, BufReader};
    use std::os::fd::AsFd;
    use std::os::unix::net::{UnixDatagram, UnixStream};

    let (control, receiver) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    let (peer, owned) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let owner = control.clone();
    let thread = std::thread::spawn(move || super::worker_wire(owned, &owner, receiver));
    let (clock, endpoint) = UnixDatagram::pair().unwrap();
    super::write_bounded_with(
        &peer,
        b"{\"command\":\"status\"}\n",
        Some(endpoint.as_fd()),
        Instant::now() + Duration::from_secs(5),
    )
    .unwrap();
    drop(endpoint);
    let mut reader = BufReader::new(peer);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["event"], "status");
    assert!(clock.send(b"x").is_err(), "the descriptor stayed open");
    drop(reader);
    thread.join().unwrap().unwrap();
}

/// A command that crosses the end of the process is refused by it. The
/// receipt still tells why the process ended.
#[test]
fn a_refused_command_does_not_cost_the_retirement_receipt() {
    use std::io::{Read, Write};

    let lost = wlr_platform::PlatformError::WaylandCompositorLost {
        stage: "dispatch",
        message: "socket closed".into(),
    };
    for (result, cause) in [
        (Err(lost.into()), serde_json::json!("compositor-lost")),
        (Ok(()), serde_json::Value::Null),
    ] {
        let mut fixture = ControlFixture::new();
        let command = b"{\"command\":\"activate\",\"sequence\":99}\n";
        fixture.peer.write_all(command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fixture.control.0.stop.is_stopped() {
            assert!(
                Instant::now() < deadline,
                "the refused command ends the run"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = fixture.control.finish(&result);
        let mut text = String::new();
        fixture.peer.read_to_string(&mut text).unwrap();
        let last = text.lines().last().expect("a receipt");
        let receipt: serde_json::Value = serde_json::from_str(last).unwrap();
        assert_eq!(receipt["event"], "retired");
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["cause"], cause);
        let refused = receipt["error"]
            .as_str()
            .unwrap()
            .contains("activation sequence");
        assert_eq!(refused, result.is_ok(), "{receipt}");
        assert!(fixture.thread.take().unwrap().join().unwrap().is_err());
    }
}
