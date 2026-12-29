//! Variant B member protocol without a GPU, against the real group control.
//! Lane samples are synthetic; no Publication or native frame is fabricated.
use super::*;
use crate::manager::WorkerEvents;
#[cfg(target_os = "linux")]
use crate::manager::group_control::SentFrame;
use crate::manager::group_control::{MemberEvent, Message};
use serde_json::Value;
use std::sync::mpsc::Receiver;

/// The owner uses the current source interval. A fixed health bound would
/// cap the wait independently of the source schedule.
#[test]
fn service_owner_uses_the_source_interval() {
    let interval = Duration::from_millis(350);
    let deadline = Instant::now() + interval;
    assert_eq!(
        service_wait_interval(1, 1, Some(deadline), interval),
        Some(interval)
    );
    assert_eq!(
        member_service_deadline(1, 1, Some(deadline), interval),
        Some(deadline)
    );
}

/// A non-owner leaves its routine wake to the backup deadline. Returning
/// the source interval would wake it early alongside the owner.
#[test]
fn other_outputs_use_the_service_backstop() {
    let interval = Duration::from_millis(17);
    let deadline = Instant::now() + interval;
    assert_eq!(service_wait_interval(0, 1, Some(deadline), interval), None);
    let own = Duration::from_millis(33);
    assert_eq!(
        member_service_deadline(0, 1, Some(deadline), own),
        Some(deadline + own)
    );
}

/// A sleeping source neither bounds a participant's wait nor gives it a
/// deadline: the paused loop sleeps until an event.
#[test]
fn a_sleeping_source_bounds_no_wait() {
    let interval = Duration::from_millis(33);
    for (index, owner) in [(0, 0), (0, 1)] {
        assert_eq!(service_wait_interval(index, owner, None, interval), None);
        assert_eq!(member_service_deadline(index, owner, None, interval), None);
    }
}

#[derive(Default)]
struct PlatformWake(AtomicU64);

impl Wake for PlatformWake {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn independent_gate_changes_wake_the_registered_surface() {
    let (control, _events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let single = super::super::single::SingleControl::new(control.clone(), false);
    let sequence = control.geometry_changed(None).expect("configure");
    control.prepared(8, 4, 128).expect("prepare");
    let signal = Arc::new(PlatformWake::default());
    let registration = single.register_presentation_waker(Waker::from(Arc::clone(&signal)));
    let activate = serde_json::json!({"command":"activate","sequence":sequence});
    control.command_for_test(&activate).expect("open the gate");
    assert_eq!(signal.0.load(Ordering::Relaxed), 1);
    control.native_retiring();
    assert_eq!(signal.0.load(Ordering::Relaxed), 2);

    drop(registration);
    control.prepared(8, 4, 128).expect("prepare again");
    control
        .command_for_test(&activate)
        .expect("reopen the gate");
    assert_eq!(signal.0.load(Ordering::Relaxed), 2);
}

fn assert_withdrawal_interrupts_hold(policy: &CommitPolicy, withdraw: impl FnOnce()) {
    let (waiting, started) = std::sync::mpsc::sync_channel(0);
    let (finished, resumed) = std::sync::mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let waiter = scope.spawn(move || {
            let state = policy.lock();
            assert!(state.allows_commit());
            waiting.send(()).expect("entered the hold");
            let state = policy.wait(state, Duration::from_secs(2));
            drop(state);
            finished
                .send(commit_frame(
                    policy,
                    None,
                    &StopToken::default(),
                    &StopToken::default(),
                    || panic!("withdrawing surface must release its frame unpresented"),
                ))
                .expect("report the commit decision");
        });
        started.recv().expect("hold started");
        withdraw();
        assert_eq!(
            resumed.recv_timeout(Duration::from_secs(1)),
            Ok(PresentOutcome::Skipped),
            "the held frame must be rejected before its deadline"
        );
        waiter.join().expect("hold ended");
    });
}

#[test]
fn independent_withdrawal_wakes_the_held_commit_and_closes_the_gate() {
    let ticket = crate::manager::Ticket {
        request: 1,
        connection: 1,
    };
    let (control, _events) = crate::manager::WorkerControl::for_test(ticket);
    let sequence = control.geometry_changed(None).expect("configure");
    let binding = binding();
    control.visual_state(binding, true).expect("bind");
    control.prepared(8, 4, 128).expect("prepare");
    control
        .command_for_test(&serde_json::json!({"command":"activate","sequence":sequence}))
        .expect("activate");
    let platform = Arc::new(PlatformWake::default());
    let _registration = control.register_presentation_waker(Waker::from(Arc::clone(&platform)));
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 7,
        expected: binding,
    };
    assert_withdrawal_interrupts_hold(control.commit_policy(), || {
        control
            .command_for_test(
                &serde_json::json!({"command":"withdraw-visual","sequence":sequence,
                "withdrawal": crate::manager_visual::request_value(request)}),
            )
            .expect("request visual withdrawal");
    });
    assert!(!control.presentation_allowed());
    assert_eq!(platform.0.load(Ordering::Relaxed), 1);
    assert_eq!(control.take_visual_withdrawal(), Some(request));
}

