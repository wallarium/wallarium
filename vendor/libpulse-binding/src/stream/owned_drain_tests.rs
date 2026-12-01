// Local Wallarium extension, licensed MIT OR Apache-2.0.
// See LICENSE-MIT and LICENSE-APACHE in this crate.

//! Rust-only shims execute the real drain owner, callback and cleanup path.

use super::*;
use std::cell::RefCell;
use std::ptr;

type Events = Rc<RefCell<Vec<&'static str>>>;

struct Request {
    null: bool,
    operation: *mut FakeOperation,
    events: Events,
}

struct FakeOperation {
    state: Cell<State>,
    callback: capi::pa_stream_success_cb_t,
    userdata: *mut c_void,
    events: Events,
}

unsafe extern "C" fn start(
    stream: *mut capi::pa_stream,
    callback: capi::pa_stream_success_cb_t,
    userdata: *mut c_void,
) -> *mut capi::pa_operation {
    // SAFETY: Fixture passes its live Request allocation as this shim's opaque
    // stream pointer. No native C implementation reads or receives this pointer.
    let request = unsafe { &mut *stream.cast::<Request>() };
    if request.null {
        request.events.borrow_mut().push("null");
        return ptr::null_mut();
    }
    request.events.borrow_mut().push("start");
    let operation = Box::new(FakeOperation {
        state: Cell::new(State::Running),
        callback,
        userdata,
        events: Rc::clone(&request.events),
    });
    request.operation = Box::into_raw(operation);
    request.operation.cast()
}

unsafe extern "C" fn state(operation: *const capi::pa_operation) -> State {
    // SAFETY: the owner retains the FakeOperation allocation created by start;
    // this shim only reads it before the exactly-once unref consumes that Box.
    unsafe { &*operation.cast::<FakeOperation>() }.state.get()
}

unsafe extern "C" fn cancel(operation: *mut capi::pa_operation) {
    // SAFETY: start created this FakeOperation; unref has not consumed it yet,
    // and all fixture access is serialized on this test thread.
    let operation = unsafe { &mut *operation.cast::<FakeOperation>() };
    operation.events.borrow_mut().push("cancel");
    operation.callback = None;
    operation.userdata = ptr::null_mut();
    operation.state.set(State::Cancelled);
}

unsafe extern "C" fn unref(operation: *mut capi::pa_operation) {
    // SAFETY: DrainOwner owns the single Box allocation returned by start and
    // invokes this matching shim exactly once, after suppressing pending callback.
    let operation = unsafe { Box::from_raw(operation.cast::<FakeOperation>()) };
    operation.events.borrow_mut().push("unref");
}

const SHIM: DrainFunctions = DrainFunctions {
    start,
    state,
    cancel,
    unref,
};

struct Fixture {
    request: Box<Request>,
    owner: Option<DrainOwner>,
    events: Events,
}

impl Fixture {
    fn new(null: bool) -> Self {
        let events = Rc::new(RefCell::new(Vec::new()));
        let mut request = Box::new(Request {
            null,
            operation: ptr::null_mut(),
            events: Rc::clone(&events),
        });
        let mut callback = Box::new(CallbackState::new());
        let on_drop = Rc::clone(&events);
        callback.on_drop = Some(Box::new(move || on_drop.borrow_mut().push("state_free")));
        // SAFETY: SHIM treats this live Request as an opaque stream and returns
        // exactly one owned FakeOperation or null with no retained callback.
        // cancel clears delivery and unref consumes that allocation exactly once.
        // All shim/callback/owner access remains on this thread, and Request is
        // retained until after owner cleanup in Fixture::drop.
        let owner =
            unsafe { DrainOwner::start((&mut *request as *mut Request).cast(), callback, SHIM) };
        Self {
            request,
            owner,
            events,
        }
    }

    fn owner(&self) -> &DrainOwner {
        self.owner.as_ref().expect("non-null fixture owner")
    }
    fn owner_mut(&mut self) -> &mut DrainOwner {
        self.owner.as_mut().expect("non-null fixture owner")
    }

