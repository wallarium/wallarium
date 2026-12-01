//! CPU-only seam controls; no Wayland connection, GPU or runtime visibility claim.
use super::*;
use std::cell::{Cell, RefCell};

struct Fake<'a> {
    events: &'a RefCell<Vec<&'static str>>,
    updates: &'a Cell<usize>,
    fence: VisualFence,
    fail_fence: bool,
}
impl Presenter for Fake<'_> {
    type Error = std::io::Error;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
        panic!("no resize in withdrawal seam")
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
        panic!("no present in withdrawal seam")
    }
    fn fence_visual(&mut self, _: VisualWithdrawalRequest) -> Result<VisualFence, Self::Error> {
        self.events.borrow_mut().push("fence");
        if self.fail_fence {
            Err(std::io::Error::other("fixture fence failure"))
        } else {
            Ok(self.fence)
        }
    }
    fn visual_withdrawn(&mut self, _: VisualWithdrawalReceipt) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("receipt");
        Ok(())
    }
    fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
        self.updates.set(self.updates.get() + 1);
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.events.borrow_mut().push("shutdown");
        Err(std::io::Error::other("separate fixture shutdown failure"))
    }
}
fn active() -> (VisualLifecycle, VisualWithdrawalRequest) {
    let mut lifecycle = VisualLifecycle::new().unwrap();
    lifecycle.new_target().unwrap();
    let binding = lifecycle
        .geometry(SurfaceSize {
            physical: PhysicalSize {
                width: 8,
                height: 8,
            },
            css_size: [8, 8],
            scale120: 120,
        })
        .unwrap()
        .unwrap();
    (
        lifecycle,
        VisualWithdrawalRequest {
            sequence: 41,
            expected: binding,
        },
    )
}
#[test]
fn withdrawal_fences_before_native_commands_and_keeps_update_and_shutdown_separate() {
    let events = RefCell::new(Vec::new());
    let updates = Cell::new(0);
    let mut renderer = Some(Fake {
        events: &events,
        updates: &updates,
        fence: VisualFence::Fenced,
        fail_fence: false,
    });
    let (mut lifecycle, request) = active();
    begin_visual_withdrawal(
        renderer.as_mut().unwrap(),
        &mut lifecycle,
        request,
        || {
            events
                .borrow_mut()
                .extend(["null commit", "same connection sync"]);
        },
        Instant::now,
    )
    .unwrap();
    assert_eq!(
        *events.borrow(),
        ["fence", "null commit", "same connection sync"]
    );
    assert!(lifecycle.fenced());
    assert!(lifecycle.new_target().is_err());
    renderer.as_mut().unwrap().update(Duration::ZERO).unwrap();
    assert_eq!(updates.get(), 1);
    // An actual callback dispatcher performs the proxy check before this matching
    // completion; no receipt is delivered by begin_visual_withdrawal itself.
    let receipt = lifecycle
        .complete(request, Instant::now())
        .unwrap()
        .unwrap();
    renderer
        .as_mut()
        .unwrap()
        .visual_withdrawn(receipt)
        .unwrap();
    assert_eq!(events.borrow().last(), Some(&"receipt"));
    assert!(retire_presenter(&mut renderer).is_err());
    assert!(renderer.is_none());
    assert_eq!(events.borrow().last(), Some(&"shutdown"));
    assert!(lifecycle.fenced());
}
#[test]
fn unsupported_or_failed_presenter_fence_never_issues_native_withdrawal_or_receipt() {
    for (fence, fail_fence) in [
        (VisualFence::Unsupported, false),
        (VisualFence::Fenced, true),
    ] {
        let events = RefCell::new(Vec::new());
        let updates = Cell::new(0);
        let mut renderer = Fake {
            events: &events,
            updates: &updates,
            fence,
            fail_fence,
        };
        let (mut lifecycle, request) = active();
        assert!(
            begin_visual_withdrawal(
                &mut renderer,
                &mut lifecycle,
                request,
                || panic!("must not queue native commands"),
                Instant::now,
            )
            .is_err()
        );
        assert!(lifecycle.fenced());
        assert!(lifecycle.complete(request, Instant::now()).is_err());
        assert_eq!(*events.borrow(), ["fence"]);
    }
}

