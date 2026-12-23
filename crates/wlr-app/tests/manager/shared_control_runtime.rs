//! In-memory mailbox/owned-content controls. Synthetic bindings are NOT native proof.
use super::*;
use crate::manager::WorkerEvents;
use crate::manager_visual as visual;
use std::sync::mpsc::Receiver;

fn control_fixture() -> (Arc<Control>, Receiver<Value>, wlr_platform::StopToken) {
    let config = Config::parse(br#"{"version":11,"assignments":[{"output":"A","project":"/shared-control-fixture","fps":60},{"output":"B","project":"/shared-control-fixture","fps":24}]}"#).unwrap();
    let (events, received) = WorkerEvents::channel(64).unwrap();
    let stop = wlr_platform::StopToken::default();
    let members = config
        .assignments
        .into_iter()
        .enumerate()
        .map(|(index, assignment)| {
            (
                assignment,
                Ticket {
                    request: index as u64 + 1,
                    connection: 3,
                },
            )
        })
        .collect();
    let control = Control::new(
        Ticket {
            request: 90,
            connection: 7,
        },
        members,
        events,
        stop.clone(),
    )
    .unwrap();
    (control, received, stop)
}

fn synthetic_binding(geometry: u64) -> wlr_platform::VisualBinding {
    visual::binding(&json!({"connection":1,"surface":1,"geometry":geometry,
        "physical":[8,4],"logical":[8,4],"scale120":120}))
    .unwrap()
}

fn synthetic_lane(demand: u64) -> LaneSample {
    LaneSample {
        lifetime: 1,
        generation: 1,
        demand,
        publication: [1, demand + 1],
    }
}

fn member_message(member: &ExpectedMember, event: MemberEvent) -> Message {
    Message::Member {
        address: member.address.clone(),
        event,
    }
}

fn activate(control: &Control, index: usize, geometry: u64) -> ExpectedMember {
    control.visual(index, synthetic_binding(geometry)).unwrap();
    control.prepared(index).unwrap();
    let member = control.snapshot(index).unwrap();
    let current = member.current.unwrap();
    control
        .command(member_message(
            &member,
            MemberEvent::Activate {
                sequence: current.sequence,
                confirmation: current.confirmation,
            },
        ))
        .unwrap();
    control.snapshot(index).unwrap()
}

#[test]
fn shared_runtime_control_members_activate_independently_with_local_fps_and_unbound_sibling() {
    let (control, events, stop) = control_fixture();
    assert!(!control.any_allowed());
    let a = activate(&control, 0, 1);
    let b = control.snapshot(1).unwrap();
    assert!(control.allowed(0) && control.any_allowed());
    assert!(!control.allowed(1));
    assert!(b.current.is_none() && b.sent.is_none() && b.current_lane.is_none());
    let views = control.views();
    assert_eq!((views[0].name.as_str(), views[0].max_fps), ("A", 60));
    assert_eq!((views[1].name.as_str(), views[1].max_fps), ("B", 24));
    activate(&control, 1, 1);
    assert_eq!(control.snapshot(0).unwrap(), a);
    assert!(control.allowed(0) && control.allowed(1));
    assert!(!stop.is_stopped());
    assert_eq!(
        events
            .try_iter()
            .filter(|event| event["message"]["kind"] == "prepared")
            .count(),
        2
    );
}

#[test]
fn shared_runtime_control_stale_address_sequence_and_confirmation_never_grant_activation() {
    let (control, _events, stop) = control_fixture();
    control.visual(0, synthetic_binding(1)).unwrap();
    let a = control.snapshot(0).unwrap();
    let context = a.current.unwrap();
    let activation = MemberEvent::Activate {
        sequence: context.sequence,
        confirmation: 0,
    };
    assert!(
        control
            .command(member_message(&a, activation.clone()))
            .is_err()
    );
    assert!(!control.allowed(0));
    control.prepared(0).unwrap();
    let mut wrong_address = a.clone();
    wrong_address.address.ticket.connection += 1;
    assert!(
        control
            .command(member_message(&wrong_address, activation.clone()))
            .is_err()
    );
    assert!(
        control
            .command(member_message(
                &a,
                MemberEvent::Activate {
                    sequence: context.sequence + 1,
                    confirmation: 0,
                }
            ))
            .is_err()
    );
    assert!(
        control
            .command(member_message(
                &a,
                MemberEvent::Activate {
                    sequence: context.sequence,
                    confirmation: 1,
                }
            ))
            .is_err()
    );
    assert!(!control.allowed(0));
    control
        .command(member_message(&a, activation.clone()))
        .unwrap();
    assert!(
        control
            .command(member_message(
                &a,
                MemberEvent::Confirm {
                    sequence: context.sequence + 1,
                    confirmation: 1,
                }
            ))
            .is_err()
    );
    assert!(
        control
            .command(member_message(
                &a,
                MemberEvent::Confirm {
                    sequence: context.sequence,
                    confirmation: 2,
                }
            ))
            .is_err()
    );
    control
        .command(member_message(
            &a,
            MemberEvent::Confirm {
                sequence: context.sequence,
                confirmation: 1,
            },
        ))
        .unwrap();
    assert!(control.command(member_message(&a, activation)).is_err());
    assert_eq!(
        control.snapshot(0).unwrap().current.unwrap().confirmation,
        1
    );
    assert!(
        control
            .command(Message::StopGroup(GroupGeneration::new(91).unwrap()))
            .is_err()
    );
    assert!(!stop.is_stopped());
}

#[test]
fn shared_runtime_control_freeze_keeps_sent_context_across_geometry_change_and_unbound() {
    let (control, _events, _stop) = control_fixture();
    let a = activate(&control, 0, 1);
    control.submit_test_frame(0, synthetic_lane(0)).unwrap();
    let frozen = control.snapshot(0).unwrap().sent.unwrap();
    assert_eq!(frozen.context, a.current.unwrap());
    control.visual(0, synthetic_binding(2)).unwrap();
    assert!(!control.allowed(0));
    assert!(control.submit_test_frame(0, synthetic_lane(1)).is_err());
    let changed = control.snapshot(0).unwrap();
    assert_eq!(changed.current.unwrap().binding, synthetic_binding(2));
    assert_eq!(changed.sent, Some(frozen));
    assert!(changed.current_lane.is_none());
    control.unbound(0).unwrap();
    let unbound = control.snapshot(0).unwrap();
    assert!(unbound.current.is_none() && unbound.current_lane.is_none());
    assert_eq!(unbound.sent, Some(frozen));
    assert!(!control.allowed(0));
    let expected = [unbound.clone()];
    assert_eq!(
        ExpectedGroup::new(unbound.address.group, &expected)
            .unwrap()
            .validate(&member_message(&unbound, MemberEvent::FirstPresent(frozen)))
            .unwrap(),
        Matched::Present {
            current_identity: false
        }
    );
}

#[test]
fn shared_runtime_control_detach_needs_exact_nonce_delivery_and_fence_without_stopping_sibling() {
    let (control, events, stop) = control_fixture();
    let a = activate(&control, 0, 1);
    let b = activate(&control, 1, 1);
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 17,
        expected: a.current.unwrap().binding,
    };
    let receipt = wlr_platform::VisualWithdrawalReceipt {
        request,
        binding: request.expected,
    };
    assert!(
        control
            .request_detach(
                &a.address,
                wlr_platform::VisualWithdrawalRequest {
                    expected: synthetic_binding(2),
                    ..request
                }
            )
            .is_err()
    );
    control.request_detach(&a.address, request).unwrap();
    assert!(!control.allowed(0) && control.allowed(1));
    assert!(control.fenced(0, request).is_err());
    assert!(control.withdrawn(0, receipt).is_err());
    assert_eq!(control.take_withdrawal(0), Some(request));
    assert_eq!(control.take_withdrawal(0), None);
    let stale = wlr_platform::VisualWithdrawalRequest {
        sequence: 18,
        ..request
    };
    assert!(control.fenced(0, stale).is_err());
    control.fenced(0, request).unwrap();
    assert!(
        control
            .withdrawn(
                0,
                wlr_platform::VisualWithdrawalReceipt {
                    request: stale,
                    ..receipt
                }
            )
            .is_err()
    );
    assert!(
        control
            .withdrawn(
                0,
                wlr_platform::VisualWithdrawalReceipt {
                    binding: synthetic_binding(2),
                    ..receipt
                }
            )
            .is_err()
    );
    control.withdrawn(0, receipt).unwrap();
    control.unbound(0).unwrap();
    assert!(control.snapshot(0).unwrap().current.is_none());
    assert_eq!(control.snapshot(1).unwrap(), b);
    assert!(control.allowed(1) && !stop.is_stopped());
    assert_eq!(
        events
            .try_iter()
            .filter(|event| event["message"]["kind"] == "detached")
            .count(),
        1
    );
}

