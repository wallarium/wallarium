// Local Wallarium extension, licensed MIT OR Apache-2.0.
// See LICENSE-MIT and LICENSE-APACHE in this crate.

//! Owned callback storage for local introspection and subscription requests.

use super::{Introspector, ServerInfo, SinkInfo, SinkInputInfo, SourceInfo};
use crate::callbacks::ListResult;
use crate::context::{Context, subscribe::InterestMaskSet};
use crate::operation::State;
use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_void};
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::rc::Rc;

/// Owns an introspection operation and callback storage on one mainloop thread.
///
/// Construct with the `*_owned_local` methods on [`Introspector`]. Item callbacks
/// borrow their information only for the call. Completion is separate: list
/// queries require End; Error (including an item callback panic) means failure.
/// A server query completes after its single callback. Callback storage is never
/// self-freed, and Drop cancels, unreferences, then frees it exactly once.
///
/// The guard borrows the introspector, which retains a native context reference.
/// It deliberately cannot be sent or shared, even though Introspector can be.
///
/// ```compile_fail
/// use libpulse_binding::context::introspect::Introspector;
/// fn invalid(mut introspector: Introspector) {
///     let _guard = unsafe { introspector.get_server_info_owned_local(|_| {}) };
///     drop(introspector);
/// }
/// ```
///
/// ```compile_fail
/// use libpulse_binding::context::introspect::OwnedIntrospection;
/// fn require_send<T: Send>() {}
/// require_send::<OwnedIntrospection<'static, fn()>>();
/// ```
///
/// ```compile_fail
/// use libpulse_binding::context::introspect::OwnedIntrospection;
/// fn require_sync<T: Sync>() {}
/// require_sync::<OwnedIntrospection<'static, fn()>>();
/// ```
pub struct OwnedIntrospection<'context, F> {
    _context: &'context mut Introspector,
    owner: QueryOwner<F>,
    _local: PhantomData<Rc<()>>,
}

impl<F> OwnedIntrospection<'_, F> {
    /// Returns `None` while pending, `Some(true)` on End/single-server completion,
    /// or `Some(false)` on Error, null callback information or callback panic.
    /// Cancellation does not fabricate or erase a completion receipt.
    pub fn completion(&self) -> Option<bool> {
        self.owner.callback.state().completion.get()
    }

    /// Cancels a running operation outside callback dispatch, idempotently.
    /// Recorded items and completion remain available to the owner.
    pub fn cancel(&mut self) {
        self.owner.cancel();
    }
}

impl<F> Drop for OwnedIntrospection<'_, F> {
    fn drop(&mut self) {
        // Keep the introspector borrow live through the owner's following field
        // destruction, including cancel/unref and callback allocation release.
    }
}

impl<F> std::fmt::Debug for OwnedIntrospection<'_, F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedIntrospection")
            .field("completion", &self.completion())
            .field("cancelled", &self.owner.cancelled)
            .finish()
    }
}

