//! CPU fake-owner controls of the actual retirement worker/poll path; no CEF.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
fn owner(text: &str) -> CefInstance {
    let mut owner = super::recovery_tests::inert_owner();
    owner.instance.terminal = None;
    owner.instance.cleanup_failure = None;
    owner.instance.diagnostics = text.as_bytes().to_vec();
    owner
}
fn work(owner: CefInstance) -> RecoveryWork {
    RecoveryWork {
        retired: RetirementDiagnostics::default(),
        owner: Some(owner),
        recipe: None,
        viewport: CefViewport::new([1, 1], 120).unwrap(),
        epoch: 0,
        recreate: false,
    }
}
fn record(text: &str) -> CefRetirementDiagnostics {
    let mut work = work(owner(text));
    let (status, error) = work.run(&AtomicBool::new(false));
    assert!(matches!(status, RecoveryStatus::Stopped));
    assert!(error.is_none());
    assert!(work.owner.is_none());
    work.retired.records.pop_front().unwrap()
}
#[test]
fn actual_worker_retains_snapshot_only_after_stop_and_before_owner_drop() {
    let snapshot = record("first-line\nfinal-line\n");
    assert!(snapshot.diagnostics().contains("first-line"));
    assert!(snapshot.diagnostics().contains("final-line"));
    assert!(snapshot.stderr_complete()); // Fake owner /dev/null, not a native CEF proof.
    assert_eq!(snapshot.stop_error(), None);
    assert_eq!(snapshot.drain_error(), None);
    let mut missing = work(owner("no fake retirement"));
    missing.owner = None;
    missing.run(&AtomicBool::new(false));
    assert!(
        missing.retired.records.is_empty(),
        "absence cannot manufacture a record"
    );
}
#[test]
fn actual_ready_poll_moves_old_retirement_before_clearing_result_and_cancellation() {
    let old = record("old-retired");
    let old_identity = old.identity();
    let mut pending_work = work(owner("new-owner"));
    pending_work.retired.push(old);
    let worker = std::thread::spawn(move || RecoveryResult {
        work: pending_work,
        status: RecoveryStatus::Ready,
        failure: None,
    });
    let mut handle = CefRecovery {
        retired: RetirementDiagnostics::default(),
        worker: Some(worker),
        result: None,
        cancel: Arc::new(AtomicBool::new(false)),
        failure: None,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut next = loop {
        match handle.poll().unwrap() {
            CefRecoveryPoll::Pending => {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            CefRecoveryPoll::Ready(owner) => break Some(*owner),
            other => panic!("{other:?}"),
        }
    };
    assert!(
        handle.result.is_none(),
        "Ready clears result, not its diagnostic record"
    );
    assert_eq!(
        handle.take_retired_diagnostics().unwrap().identity(),
        old_identity
    );
    assert!(handle.take_retired_diagnostics().is_none());
    let mut stop = CefRecovery::stop(&mut next).unwrap();
    stop.cancel();
    loop {
        match stop.poll().unwrap() {
            CefRecoveryPoll::Pending => {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            CefRecoveryPoll::Stopped => break,
            other => panic!("{other:?}"),
        }
    }
    assert!(next.is_none());
    let new = stop.take_retired_diagnostics().unwrap();
    assert_ne!(new.identity().instance(), old_identity.instance());
    assert!(new.diagnostics().contains("new-owner"));
    assert!(stop.take_retired_diagnostics().is_none());
}
#[test]
fn retained_failed_owner_and_cancel_cannot_fake_retirement() {
    let result = RecoveryResult {
        work: work(owner("still-owned")),
        status: RecoveryStatus::Failed,
        failure: Some("retirement unknown".into()),
    };
    let mut handle = CefRecovery {
        retired: RetirementDiagnostics::default(),
        worker: None,
        result: Some(result),
        cancel: Arc::new(AtomicBool::new(false)),
        failure: None,
    };
    handle.cancel();
    for _ in 0..3 {
        assert!(matches!(handle.poll().unwrap(), CefRecoveryPoll::Failed));
        assert!(handle.take_retired_diagnostics().is_none());
        assert!(handle.result.as_ref().unwrap().work.owner.is_some());
    }
    assert!(handle.cancel.load(Ordering::Acquire));
    assert_eq!(handle.failure(), Some("retirement unknown"));
}
#[test]
fn bounded_retirement_queue_preserves_first_latest_and_counts_loss() {
    let mut queue = RetirementDiagnostics::default();
    for index in 0..4 {
        queue.push(record(&format!("retired-{index}")));
    }
    assert_eq!(queue.records.len(), 2);
    assert_eq!(queue.lost, 2);
    assert!(
        queue
            .records
            .front()
            .unwrap()
            .diagnostics()
            .contains("retired-0")
    );
    assert!(
        queue
            .records
            .back()
            .unwrap()
            .diagnostics()
            .contains("retired-3")
    );
    let mut destination = RetirementDiagnostics::default();
    queue.transfer_to(&mut destination);
    assert!(queue.records.is_empty());
    assert_eq!(queue.lost, 0);
    assert_eq!(destination.lost, 2);
    let capped = record(&"😀".repeat(40_000));
    assert!(capped.diagnostics().len() <= 65536);
    assert!(capped.truncated_bytes() > 0);
    assert!(
        capped
            .diagnostics()
            .is_char_boundary(capped.diagnostics().len())
    );
}

#[test]
fn old_record_does_not_identify_new_failed_owner_and_unpainted_owner_keeps_context() {
    let old = record("old owner already retired");
    let old_identity = old.identity();
    let mut new = owner("new still retained");
    new.instance.epoch = 7;
    new.views.open[0].generation = 19;
    let new_identity = new
        .view(crate::CefViewId::FIRST)
        .unwrap()
        .document_state()
        .identity();
    let mut retired = RetirementDiagnostics::default();
    retired.push(old);
    let mut handle = CefRecovery {
        retired,
        worker: None,
        result: Some(RecoveryResult {
            work: work(new),
            status: RecoveryStatus::Failed,
            failure: Some("unknown new retirement".into()),
        }),
        cancel: Arc::new(AtomicBool::new(false)),
        failure: None,
    };
    assert!(matches!(handle.poll().unwrap(), CefRecoveryPoll::Failed));
    assert_eq!(
        handle.take_retired_diagnostics().unwrap().identity(),
        old_identity
    );
    assert_ne!(old_identity.instance(), new_identity.instance());
    assert_eq!(
        handle
            .result
            .as_ref()
            .unwrap()
            .work
            .owner
            .as_ref()
            .unwrap()
            .epoch(),
        7
    );
    assert!(handle.take_retired_diagnostics().is_none());
    // Separate unpainted startup/cancel owner must retain explicit session context.
    let mut unpainted = owner("no copied paint");
    unpainted.instance.epoch = 3;
    unpainted.views.open[0].generation = 11;
    let instance = unpainted.instance.id;
    let mut pending = work(unpainted);
    pending.run(&AtomicBool::new(true));
    let snapshot = pending.retired.records.pop_front().unwrap();
    assert_eq!(snapshot.identity().instance(), instance);
    assert_eq!(snapshot.identity().transport_epoch(), 3);
    assert_eq!(snapshot.identity().viewport_generation(), 11);
    assert_eq!(snapshot.identity().document_revision().get(), 0);
}

#[test]
fn diagnostic_eof_absence_is_unknown_even_after_fake_owner_retirement() {
    use std::os::unix::net::UnixStream;
    let (reader, _held_writer) = UnixStream::pair().unwrap();
    reader.set_nonblocking(true).unwrap();
    let mut fake = owner("bounded partial diagnostics");
    fake.instance.errors = File::from(OwnedFd::from(reader));
    let mut pending = work(fake);
    let (status, error) = pending.run(&AtomicBool::new(false));
    assert!(matches!(status, RecoveryStatus::Stopped) && error.is_none());
    let snapshot = pending.retired.records.pop_front().unwrap();
    assert!(!snapshot.stderr_complete());
    let json = snapshot.into_json();
    assert_eq!(json["stderr_complete"], false);
    assert_eq!(json["unverified_text"], true);
}