#[test]
fn shared_runtime_control_source_and_native_cleanup_facts_are_separate() {
    let (control, _events, stop) = control_fixture();
    assert!(!control.cleanup_confirmed());
    control.source_retired(true);
    assert!(!control.cleanup_confirmed());
    control.native_finished(true);
    assert!(control.cleanup_confirmed());
    assert!(!stop.is_stopped());
    let (native_failed, _events, _stop) = control_fixture();
    native_failed.source_retired(true);
    native_failed.native_finished(false);
    assert!(!native_failed.cleanup_confirmed());
    let (source_failed, _events, _stop) = control_fixture();
    source_failed.native_finished(true);
    assert!(!source_failed.cleanup_confirmed());
    source_failed.source_retired(false);
    assert!(!source_failed.cleanup_confirmed());
}

#[test]
fn shared_runtime_control_first_present_is_once_per_context_with_bounded_history() {
    let (control, events, _stop) = control_fixture();
    for geometry in 1..=6 {
        let member = activate(&control, 0, geometry);
        control
            .submit_test_frame(0, synthetic_lane(geometry))
            .unwrap();
        let sent = control.snapshot(0).unwrap().sent.unwrap();
        let message = member_message(&member, MemberEvent::FirstPresent(sent));
        control.present_message(message.clone()).unwrap();
        control.present_message(message).unwrap();
        control
            .submit_test_frame(0, synthetic_lane(geometry + 1))
            .unwrap();
        let next_frame = control.snapshot(0).unwrap().sent.unwrap();
        control
            .present_message(member_message(
                &member,
                MemberEvent::FirstPresent(next_frame),
            ))
            .unwrap();
        assert!(control.members[0].lock().unwrap().reported.len() <= 4);
    }
    assert_eq!(control.members[0].lock().unwrap().reported.len(), 4);
    assert_eq!(
        events
            .try_iter()
            .filter(|event| event["message"]["kind"] == "first-present")
            .count(),
        6
    );
}

