// Local Wallarium extension, licensed MIT OR Apache-2.0.
// See LICENSE-MIT and LICENSE-APACHE in this crate.

//! Thread-confined drain ownership for a standard PulseAudio mainloop.

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::os::raw::c_void;
use std::ptr::NonNull;
use std::rc::Rc;

use super::{State as StreamState, Stream};
use crate::operation::State;

/// Owns one drain operation and its callback storage while borrowing its stream.
///
/// Construct with [`Stream::drain_owned_local`]. This guard is confined to the
/// standard-mainloop thread. Completion is a callback receipt, independent of
/// operation state; `Done` with no receipt is not successful draining.
///
/// Drop cancels a pending operation, unreferences it exactly once, then releases
/// callback storage. It neither dispatches the mainloop nor waits for playback.
///
/// The unique borrow prevents stream destruction while the guard is retained:
///
/// ```compile_fail
/// use libpulse_binding::stream::Stream;
/// fn invalid(mut stream: Stream) {
///     let _guard = unsafe { stream.drain_owned_local() };
///     drop(stream);
/// }
/// ```
///
/// The guard cannot be transferred to another thread:
///
/// ```compile_fail
/// use libpulse_binding::stream::OwnedDrain;
/// fn require_send<T: Send>() {}
/// require_send::<OwnedDrain<'static>>();
/// ```
///
/// The guard cannot be shared between threads:
///
/// ```compile_fail
/// use libpulse_binding::stream::OwnedDrain;
/// fn require_sync<T: Sync>() {}
/// require_sync::<OwnedDrain<'static>>();
/// ```
pub struct OwnedDrain<'a> {
    stream: &'a mut Stream,
    owner: DrainOwner,
    // Stream itself implements Send/Sync; this local guard deliberately does not.
    local: PhantomData<Rc<()>>,
}

impl OwnedDrain<'_> {
    /// Returns the first drain callback result, or `None` before any callback.
    ///
    /// Repeated observation and cancellation never erase a recorded result.
    pub fn completion(&self) -> Option<bool> {
        self.owner.completion()
    }

    /// Returns native operation state without interpreting `Done` as success.
    pub fn get_state(&self) -> State {
        self.owner.get_state()
    }

    /// Cancels a running operation and suppresses future callback delivery.
    ///
    /// Repeated cancellation is harmless. Completed operations remain completed;
    /// their existing callback result is retained. Cancellation does not confirm
    /// playback completion or necessarily stop server-side work.
    pub fn cancel(&mut self) {
        self.owner.cancel();
    }

    /// Returns the borrowed stream's state without releasing its unique borrow.
    pub fn stream_state(&self) -> StreamState {
        self.stream.get_state()
    }

    /// Returns the borrowed stream's last native underflow index, if available.
    pub fn get_underflow_index(&self) -> Option<u64> {
        self.stream.get_underflow_index()
    }
}

impl<'a> OwnedDrain<'a> {
    /// # Safety
    /// The caller upholds the serialization and lifetime contract of
    /// `Stream::drain_owned_local` for the entire lifetime of the returned guard.
    pub(super) unsafe fn new(stream: &'a mut Stream) -> Option<Self> {
        let callback = Box::new(CallbackState::new());
        // SAFETY: the caller guarantees that this live native stream belongs to
        // the same standard-mainloop thread, with no concurrent dispatch/access.
        let owner = unsafe { DrainOwner::start(stream.ptr, callback, NATIVE) }?;
        Some(Self {
            stream,
            owner,
            local: PhantomData,
        })
    }
}

impl Drop for OwnedDrain<'_> {
    fn drop(&mut self) {
        // Explicit Drop keeps the stream borrow live through this guard's
        // destruction, even when the caller never reads the guard again.
        // DrainOwner's field destructor performs cancel/unref/userdata cleanup.
    }
}

impl fmt::Debug for OwnedDrain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnedDrain")
            .field("completion", &self.completion())
            .field("cancelled", &self.owner.cancelled)
            .finish()
    }
}

struct CallbackState {
    result: Cell<Option<bool>>,
    #[cfg(test)]
    on_drop: Option<Box<dyn FnOnce()>>,
}

impl CallbackState {
    fn new() -> Self {
        Self {
            result: Cell::new(None),
            #[cfg(test)]
            on_drop: None,
        }
    }
}

#[cfg(test)]
impl Drop for CallbackState {
    fn drop(&mut self) {
        if let Some(notify) = self.on_drop.take() {
            notify();
        }
    }
}

/// Owns a raw allocation without reintroducing a Box while C retains its pointer.
struct CallbackAllocation {
    pointer: NonNull<CallbackState>,
}

impl CallbackAllocation {
    fn new(callback: Box<CallbackState>) -> Self {
        let pointer = Box::into_raw(callback);
        // SAFETY: Box::into_raw returns a non-null, aligned allocation. Ownership
        // immediately transfers into this guard, whose Drop reconstructs it once.
        Self {
            pointer: unsafe { NonNull::new_unchecked(pointer) },
        }
    }