#[test]
fn independent_withdrawal_ends_with_the_surface_lifetime() {
    use serde_json::json;

    for complete in [false, true] {
        let (control, _events) = crate::manager::WorkerControl::for_test(crate::manager::Ticket {
            request: 1,
            connection: 1,
        });
        let activate = |sequence| {
            control.prepared(8, 4, 128).expect("prepare");
            control
                .command_for_test(&json!({"command":"activate","sequence":sequence}))
                .expect("activate");
        };
        let sequence = control.geometry_changed(None).expect("configure");
        let original = binding();
        control.visual_state(original, true).expect("bind");
        activate(sequence);
        let request = wlr_platform::VisualWithdrawalRequest {
            sequence: 7,
            expected: original,
        };
        control
            .command_for_test(&json!({"command":"withdraw-visual","sequence":sequence,
                "withdrawal":crate::manager_visual::request_value(request)}))
            .expect("withdraw");
        if complete {
            assert_eq!(control.take_visual_withdrawal(), Some(request));
            control.visual_fenced(request).expect("fence");
            control
                .visual_withdrawn(wlr_platform::VisualWithdrawalReceipt {
                    request,
                    binding: original,
                })
                .expect("withdrawal receipt");
            // An activation cannot reopen the same fenced lifetime.
            activate(sequence);
            assert!(!control.presentation_allowed());
        }
        control.native_retiring();
        control.native_retired(true).expect("retire");
        assert_eq!(control.take_visual_withdrawal(), None);
        let rebound = wlr_platform::VisualBinding {
            surface_generation: original.surface_generation + 1,
            ..original
        };
        let sequence = control.geometry_changed(None).expect("configure again");
        control.visual_state(rebound, true).expect("rebind");
        activate(sequence);
        assert_eq!(
            commit_frame(
                control.commit_policy(),
                None,
                &StopToken::default(),
                &StopToken::default(),
                || {},
            ),
            PresentOutcome::Presented,
            "a fresh visual can commit after the old one retires"
        );
    }
}

#[test]
fn group_desktop_policy_wakes_only_affected_outputs_and_one_mute_consumer() {
    use super::super::source::SourceSignals;
    use crate::manager::{Ticket, WorkerControl};
    use serde_json::json;

    let ticket = Ticket {
        request: 9,
        connection: 1,
    };
    let (control, _events) = WorkerControl::for_test(ticket);
    control.shared_profile_prepared().expect("prepare group");
    let group = control
        .install_group(
            group_assignments(&["A", "B"])
                .into_iter()
                .enumerate()
                .map(|(index, assignment)| {
                    (
                        assignment,
                        Ticket {
                            request: 10 + index as u64,
                            ..ticket
                        },
                    )
                })
                .collect(),
        )
        .expect("group control");
    let signals = Arc::new(SourceSignals::default());
    let _source = group
        .register_source_waker(Waker::from(Arc::clone(&signals)))
        .expect("source waker");
    let _mute = group
        .register_desktop_mute_waker(signals.desktop_mute_waker())
        .expect("mute waker");
    let [a, b] = [(); 2].map(|()| Arc::new(PlatformWake::default()));
    let _members: Vec<_> = [&a, &b]
        .into_iter()
        .enumerate()
        .map(|(index, wake)| {
            let waker = Waker::from(Arc::clone(wake));
            signals.join(index, waker.clone());
            group
                .register_member_waker(index, waker)
                .expect("member waker")
        })
        .collect();
    for index in 0..2 {
        signals.take_stale(index);
    }
    let wakes = || [a.0.load(Ordering::Relaxed), b.0.load(Ordering::Relaxed)];
    let set_policy = |revision, cap, paused, muted| {
        control
            .command_for_test(&json!({"command":"desktop-pause","policy":{
                "request":ticket.request,"sequence":1,"revision":revision,"paused":false,
                "cap":null,"members":{"A":{"paused":false,"cap":null},
                    "B":{"paused":paused,"cap":cap}},"muted":muted}}))
            .expect("apply desktop policy");
    };
    let initial = wakes();
    set_policy(1, Some(15), false, false);
    assert_eq!(wakes(), [initial[0], initial[1] + 1]);
    assert_eq!(group.member_desktop_cap(1), Some(15));
    assert!(!signals.take_stale(0), "cap changes leave the source alone");
    set_policy(2, None, true, false);
    assert_eq!(wakes(), [initial[0], initial[1] + 2]);
    assert!(group.member_desktop_paused(1));
    set_policy(3, None, true, true);
    assert!(control.desktop_muted());
    assert_eq!(wakes(), [initial[0] + 1, initial[1] + 2]);
    assert!(
        signals.take_stale(0),
        "the mute consumer must take the source lock"
    );
    set_policy(4, None, true, true);
    assert_eq!(wakes(), [initial[0] + 1, initial[1] + 2]);
}

fn control() -> (Arc<GroupControl>, Receiver<Value>) {
    control_of(&["A"])
}

pub(in crate::shared_host) fn group_assignments(
    outputs: &[&str],
) -> Vec<crate::config::Assignment> {
    let assignments: Vec<_> = outputs
        .iter()
        .map(|output| serde_json::json!({"output": output, "project": "/variant-b-fixture"}))
        .collect();
    crate::config::Config::parse(
        &serde_json::to_vec(&serde_json::json!({"version": crate::config::CURRENT_VERSION, "assignments": assignments}))
            .expect("fixture JSON"),
    )
    .expect("CPU fixture")
    .assignments
}

fn control_of(outputs: &[&str]) -> (Arc<GroupControl>, Receiver<Value>) {
    let (events, received) = WorkerEvents::channel(64).unwrap();
    let members = group_assignments(outputs)
        .into_iter()
        .map(|assignment| {
            (
                assignment,
                crate::manager::Ticket {
                    request: 1,
                    connection: 1,
                },
            )
        })
        .collect();
    let control = GroupControl::new(
        crate::manager::Ticket {
            request: 90,
            connection: 1,
        },
        members,
        events,
        StopToken::default(),
    )
    .expect("in-memory group");
    (control, received)
}

fn group(control: &Arc<GroupControl>, index: usize) -> OutputControl {
    OutputControl::Group {
        control: Arc::clone(control),
        index,
    }
}

fn binding() -> wlr_platform::VisualBinding {
    crate::manager_visual::binding(&serde_json::json!({"connection":1,"surface":1,"geometry":1,"physical":[8,4],"logical":[8,4],"scale120":120}))
        .expect("synthetic visual identity, not native proof")
}

fn command(control: &GroupControl, event: impl FnOnce(FrameContext) -> MemberEvent) {
    command_member(control, 0, event);
}