fn owned_tint_scene() -> wlr_content::Scene {
    let module = wlr_content::PropertyModule::tint_color(
        wlr_content::PropertyIdentity {
            object_index: 0,
            effect_index: 0,
            pass_index: 0,
        },
        wlr_content::Vec3Target::TintColor {
            image: 0,
            effect: 0,
        },
        "export function update(value) { return value; }".to_owned(),
        [0.25, 0.5, 0.75],
    )
    .unwrap();
    let tint = wlr_content::Tint {
        mask: None,
        alpha: 1.,
        color: module.initial_vec3,
        slot: Some(module.slot),
        enabled: true,
        blend_mode: 0,
    };
    wlr_content::Scene {
        width: 1,
        height: 1,
        clear_color: [0.; 4],
        draw_order: None,
        bloom: None,
        parallax: None,
        camera_zoom: wlr_content::CameraZoom::ONE,
        shake: None,
        particles: Vec::new(),
        particle_atlases: Vec::new(),
        sounds: Vec::new(),
        property_animations: Vec::new(),
        property_modules: vec![module],
        images: vec![wlr_content::SceneImage {
            pivot: [0.; 2],
            initially_visible: true,
            source: wlr_content::ImageSource::Texture(wlr_content::DecodedImage {
                width: 1,
                height: 1,
                rgba: vec![1, 2, 3, 255],
            }),
            origin: [0.; 3],
            parallax_depth: [0.; 2],
            perspective: false,
            size: [1.; 2],
            scale: [1.; 3],
            angles: [0.; 3],
            color: [1.; 4],
            blend_mode: wlr_content::BlendMode::Opaque,
            color_blend_mode: None,
            effects: vec![wlr_content::ImageEffect::Tint(tint)],
            puppet: None,
            mesh: None,
        }],
    }
}