    fn userdata(&self) -> *mut c_void {
        self.pointer.as_ptr().cast()
    }

    fn completion(&self) -> Option<bool> {
        // SAFETY: this guard retains the raw allocation until serialized cleanup.
        // Only shared references and Cell access are used while native callbacks
        // can refer to it; no Box/exclusive reference is recreated in that period.
        unsafe { self.pointer.as_ref() }.result.get()
    }
}

impl Drop for CallbackAllocation {
    fn drop(&mut self) {
        // SAFETY: this pointer came from exactly one Box::into_raw above, and this
        // unique non-cloneable owner reconstructs it exactly once. On null create
        // the backend retained no userdata; otherwise DrainOwner cancelled and
        // unreferenced the operation before dropping this allocation guard.
        drop(unsafe { Box::from_raw(self.pointer.as_ptr()) });
    }
}

// No user code, allocation, assertions or fallible conversion runs across FFI.
extern "C" fn drain_callback(_: *mut capi::pa_stream, success: i32, userdata: *mut c_void) {
    // SAFETY: DrainOwner passes the original Box::into_raw allocation pointer.
    // No Box or exclusive reference is recreated while callbacks can access it.
    // Serialized cleanup cancels/unrefs before reconstructing the Box to free it;
    // this callback only creates a shared reference and mutates the local Cell.
    let callback = unsafe { &*userdata.cast::<CallbackState>() };
    if callback.result.get().is_none() {
        callback.result.set(Some(success != 0));
    }
}

#[derive(Clone, Copy)]
struct DrainFunctions {
    start: unsafe extern "C" fn(
        *mut capi::pa_stream,
        capi::pa_stream_success_cb_t,
        *mut c_void,
    ) -> *mut capi::pa_operation,
    state: unsafe extern "C" fn(*const capi::pa_operation) -> State,
    cancel: unsafe extern "C" fn(*mut capi::pa_operation),
    unref: unsafe extern "C" fn(*mut capi::pa_operation),
}

const NATIVE: DrainFunctions = DrainFunctions {
    start: capi::pa_stream_drain,
    state: capi::pa_operation_get_state,
    cancel: capi::pa_operation_cancel,
    unref: capi::pa_operation_unref,
};

/// One narrow owner shared with Rust-only ownership shims; not generic Operation.
struct DrainOwner {
    operation: NonNull<capi::pa_operation>,
    callback: Option<CallbackAllocation>,
    functions: DrainFunctions,
    cancelled: bool,
}

impl DrainOwner {
    /// # Safety
    /// `stream` and all function entries must describe one compatible backend.
    /// Start returns either null with no retained userdata or one owned operation
    /// reference. Callbacks run only during serialized local dispatch, never
    /// concurrently with owner access. Cancel prevents all future callbacks;
    /// unref releases exactly the owned reference. These guarantees must hold
    /// through Drop, and native stream/context/mainloop lifetimes must remain valid.
    unsafe fn start(
        stream: *mut capi::pa_stream,
        callback: Box<CallbackState>,
        functions: DrainFunctions,
    ) -> Option<Self> {
        // Convert into a raw owning guard before publishing userdata. Merely
        // preserving a Box's address across moves would not preserve raw alias
        // rights. This guard moves only the raw pointer and keeps RAII cleanup
        // active across null creation and all constructor exits.
        let callback = CallbackAllocation::new(callback);
        let userdata = callback.userdata();
        // SAFETY: our caller supplies a live compatible backend with serialized
        // callbacks. Callback storage stays alive across nullable creation.
        let operation = unsafe { (functions.start)(stream, Some(drain_callback), userdata) };
        let operation = NonNull::new(operation)?;
        Some(Self {
            operation,
            callback: Some(callback),
            functions,
            cancelled: false,
        })
    }

    fn completion(&self) -> Option<bool> {
        self.callback
            .as_ref()
            .and_then(CallbackAllocation::completion)
    }

    fn get_state(&self) -> State {
        // SAFETY: we retain the unique owned operation reference until Drop;
        // construction's local-thread serialization contract remains in force.
        unsafe { (self.functions.state)(self.operation.as_ptr()) }
    }

    fn cancel(&mut self) {
        if !self.cancelled && self.get_state() == State::Running {
            // SAFETY: operation and callback storage are still alive, and cancel
            // runs outside callbacks on the same serialized mainloop thread.
            unsafe { (self.functions.cancel)(self.operation.as_ptr()) };
            self.cancelled = true;
        }
    }
}

impl Drop for DrainOwner {
    fn drop(&mut self) {
        self.cancel();
        // SAFETY: we own exactly one native reference and unref it exactly once.
        // Pending callbacks were cancelled above. Storage remains alive throughout
        // unref, including native operation destruction, then is freed below.
        unsafe { (self.functions.unref)(self.operation.as_ptr()) };
        drop(self.callback.take());
    }
}

#[cfg(test)]
#[path = "owned_drain_tests.rs"]
mod tests;