#[test]
fn withdrawal_diagnostic_distinguishes_actual_expiry_phase_without_changing_receipts() {
    let began = Instant::now();
    for (fence_ms, queued_ms, branch, phase, issued) in [
        (
            201,
            202,
            "after-fence-before-native-issue",
            "FenceReturned",
            false,
        ),
        (5, 201, "after-native-issue", "NativeQueued", true),
    ] {
        let events = RefCell::new(Vec::new());
        let updates = Cell::new(0);
        let mut renderer = Fake {
            events: &events,
            updates: &updates,
            fence: VisualFence::Fenced,
            fail_fence: false,
        };
        let (mut lifecycle, request) = active();
        let mut times = [
            began,
            began + Duration::from_millis(fence_ms),
            began + Duration::from_millis(queued_ms),
        ]
        .into_iter();
        let queued = Cell::new(false);
        let error = begin_visual_withdrawal(
            &mut renderer,
            &mut lifecycle,
            request,
            || queued.set(true),
            || {
                times
                    .next()
                    .expect("exact existing helper clock boundaries")
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("visual withdrawal protocol timeout"));
        assert!(error.contains(&format!("branch={branch} phase={phase}")));
        assert!(error.contains("elapsed_ns=201000000 begin_ns=0"));
        assert!(error.contains(&format!("request={request:?}")));
        assert_eq!(
            queued.get(),
            issued,
            "diagnosis must not issue extra commands"
        );
        assert!(
            lifecycle.complete(request, began).is_err(),
            "expiry stays sticky"
        );
    }

    for received in [false, true] {
        let events = RefCell::new(Vec::new());
        let updates = Cell::new(0);
        let mut renderer = Fake {
            events: &events,
            updates: &updates,
            fence: VisualFence::Fenced,
            fail_fence: false,
        };
        let (mut lifecycle, request) = active();
        let mut times = [
            began,
            began + Duration::from_millis(1),
            began + Duration::from_millis(2),
        ]
        .into_iter();
        let (_, mut diagnostic) = begin_visual_withdrawal(
            &mut renderer,
            &mut lifecycle,
            request,
            || (),
            || times.next().unwrap(),
        )
        .unwrap();
        let mut wrong = request;
        wrong.sequence += 1;
        diagnostic.issued_callback_id = Some(35);
        diagnostic.dispatch_enter(began + Duration::from_millis(3));
        diagnostic.dispatch_return(began + Duration::from_millis(4), true);
        diagnostic.dispatch_enter(began + Duration::from_millis(5));
        diagnostic.raw_done(
            began + Duration::from_millis(6),
            WithdrawalDoneIdentity {
                actual_id: 34,
                pending_id: Some(35),
                proxy_match: false,
                request_match: false,
                actual_request: wrong,
            },
        );
        diagnostic.dispatch_return(began + Duration::from_millis(7), false);
        assert_eq!(diagnostic.dispatch.count, 2);
        assert_eq!(diagnostic.dispatch.first_enter_ns, Some(3_000_000));
        assert_eq!(diagnostic.dispatch.last_enter_ns, Some(5_000_000));
        assert_eq!(diagnostic.dispatch.first_return_ns, Some(4_000_000));
        assert_eq!(diagnostic.dispatch.last_return_ns, Some(7_000_000));
        assert_eq!(diagnostic.dispatch.last_ok, Some(false));
        assert_eq!(diagnostic.raw_done.count, 1);
        assert_eq!(diagnostic.raw_done.first_ns, Some(6_000_000));
        assert_eq!(diagnostic.raw_done.last_ns, Some(6_000_000));
        let identity = diagnostic.raw_done.last.as_ref().unwrap();
        assert_eq!(identity.actual_id, 34);
        assert_eq!(identity.pending_id, Some(35));
        assert_eq!(identity.actual_request, wrong);
        assert!(!identity.proxy_match && !identity.request_match);
        // Equal numeric IDs do not prove equal proxies/connections. Neither
        // individual match grants acceptance or changes the held request.
        for (proxy_match, request_match, actual_request) in
            [(false, true, request), (true, false, wrong)]
        {
            diagnostic.raw_done(
                began + Duration::from_millis(8),
                WithdrawalDoneIdentity {
                    actual_id: 35,
                    pending_id: Some(35),
                    proxy_match,
                    request_match,
                    actual_request,
                },
            );
            assert_eq!(diagnostic.phase, WithdrawalPhase::NativeQueued);
            assert_eq!(diagnostic.request, request);
            assert!(diagnostic.callback_received_ns.is_none());
            assert!(diagnostic.callback_consumed_ns.is_none());
        }
        assert!(
            lifecycle
                .complete(wrong, began + Duration::from_millis(7))
                .unwrap()
                .is_none()
        );
        diagnostic.received(wrong, began + Duration::from_millis(3));
        diagnostic.consumed(request, began + Duration::from_millis(4));
        assert_eq!(diagnostic.phase, WithdrawalPhase::NativeQueued);
        assert!(diagnostic.callback_received_ns.is_none());
        assert!(diagnostic.callback_consumed_ns.is_none());
        if received {
            diagnostic.raw_done(
                began + Duration::from_millis(10),
                WithdrawalDoneIdentity {
                    actual_id: 35,
                    pending_id: Some(35),
                    proxy_match: true,
                    request_match: true,
                    actual_request: request,
                },
            );
            diagnostic.received(request, began + Duration::from_millis(10));
        }
        let at = began + Duration::from_millis(201);
        let reason = lifecycle.expire(at).unwrap_err();
        let error = diagnostic.error("loop-expiry", at, reason).to_string();
        let phase = if received {
            "CallbackReceived"
        } else {
            "NativeQueued"
        };
        assert!(error.contains(&format!("branch=loop-expiry phase={phase}")));
        assert!(error.contains("fence_returned_ns=Some(1000000) native_queued_ns=Some(2000000)"));
        assert!(error.contains("issued_callback_id=Some(35) dispatch(count,first_enter_ns,last_enter_ns,first_return_ns,last_return_ns,last_ok)=(2, Some(3000000), Some(5000000), Some(4000000), Some(7000000), Some(false))"));
        assert!(error.contains(&format!("raw_done_count={}", if received { 4 } else { 3 })));
        assert!(error.contains(&format!("request={request:?}")));
        assert_eq!(diagnostic.raw_done.count, if received { 4 } else { 3 });
        assert_eq!(
            diagnostic.callback_received_ns,
            received.then_some(10_000_000)
        );
        assert!(diagnostic.callback_consumed_ns.is_none());
        assert!(
            lifecycle.complete(request, at).is_err(),
            "received is not a late receipt"
        );
    }

    // Observation also distinguishes successful consumption, without granting it.
    let (mut lifecycle, request) = active();
    lifecycle.begin(request, began).unwrap();
    let mut diagnostic = WithdrawalDiagnostic::new(request, began);
    diagnostic.phase = WithdrawalPhase::NativeQueued;
    diagnostic.received(request, began + Duration::from_millis(10));
    let at = began + Duration::from_millis(11);
    assert!(lifecycle.complete(request, at).unwrap().is_some());
    diagnostic.consumed(request, at);
    assert_eq!(diagnostic.phase, WithdrawalPhase::CallbackConsumed);
    assert_eq!(diagnostic.callback_received_ns, Some(10_000_000));
    assert_eq!(diagnostic.callback_consumed_ns, Some(11_000_000));

    // Saturating counters retain one fixed-size last observation, not an event list.
    diagnostic.dispatch.count = u64::MAX;
    diagnostic.dispatch_enter(began + Duration::from_millis(12));
    assert_eq!(diagnostic.dispatch.count, u64::MAX);
    diagnostic.raw_done.count = u64::MAX;
    diagnostic.raw_done(
        began + Duration::from_millis(12),
        WithdrawalDoneIdentity {
            actual_id: 35,
            pending_id: None,
            proxy_match: false,
            request_match: false,
            actual_request: request,
        },
    );
    assert_eq!(diagnostic.raw_done.count, u64::MAX);
    assert_eq!(diagnostic.phase, WithdrawalPhase::CallbackConsumed);
    assert_eq!(diagnostic.callback_consumed_ns, Some(11_000_000));
}