impl Introspector {
    /// Gets one sink with owned local callback storage and nullable creation.
    ///
    /// `name` selects by name; `None` selects `index`. Returns `None` for a name
    /// containing NUL or failure to create the native operation. The item callback
    /// does not signal completion; poll [`OwnedIntrospection::completion`].
    ///
    /// # Safety
    /// Use a standard nonthreaded mainloop confined to this thread. The mainloop
    /// and connected context must outlive the guard. Registration, mainloop
    /// dispatch, guard access, cancellation, Drop and all related native access
    /// must be serialized on that thread, outside callbacks. Do not access the
    /// guard during dispatch. These rules apply through unwinding and prohibit
    /// threaded mainloops. Never leak the guard or disconnect its context while
    /// retained. The callback must not reenter native dispatch or disconnect it.
    pub unsafe fn get_sink_info_owned_local<F>(
        &mut self,
        name: Option<&str>,
        index: u32,
        callback: F,
    ) -> Option<OwnedIntrospection<'_, F>>
    where
        F: FnMut(&SinkInfo<'_>) + 'static,
    {
        let name = match name {
            Some(name) => Some(CString::new(name).ok()?),
            None => None,
        };
        let context = self.context;
        // SAFETY: the caller guarantees the local dispatch/lifetime contract.
        // Callback allocation precedes registration, including synchronous delivery.
        let owner = unsafe {
            QueryOwner::start(callback, NATIVE, |userdata| match &name {
                Some(name) => capi::pa_context_get_sink_info_by_name(
                    context,
                    name.as_ptr(),
                    Some(sink_callback::<F>),
                    userdata,
                ),
                None => capi::pa_context_get_sink_info_by_index(
                    context,
                    index,
                    Some(sink_callback::<F>),
                    userdata,
                ),
            })
        }?;
        Some(OwnedIntrospection {
            _context: self,
            owner,
            _local: PhantomData,
        })
    }

    /// Gets one source with owned local callback storage and nullable creation.
    ///
    /// Selection, nullable creation and separate item/completion semantics match
    /// [`Self::get_sink_info_owned_local`].
    ///
    /// # Safety
    /// Uphold the entire same-thread, nonthreaded-mainloop, callback nonreentrancy
    /// and native lifetime contract of [`Self::get_sink_info_owned_local`] until
    /// the returned guard has been dropped, including on unwind.
    pub unsafe fn get_source_info_owned_local<F>(
        &mut self,
        name: Option<&str>,
        index: u32,
        callback: F,
    ) -> Option<OwnedIntrospection<'_, F>>
    where
        F: FnMut(&SourceInfo<'_>) + 'static,
    {
        let name = match name {
            Some(name) => Some(CString::new(name).ok()?),
            None => None,
        };
        let context = self.context;
        // SAFETY: the caller guarantees local serialized dispatch and lifetimes;
        // callback allocation remains owned before, during and after registration.
        let owner = unsafe {
            QueryOwner::start(callback, NATIVE, |userdata| match &name {
                Some(name) => capi::pa_context_get_source_info_by_name(
                    context,
                    name.as_ptr(),
                    Some(source_callback::<F>),
                    userdata,
                ),
                None => capi::pa_context_get_source_info_by_index(
                    context,
                    index,
                    Some(source_callback::<F>),
                    userdata,
                ),
            })
        }?;
        Some(OwnedIntrospection {
            _context: self,
            owner,
            _local: PhantomData,
        })
    }

    /// Gets server information with owned local callback storage.
    ///
    /// Returns `None` on native creation failure. The single server callback
    /// records completion after the item callback returns successfully.
    ///
    /// # Safety
    /// Uphold the entire same-thread, nonthreaded-mainloop, callback nonreentrancy
    /// and native lifetime contract of [`Self::get_sink_info_owned_local`] until
    /// the returned guard has been dropped, including on unwind.
    pub unsafe fn get_server_info_owned_local<F>(
        &mut self,
        callback: F,
    ) -> Option<OwnedIntrospection<'_, F>>
    where
        F: FnMut(&ServerInfo<'_>) + 'static,
    {
        let context = self.context;
        // SAFETY: the caller guarantees the local dispatch/lifetime contract;
        // QueryOwner publishes stable owned storage before calling registration.
        let owner = unsafe {
            QueryOwner::start(callback, NATIVE, |userdata| {
                capi::pa_context_get_server_info(context, Some(server_callback::<F>), userdata)
            })
        }?;
        Some(OwnedIntrospection {
            _context: self,
            owner,
            _local: PhantomData,
        })
    }
}

/// Owns a context operation and its callback storage on one standard mainloop thread.
///
/// Drop cancels a running operation, releases its native reference, then frees
/// the callback storage. A context disconnect also cancels any running operation
/// on the native side. The guard retains its reference and storage until Drop,
/// including after the context is destroyed. It is neither Send nor Sync.
pub struct OwnedContextRequest<F> {
    owner: QueryOwner<F>,
    _local: PhantomData<Rc<()>>,
}

impl<F> OwnedContextRequest<F> {
    /// Returns the native operation state. A terminal state may have no reply.
    pub fn get_state(&self) -> State {
        self.owner.get_state()
    }

    /// Returns the subscription acknowledgement or the sink input list's
    /// completion result. A callback panic also records failure.
    pub fn completion(&self) -> Option<bool> {
        self.owner.callback.state().completion.get()
    }

    /// Cancels a running operation, suppressing further callbacks.
    ///
    /// Repeated calls are harmless. The guard retains its storage until Drop.
    pub fn cancel(&mut self) {
        self.owner.cancel();
    }
}

impl<F> std::fmt::Debug for OwnedContextRequest<F> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedContextRequest")
            .field("state", &self.get_state())
            .field("completion", &self.completion())
            .finish()
    }
}

impl Context {
    /// Enables events and records the acknowledgement in the returned guard.
    ///
    /// Returns `None` if libpulse cannot start the request. Use
    /// [`Self::set_subscribe_callback`] to register the ongoing event callback.
    ///
    /// # Safety
    /// Use a standard nonthreaded mainloop. Serialize registration, dispatch,
    /// native context access and guard access, cancel and Drop on its thread,
    /// including during unwinding. Register and use the guard outside callbacks.
    /// Callbacks must not reenter dispatch or disconnect or destroy the context.
    /// Keep the mainloop alive while the native context uses it. Disconnection
    /// and context destruction outside callbacks may precede guard Drop.
    pub unsafe fn subscribe_owned_local(
        &mut self,
        mask: InterestMaskSet,
    ) -> Option<OwnedContextRequest<()>> {
        // SAFETY: the caller serializes access and dispatch on the local mainloop.
        // libpulse returns an owned reference or null with no retained userdata.
        let owner = unsafe {
            QueryOwner::start((), NATIVE, |userdata| {
                capi::pa_context_subscribe(
                    self.ptr,
                    mask.bits(),
                    Some(subscribe_callback),
                    userdata,
                )
            })
        }?;
        Some(OwnedContextRequest {
            owner,
            _local: PhantomData,
        })
    }

