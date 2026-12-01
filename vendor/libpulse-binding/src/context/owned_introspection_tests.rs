// Local Wallarium extension, licensed MIT OR Apache-2.0.
// See LICENSE-MIT and LICENSE-APACHE in this crate.

//! Rust-only backend drives the real allocation, receipt and cleanup paths.

use super::*;
use std::ptr;

type Events = Rc<RefCell<Vec<&'static str>>>;
type Callback = Box<dyn FnMut(u32)>;

struct FakeOperation {
    state: Cell<State>,
    callback: Option<extern "C" fn(i32, u32, *mut c_void)>,
    userdata: *mut c_void,
    events: Events,
}

unsafe extern "C" fn state(operation: *const capi::pa_operation) -> State {
    // SAFETY: registration returns a live FakeOperation, retained until unref.
    unsafe { &*operation.cast::<FakeOperation>() }.state.get()
}
unsafe extern "C" fn cancel(operation: *mut capi::pa_operation) {
    // SAFETY: the fake operation remains uniquely owned and all accesses are
    // serialized on this test thread. unref has not consumed its Box yet.
    let operation = unsafe { &mut *operation.cast::<FakeOperation>() };
    operation.events.borrow_mut().push("cancel");
    operation.callback = None;
    operation.userdata = ptr::null_mut();
    operation.state.set(State::Cancelled);
}
unsafe extern "C" fn unref(operation: *mut capi::pa_operation) {
    // SAFETY: QueryOwner consumes the single fake operation reference once,
    // only after disabling pending delivery; no later pointer access occurs.
    let operation = unsafe { Box::from_raw(operation.cast::<FakeOperation>()) };
    operation.events.borrow_mut().push("unref");
}
const SHIM: OperationFunctions = OperationFunctions {
    state,
    cancel,
    unref,
};

extern "C" fn item_callback(eol: i32, value: u32, userdata: *mut c_void) {
    // SAFETY: the fixture registers this exact live callback allocation. The
    // serialized backend clears callback/userdata before owner destruction.
    let state = unsafe { &*userdata.cast::<CallbackState<Callback>>() };
    // This is the same receipt/unwind path used by all native C proxies. Only
    // the conversion of a synthetic u32 item replaces native Info construction.
    state.receive(eol, |callback| callback(value));
}

