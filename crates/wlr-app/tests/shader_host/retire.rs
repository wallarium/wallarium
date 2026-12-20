//! Retirement of a shader worker whose cleanup the host could not confirm;
//! no worker process runs.
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc,
};
use wlr_content::shader::worker::{CleanupError, ShaderWorkerCleanup};

/// A worker that never confirms its retirement; `dropped` tells whether its
/// owner was let go.
#[derive(Debug)]
struct NeverRetires {
    dropped: Arc<AtomicBool>,
}

impl ShaderWorkerCleanup for NeverRetires {
    fn retry_retire(&mut self, _deadline: Instant) -> std::result::Result<(), CleanupError> {
        Err(CleanupError {
            reason: "direct child not reaped".into(),
        })
    }
}

impl Drop for NeverRetires {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct ConfirmsRetirement(Arc<AtomicUsize>);

impl ShaderWorkerCleanup for ConfirmsRetirement {
    fn retry_retire(&mut self, _deadline: Instant) -> std::result::Result<(), CleanupError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn load_error_after_pool_retirement(load: ContentError) -> ContentError {
    let attempts = Arc::new(AtomicUsize::new(0));
    let result = with_pool_retirement::<()>(
        Err(load),
        Err(Box::new(ConfirmsRetirement(Arc::clone(&attempts)))),
    );

    let result = retire_preparation(
        result,
        None,
        &wlr_platform::StopToken::default(),
        Duration::ZERO,
    )
    .expect("retirement was confirmed")
    .expect_err("initial failure is still reported");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    result
}

#[test]
fn idle_pool_cleanup_preserves_the_load_error_after_retirement() {
    let error = load_error_after_pool_retirement(ContentError::Invalid {
        asset: "scene.json".into(),
        reason: "invalid layer type".into(),
    });
    let ContentError::Invalid { ref asset, .. } = error else {
        panic!("expected the original Invalid error, got {error:?}");
    };
    assert_eq!(asset, "scene.json");
}

#[test]
fn idle_pool_cleanup_preserves_an_unsupported_error_after_retirement() {
    let error = load_error_after_pool_retirement(ContentError::Unsupported {
        asset: "materials/a.json".into(),
        feature: "unsupported blend mode".into(),
    });
    let ContentError::Unsupported { ref asset, .. } = error else {
        panic!("expected the original Unsupported error, got {error:?}");
    };
    assert_eq!(asset, "materials/a.json");
}

#[test]
fn prefetch_cleanup_preserves_the_load_error_with_or_without_idle_pool_cleanup() {
    let pool_attempts = Arc::new(AtomicUsize::new(0));
    let pool_cleanup: Box<dyn ShaderWorkerCleanup> =
        Box::new(ConfirmsRetirement(Arc::clone(&pool_attempts)));

    for (pool_retirement, expected_pool_attempts) in [(Ok(()), 0), (Err(pool_cleanup), 1)] {
        let request_attempts = Arc::new(AtomicUsize::new(0));
        let load = ContentError::ShaderWorkerCleanupUnconfirmed {
            asset: "materials/a.json".into(),
            reason: "speculative shader worker did not exit".into(),
            cleanup: Box::new(ConfirmsRetirement(Arc::clone(&request_attempts))),
            load_error: Some(Box::new(ContentError::Unsupported {
                asset: "materials/a.json".into(),
                feature: "unsupported blend mode".into(),
            })),
        };
        let result = retire_preparation(
            with_pool_retirement::<()>(Err(load), pool_retirement),
            None,
            &wlr_platform::StopToken::default(),
            Duration::ZERO,
        )
        .expect("retirement was confirmed")
        .expect_err("initial failure is still reported");
        let ContentError::Unsupported {
            ref asset,
            ref feature,
        } = result
        else {
            panic!("expected the original Unsupported error, got {result:?}");
        };
        assert_eq!(asset, "materials/a.json");
        assert_eq!(feature, "unsupported blend mode");
        assert_eq!(request_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(pool_attempts.load(Ordering::SeqCst), expected_pool_attempts);
    }
}

#[test]
fn an_unconfirmed_request_cleanup_does_not_skip_the_idle_pool_cleanup() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let load = ContentError::ShaderWorkerCleanupUnconfirmed {
        asset: "shader.frag".into(),
        reason: "request worker did not exit".into(),
        cleanup: Box::new(NeverRetires {
            dropped: Arc::new(AtomicBool::new(false)),
        }),
        load_error: None,
    };
    let PreparationResult::CleanupUnconfirmed {
        asset,
        reason,
        mut cleanup,
        ..
    } = with_pool_retirement::<()>(
        Err(load),
        Err(Box::new(ConfirmsRetirement(Arc::clone(&attempts)))),
    )
    else {
        panic!("both owners must follow recovery");
    };

    assert_eq!(asset, "shader.frag");
    assert!(reason.contains("request worker did not exit"), "{reason}");
    assert!(cleanup.retry_retire(Instant::now()).is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

/// A worker that never confirms its cleanup ends the wait within the bound:
/// the manager hears `cleanup-unconfirmed`, the caller gets an error that
/// says so, and the owner stays retained rather than dropped.
#[test]
fn an_unconfirmed_cleanup_ends_the_wait_reported_and_retained() {
    let dropped = Arc::new(AtomicBool::new(false));
    let unconfirmed = wlr_content::ContentError::ShaderWorkerCleanupUnconfirmed {
        asset: "shaders/a.frag".into(),
        reason: "worker did not exit".into(),
        cleanup: Box::new(NeverRetires {
            dropped: Arc::clone(&dropped),
        }),
        load_error: Some(Box::new(ContentError::Unsupported {
            asset: "materials/a.json".into(),
            feature: "unsupported blend mode".into(),
        })),
    };
    let (control, events) = WorkerControl::for_test(crate::manager::Ticket {
        request: 1,
        connection: 1,
    });
    let (done, outcome) = mpsc::channel();
    // On its own thread: without the bound this call never returns.
    thread::spawn(move || {
        let stop = wlr_platform::StopToken::default();
        let result = retire_preparation(
            with_pool_retirement::<()>(Err(unconfirmed), Ok(())),
            Some(&control),
            &stop,
            Duration::from_millis(200),
        );
        let _ = done.send(
            result
                .map(|inner| inner.is_ok())
                .map_err(|e| format!("{e:#}")),
        );
    });
    let result = outcome
        .recv_timeout(Duration::from_secs(10))
        .expect("the unconfirmed retirement wait is bounded");
    let error = result.expect_err("an unconfirmed retirement is an error");
    assert!(
        error.contains("cleanup unconfirmed") && error.contains("shaders/a.frag"),
        "{error}"
    );
    let event = events.try_recv().expect("the manager is told");
    assert_eq!(event["event"], "cleanup-unconfirmed");
    assert_eq!(event["error"], "worker did not exit");
    assert!(
        !dropped.load(Ordering::SeqCst),
        "the unconfirmed owner is retained, not dropped"
    );
}