fn command_member(
    control: &GroupControl,
    index: usize,
    event: impl FnOnce(FrameContext) -> MemberEvent,
) {
    let member = control.snapshot(index).expect("member");
    let current = member.current.expect("bound");
    control
        .command(Message::Member {
            address: member.address,
            event: event(current),
        })
        .expect("manager command");
}

/// Bound, prepared, activated by the manager and with a ready source.
fn active_member() -> (Member, Arc<GroupControl>, Receiver<Value>) {
    let (control, events) = control();
    let mut member = Member::new(
        0,
        Some(group(&control, 0)),
        None,
        None,
        StopToken::default(),
    )
    .expect("member");
    member.visual_state(binding()).expect("visual binding");
    control.prepared(0).expect("source prepared");
    command(&control, |current| MemberEvent::Activate {
        sequence: current.sequence,
        confirmation: current.confirmation,
    });
    member.ready = true;
    member.observe_policy();
    (member, control, events)
}

fn lane(member: &Member, revision: u64) -> LaneSample {
    LaneSample {
        lifetime: member.lifetime,
        generation: member.generation,
        demand: member.demand,
        publication: [7, revision],
    }
}

fn kinds(events: &Receiver<Value>) -> Vec<String> {
    events
        .try_iter()
        .filter_map(|event| event["message"]["kind"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn unmanaged_member_has_no_fence_and_repaints_once_per_geometry() {
    let mut member = Member::new(0, None, None, None, StopToken::default()).expect("member");
    assert!(
        !member.frame_pending(),
        "nothing to show before the source is ready"
    );
    assert!(!member.presentation_allowed());
    member.ready = true;
    member.observe_policy();
    assert!(member.presentation_allowed());
    assert!(member.frame_pending(), "initial content is pending");
    assert!(member.take_repaint());
    assert!(!member.take_repaint(), "one-shot request");
    let frame = lane(&member, 1);
    assert_eq!(member.freeze(frame), Some(None));
    presented(&mut member, frame, true, None).expect("ack");
    assert!(!member.frame_pending(), "static content acknowledged");
    member.continuous = true;
    assert!(member.frame_pending(), "continuous scenes always present");
    member.continuous = false;
    member.resized().expect("resize");
    assert_eq!(member.generation, 2);
    assert!(member.frame_pending() && member.take_repaint());
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 1,
        expected: binding(),
    };
    assert_eq!(
        member.fence(request).expect("unmanaged"),
        wlr_platform::VisualFence::Unsupported
    );
    member.retire();
    assert_eq!(member.generation, 0);
    assert!(member.check_frame().is_err() && member.resized().is_err());
}

#[test]
fn stale_ack_is_a_present_but_does_not_clear_demand() {
    let mut member = Member::new(0, None, None, None, StopToken::default()).expect("member");
    member.ready = true;
    let frame = lane(&member, 1);
    presented(&mut member, frame, false, None).expect("stale ack");
    assert!(
        member.frame_pending(),
        "only the current receipt clears demand"
    );
    presented(&mut member, frame, true, None).expect("current ack");
    assert!(!member.frame_pending());
}

/// Both steps after a native present, in `SharedOutputPresenter::present`
/// order: the manager report, then the acknowledgement of the receipt.
pub(super) fn presented(
    member: &mut Member,
    lane: LaneSample,
    current: bool,
    frozen: Option<FrozenFrame>,
) -> Result<(), RenderError> {
    member.report_present(frozen)?;
    member.acknowledge_present(lane, current)
}

fn present(member: &mut Member, revision: u64) -> FrameContext {
    let frame = lane(member, revision);
    let frozen = member.freeze(frame).expect("allowed").expect("managed");
    let FrozenFrame::Group(sent) = frozen else {
        panic!("expected a group frame");
    };
    presented(member, frame, true, Some(frozen)).expect("present");
    sent.context
}

#[test]
fn policy_edges_after_frame_preparation_skip_the_native_commit() {
    use serde_json::json;

    for edge in ["stop", "pause", "gate", "withdraw"] {
        let (member, control, _events) = active_member();
        let policy = control.commit_policy(0);
        let external_stop = StopToken::default();
        let commit = Some(HeldCommit {
            at: Instant::now(),
            desktop_cap: None,
        });
        assert!(commit_allowed(
            &policy.lock(),
            commit,
            &external_stop,
            &member.output_stop
        ));
        assert!(
            member.freeze(lane(&member, 1)).is_some(),
            "prepare the frame after the hold"
        );
        match edge {
            "stop" => external_stop.stop(),
            "pause" => control
                .set_desktop_pause(
                    1,
                    json!({"A":{"paused":true,"cap":null}}).as_object().unwrap(),
                )
                .expect("pause"),
            "gate" => control.unbound(0).expect("close the presentation gate"),
            "withdraw" => {
                let address = control.snapshot(0).expect("member").address;
                control
                    .request_detach(
                        &address,
                        wlr_platform::VisualWithdrawalRequest {
                            sequence: 7,
                            expected: binding(),
                        },
                    )
                    .expect("withdraw");
            }
            _ => unreachable!(),
        }
        assert_eq!(
            commit_frame(&policy, commit, &external_stop, &member.output_stop, || {
                panic!("{edge} arrived before native present");
            }),
            PresentOutcome::Skipped
        );
    }
}

#[test]
fn pause_publication_completes_during_native_present() {
    use std::sync::mpsc::sync_channel;

    let held = HeldCommit {
        at: Instant::now(),
        desktop_cap: None,
    };
    for commit in [None, Some(held)] {
        let policy = &CommitPolicy::default();
        let stop = StopToken::default();
        assert!(policy.update(|state| state.allowed = true));
        let (updated, publication) = sync_channel(1);
        let outcome = std::thread::scope(|scope| {
            commit_frame(policy, commit, &stop, &stop, || {
                // Start publication only after the final check admitted this frame.
                scope.spawn(move || {
                    let changed = policy.update(|state| state.paused = true);
                    updated.send(changed).expect("report pause publication");
                });
                assert_eq!(
                    publication.recv_timeout(Duration::from_millis(300)),
                    Ok(true),
                    "the pause must be published while the sink is still in present"
                );
            })
        });
        assert_eq!(outcome, PresentOutcome::Presented, "admitted before pause");
        assert_eq!(
            commit_frame(policy, commit, &stop, &stop, || {
                panic!("the next frame must see the pause");
            }),
            PresentOutcome::Skipped,
        );
    }
}

#[test]
fn stalled_native_present_delays_teardown_without_blocking_control() {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};

    const WATCHDOG: Duration = Duration::from_secs(2);
    const PUBLICATION_TIMEOUT: Duration = Duration::from_millis(300);
    const STALL: Duration = Duration::from_millis(150);

    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 7,
        expected: binding(),
    };
    for withdrawal in [Some(request), None] {
        let (mut member, control, events) = active_member();
        let _ = kinds(&events);
        let address = control.snapshot(0).expect("bound member").address;
        let policy = &control.commit_policy(0);
        let output_stop = member.output_stop.clone();
        let _stop_registration = output_stop.register_waker(Waker::from(Arc::new(StopWake {
            platform: Waker::noop().clone(),
            token: output_stop.clone(),
            policy: Arc::clone(policy),
        })));
        let (source, _) = measured_source(1);
        let source = &source;
        source.join(0).expect("join the output slot");
        exchange(&mut source.lock(), &mut member);

        let (entered, presenting) = sync_channel(1);
        let (release, resume) = sync_channel(1);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let outcome = commit_frame(
                    policy,
                    None,
                    &StopToken::default(),
                    &member.output_stop,
                    || {
                        entered.send(()).expect("enter the fake native present");
                        resume
                            .recv_timeout(WATCHDOG)
                            .expect("release the fake sink");
                    },
                );
                assert_eq!(outcome, PresentOutcome::Presented);

                // The Wayland loop takes the request and applies the fence on
                // the output thread, then delivers the native sync receipt there.
                if let Some(request) = withdrawal {
                    assert_eq!(member.take_withdrawal(), Some(request));
                    assert_eq!(
                        member.fence(request).unwrap(),
                        wlr_platform::VisualFence::Fenced
                    );
                    member
                        .withdrawn(wlr_platform::VisualWithdrawalReceipt {
                            request,
                            binding: request.expected,
                        })
                        .expect("deliver the simulated Wayland receipt");
                }
                assert!(member.output_stop.is_stopped(), "the output loop must end");
                detach(&mut member, source).expect("detach on output-thread shutdown");
            });
            presenting
                .recv_timeout(WATCHDOG)
                .expect("native present started");
            let (published, publication) = sync_channel(1);
            let control = &control;
            scope.spawn(move || {
                control
                    .set_desktop_pause(
                        1,
                        serde_json::json!({"A":{"paused":true,"cap":null}})
                            .as_object()
                            .unwrap(),
                    )
                    .expect("publish pause");
                if let Some(request) = withdrawal {
                    control
                        .request_detach(&address, request)
                        .expect("publish withdrawal");
                } else {
                    output_stop.stop();
                    assert!(policy.lock().stopped, "the stop waker published the stop");
                }
                published.send(()).expect("report control publication");
            });
            let published_during_present = publication.recv_timeout(PUBLICATION_TIMEOUT);
            let early_event = events.recv_timeout(STALL);
            let attached = source.lock().slot(0).attached;
            release.send(()).expect("finish the native present");
            assert_eq!(
                published_during_present,
                Ok(()),
                "control is still responsive"
            );
            assert_eq!(
                early_event,
                Err(RecvTimeoutError::Timeout),
                "no early teardown receipt"
            );
            assert!(attached, "slot still attached during native present");
        });

        if withdrawal.is_some() {
            let receipt = events
                .try_recv()
                .expect("withdrawal acknowledged after present");
            assert_eq!(receipt["message"]["kind"], "detached");
        }
        let retirement = events
            .try_recv()
            .expect("retirement reported after present");
        assert_eq!(retirement["event"], "shared-member-unbound");
        assert!(!source.lock().slot(0).attached);
        source.leave(0).expect("retire the source");
    }
}