    /// Queries one sink input. Returns `None` if libpulse cannot start the request.
    ///
    /// A reply delivers items followed by End or Error. The callback borrows
    /// item data for the duration of the call.
    ///
    /// # Safety
    /// Uphold [`Self::subscribe_owned_local`]'s mainloop and serialization
    /// contract, including the restrictions on callback reentrancy.
    pub unsafe fn get_sink_input_info_owned_local<F>(
        &self,
        index: u32,
        callback: F,
    ) -> Option<OwnedContextRequest<F>>
    where
        F: FnMut(ListResult<&SinkInputInfo<'_>>) + 'static,
    {
        // SAFETY: the caller serializes access and dispatch on the local mainloop.
        // libpulse returns an owned reference or null with no retained userdata.
        let owner = unsafe {
            QueryOwner::start(callback, NATIVE, |userdata| {
                capi::pa_context_get_sink_input_info(
                    self.ptr,
                    index,
                    Some(sink_input_callback::<F>),
                    userdata,
                )
            })
        }?;
        Some(OwnedContextRequest {
            owner,
            _local: PhantomData,
        })
    }

    /// Lists sink inputs. Returns `None` if libpulse cannot start the request.
    ///
    /// A reply delivers items followed by End or Error. The callback borrows
    /// item data for the duration of the call.
    ///
    /// # Safety
    /// Uphold [`Self::subscribe_owned_local`]'s mainloop and serialization
    /// contract, including the restrictions on callback reentrancy.
    pub unsafe fn get_sink_input_info_list_owned_local<F>(
        &self,
        callback: F,
    ) -> Option<OwnedContextRequest<F>>
    where
        F: FnMut(ListResult<&SinkInputInfo<'_>>) + 'static,
    {
        // SAFETY: the caller serializes access and dispatch on the local mainloop.
        // libpulse returns an owned reference or null with no retained userdata.
        let owner = unsafe {
            QueryOwner::start(callback, NATIVE, |userdata| {
                capi::pa_context_get_sink_input_info_list(
                    self.ptr,
                    Some(sink_input_callback::<F>),
                    userdata,
                )
            })
        }?;
        Some(OwnedContextRequest {
            owner,
            _local: PhantomData,
        })
    }
}

struct CallbackState<F> {
    callback: RefCell<F>,
    completion: Cell<Option<bool>>,
    #[cfg(test)]
    on_drop: Option<Box<dyn FnOnce()>>,
}

impl<F> CallbackState<F> {
    fn new(callback: F) -> Self {
        Self {
            callback: RefCell::new(callback),
            completion: Cell::new(None),
            #[cfg(test)]
            on_drop: None,
        }
    }

    // All C proxies use this terminal/item path. A callback panic is a terminal
    // failure, never a silent pending query, and cannot unwind into the C caller.
    fn receive(&self, eol: i32, item: impl FnOnce(&mut F)) {
        if self.completion.get().is_some() {
            return;
        }
        if eol != 0 {
            self.completion.set(Some(eol > 0));
            return;
        }
        if let Err(payload) =
            catch_unwind(AssertUnwindSafe(|| item(&mut self.callback.borrow_mut())))
        {
            self.completion.set(Some(false));
            // An arbitrary panic payload can itself panic on Drop. Forget only
            // that exceptional payload so neither unwind can cross the C ABI.
            std::mem::forget(payload);
        }
    }

    fn fail(&self) {
        self.completion.set(Some(false));
    }
}

#[cfg(test)]
impl<F> Drop for CallbackState<F> {
    fn drop(&mut self) {
        if let Some(notify) = self.on_drop.take() {
            notify();
        }
    }
}

// The guard owns the Box::into_raw allocation until cancel/unref; callbacks only
// borrow it and never free it. Serialized local cancellation suppresses delivery
// before the guard reconstructs exactly one Box, with context/mainloop still live.
struct CallbackAllocation<F> {
    pointer: NonNull<CallbackState<F>>,
}
impl<F> CallbackAllocation<F> {
    fn new(callback: CallbackState<F>) -> Self {
        let pointer = Box::into_raw(Box::new(callback));
        Self {
            pointer: NonNull::new(pointer).expect("Box allocation is non-null"),
        }
    }
    fn userdata(&self) -> *mut c_void {
        self.pointer.as_ptr().cast()
    }
    fn state(&self) -> &CallbackState<F> {
        // SAFETY: the unique raw owner keeps this allocation alive. Owner access
        // and native callbacks are serialized; only shared refs/interior mutation
        // exist until native delivery has stopped and Drop reconstructs the Box.
        unsafe { self.pointer.as_ref() }
    }
}
impl<F> Drop for CallbackAllocation<F> {
    fn drop(&mut self) {
        // SAFETY: this unique owner reconstructs its Box::into_raw allocation
        // once. Null/failed registration retains no callback; on a live operation
        // QueryOwner has cancelled/unreferenced it before this field is dropped.
        drop(unsafe { Box::from_raw(self.pointer.as_ptr()) });
    }
}

#[derive(Clone, Copy)]
struct OperationFunctions {
    state: unsafe extern "C" fn(*const capi::pa_operation) -> State,
    cancel: unsafe extern "C" fn(*mut capi::pa_operation),
    unref: unsafe extern "C" fn(*mut capi::pa_operation),
}
const NATIVE: OperationFunctions = OperationFunctions {
    state: capi::pa_operation_get_state,
    cancel: capi::pa_operation_cancel,
    unref: capi::pa_operation_unref,
};

struct QueryOwner<F> {
    operation: NonNull<capi::pa_operation>,
    callback: CallbackAllocation<F>,
    functions: OperationFunctions,
    cancelled: bool,
}
impl<F> QueryOwner<F> {
    /// # Safety
    /// Registration returns null retaining no userdata, or one owned compatible
    /// operation reference. The callback may run during registration but never
    /// concurrently; all later dispatch/access/cleanup are serialized locally.
    /// Cancel prevents further delivery; unref consumes one owned reference.
    /// The mainloop must outlive native context use, and any context destruction
    /// before owner Drop must detach the operation and disable delivery.
    unsafe fn start(
        callback: F,
        functions: OperationFunctions,
        register: impl FnOnce(*mut c_void) -> *mut capi::pa_operation,
    ) -> Option<Self> {
        // Stable raw allocation is owned before registration: synchronous callbacks
        // use it without relying on an operation handle not yet returned.
        let callback = CallbackAllocation::new(CallbackState::new(callback));
        // SAFETY: start's caller supplies exactly register's backend/lifetime contract.
        unsafe { Self::register(callback, functions, register) }
    }

    /// # Safety
    /// Uphold start's entire registration/backend/serialization/lifetime contract.
    /// Tests enter here with counted storage and a compatible Rust-only backend.
    unsafe fn register(
        callback: CallbackAllocation<F>,
        functions: OperationFunctions,
        register: impl FnOnce(*mut c_void) -> *mut capi::pa_operation,
    ) -> Option<Self> {
        let operation = NonNull::new(register(callback.userdata()))?;
        Some(Self {
            operation,
            callback,
            functions,
            cancelled: false,
        })
    }

    fn get_state(&self) -> State {
        // SAFETY: construction retains one live operation reference and guarantees
        // serialized access outside callbacks, including after native unlink.
        unsafe { (self.functions.state)(self.operation.as_ptr()) }
    }

    fn cancel(&mut self) {
        if !self.cancelled && self.get_state() == State::Running {
            // SAFETY: the operation is retained and callbacks are not executing;
            // the backend contract suppresses every future callback before return.
            unsafe { (self.functions.cancel)(self.operation.as_ptr()) };
            self.cancelled = true;
        }
    }
}
impl<F> Drop for QueryOwner<F> {
    fn drop(&mut self) {
        self.cancel();
        // SAFETY: consume the single reference from successful registration once,
        // after suppressing pending callbacks. Callback storage stays alive through
        // native operation destruction and is freed by its following field Drop.
        unsafe { (self.functions.unref)(self.operation.as_ptr()) };
    }
}

extern "C" fn subscribe_callback(_: *mut capi::pa_context, success: i32, userdata: *mut c_void) {
    // SAFETY: QueryOwner publishes this allocation before registration and
    // retains it across serialized dispatch until the operation is unreferenced.
    let state = unsafe { &*userdata.cast::<CallbackState<()>>() };
    let eol = if success != 0 { 1 } else { -1 };
    state.receive(eol, |_| {});
}

extern "C" fn sink_input_callback<F>(
    _: *mut capi::pa_context,
    info: *const capi::pa_sink_input_info,
    eol: i32,
    userdata: *mut c_void,
) where
    F: FnMut(ListResult<&SinkInputInfo<'_>>),
{
    // SAFETY: QueryOwner published this live allocation for the matching F and
    // retains it through serialized dispatch, cancel and unref.
    let state = unsafe { &*userdata.cast::<CallbackState<F>>() };
    if eol == 0 && info.is_null() {
        state.fail();
        return;
    }
    // Both conversion and the user callback run behind receive's unwind barrier.
    // The item borrow ends before libpulse frees the native data.
    state.receive(0, |callback| match eol.cmp(&0) {
        std::cmp::Ordering::Less => callback(ListResult::Error),
        std::cmp::Ordering::Equal => callback(ListResult::Item(&SinkInputInfo::new_from_raw(info))),
        std::cmp::Ordering::Greater => callback(ListResult::End),
    });
    if eol != 0 {
        state.receive(eol, |_| {});
    }
}

extern "C" fn sink_callback<F>(
    _: *mut capi::pa_context,
    info: *const capi::pa_sink_info,
    eol: i32,
    userdata: *mut c_void,
) where
    F: FnMut(&SinkInfo<'_>),
{
    // SAFETY: registration supplied this exact live allocation, kept until
    // serialized cancel/unref. No Box or exclusive allocation ref is recreated.
    let state = unsafe { &*userdata.cast::<CallbackState<F>>() };
    if eol == 0 && info.is_null() {
        state.fail();
        return;
    }
    state.receive(eol, |callback| {
        // Native item information is valid only during this callback. Conversion
        // and user code both run inside receive's unwind barrier.
        callback(&SinkInfo::new_from_raw(info));
    });
}
extern "C" fn source_callback<F>(
    _: *mut capi::pa_context,
    info: *const capi::pa_source_info,
    eol: i32,
    userdata: *mut c_void,
) where
    F: FnMut(&SourceInfo<'_>),
{
    // SAFETY: the local raw allocation owner outlives registration and all
    // serialized callbacks, then cancel/unref disables future pointer access.
    let state = unsafe { &*userdata.cast::<CallbackState<F>>() };
    if eol == 0 && info.is_null() {
        state.fail();
        return;
    }
    state.receive(eol, |callback| callback(&SourceInfo::new_from_raw(info)));
}
extern "C" fn server_callback<F>(
    _: *mut capi::pa_context,
    info: *const capi::pa_server_info,
    userdata: *mut c_void,
) where
    F: FnMut(&ServerInfo<'_>),
{
    // SAFETY: this is the live CallbackState allocation retained by QueryOwner;
    // registration and dispatch never overlap owner access or destruction.
    let state = unsafe { &*userdata.cast::<CallbackState<F>>() };
    if info.is_null() {
        state.fail();
        return;
    }
    state.receive(0, |callback| callback(&ServerInfo::new_from_raw(info)));
    // Preserve panic failure; otherwise the single server item is terminal.
    state.receive(1, |_| {});
}

#[cfg(test)]
#[path = "owned_introspection_tests.rs"]
mod tests;