#[test]
fn shared_runtime_control_prepared_source_keeps_owned_tint_target_admits_resting_parallax_and_history_and_refuses_bad_target()
 {
    let scene = owned_tint_scene();
    let pixels = scene.images[0].source.as_texture().unwrap().rgba.as_ptr();
    let script = scene.property_modules[0].source.as_ptr();
    let mut prepared = PreparedSource::new(scene, false).unwrap();
    assert_eq!(
        prepared.scene().images[0]
            .source
            .as_texture()
            .unwrap()
            .rgba
            .as_ptr(),
        pixels
    );
    assert_eq!(prepared.scene().property_modules[0].source.as_ptr(), script);
    assert_eq!(
        prepared.scene().property_modules[0].target,
        wlr_content::Vec3Target::TintColor {
            image: 0,
            effect: 0
        }
    );
    assert_eq!(
        prepared.scene().property_modules[0].initial_vec3,
        [0.25, 0.5, 0.75]
    );
    let mut camera = owned_tint_scene();
    camera.parallax = Some(wlr_content::CameraParallax {
        amount: 1.,
        delay: 0.,
        mouse_influence: 1.,
    });
    // A group passes pointer input through: the parallax camera rests at the
    // centre on every output, as in an independent session (decision `video/parallax-in-shared-passthrough`).
    assert!(PreparedSource::new(camera, false).is_ok());
    let mut bad_target = owned_tint_scene();
    bad_target.property_modules[0].target = wlr_content::Vec3Target::TintColor {
        image: 1,
        effect: 0,
    };
    assert!(PreparedSource::new(bad_target, false).is_err());
    let mut missing_slot = owned_tint_scene();
    let wlr_content::ImageEffect::Tint(tint) = &mut missing_slot.images[0].effects[0] else {
        panic!("typed tint fixture");
    };
    tint.slot = None;
    assert!(PreparedSource::new(missing_slot, false).is_err());
    let mut history_copy = owned_tint_scene();
    history_copy.images[0]
        .effects
        .push(wlr_content::ImageEffect::LocalCopy(
            wlr_content::LocalTargetCopy {
                local: wlr_content::LocalPass {
                    scope: 1,
                    draw: 1,
                    ingress_extent: [1, 1],
                    pixel_quad: false,
                    output_sampling: wlr_content::TextureSampling {
                        address: wlr_content::TextureAddress::ClampToEdge,
                        mag: wlr_content::TextureFilter::Linear,
                        min: wlr_content::TextureFilter::Linear,
                        mip: wlr_content::TextureFilter::Linear,
                    },
                },
                source: wlr_content::LocalTargetId {
                    scope: 1,
                    version: 1,
                },
                destination: wlr_content::LocalHistoryId {
                    scope: 1,
                    target: 0,
                },
                extent: [1, 1],
            },
        ));
    // A typed history copy is source work done once per production
    // (decision `shared/history-localcopy-allowed`): a group prepares it like an independent session.
    assert!(PreparedSource::new(history_copy, false).is_ok());
}