#[test]
fn native_present_panic_leaves_the_policy_usable() {
    let policy = CommitPolicy::default();
    let stop = StopToken::default();
    policy.update(|state| state.allowed = true);

    let result = std::panic::catch_unwind(|| {
        commit_frame(&policy, None, &stop, &stop, || {
            panic!("native sink panicked")
        })
    });
    assert!(result.is_err());
    assert_eq!(
        commit_frame(&policy, None, &stop, &stop, || {}),
        PresentOutcome::Presented,
        "the panic released the in-flight commit and left the policy lock usable"
    );
}

#[test]
fn a_cancelled_group_frame_preserves_confirmation_of_the_previous_native_present() {
    use serde_json::json;

    let (mut member, control, events) = active_member();
    let _ = kinds(&events);
    present(&mut member, 1);
    assert_eq!(kinds(&events), ["first-present"]);
    let _frozen = member
        .freeze(lane(&member, 2))
        .expect("prepare a newer frame");
    let pause = |revision, paused| {
        control
            .set_desktop_pause(
                revision,
                json!({"A":{"paused":paused,"cap":null}})
                    .as_object()
                    .unwrap(),
            )
            .expect("desktop policy");
    };
    pause(1, true);
    assert_eq!(
        commit_frame(
            &control.commit_policy(0),
            None,
            &StopToken::default(),
            &member.output_stop,
            || panic!("paused output submitted the new frame"),
        ),
        PresentOutcome::Skipped
    );
    member.observe_policy();
    pause(2, false);
    member.observe_policy();
    command(&control, |current| MemberEvent::Confirm {
        sequence: current.sequence,
        confirmation: 1,
    });
    assert!(
        member
            .confirm()
            .expect("confirm the frame the sink actually saw")
    );
    assert_eq!(kinds(&events), ["confirmed-present"]);
    assert_eq!(present(&mut member, 2).confirmation, 1, "retry can present");
    assert_eq!(kinds(&events), ["first-present"]);
}

