//! CoreGraphics display notifications for the macOS output watch (decision
//! `platform/macos-output-watch`). Registration, removal and AppKit screen reads
//! run on the main thread. Reads after a notification are deferred to the main
//! queue so AppKit can update `NSScreen.screens` after the callback returns.
//!
//! **[not verified on a Mac]** Callback delivery and the timing of the screen
//! list update depend on the application's main run loop.

use std::{
    ffi::c_void,
    panic::{self, UnwindSafe},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::Waker,
};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayReconfigurationCallBack,
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback, CGError,
};

use crate::{
    OutputsError, OutputsSnapshot, WatchedOutputs, appkit, appkit_screen,
    output_watch_rules::{self, RefreshGate},
};

const REGISTRATION_FAILED: &str = "display reconfiguration callback not registered";
// CoreGraphics identifies the registration by the function and user-info pointers.
static DISPLAY_CALLBACK: CGDisplayReconfigurationCallBack = Some(display_reconfigured);

struct Shared {
    latest: Mutex<OutputsSnapshot>,
    wake: Option<Waker>,
    gate: RefreshGate,
    stopped: AtomicBool,
    // Only the main thread accesses this flag. While set, CoreGraphics owns a
    // strong reference represented by the raw user_info pointer.
    registered: AtomicBool,
}

/// Owns the display watch. Dropping it stops updates and removes the callback
/// on the main thread without waiting for the main queue.
pub struct OutputWatch {
    shared: Arc<Shared>,
}

impl OutputWatch {
    /// Starts watching displays and wakes `wake`, if present, after each
    /// published change while running. Off the main thread, registration and
    /// the first read are queued, so the snapshot is initially unknown.
    ///
    /// # Errors
    /// Returns [`OutputsError::AppKit`] if registration fails on the main
    /// thread during this call. A queued registration failure is logged and
    /// leaves the snapshot unknown.
    pub fn start(
        wake: Option<Waker>,
        // launchd ends the service with the session.
        _over: impl FnOnce() + Send + 'static,
    ) -> Result<Self, OutputsError> {
        let watch = Self {
            shared: Arc::new(Shared {
                latest: Mutex::new(OutputsSnapshot::default()),
                wake,
                gate: RefreshGate::new(),
                stopped: AtomicBool::new(false),
                registered: AtomicBool::new(false),
            }),
        };
        if let Some(mtm) = MainThreadMarker::new() {
            watch
                .shared
                .register(mtm)
                .map_err(|_| OutputsError::AppKit(REGISTRATION_FAILED))?;
        } else {
            let shared = Arc::clone(&watch.shared);
            on_main_async(move |mtm| {
                if let Err(error) = shared.register(mtm) {
                    eprintln!(
                        "output watch: {REGISTRATION_FAILED} (CoreGraphics error {})",
                        error.0
                    );
                }
            });
        }
        Ok(watch)
    }

    /// The latest snapshot.
    pub fn snapshot(&self) -> OutputsSnapshot {
        self.shared
            .latest
            .lock()
            .expect("output snapshot poisoned")
            .clone()
    }
}

impl Drop for OutputWatch {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        output_watch_rules::publish(
            &mut self.shared.latest.lock().expect("output snapshot poisoned"),
            WatchedOutputs::Unknown,
        );

        if let Some(mtm) = MainThreadMarker::new() {
            self.shared.unregister(mtm);
        } else {
            let shared = Arc::clone(&self.shared);
            // Any queued registration was submitted before this job. If the
            // main queue never drains, its raw reference remains valid.
            on_main_async(move |mtm| shared.unregister(mtm));
        }
    }
}

impl Shared {
    fn register(self: &Arc<Self>, mtm: MainThreadMarker) -> Result<(), CGError> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(());
        }

        let registration = Arc::into_raw(Arc::clone(self));
        // SAFETY: The marker proves this is the main thread. The raw Arc owns
        // a strong reference for CoreGraphics until removal, and the callback
        // catches Rust panics.
        let result = unsafe {
            CGDisplayRegisterReconfigurationCallback(
                DISPLAY_CALLBACK,
                registration.cast_mut().cast(),
            )
        };
        if result != CGError::Success {
            // SAFETY: This pointer came from into_raw and a failed registration
            // leaves the strong reference with us.
            unsafe { drop(Arc::from_raw(registration)) };
            return Err(result);
        }

        self.registered.store(true, Ordering::Relaxed);
        self.refresh(mtm);
        Ok(())
    }

    fn unregister(self: &Arc<Self>, _mtm: MainThreadMarker) {
        if !self.registered.swap(false, Ordering::Relaxed) {
            return;
        }

        let registration = Arc::as_ptr(self);
        // SAFETY: This is the same allocation and callback used in register.
        // The registration still owns its strong reference. The marker proves
        // removal is serialized with callbacks on the main thread.
        let result = unsafe {
            CGDisplayRemoveReconfigurationCallback(DISPLAY_CALLBACK, registration.cast_mut().cast())
        };
        if result != CGError::Success {
            // A later callback may still need the raw pointer.
            return;
        }
        // SAFETY: Successful removal ends CoreGraphics' access. Reclaim
        // exactly the reference created by into_raw for this allocation.
        unsafe { drop(Arc::from_raw(registration)) };
    }

    fn refresh(&self, mtm: MainThreadMarker) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.gate.begin();
        let outputs = appkit_screen::describe(&appkit::screens(mtm));
        let changed = {
            let mut latest = self.latest.lock().expect("output snapshot poisoned");
            // Drop can clear the snapshot while AppKit is reading screens.
            !self.stopped.load(Ordering::Acquire)
                && output_watch_rules::publish(&mut latest, WatchedOutputs::Connected(outputs))
        };
        if changed && let Some(wake) = &self.wake {
            wake.wake_by_ref();
        }
    }
}

/// # Safety
/// CoreGraphics must pass the live `user_info` from this watch's registration.
unsafe extern "C-unwind" fn display_reconfigured(
    _: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    user_info: *mut c_void,
) {
    ignore_unwind(|| {
        if !output_watch_rules::refresh_wanted(flags.0) || MainThreadMarker::new().is_none() {
            return;
        }

        let registration = user_info.cast::<Shared>();
        // SAFETY: CoreGraphics passes the pointer from into_raw. This is the
        // main thread, so removal and release cannot race the callback.
        let shared = unsafe { &*registration };
        // The initial read covers any notifications during registration.
        if shared.stopped.load(Ordering::Acquire)
            || !shared.registered.load(Ordering::Relaxed)
            || !shared.gate.request()
        {
            return;
        }

        // SAFETY: The registration's strong reference keeps the allocation
        // alive here. from_raw takes ownership of the increment for the job.
        let shared = unsafe {
            Arc::increment_strong_count(registration);
            Arc::from_raw(registration)
        };
        on_main_async(move |mtm| shared.refresh(mtm));
    });
}

fn on_main_async(job: impl FnOnce(MainThreadMarker) + Send + UnwindSafe + 'static) {
    // dispatch2 also invokes its job through an FFI callback.
    DispatchQueue::main().exec_async(move || {
        ignore_unwind(move || {
            if let Some(mtm) = MainThreadMarker::new() {
                job(mtm);
            }
        });
    });
}

fn ignore_unwind(job: impl FnOnce() + UnwindSafe) {
    if let Err(payload) = panic::catch_unwind(job) {
        // A custom panic payload can itself panic when dropped.
        std::mem::forget(payload);
    }
}