#[test]
fn shared_runtime_control_unbound_cancel_stops_only_that_output_and_requires_clean_return() {
    let (control, events, root_stop) = control_fixture();
    let a = activate(&control, 0, 1);
    let b = control.snapshot(1).unwrap();
    events.try_iter().for_each(drop);
    let a_stop = control.output_stop(0);
    let b_stop = control.output_stop(1);
    let stale = Ticket {
        request: b.address.ticket.request + 1,
        ..b.address.ticket
    };
    assert!(control.stop_member("B", stale, 17).is_err());
    assert!(control.stop_member("B", b.address.ticket, 0).is_err());
    assert!(!a_stop.is_stopped() && !b_stop.is_stopped() && !root_stop.is_stopped());
    control.stop_member("B", b.address.ticket, 17).unwrap();
    assert!(b_stop.is_stopped());
    assert!(!a_stop.is_stopped() && !root_stop.is_stopped());
    assert!(control.allowed(0));
    assert_eq!(control.snapshot(0).unwrap(), a);
    let cancelled = control.snapshot(1).unwrap();
    assert!(cancelled.current.is_none() && cancelled.sent.is_none());
    assert!(cancelled.withdrawal.is_none());
    assert_eq!(control.take_withdrawal(1), None);
    control.output_returned(1, false).unwrap();
    assert!(
        events.try_recv().is_err(),
        "unclean return is not completion"
    );
    control.output_returned(1, true).unwrap();
    let completion = events.try_recv().unwrap();
    assert_eq!(completion["event"], "shared-member-unbound-cancelled");
    assert_eq!(completion["output"], "B");
    assert_eq!(completion["member_request"], b.address.ticket.request);
    assert_eq!(completion["member_connection"], b.address.ticket.connection);
    assert!(
        completion.get("message").is_none(),
        "no fabricated Detached/visual receipt"
    );
    assert!(events.try_recv().is_err());
    assert_eq!(control.snapshot(0).unwrap(), a);
    assert!(!root_stop.is_stopped());
}

#[test]
fn shared_runtime_control_bound_stop_reports_exact_target_then_requires_real_fence_receipt_path() {
    let (control, events, root_stop) = control_fixture();
    let a = activate(&control, 0, 1);
    let b = activate(&control, 1, 1);
    events.try_iter().for_each(drop);
    let a_stop = control.output_stop(0);
    let b_stop = control.output_stop(1);
    control.stop_member("A", a.address.ticket, 31).unwrap();
    let target = events.try_recv().unwrap();
    assert_eq!(target["event"], "shared-member-stop-target");
    assert_eq!(target["output"], "A");
    let request = visual::request(&target["withdrawal"]).unwrap();
    assert_eq!(request.sequence, 31);
    assert_eq!(request.expected, a.current.unwrap().binding);
    assert_eq!(control.snapshot(0).unwrap().withdrawal, Some(request));
    assert!(!control.allowed(0) && control.allowed(1));
    assert!(
        !a_stop.is_stopped(),
        "bound cancellation belongs to actual lane handler"
    );
    assert!(control.visual(0, synthetic_binding(2)).is_err());
    let receipt = wlr_platform::VisualWithdrawalReceipt {
        request,
        binding: request.expected,
    };
    assert!(control.withdrawn(0, receipt).is_err());
    assert_eq!(control.take_withdrawal(0), Some(request));
    assert!(control.withdrawn(0, receipt).is_err());
    control.fenced(0, request).unwrap();
    control.withdrawn(0, receipt).unwrap();
    let detached = events.try_recv().unwrap();
    assert_eq!(detached["message"]["kind"], "detached");
    assert_eq!(
        visual::receipt(&detached["message"]["data"]).unwrap(),
        receipt
    );
    assert!(events.try_recv().is_err());
    assert_eq!(control.snapshot(1).unwrap(), b);
    assert!(control.allowed(1));
    assert!(!a_stop.is_stopped() && !b_stop.is_stopped() && !root_stop.is_stopped());
}