/// A real member with synthetic source publications and a successful native sink.
#[cfg(target_os = "linux")]
pub(crate) struct StaticGroupMember(Member);

#[cfg(target_os = "linux")]
impl StaticGroupMember {
    pub(crate) fn new(
        control: &Arc<GroupControl>,
        index: usize,
        binding: wlr_platform::VisualBinding,
    ) -> Self {
        let mut member = Member::new(
            index,
            Some(group(control, index)),
            None,
            None,
            control.output_stop(index),
        )
        .expect("test group member");
        member.visual_state(binding).expect("visual binding");
        member.ready = true;
        control.prepared(index).expect("source prepared");
        Self(member)
    }

    /// Runs the member's update and presents only if the platform would have a frame.
    pub(crate) fn update(&mut self, revision: u64) -> (bool, Option<SentFrame>) {
        let member = &mut self.0;
        // A changed revision represents a new demand and its publication.
        member.demand = revision;
        member.observe_policy();
        member.confirm().expect("member update");
        if !member.presentation_allowed() {
            return (false, None);
        }
        let repaint = member.take_repaint();
        let sent = member.frame_pending().then(|| SentFrame {
            lane: lane(member, revision),
            context: present(member, revision),
        });
        (repaint, sent)
    }
}

#[test]
fn static_first_present_is_confirmed_once_after_the_manager_confirms() {
    let (mut member, control, events) = active_member();
    assert!(member.presentation_allowed());
    assert_eq!(kinds(&events), ["visual-state", "prepared"]);
    present(&mut member, 1);
    assert_eq!(kinds(&events), ["first-present"]);
    assert!(!member.confirm().expect("no confirmation yet"));
    // The manager confirms the frame it saw; with no newer frame the next
    // update sends the confirmed present exactly once.
    command(&control, |current| MemberEvent::Confirm {
        sequence: current.sequence,
        confirmation: 1,
    });
    assert!(member.confirm().expect("confirmed"));
    assert!(!member.confirm().expect("already confirmed"));
    assert_eq!(kinds(&events), ["confirmed-present"]);
}

#[test]
fn an_activated_member_reports_each_step_to_its_first_frame_once() {
    use crate::manager::group_control::PresentStep;
    let (member, control, events) = active_member();
    kinds(&events);
    let report = |step| {
        member.reached(step);
        kinds(&events).len()
    };
    assert_eq!(report(PresentStep::Picture), 1);
    assert_eq!(report(PresentStep::Picture), 0);
    assert_eq!(report(PresentStep::Drawn), 1);
    assert_eq!(report(PresentStep::Target), 0, "only forward");
    let activate = |current: FrameContext| MemberEvent::Activate {
        sequence: current.sequence,
        confirmation: current.confirmation,
    };
    command(&control, activate);
    assert_eq!(report(PresentStep::Picture), 1, "a new activation");
    control.unbound(0).expect("the surface went away");
    kinds(&events);
    assert_eq!(report(PresentStep::Drawn), 0, "not activated");
}

#[test]
fn superseded_first_present_requests_one_frame_to_confirm_static_text() {
    use crate::scene_script_live::tests::{Project, load_live, step};

    let script = "export function update(v){ return engine.runtime < 2 ? 'A' : 'B'; }";
    let project = Project::new(serde_json::json!([
        {"text":{"value":"S","script":script},"font":"font.ttf","pointsize":12,"origin":"32 16 0"}
    ]));
    let (_, mut live) = load_live(&project);
    let (mut member, control, events) = active_member();
    assert_eq!(kinds(&events), ["visual-state", "prepared"]);
    assert!(member.presentation_allowed() && member.take_repaint());

    for revision in [1, 2] {
        step(&mut live, revision as f64);
        assert!(live.take_visible_change(), "text change {revision}");
        // Mirror the demand the source publishes for each script change.
        member.demand += 1;
        assert!(member.frame_pending(), "text frame {revision} is pending");
        assert_eq!(present(&mut member, revision).confirmation, 0);
        assert!(!member.frame_pending(), "text frame {revision} was shown");
    }
    assert_eq!(kinds(&events), ["first-present"], "only A was projected");
    step(&mut live, 3.0);
    assert!(!live.take_visible_change(), "B remains on screen");
    assert_eq!(live.frozen(), None);

    let confirm = |current: FrameContext| MemberEvent::Confirm {
        sequence: current.sequence,
        confirmation: 1,
    };
    command(&control, confirm);
    assert!(!member.confirm().expect("A cannot be acknowledged after B"));
    assert!(
        member.frame_pending(),
        "Confirm makes the current frame pending"
    );
    assert!(
        member.take_repaint(),
        "Confirm grants a submission without new content"
    );
    command(&control, confirm);
    assert!(!member.confirm().expect("waiting for the confirmed present"));
    assert!(
        !member.take_repaint(),
        "repeated Confirm does not rearm the request"
    );
    assert!(
        member.frame_pending(),
        "pending until the native present succeeds"
    );
    assert_eq!(present(&mut member, 2).confirmation, 1);
    assert_eq!(
        kinds(&events),
        ["first-present"],
        "B was reported in the confirmed context"
    );
    assert!(
        !member
            .confirm()
            .expect("already presented the confirmed frame")
    );
    assert!(!member.frame_pending() && !member.take_repaint());
}