struct Fixture {
    operation: *mut FakeOperation,
    owner: Option<QueryOwner<Callback>>,
    values: Rc<RefCell<Vec<u32>>>,
    events: Events,
}
impl Fixture {
    fn new(null: bool, synchronous: &[i32], panic_item: bool) -> Self {
        let events = Rc::new(RefCell::new(Vec::new()));
        let values = Rc::new(RefCell::new(Vec::new()));
        let output = Rc::clone(&values);
        let callback: Callback = Box::new(move |value| {
            assert!(!panic_item, "injected item callback failure");
            output.borrow_mut().push(value);
        });
        let mut callback = CallbackState::new(callback);
        let drops = Rc::clone(&events);
        callback.on_drop = Some(Box::new(move || drops.borrow_mut().push("callback_free")));
        let callback = CallbackAllocation::new(callback);
        let mut operation = ptr::null_mut();
        // SAFETY: this backend retains no userdata on null, otherwise returns
        // exactly one FakeOperation reference. It can deliver synchronously while
        // callback storage already exists. All dispatch is local, cancel suppresses
        // delivery, unref consumes its Box, and owner cleanup precedes fixture drop.
        let owner = unsafe {
            QueryOwner::register(callback, SHIM, |userdata| {
                events.borrow_mut().push("register");
                for &eol in synchronous {
                    item_callback(eol, 7, userdata);
                }
                if null {
                    return ptr::null_mut();
                }
                operation = Box::into_raw(Box::new(FakeOperation {
                    state: Cell::new(if synchronous.iter().any(|&eol| eol != 0) {
                        State::Done
                    } else {
                        State::Running
                    }),
                    callback: Some(item_callback),
                    userdata,
                    events: Rc::clone(&events),
                }));
                operation.cast()
            })
        };
        Self {
            operation,
            owner,
            values,
            events,
        }
    }
    fn owner(&self) -> &QueryOwner<Callback> {
        self.owner.as_ref().expect("successful fake registration")
    }
    fn completion(&self) -> Option<bool> {
        self.owner().callback.state().completion.get()
    }
    fn deliver(&mut self, eol: i32) -> bool {
        assert!(self.owner.is_some(), "delivery requires a live owner");
        // SAFETY: the live owner retains this FakeOperation until cleanup; all
        // dispatch is serialized with cancellation on this test thread.
        let operation = unsafe { &mut *self.operation };
        let Some(callback) = operation.callback else {
            return false;
        };
        operation.events.borrow_mut().push("dispatch");
        callback(eol, 42, operation.userdata);
        if eol != 0 {
            operation.callback = None;
            operation.state.set(State::Done);
        }
        true
    }
    fn cancel(&mut self) {
        self.owner.as_mut().expect("live owner").cancel();
    }
    fn cleanup(&mut self) {
        drop(self.owner.take());
    }
    fn assert_freed_once(&self) {
        assert_eq!(
            self.events
                .borrow()
                .iter()
                .filter(|&&e| e == "callback_free")
                .count(),
            1
        );
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[test]
fn owned_introspection_item_then_cancel_retains_item_and_disables_late_delivery() {
    let mut fixture = Fixture::new(false, &[], false);
    assert!(fixture.deliver(0));
    assert_eq!(*fixture.values.borrow(), [42]);
    assert_eq!(
        fixture.completion(),
        None,
        "Item must not complete a list query"
    );
    fixture.cancel();
    fixture.cancel();
    assert!(
        !fixture.deliver(1),
        "cancel must suppress future End callback"
    );
    fixture.cleanup();
    fixture.cleanup();
    fixture.assert_freed_once();
    assert_eq!(
        *fixture.events.borrow(),
        ["register", "dispatch", "cancel", "unref", "callback_free"]
    );
}
#[test]
fn owned_introspection_item_then_end_preserves_item_without_self_free() {
    let mut fixture = Fixture::new(false, &[], false);
    assert!(fixture.deliver(0));
    assert!(fixture.deliver(1));
    assert_eq!(fixture.completion(), Some(true));
    assert_eq!(*fixture.values.borrow(), [42]);
    assert!(!fixture.events.borrow().contains(&"callback_free"));
    fixture.cancel();
    fixture.cleanup();
    fixture.assert_freed_once();
    assert!(
        !fixture.events.borrow().contains(&"cancel"),
        "Done needs only unref"
    );
}
#[test]
fn owned_introspection_error_after_item_is_failure_not_partial_success() {
    for item_first in [false, true] {
        let mut fixture = Fixture::new(false, &[], false);
        if item_first {
            assert!(fixture.deliver(0));
        }
        assert!(fixture.deliver(-1));
        assert_eq!(fixture.completion(), Some(false));
        assert_eq!(fixture.values.borrow().len(), usize::from(item_first));
        fixture.cleanup();
        fixture.assert_freed_once();
    }
}
#[test]
fn owned_introspection_cancel_before_item_suppresses_delivery_and_frees_once() {
    let mut fixture = Fixture::new(false, &[], false);
    fixture.cancel();
    assert!(!fixture.deliver(0));
    assert!(!fixture.deliver(-1));
    assert!(fixture.values.borrow().is_empty());
    fixture.cleanup();
    fixture.assert_freed_once();
}
#[test]
fn owned_introspection_pending_timeout_return_drops_owner_cancel_unref_free() {
    // The caller's deadline/cancel/iterate-error exits all drop this same owner;
    // no operation state or callback receipt is fabricated by a timeout.
    let mut fixture = Fixture::new(false, &[], false);
    assert_eq!(fixture.completion(), None);
    fixture.cleanup();
    fixture.assert_freed_once();
    assert_eq!(
        *fixture.events.borrow(),
        ["register", "cancel", "unref", "callback_free"]
    );
}
#[test]
fn owned_introspection_null_operation_even_after_synchronous_delivery_frees_once() {
    for synchronous in [vec![], vec![0], vec![0, 1], vec![-1]] {
        let mut fixture = Fixture::new(true, &synchronous, false);
        assert!(fixture.owner.is_none());
        fixture.cleanup();
        fixture.assert_freed_once();
        assert_eq!(*fixture.events.borrow(), ["register", "callback_free"]);
    }
}
#[test]
fn owned_introspection_synchronous_registration_callbacks_need_no_operation_handle() {
    for (sequence, completion) in [
        (vec![0], None),
        (vec![0, 1], Some(true)),
        (vec![0, -1], Some(false)),
    ] {
        let mut fixture = Fixture::new(false, &sequence, false);
        assert_eq!(*fixture.values.borrow(), [7]);
        assert_eq!(fixture.completion(), completion);
        fixture.cleanup();
        fixture.assert_freed_once();
    }
}
#[test]
fn owned_introspection_item_panic_is_terminal_failure_and_never_unwinds_c_abi() {
    let mut fixture = Fixture::new(false, &[], true);
    assert!(fixture.deliver(0));
    assert_eq!(fixture.completion(), Some(false));
    assert!(fixture.deliver(1));
    assert_eq!(
        fixture.completion(),
        Some(false),
        "End must not replace panic failure"
    );
    fixture.cleanup();
    fixture.assert_freed_once();
}
#[test]
fn owned_introspection_registration_unwind_reclaims_unpublished_callback_allocation() {
    let freed = Rc::new(Cell::new(0));
    let notify = Rc::clone(&freed);
    let mut callback = CallbackState::new(());
    callback.on_drop = Some(Box::new(move || notify.set(notify.get() + 1)));
    let callback = CallbackAllocation::new(callback);
    let failure = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: this injected registration fails before creating an operation
        // or retaining any userdata. No future callback can access the allocation.
        unsafe { QueryOwner::register(callback, SHIM, |_| panic!("registration failure")) }
    }));
    assert!(failure.is_err());
    assert_eq!(freed.get(), 1);
}
#[test]
fn owned_introspection_raw_allocation_survives_owner_moves() {
    let mut fixture = Fixture::new(false, &[], false);
    let moved = fixture.owner.take().unwrap();
    let mut queue = vec![Box::new(moved)];
    fixture.owner = queue.pop().map(|owner| *owner);
    assert!(fixture.deliver(0));
    assert!(fixture.deliver(1));
    assert_eq!(fixture.completion(), Some(true));
    fixture.cleanup();
    fixture.assert_freed_once();
}