#[test]
fn desktop_policy_shared_uses_live_consumers_and_preserves_stop_and_visual_identity() {
    let (control, _events, root_stop) = control_fixture();
    assert!(
        control.source_desktop_paused(),
        "zero live consumers suppress source work"
    );
    let a = activate(&control, 0, 1);
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":true,"cap":null},"B":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(control.member_desktop_paused(0));
    assert!(
        control.source_desktop_paused(),
        "unbound B cannot keep paused A's source running"
    );
    assert_eq!(
        control.snapshot(0).unwrap(),
        a,
        "pause never changes binding or native receipts"
    );
    assert!(
        control.allowed(0),
        "policy is independent of activation permission"
    );
    let b = activate(&control, 1, 1);
    assert!(
        !control.source_desktop_paused(),
        "live B remains independent of A pause"
    );
    control
        .set_desktop_pause(
            2,
            json!({"A":{"paused":true,"cap":null},"B":{"paused":true,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(control.source_desktop_paused());
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":false,"cap":null},"B":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(
        control.source_desktop_paused(),
        "stale policy cannot resume"
    );
    assert!(
        control
            .set_desktop_pause(
                2,
                json!({"A":{"paused":false,"cap":null},"B":{"paused":false,"cap":null}})
                    .as_object()
                    .unwrap()
            )
            .is_err()
    );
    assert!(
        control
            .set_desktop_pause(
                3,
                json!({"A":{"paused":false,"cap":null},"X":{"paused":true,"cap":null}})
                    .as_object()
                    .unwrap()
            )
            .is_err()
    );
    assert_eq!(control.snapshot(1).unwrap(), b);
    control.unbound(1).unwrap();
    control
        .set_desktop_pause(
            3,
            json!({"A":{"paused":false,"cap":null},"B":{"paused":true,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(!control.source_desktop_paused());
    assert!(!root_stop.is_stopped());
    let latest = control.snapshot(0).unwrap();
    control
        .command(Message::StopGroup(latest.address.group))
        .unwrap();
    assert!(
        root_stop.is_stopped(),
        "Stop remains available while policy is set"
    );
}

/// Re-enters real Control state from Wake and Drop, without a compositor/thread.
struct ControlWakeProbe {
    control: std::sync::Weak<Control>,
    wakes: std::sync::atomic::AtomicUsize,
}
impl ControlWakeProbe {
    fn assert_unlocked(&self) {
        let Some(control) = self.control.upgrade() else {
            return;
        };
        drop(
            control
                .source_waker
                .current
                .try_lock()
                .expect("wake held source notifier lock"),
        );
        for waker in &control.member_wakers {
            drop(
                waker
                    .current
                    .try_lock()
                    .expect("wake held member notifier lock"),
            );
        }
        let (revision, paused) = {
            let policy = control
                .desktop_pause
                .try_lock()
                .expect("wake held policy lock");
            (policy.0, policy.1.clone())
        };
        let mut values = serde_json::Map::new();
        for member in &control.members {
            let member = member.try_lock().expect("wake held member lock");
            let output = &member.expected.address.output;
            values.insert(
                output.clone(),
                serde_json::json!({"paused":paused.contains(output),"cap":null}),
            );
        }
        // Idempotent re-entry must neither deadlock nor publish another wake.
        control.set_desktop_pause(revision, &values).unwrap();
        let _ = control.source_desktop_paused();
    }
}
impl std::task::Wake for ControlWakeProbe {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.assert_unlocked();
        self.wakes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}
impl Drop for ControlWakeProbe {
    fn drop(&mut self) {
        self.assert_unlocked();
    }
}
fn control_wake_probe(control: &Arc<Control>) -> Arc<ControlWakeProbe> {
    Arc::new(ControlWakeProbe {
        control: Arc::downgrade(control),
        wakes: std::sync::atomic::AtomicUsize::new(0),
    })
}
fn wake_count(probe: &ControlWakeProbe) -> usize {
    probe.wakes.load(std::sync::atomic::Ordering::Relaxed)
}

struct RegisteringControlWake {
    control: std::sync::Weak<Control>,
    registration: Mutex<Option<WakeRegistration>>,
    wakes: std::sync::atomic::AtomicUsize,
}
impl std::task::Wake for RegisteringControlWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if self
            .wakes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            == 0
        {
            let control = self.control.upgrade().unwrap();
            let replaced = control
                .register_source_waker(std::task::Waker::from(Arc::clone(self)))
                .unwrap();
            *self.registration.lock().unwrap() = Some(replaced);
        }
    }
}

#[test]
fn shared_control_waker_initial_edge_and_replacement_guards_do_not_lose_current_owner() {
    let (control, _events, _stop) = control_fixture();
    activate(&control, 0, 1); // The activation precedes notifier installation.
    let first = control_wake_probe(&control);
    let old = control
        .register_member_waker(0, std::task::Waker::from(Arc::clone(&first)))
        .unwrap();
    assert_eq!(wake_count(&first), 1);
    assert!(
        control.allowed(0),
        "initial wake can observe the prior edge"
    );
    let same = control
        .register_member_waker(0, std::task::Waker::from(Arc::clone(&first)))
        .unwrap();
    assert_eq!(wake_count(&first), 1, "same waiter does not busy-wake");
    drop(old);
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":true,"cap":null},"B":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(wake_count(&first), 2, "stale guard kept the replacement");

    let released = Arc::downgrade(&first);
    drop(first);
    let replacement = control_wake_probe(&control);
    let current = control
        .register_member_waker(0, std::task::Waker::from(Arc::clone(&replacement)))
        .unwrap();
    assert!(released.upgrade().is_none(), "replaced waiter was released");
    assert_eq!(wake_count(&replacement), 1);
    drop(same);
    control.unbound(0).unwrap();
    assert_eq!(wake_count(&replacement), 2);
    drop(current);
    control.visual(0, synthetic_binding(2)).unwrap();
    assert_eq!(wake_count(&replacement), 2, "removed waiter stays removed");
    assert!(
        control
            .register_member_waker(99, std::task::Waker::from(Arc::clone(&replacement)))
            .is_err()
    );
    // An initial callback can itself replace the registration before the outer
    // guard exists. Dropping that older guard must preserve the new waiter.
    let registering = Arc::new(RegisteringControlWake {
        control: Arc::downgrade(&control),
        registration: Mutex::new(None),
        wakes: std::sync::atomic::AtomicUsize::new(0),
    });
    let outer = control
        .register_source_waker(std::task::Waker::from(Arc::clone(&registering)))
        .unwrap();
    assert_eq!(
        registering.wakes.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    drop(outer);
    control.visual(0, synthetic_binding(3)).unwrap();
    assert_eq!(
        registering.wakes.load(std::sync::atomic::Ordering::Relaxed),
        2
    );
    let inner = registering.registration.lock().unwrap().take();
    drop(inner);
    assert!(control.source_waker.current.lock().unwrap().waker.is_none());
    control.source_waker.current.lock().unwrap().registration = u64::MAX;
    assert!(
        control
            .register_source_waker(std::task::Waker::from(Arc::clone(&replacement)))
            .is_err()
    );
    assert_eq!(wake_count(&replacement), 2, "refusal is not a wake");
    let lifetime = Arc::downgrade(&control);
    drop(control);
    assert!(
        lifetime.upgrade().is_none(),
        "registrations hold no Control owner"
    );
}

#[test]
fn shared_control_waker_edges_reenter_unlocked_real_state_even_after_failed_dto_send() {
    let (control, events, _stop) = control_fixture();
    let source = control_wake_probe(&control);
    let a = control_wake_probe(&control);
    let b = control_wake_probe(&control);
    let _source = control
        .register_source_waker(std::task::Waker::from(Arc::clone(&source)))
        .unwrap();
    let _a = control
        .register_member_waker(0, std::task::Waker::from(Arc::clone(&a)))
        .unwrap();
    let _b = control
        .register_member_waker(1, std::task::Waker::from(Arc::clone(&b)))
        .unwrap();
    let active = activate(&control, 0, 1);
    assert!(control.allowed(0));
    assert!(wake_count(&source) > 1 && wake_count(&a) > 1);
    assert_eq!(wake_count(&b), 1, "independent member had no edge");
    let before = wake_count(&a);
    control
        .command(member_message(
            &active,
            MemberEvent::Confirm {
                sequence: active.current.unwrap().sequence,
                confirmation: 1,
            },
        ))
        .unwrap();
    assert!(wake_count(&a) > before);
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":true,"cap":null},"B":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert!(control.member_desktop_paused(0));
    let unchanged = (wake_count(&source), wake_count(&a), wake_count(&b));
    control
        .set_desktop_pause(
            1,
            json!({"A":{"paused":true,"cap":null},"B":{"paused":false,"cap":null}})
                .as_object()
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        (wake_count(&source), wake_count(&a), wake_count(&b)),
        unchanged
    );
    control.submit_test_frame(0, synthetic_lane(1)).unwrap();
    assert_eq!(
        (wake_count(&source), wake_count(&a), wake_count(&b)),
        unchanged,
        "per-frame freeze is not a control edge"
    );
    let current = control.snapshot(0).unwrap().current.unwrap();
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 8,
        expected: current.binding,
    };
    control.request_detach(&active.address, request).unwrap();
    assert!(!control.allowed(0));
    assert_eq!(control.take_withdrawal(0), Some(request));
    control.fenced(0, request).unwrap();
    control
        .withdrawn(
            0,
            wlr_platform::VisualWithdrawalReceipt {
                request,
                binding: request.expected,
            },
        )
        .unwrap();
    assert!(wake_count(&a) > unchanged.1);
    drop(events);
    let before = (wake_count(&source), wake_count(&b));
    assert!(control.visual(1, synthetic_binding(1)).is_err());
    assert!(
        control.snapshot(1).unwrap().current.is_some(),
        "failed DTO did not undo the state mutation"
    );
    assert!(wake_count(&source) > before.0 && wake_count(&b) > before.1);
    let before = wake_count(&b);
    assert!(control.member_failed(1, "native owner failed").is_err());
    assert!(control.snapshot(1).unwrap().current.is_none());
    assert!(
        wake_count(&b) > before,
        "failure after mutation still wakes"
    );
}

#[test]
fn shared_control_waker_terminal_cancel_and_cleanup_release_waiters_without_clean_claims() {
    let (control, events, _stop) = control_fixture();
    let source = control_wake_probe(&control);
    let source_lifetime = Arc::downgrade(&source);
    let source_guard = control
        .register_source_waker(std::task::Waker::from(Arc::clone(&source)))
        .unwrap();
    let a = control_wake_probe(&control);
    let a_lifetime = Arc::downgrade(&a);
    let a_guard = control
        .register_member_waker(0, std::task::Waker::from(Arc::clone(&a)))
        .unwrap();
    let b = control_wake_probe(&control);
    let b_guard = control
        .register_member_waker(1, std::task::Waker::from(Arc::clone(&b)))
        .unwrap();
    let member = control.snapshot(1).unwrap();
    control.stop_member("B", member.address.ticket, 8).unwrap();
    assert!(control.output_stop(1).is_stopped());
    drop(events);
    let before = wake_count(&b);
    assert!(
        control.output_returned(1, true).is_err(),
        "failed cancellation DTO is preserved"
    );
    assert!(
        wake_count(&b) > before,
        "terminal cancellation wakes despite DTO error"
    );
    let after = wake_count(&b);
    assert!(control.output_returned(1, true).is_err());
    assert_eq!(wake_count(&b), after, "retired member is not busy-woken");
    let late = control
        .register_member_waker(1, std::task::Waker::from(Arc::clone(&b)))
        .unwrap();
    assert_eq!(
        wake_count(&b),
        after + 1,
        "racing late waiter observes terminal once"
    );
    assert!(
        control.member_wakers[1]
            .current
            .lock()
            .unwrap()
            .waker
            .is_none()
    );
    drop(late);
    assert!(!control.cleanup_confirmed());
    let before = wake_count(&source);
    control.source_retired(false);
    assert!(wake_count(&source) > before);
    let after = wake_count(&source);
    control.source_retired(false);
    assert_eq!(wake_count(&source), after);
    drop(source);
    assert!(source_lifetime.upgrade().is_none());
    let before = wake_count(&a);
    control.native_finished(false);
    assert!(wake_count(&a) > before);
    let after = wake_count(&a);
    control.native_finished(false);
    assert_eq!(wake_count(&a), after);
    assert!(
        !control.cleanup_confirmed(),
        "closing notifiers never proves cleanup"
    );
    drop(a);
    assert!(a_lifetime.upgrade().is_none());
    drop((source_guard, a_guard, b_guard));
}