#[test]
fn continuous_first_present_is_projected_once_per_context() {
    let (mut member, control, events) = active_member();
    let _ = kinds(&events);
    // Every frame freezes its context; only the first present of a context
    // is projected (П5), the rest skip snapshot/clone/classify entirely.
    for revision in 1..=5 {
        assert_eq!(present(&mut member, revision).confirmation, 0);
    }
    assert_eq!(kinds(&events), ["first-present"]);
    command(&control, |current| MemberEvent::Confirm {
        sequence: current.sequence,
        confirmation: 1,
    });
    // A newer frame was already sent, so the old one is not confirmed; the
    // first present of the confirmed context is the manager's confirmation.
    assert!(!member.confirm().expect("newer frame sent"));
    for revision in 6..=8 {
        assert_eq!(present(&mut member, revision).confirmation, 1);
    }
    assert_eq!(kinds(&events), ["first-present"]);
    let sent = control.snapshot(0).expect("member").sent.expect("sent");
    assert_eq!(sent.lane, lane(&member, 8), "every frame is frozen");
}

#[test]
fn ack_of_a_frame_the_manager_did_not_allow_is_never_sent() {
    let (member, control, _events) = active_member();
    member.visual_state_for_test(&control);
    assert!(!member.presentation_allowed());
    assert_eq!(
        member.freeze(lane(&member, 1)),
        None,
        "frame is dropped unpresented"
    );
}

#[test]
fn withdrawal_fences_synchronously_and_only_the_receipt_stops_the_output() {
    let (mut member, control, events) = active_member();
    let _ = kinds(&events);
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 3,
        expected: binding(),
    };
    let address = control.snapshot(0).expect("member").address;
    assert_withdrawal_interrupts_hold(&control.commit_policy(0), || {
        control
            .request_detach(&address, request)
            .expect("manager detach");
    });
    assert!(!member.presentation_allowed());
    assert_eq!(member.take_withdrawal(), Some(request));
    assert_eq!(member.take_withdrawal(), None, "delivered once");
    assert_eq!(
        member.fence(request).expect("held surface fence"),
        wlr_platform::VisualFence::Fenced
    );
    assert_eq!(member.generation, 0);
    assert!(!member.ready && !member.frame_pending() && !member.take_repaint());
    assert!(member.check_frame().is_err(), "no present after the fence");
    assert!(member.resized().is_err(), "no reconfigure after the fence");
    assert!(member.fence(request).is_err(), "fence is permanent");
    assert!(
        !member.output_stop.is_stopped(),
        "surface lives until the receipt"
    );
    member
        .withdrawn(wlr_platform::VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        })
        .expect("actual withdrawal");
    assert!(member.output_stop.is_stopped());
    assert_eq!(kinds(&events), ["detached"]);
}

#[test]
fn desktop_pause_is_applied_from_member_policy() {
    let (mut member, control, _events) = active_member();
    control
        .set_desktop_pause(
            1,
            serde_json::json!({"A": {"paused": true, "cap": null}})
                .as_object()
                .expect("policy"),
        )
        .expect("pause");
    member.observe_policy();
    assert!(member.desktop_paused && !member.active());
    assert!(!member.presentation_allowed() && !member.frame_pending());
    assert!(
        !member.bootstrap_candidate(),
        "requested pause stops bootstrap"
    );
    control
        .set_desktop_pause(
            2,
            serde_json::json!({"A": {"paused": false, "cap": null}})
                .as_object()
                .expect("policy"),
        )
        .expect("resume");
    member.observe_policy();
    assert!(member.active() && member.presentation_allowed());
}

#[test]
fn resuming_a_static_member_requests_one_frame_of_the_same_content() {
    let (mut member, control, _events) = active_member();
    assert!(member.take_repaint() && member.frame_pending());
    present(&mut member, 1);
    command(&control, |current| MemberEvent::Confirm {
        sequence: current.sequence,
        confirmation: 1,
    });
    assert!(member.confirm().expect("existing present is confirmed"));
    assert!(!member.frame_pending() && !member.take_repaint());
    let frame = lane(&member, 1);

    let policy = |revision, paused| {
        control
            .set_desktop_pause(
                revision,
                serde_json::json!({"A": {"paused": paused, "cap": null}})
                    .as_object()
                    .expect("policy"),
            )
            .expect("desktop policy");
    };
    policy(1, true);
    assert!(member.observe_policy());
    assert!(!member.presentation_allowed() && !member.frame_pending() && !member.take_repaint());

    policy(2, false);
    assert!(member.observe_policy());
    assert!(member.presentation_allowed() && member.frame_pending());
    assert!(member.take_repaint());
    assert!(!member.observe_policy() && !member.take_repaint());
    assert!(member.frame_pending(), "pending until the frame is shown");
    assert_eq!(
        lane(&member, 1),
        frame,
        "same surface generation and demand"
    );
    assert_eq!(present(&mut member, 1).confirmation, 1);
    assert!(!member.frame_pending() && !member.take_repaint());
}

/// A measured source with `outputs` slots and its first output's counters.
fn measured_source(outputs: usize) -> (SharedSource, measurement::Output) {
    let now = crate::measurement::kernel_clock()
        .expect("kernel clock")
        .read()
        .expect("clock read")
        .ns();
    let window = [now + 1_000_000_000, now + 2_000_000_000];
    let run = measurement::Run::new(&"a".repeat(64), outputs, window, Duration::from_secs(60))
        .expect("measurement run");
    let output = run.output(0);
    let core = SourceCore::new(super::super::source::SourceSetup {
        started: Instant::now(),
        mode: crate::presentation::Mode::Source,
        management: None,
        control: None,
        properties: None,
        measurement: Some(run),
        caps: vec![60; outputs],
        signals: Arc::new(super::super::source::SourceSignals::default()),
        rate: wlr_control::protocol::PlaybackRate::NORMAL,
        clock: super::super::single::ClockPolicy::GROUP,
    });
    (SharedSource::new(core), output)
}