    fn complete(&mut self, success: bool) -> bool {
        // SAFETY: successful construction allocated this FakeOperation, and the
        // fixture calls completion only while its DrainOwner still retains it.
        let operation = unsafe { &mut *self.request.operation };
        if let Some(callback) = operation.callback.take() {
            operation.events.borrow_mut().push("callback");
            callback(ptr::null_mut(), i32::from(success), operation.userdata);
            operation.state.set(State::Done);
            true
        } else {
            false
        }
    }

    fn cleanup(&mut self) {
        drop(self.owner.take());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[test]
fn owned_drain_null_creation_frees_userdata_once_without_native_cleanup() {
    let mut fixture = Fixture::new(true);
    assert!(fixture.owner.is_none());
    fixture.cleanup();
    fixture.cleanup();
    assert_eq!(*fixture.events.borrow(), vec!["null", "state_free"]);
}

#[test]
fn owned_drain_true_and_false_callbacks_are_retained_without_self_free() {
    for success in [true, false] {
        let mut fixture = Fixture::new(false);
        assert_eq!(fixture.owner().completion(), None);
        assert_eq!(fixture.owner().get_state(), State::Running);
        assert!(fixture.complete(success));
        assert_eq!(fixture.owner().completion(), Some(success));
        assert_eq!(fixture.owner().completion(), Some(success));
        assert_eq!(fixture.owner().get_state(), State::Done);
        assert_eq!(*fixture.events.borrow(), vec!["start", "callback"]);
        fixture.cleanup();
        assert_eq!(
            *fixture.events.borrow(),
            vec!["start", "callback", "unref", "state_free"]
        );
    }
}

#[test]
fn owned_drain_cancel_before_callback_is_idempotent_and_suppresses_delivery() {
    let mut fixture = Fixture::new(false);
    fixture.owner_mut().cancel();
    fixture.owner_mut().cancel();
    assert!(
        !fixture.complete(true),
        "cancel must exclude future callback dispatch"
    );
    assert_eq!(fixture.owner().completion(), None);
    assert_eq!(fixture.owner().get_state(), State::Cancelled);
    fixture.cleanup();
    fixture.cleanup();
    assert_eq!(
        *fixture.events.borrow(),
        vec!["start", "cancel", "unref", "state_free"]
    );
}

#[test]
fn owned_drain_cancel_after_callback_retains_receipt_and_done_classification() {
    for success in [true, false] {
        let mut fixture = Fixture::new(false);
        assert!(fixture.complete(success));
        fixture.owner_mut().cancel();
        fixture.owner_mut().cancel();
        assert_eq!(fixture.owner().completion(), Some(success));
        assert_eq!(fixture.owner().get_state(), State::Done);
        fixture.cleanup();
        assert_eq!(
            *fixture.events.borrow(),
            vec!["start", "callback", "unref", "state_free"]
        );
    }
}

#[test]
fn owned_drain_drop_pending_cancels_then_unrefs_before_freeing_userdata() {
    let mut fixture = Fixture::new(false);
    let events = Rc::clone(&fixture.events);
    fixture.cleanup();
    drop(fixture);
    assert_eq!(
        *events.borrow(),
        vec!["start", "cancel", "unref", "state_free"]
    );
}

#[test]
fn owned_drain_done_without_callback_is_not_success() {
    let mut fixture = Fixture::new(false);
    // SAFETY: the fixture retains the live owned shim operation. This models a
    // terminal operation state with no callback receipt, without native dispatch.
    unsafe { &*fixture.request.operation }
        .state
        .set(State::Done);
    assert_eq!(fixture.owner().get_state(), State::Done);
    assert_eq!(fixture.owner().completion(), None);
    fixture.cleanup();
    assert_eq!(
        *fixture.events.borrow(),
        vec!["start", "unref", "state_free"]
    );
}

#[test]
fn owned_drain_callback_remains_valid_after_raw_owner_moves() {
    let mut fixture = Fixture::new(false);
    let owner = fixture.owner.take().unwrap();
    let moved = Box::new(owner);
    let mut queue = vec![*moved];
    fixture.owner = queue.pop();
    assert_eq!(fixture.owner().completion(), None);
    assert!(fixture.complete(true));
    assert_eq!(fixture.owner().completion(), Some(true));
    fixture.cleanup();
    assert_eq!(
        *fixture.events.borrow(),
        vec!["start", "callback", "unref", "state_free"]
    );
}