#[test]
fn owned_introspection_native_server_proxy_single_callback_and_null_failure() {
    fn server_item(_: &ServerInfo<'_>) {}
    type ServerCallback = fn(&ServerInfo<'_>);
    let info = capi::pa_server_info {
        user_name: ptr::null(),
        host_name: ptr::null(),
        server_version: ptr::null(),
        server_name: ptr::null(),
        sample_spec: capi::pa_sample_spec {
            format: capi::pa_sample_format_t::S16le,
            rate: 48_000,
            channels: 2,
        },
        default_sink_name: ptr::null(),
        default_source_name: ptr::null(),
        cookie: 0,
        channel_map: capi::pa_channel_map {
            channels: 2,
            map: [capi::pa_channel_position_t::FrontLeft; 32],
        },
    };
    for null in [false, true] {
        let callback: ServerCallback = server_item;
        let allocation = CallbackAllocation::new(CallbackState::new(callback));
        server_callback::<ServerCallback>(
            ptr::null_mut(),
            if null { ptr::null() } else { &info },
            allocation.userdata(),
        );
        assert_eq!(allocation.state().completion.get(), Some(!null));
    }
}

#[test]
fn owned_introspection_native_list_proxies_accept_terminal_null_info() {
    fn sink_item(_: &SinkInfo<'_>) {}
    fn source_item(_: &SourceInfo<'_>) {}
    type SinkCallback = fn(&SinkInfo<'_>);
    type SourceCallback = fn(&SourceInfo<'_>);
    for eol in [-1, 0, 1] {
        let callback: SinkCallback = sink_item;
        let sink = CallbackAllocation::new(CallbackState::new(callback));
        sink_callback::<SinkCallback>(ptr::null_mut(), ptr::null(), eol, sink.userdata());
        assert_eq!(sink.state().completion.get(), Some(eol > 0));
        let callback: SourceCallback = source_item;
        let source = CallbackAllocation::new(CallbackState::new(callback));
        source_callback::<SourceCallback>(ptr::null_mut(), ptr::null(), eol, source.userdata());
        assert_eq!(source.state().completion.get(), Some(eol > 0));
    }
}

#[test]
fn owned_introspection_panic_payload_destructor_cannot_unwind_through_proxy() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct PanickingPayload(Arc<AtomicUsize>);
    impl Drop for PanickingPayload {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
            panic!("injected panic payload destructor");
        }
    }
    let payload_drops = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::clone(&payload_drops);
    let callback: Callback = Box::new(move |_| {
        std::panic::panic_any(PanickingPayload(Arc::clone(&dropped)));
    });
    let freed = Rc::new(Cell::new(0));
    let notify = Rc::clone(&freed);
    let mut state = CallbackState::new(callback);
    state.on_drop = Some(Box::new(move || notify.set(notify.get() + 1)));
    let allocation = CallbackAllocation::new(state);
    item_callback(0, 1, allocation.userdata());
    assert_eq!(allocation.state().completion.get(), Some(false));
    assert_eq!(
        payload_drops.load(Ordering::Relaxed),
        0,
        "caught payload is deliberately forgotten"
    );
    drop(allocation);
    assert_eq!(
        freed.get(),
        1,
        "callback allocation is still destroyed once"
    );
}

fn context_request<F>(callback: F) -> (OwnedContextRequest<F>, Events) {
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut state = CallbackState::new(callback);
    let drops = Rc::clone(&events);
    state.on_drop = Some(Box::new(move || drops.borrow_mut().push("callback_free")));
    let callback = CallbackAllocation::new(state);
    // SAFETY: this registration retains one FakeOperation for the guard. The
    // shim cancels/unrefs on the same test thread and cannot dispatch afterward.
    let owner = unsafe {
        QueryOwner::register(callback, SHIM, |userdata| {
            Box::into_raw(Box::new(FakeOperation {
                state: Cell::new(State::Running),
                callback: None,
                userdata,
                events: Rc::clone(&events),
            }))
            .cast()
        })
    }
    .unwrap();
    (
        OwnedContextRequest {
            owner,
            _local: PhantomData,
        },
        events,
    )
}

fn deliver_context_reply<F>(request: &OwnedContextRequest<F>, callback: impl FnOnce(*mut c_void)) {
    // SAFETY: context_request allocates a live FakeOperation retained by request.
    // Only this shim accesses it while delivering a callback on this thread.
    let operation = unsafe { &mut *request.owner.operation.as_ptr().cast::<FakeOperation>() };
    assert_eq!(operation.state.get(), State::Running);
    operation.events.borrow_mut().push("dispatch");
    callback(operation.userdata);
    operation.userdata = ptr::null_mut();
    operation.state.set(State::Done);
}

#[test]
fn owned_context_request_releases_subscription_acknowledgement_storage_once() {
    for success in [0, 1] {
        let (request, events) = context_request(());
        deliver_context_reply(&request, |userdata| {
            subscribe_callback(ptr::null_mut(), success, userdata);
        });
        assert_eq!(request.completion(), Some(success != 0));
        assert_eq!(*events.borrow(), ["dispatch"]);
        drop(request);
        assert_eq!(*events.borrow(), ["dispatch", "unref", "callback_free"]);
    }
}

#[test]
fn owned_context_request_releases_sink_input_storage_once_after_end_or_error() {
    type SinkInputCallback = Box<dyn FnMut(ListResult<&SinkInputInfo<'_>>)>;
    for eol in [-1, 1] {
        let result = Rc::new(Cell::new(None));
        let received = Rc::clone(&result);
        let callback: SinkInputCallback = Box::new(move |response| {
            received.set(Some(matches!(response, ListResult::End)));
        });
        let (request, events) = context_request(callback);
        deliver_context_reply(&request, |userdata| {
            sink_input_callback::<SinkInputCallback>(ptr::null_mut(), ptr::null(), eol, userdata);
        });
        assert_eq!(result.get(), Some(eol > 0));
        assert_eq!(request.completion(), result.get());
        assert_eq!(*events.borrow(), ["dispatch"]);
        drop(request);
        assert_eq!(*events.borrow(), ["dispatch", "unref", "callback_free"]);
    }
}

#[test]
fn owned_context_request_releases_storage_once_on_cancel_before_reply() {
    let (mut request, events) = context_request(());
    request.cancel();
    request.cancel();
    assert_eq!(request.get_state(), State::Cancelled);
    assert_eq!(request.completion(), None);
    drop(request);
    assert_eq!(*events.borrow(), ["cancel", "unref", "callback_free"]);
}

#[test]
fn owned_context_request_drop_cancels_and_frees_a_pending_reply() {
    let (request, events) = context_request(());
    drop(request);
    assert_eq!(*events.borrow(), ["cancel", "unref", "callback_free"]);
}

#[test]
fn owned_context_request_releases_storage_once_after_disconnect_without_reply() {
    let (request, events) = context_request(());
    // SAFETY: the request still retains this FakeOperation and no callbacks are
    // running. Cancel via the shim directly to model native context unlink.
    unsafe { cancel(request.owner.operation.as_ptr()) };
    assert_eq!(request.get_state(), State::Cancelled);
    assert_eq!(request.completion(), None);
    drop(request);
    assert_eq!(*events.borrow(), ["cancel", "unref", "callback_free"]);
}