/// A surface going away (lost, closed, output unplugged) detaches from its
/// slot but keeps the participant: the source neither retires nor counts a
/// lost member, and a new surface of the same output attaches again.
#[test]
fn a_lost_surface_detaches_without_ending_the_group() {
    let (source, output) = measured_source(1);
    source.join(0).expect("participant");
    let mut member = Member::new(0, None, None, None, StopToken::default()).expect("member");
    {
        let mut core = source.lock();
        exchange(&mut core, &mut member);
        assert!(core.slot(0).attached);
    }
    detach(&mut member, &source).expect("surface lost");
    assert!(!source.lock().slot(0).attached);
    assert_eq!(output.member_losses(), 0);
    assert!(source.take_completion().is_none(), "the group still runs");
    let mut reconnected =
        Member::new(0, None, None, None, StopToken::default()).expect("new surface lifetime");
    assert_ne!(
        reconnected.lifetime, member.lifetime,
        "receipts cannot alias"
    );
    exchange(&mut source.lock(), &mut reconnected);
    assert!(source.lock().slot(0).attached);
    source.leave(0).expect("participant ends");
    assert_eq!(output.member_losses(), 1);
    assert!(source.take_completion().is_some());
}

/// Under a poisoned source a detach while unwinding does nothing: a panic
/// there would abort the unwinding thread, and the group falls anyway
/// (решение `shared/poisoned-lock-panics`).
#[test]
fn a_detach_while_unwinding_leaves_a_poisoned_source_alone() {
    let (source, output) = measured_source(1);
    let source = Arc::new(source);
    source.join(0).expect("output");
    let holder = Arc::clone(&source);
    let panicked = std::thread::spawn(move || {
        let _core = holder.lock();
        panic!("output thread failed while holding the source");
    })
    .join();
    assert!(panicked.is_err());
    let unwound = std::thread::spawn({
        let source = Arc::clone(&source);
        move || {
            struct DetachOnUnwind(Member, Arc<SharedSource>);
            impl Drop for DetachOnUnwind {
                fn drop(&mut self) {
                    assert!(detach(&mut self.0, &self.1).is_ok(), "no-op");
                }
            }
            let member = Member::new(0, None, None, None, StopToken::default()).expect("member");
            let _guard = DetachOnUnwind(member, source);
            panic!("output thread failed outside the source lock");
        }
    })
    .join();
    assert!(unwound.is_err(), "unwound without aborting");
    assert_eq!(output.member_losses(), 0);
    assert!(source.take_completion().is_none());
}

/// Two managed participants keep separate protocol state: each binds,
/// is prepared and activated on its own, projects its first present once,
/// and one output's withdrawal and pause leave the other presenting.
#[test]
fn two_managed_members_keep_separate_protocol_state() {
    let (control, events) = control_of(&["A", "B"]);
    let mut members: Vec<_> = (0..2)
        .map(|index| {
            let mut member = Member::new(
                index,
                Some(group(&control, index)),
                None,
                None,
                control.output_stop(index),
            )
            .expect("member");
            member.visual_state(binding()).expect("visual binding");
            control.prepared(index).expect("source prepared");
            command_member(&control, index, |current| MemberEvent::Activate {
                sequence: current.sequence,
                confirmation: current.confirmation,
            });
            member.ready = true;
            member.observe_policy();
            member
        })
        .collect();
    let _ = kinds(&events);
    for member in &mut members {
        assert!(member.active() && member.presentation_allowed());
        for revision in [1, 2] {
            let lane = lane(member, revision);
            let context = member.freeze(lane).expect("allowed");
            presented(member, lane, true, context).expect("presented");
        }
    }
    assert_eq!(
        kinds(&events)
            .iter()
            .filter(|kind| kind.as_str() == "first-present")
            .count(),
        2,
        "one first present per member and context"
    );
    // B is withdrawn: it fences and its loop stops; A keeps presenting.
    let request = wlr_platform::VisualWithdrawalRequest {
        sequence: 3,
        expected: binding(),
    };
    control
        .request_detach(&control.snapshot(1).expect("B").address, request)
        .expect("manager detaches B");
    assert_eq!(members[1].take_withdrawal(), Some(request));
    assert_eq!(
        members[1].fence(request).expect("fence"),
        wlr_platform::VisualFence::Fenced
    );
    members[1]
        .withdrawn(wlr_platform::VisualWithdrawalReceipt {
            request,
            binding: request.expected,
        })
        .expect("actual withdrawal");
    assert!(!members[1].active() && members[1].output_stop.is_stopped());
    assert!(!members[0].output_stop.is_stopped());
    assert!(members[0].take_withdrawal().is_none());
    assert!(members[0].active() && members[0].presentation_allowed());
    // A desktop pause of A is A's alone.
    control
        .set_desktop_pause(
            1,
            serde_json::json!({"A": {"paused": true, "cap": null}, "B": {"paused": false, "cap": null}})
                .as_object()
                .expect("policy"),
        )
        .expect("pause A");
    assert!(members[0].observe_policy(), "A's policy changed");
    assert!(!members[0].active());
    assert!(!members[1].observe_policy(), "B's did not");
    // A cap is per member too and is not a pause: A capped, B at full rate,
    // so the shared source keeps running at the fast member's cadence.
    control
        .set_desktop_pause(
            2,
            serde_json::json!({"A": {"paused": false, "cap": 15}, "B": {"paused": false, "cap": null}})
                .as_object()
                .expect("policy"),
        )
        .expect("cap A");
    members[0].observe_policy();
    assert!(members[0].active() && members[0].presentation_allowed());
    assert_eq!(members[0].desktop_cap(), Some(15));
    assert_eq!(members[1].desktop_cap(), None);
    assert!(
        !control.source_desktop_paused(),
        "a capped member keeps the source"
    );
    assert!(
        control
            .set_desktop_pause(
                3,
                serde_json::json!({"A": {"paused": true, "cap": 15}, "B": {"paused": false, "cap": null}})
                    .as_object()
                    .expect("policy"),
            )
            .is_err(),
        "a paused member cannot carry a cap"
    );
}

impl Member {
    /// Rebinds the visual so the manager withdraws its permission.
    fn visual_state_for_test(&self, control: &GroupControl) {
        let mut changed = binding();
        changed.geometry_revision += 1;
        control.visual(self.index, changed).expect("rebind");
    }
}

/// A member of a Shared group tells the manager where the wallpaper stands on
/// its output, and on no other.
#[test]
fn a_group_member_reports_where_its_wallpaper_stands() {
    let (control, events) = control_of(&["A", "B"]);
    let member = Member::new(
        1,
        Some(group(&control, 1)),
        None,
        None,
        StopToken::default(),
    )
    .expect("group member");
    while events.try_recv().is_ok() {}
    member.desktop_stacking_changed(wlr_platform::DesktopStacking {
        manager: None,
        rule: wlr_platform::StackingRule::AboveBackgrounds,
        held: false,
        budget_spent: true,
    });
    let event = events.try_recv().expect("a report for the manager");
    assert_eq!(event["event"], "shared-member");
    assert_eq!(event["message"]["kind"], "desktop-stacking");
    assert_eq!(event["message"]["member"]["output"], "B");
    assert_eq!(
        event["message"]["data"],
        serde_json::json!({"manager": null, "rule": "above-backgrounds", "held": false,
            "warnings": ["stacking-not-held"]})
    );
    assert!(events.try_recv().is_err(), "one report");
}

/// What `SharedOutputPresenter::frame_interval_changed` forwards: the root
/// reports a member's applied spacing once per change, a repeat sends nothing,
/// and a new surface of the output reports again after the old one went away
/// (decision `groups/frame-interval-protocol-message`).
#[test]
fn applied_frame_interval_is_reported_once_per_change() {
    let unmanaged = Member::new(0, None, None, None, StopToken::default()).expect("member");
    unmanaged.frame_interval_changed(Duration::from_millis(16));

    let (control, events) = control_of(&["A", "B"]);
    let member = Member::new(
        1,
        Some(group(&control, 1)),
        None,
        None,
        StopToken::default(),
    )
    .expect("member");
    let reported = |events: &Receiver<Value>| -> Vec<Value> {
        events
            .try_iter()
            .filter(|event| event["message"]["kind"] == "frame-interval")
            .collect()
    };
    let divisor_two = Duration::from_nanos(13_888_792);
    member.frame_interval_changed(divisor_two);
    let first = reported(&events);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0]["event"], "shared-member");
    assert_eq!(first[0]["request"], 90, "sent by the group root");
    let message = &first[0]["message"];
    assert_eq!(message["member"]["output"], "B");
    assert_eq!(
        message["data"],
        serde_json::json!({"interval_ns": 13_888_792})
    );

    member.frame_interval_changed(divisor_two);
    assert!(
        reported(&events).is_empty(),
        "an unchanged value sends nothing"
    );

    let capped = Duration::from_nanos(33_333_333);
    member.frame_interval_changed(capped);
    let changed = reported(&events);
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["message"]["data"]["interval_ns"], 33_333_333);

    // The manager forgets the spacing with the surface; a new surface
    // lifetime with the same spacing reports it again.
    control.unbound(1).expect("surface gone");
    let reconnected = Member::new(
        1,
        Some(group(&control, 1)),
        None,
        None,
        StopToken::default(),
    )
    .expect("new surface lifetime");
    reconnected.frame_interval_changed(capped);
    assert_eq!(reported(&events).len(), 1);
}

/// The only buffer commit of a Shared surface is the native present of an
/// acquired frame (`OutputSink::present`); the platform's own commits are
/// state-only (initial configure, input region, frame callback, null
/// withdrawal). That present runs behind two gates: the platform attempts a
/// frame only while `presentation_allowed`, and `present` hands the frame to
/// the sink only when `freeze` admits it. Counts the sink presents a burst
/// of attempts would make.
fn buffer_commits(member: &mut Member, attempts: u64) -> usize {
    let mut commits = 0;
    for revision in 1..=attempts {
        if !member.presentation_allowed() || member.check_frame().is_err() || !member.active() {
            continue;
        }
        let frame = lane(member, revision);
        let Some(context) = member.freeze(frame) else {
            continue;
        };
        commits += 1;
        presented(member, frame, true, context).expect("present");
    }
    commits
}

/// Make-before-break (решение `shared/group-make-before-break`): a
/// candidate generation prepares next to the running one, so until the
/// manager's `Activate` its surface must commit no buffer, or it would cover
/// the old wallpaper. Neither gate alone may let a frame through: bound,
/// prepared and with a ready source the member still neither attempts nor
/// freezes a frame. After `Activate` the first frame goes to the sink.
#[test]
fn a_candidate_commits_no_buffer_before_activate() {
    let (control, events) = control();
    let mut member = Member::new(
        0,
        Some(group(&control, 0)),
        None,
        None,
        StopToken::default(),
    )
    .expect("member");
    member.ready = true;
    member.observe_policy();
    assert_eq!(buffer_commits(&mut member, 3), 0, "before visual binding");
    member.visual_state(binding()).expect("visual binding");
    assert_eq!(buffer_commits(&mut member, 3), 0, "bound, not prepared");
    control.prepared(0).expect("source prepared");
    assert!(
        member.active() && member.frame_pending(),
        "ready to present"
    );
    assert_eq!(buffer_commits(&mut member, 3), 0, "prepared, not activated");
    assert!(
        !member.presentation_allowed(),
        "the platform gate holds on its own"
    );
    assert_eq!(
        member.freeze(lane(&member, 1)),
        None,
        "the sink gate holds on its own"
    );
    assert_eq!(kinds(&events), ["visual-state", "prepared"]);
    command(&control, |current| MemberEvent::Activate {
        sequence: current.sequence,
        confirmation: current.confirmation,
    });
    assert_eq!(
        buffer_commits(&mut member, 1),
        1,
        "first frame after Activate"
    );
    assert_eq!(kinds(&events), ["first-present"]);
}
