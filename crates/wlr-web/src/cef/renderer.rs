//! Renderer-thread Wallpaper Engine bindings. No V8 handle crosses threads.
use std::cell::RefCell;
use std::mem;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::generated::*;
use super::helper::{callback, text};
use super::refs::Ref;
use crate::cef_media::{Kind as MediaKind, Snapshot as MediaSnapshot};
use crate::cef_media_state::{Due, Listeners as MediaListeners, Ticket as MediaTicket};
use crate::cef_personal::{Contents, WordsStopped};

pub(super) const MESSAGE: &str = "wlr.audio.v1";

struct Registration {
    context: Ref<cef_v8_context_t>,
    activity_witness: Option<Ref<cef_v8_value_t>>,
    listener: Option<Ref<cef_v8_value_t>>,
    context_id: i32,
    generation: u64,
    last_sequence: u64,
    property_document: u64,
    property_applied: u64,
    import_bridge_ready: bool,
    general_applied: Option<(u64, u32)>,
    general_document: u64,
    media: MediaListeners<Ref<cef_v8_value_t>>,
}
/// The live main-frame context of each browser this renderer process hosts, keyed by
/// `cef_browser_t::get_identifier`. Chromium may place several views of one instance
/// (one origin) in one renderer process; each browser keeps its own registration, at
/// most `MAX_VIEWS` of them.
struct Registrations(Vec<(i32, Registration)>);
thread_local! {
    static REGISTRATIONS: RefCell<Registrations> =
        const { RefCell::new(Registrations(Vec::new())) };
    static CONTEXT_SEQUENCE: RefCell<i32> = const { RefCell::new(0) };
}

/// # Safety
/// `browser` is null or a live CEF browser borrowed for this renderer-thread call.
unsafe fn browser_id(browser: *mut cef_browser_t) -> Option<i32> {
    if browser.is_null() {
        return None;
    }
    // SAFETY: caller guarantees a live generated browser; get_identifier reads a
    // scalar and transfers no reference.
    unsafe { (*browser).get_identifier.map(|call| call(browser)) }
}

/// Runs `work` on the registration of `browser`, if that browser has one. `work` must
/// not run authored script: it only reads, updates or retains registration state.
fn with_registration<T>(browser: i32, work: impl FnOnce(Option<&mut Registration>) -> T) -> T {
    REGISTRATIONS.with(|state| {
        let mut state = state.borrow_mut();
        work(
            state
                .0
                .iter_mut()
                .find(|(id, _)| *id == browser)
                .map(|(_, registration)| registration),
        )
    })
}

/// A new main-frame context replaces the registration of its browser only.
///
/// At most `MAX_VIEWS` browsers have a registration. The helper keeps a closed view's
/// place until CEF reported `OnBeforeClose` for its browser, and only then may the host
/// create the next view: by then the browser process has destroyed the old frame and
/// sent its teardown to this renderer over the same ordered IPC channel that later
/// carries the next browser's navigation, so the old context is released (or the old
/// browser destroyed) before the next browser's context is created here. A browser
/// beyond the limit therefore means a broken invariant: abort.
fn register_context(browser: i32, registration: Registration) {
    let replaced = REGISTRATIONS.with(|state| {
        let mut state = state.borrow_mut();
        if let Some((_, current)) = state.0.iter_mut().find(|(id, _)| *id == browser) {
            return Some(mem::replace(current, registration));
        }
        if state.0.len() >= crate::cef_ipc::MAX_VIEWS {
            std::process::abort();
        }
        state.0.push((browser, registration));
        None
    });
    // V8 handles of the replaced context are released outside the registry borrow.
    drop(replaced);
}

#[repr(C)]
struct Root<T> {
    table: T,
    references: AtomicUsize,
    api: *const CefApi,
    /// The roots its getters give out: of the app, its renderer and browser handlers.
    others: [*mut cef_base_ref_counted_t; 2],
}
unsafe extern "C" fn retain<T>(base: *mut cef_base_ref_counted_t) {
    // SAFETY: callback is registered only for this exact stable Root<T>, whose table
    // and generated base both start at offset zero; CEF holds a reference during call.
    let root = unsafe { &*base.cast::<Root<T>>() };
    if root.references.fetch_add(1, Ordering::Relaxed) >= isize::MAX as usize {
        std::process::abort();
    }
}
unsafe extern "C" fn release<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: same typed stable callback object contract as retain.
    let root = unsafe { &*base.cast::<Root<T>>() };
    match root.references.fetch_sub(1, Ordering::AcqRel) {
        0 => std::process::abort(),
        1 => {
            // SAFETY: last reference to one Box::into_raw allocation; only Rust POD
            // state is destroyed here, with no V8/native calls from an arbitrary thread.
            unsafe { drop(Box::from_raw(base.cast::<Root<T>>())) };
            1
        }
        _ => 0,
    }
}
unsafe extern "C" fn one<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: typed stable callback object as above, count is atomic.
    i32::from(
        unsafe { &*base.cast::<Root<T>>() }
            .references
            .load(Ordering::Acquire)
            == 1,
    )
}
unsafe extern "C" fn any<T>(base: *mut cef_base_ref_counted_t) -> i32 {
    // SAFETY: typed stable callback object as above, count is atomic.
    i32::from(
        unsafe { &*base.cast::<Root<T>>() }
            .references
            .load(Ordering::Acquire)
            > 0,
    )
}
fn base<T>() -> cef_base_ref_counted_t {
    cef_base_ref_counted_t {
        size: mem::size_of::<T>(),
        add_ref: Some(retain::<T>),
        release: Some(release::<T>),
        has_one_ref: Some(one::<T>),
        has_at_least_one_ref: Some(any::<T>),
    }
}

/// Root tables are retained through execute_process and, in browser process, shutdown.
/// Their destruction checks the callback barrier before dropping the loaded library.
pub(super) struct Renderer<'a> {
    app: *mut Root<cef_app_t>,
    browser: *mut Root<cef_browser_process_handler_t>,
    render: *mut Root<cef_render_process_handler_t>,
    handler: *mut Root<cef_v8_handler_t>,
    _api: &'a CefApi,
}
impl<'a> Renderer<'a> {
    pub fn new(api: &'a CefApi) -> Self {
        // SAFETY: generated C callback tables have valid all-null defaults; required
        // bases and callbacks are installed before the immutable tables are published.
        let (mut app, mut browser, mut render, mut handler): (
            cef_app_t,
            cef_browser_process_handler_t,
            cef_render_process_handler_t,
            cef_v8_handler_t,
        ) = unsafe { (mem::zeroed(), mem::zeroed(), mem::zeroed(), mem::zeroed()) };
        app.base = base::<cef_app_t>();
        app.get_render_process_handler = Some(get_handler);
        app.get_browser_process_handler = Some(get_browser_handler);
        browser.base = base::<cef_browser_process_handler_t>();
        browser.on_before_child_process_launch = Some(super::browser_process::before_child_launch);
        render.base = base::<cef_render_process_handler_t>();
        render.on_context_created = Some(context_created);
        render.on_context_released = Some(context_released);
        render.on_browser_destroyed = Some(browser_destroyed);
        render.on_process_message_received = Some(message_received);
        handler.base = base::<cef_v8_handler_t>();
        handler.execute = Some(register);
        let handler = Box::into_raw(Box::new(Root {
            table: handler,
            references: AtomicUsize::new(1),
            api,
            others: [ptr::null_mut(); 2],
        }));
        let render = Box::into_raw(Box::new(Root {
            table: render,
            references: AtomicUsize::new(1),
            api,
            others: [handler.cast(), ptr::null_mut()],
        }));
        let browser = Box::into_raw(Box::new(Root {
            table: browser,
            references: AtomicUsize::new(1),
            api,
            others: [ptr::null_mut(); 2],
        }));
        let app = Box::into_raw(Box::new(Root {
            table: app,
            references: AtomicUsize::new(1),
            api,
            others: [render.cast(), browser.cast()],
        }));
        Self {
            app,
            browser,
            render,
            handler,
            _api: api,
        }
    }
    /// Transfers one additional reference for a by-value CefRefPtr app parameter.
    pub fn app(&self) -> *mut cef_app_t {
        // SAFETY: the Rust root keeps this immutable table alive; the native CAPI
        // adapter consumes the additional reference via CToCpp::Wrap.
        unsafe {
            retain::<cef_app_t>(self.app.cast());
        }
        self.app.cast()
    }
}
impl Drop for Renderer<'_> {
    fn drop(&mut self) {
        // SAFETY: native execute/shutdown completed before this owner is dropped.
        // All tables retain their Rust root; foreign refs or surviving V8 handles mean
        // no callback barrier, so abort instead of unloading the native library.
        unsafe {
            if (*self.app).references.load(Ordering::Acquire) != 1
                || (*self.browser).references.load(Ordering::Acquire) != 1
                || (*self.render).references.load(Ordering::Acquire) != 1
                || (*self.handler).references.load(Ordering::Acquire) != 1
                || REGISTRATIONS.with(|state| !state.borrow().0.is_empty())
            {
                std::process::abort();
            }
            release::<cef_app_t>(self.app.cast());
            release::<cef_browser_process_handler_t>(self.browser.cast());
            release::<cef_render_process_handler_t>(self.render.cast());
            release::<cef_v8_handler_t>(self.handler.cast());
        }
    }
}
unsafe extern "C" fn get_handler(this: *mut cef_app_t) -> *mut cef_render_process_handler_t {
    callback(|| {
        // SAFETY: stable app root and stable render root survive all native callbacks.
        unsafe {
            let root = &*this.cast::<Root<cef_app_t>>();
            retain::<cef_render_process_handler_t>(root.others[0]);
            root.others[0].cast()
        }
    })
}
unsafe extern "C" fn get_browser_handler(
    this: *mut cef_app_t,
) -> *mut cef_browser_process_handler_t {
    callback(|| {
        // SAFETY: stable app root and stable browser root survive all native callbacks.
        unsafe {
            let root = &*this.cast::<Root<cef_app_t>>();
            retain::<cef_browser_process_handler_t>(root.others[1]);
            root.others[1].cast()
        }
    })
}
/// The release of strings CEF gives to a callback of the browser handler.
///
/// # Safety
/// `this` is the live handler root of [`Renderer`].
pub(super) unsafe fn free_string(
    this: *mut cef_browser_process_handler_t,
) -> unsafe extern "C" fn(cef_string_userfree_utf16_t) {
    // SAFETY: the root and the API it points to outlive every native callback.
    unsafe {
        let root = &*this.cast::<Root<cef_browser_process_handler_t>>();
        (*root.api).cef_string_userfree_utf16_free
    }
}
unsafe extern "C" fn context_created(
    this: *mut cef_render_process_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    context: *mut cef_v8_context_t,
) {
    callback(|| {
        // SAFETY: CEF invokes this on the renderer thread with the context entered and
        // callback-borrowed frame/context. Every returned CEF object is an owned ref.
        unsafe {
            let _browser_owner = Ref::owned(browser);
            let _frame_owner = Ref::owned(frame);
            let Some(context_ref) = Ref::owned(context) else {
                return;
            };
            let Some(browser) = browser_id(browser) else {
                return;
            };
            if frame.is_null()
                || context.is_null()
                || !(*frame).is_main.is_some_and(|call| call(frame) != 0)
            {
                return;
            }
            let root = &*this.cast::<Root<cef_render_process_handler_t>>();
            let api = &*root.api;
            let Some(global) = (*context)
                .get_global
                .and_then(|call| Ref::owned(call(context)))
            else {
                return;
            };
            let (_name_buffer, name) = text("wallpaperRegisterAudioListener");
            retain::<cef_v8_handler_t>(root.others[0]);
            let Some(function) = Ref::owned((api.cef_v8_value_create_function)(
                &name,
                root.others[0].cast(),
            )) else {
                return;
            };
            let Some(set) = global.set_value_bykey else {
                return;
            };
            if set(global.ptr(), &name, function.retained().transfer(), 0) == 0 {
                return;
            }
            for kind in MediaKind::ALL {
                let (_buffer, name) = text(kind.name());
                retain::<cef_v8_handler_t>(root.others[0]);
                if let Some(function) = Ref::owned((api.cef_v8_value_create_function)(
                    &name,
                    root.others[0].cast(),
                )) {
                    set(global.ptr(), &name, function.transfer(), 0);
                }
            }
            let _ = super::media_v8::install_constants(&context_ref, &global);
            let context_id = CONTEXT_SEQUENCE.with(|sequence| {
                let mut sequence = sequence.borrow_mut();
                *sequence = sequence
                    .checked_add(1)
                    .unwrap_or_else(|| std::process::abort());
                *sequence
            });
            // No authored code/data interpolation: only the fixed native factory
            // runs here, before registering a context for property invocation.
            let import_bridge_ready = super::import_image::install(api, &context_ref).is_ok();
            let activity_witness = super::activity_v8::install(&context_ref).ok();
            retain::<cef_v8_handler_t>(root.others[0]);
            let _ = super::trusted_listener::install(
                api,
                &context_ref,
                root.others[0].cast(),
                super::graphics_v8::REPORT,
                super::graphics_v8::SOURCE,
                "wlr-internal:graphics-lost-v1",
            );
            retain::<cef_v8_handler_t>(root.others[0]);
            let _ = super::trusted_listener::install(
                api,
                &context_ref,
                root.others[0].cast(),
                super::page_call::REPORT,
                include_str!("page_problems.js"),
                "wlr-internal:page-problems-v1",
            );
            register_context(
                browser,
                Registration {
                    activity_witness,
                    context: context_ref,
                    listener: None,
                    context_id,
                    generation: 0,
                    last_sequence: 0,
                    property_document: 0,
                    property_applied: 0,
                    import_bridge_ready,
                    general_applied: None,
                    general_document: 0,
                    media: MediaListeners::default(),
                },
            );
            send(
                api,
                frame,
                Envelope {
                    kind: 0,
                    context: context_id,
                    renderer_pid: std::process::id() as i32,
                    generation: 0,
                    sequence: 0,
                    available: false,
                    delay_ms: 0,
                },
                None,
            );
        }
    });
}
unsafe extern "C" fn context_released(
    this: *mut cef_render_process_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    context: *mut cef_v8_context_t,
) {
    callback(|| {
        // SAFETY: callback refcounted arguments transfer one reference each;
        // retained V8 state is cleared before these callback references leave scope.
        let (_browser_owner, _frame_owner, _context_owner) =
            unsafe { (Ref::owned(browser), Ref::owned(frame), Ref::owned(context)) };
        // SAFETY: the callback reference above keeps the browser live for this call.
        let Some(browser) = (unsafe { browser_id(browser) }) else {
            return;
        };
        // Only the registration of this browser is released, and only for its context.
        let released = REGISTRATIONS.with(|state| {
            let mut state = state.borrow_mut();
            let index = state.0.iter().position(|(id, registration)| {
                *id == browser
                    // SAFETY: callback-borrowed context and our retained context are
                    // both live on this renderer thread; is_same needs no entry.
                    && unsafe {
                        registration.context.is_same.is_some_and(|call| {
                            call(
                                registration.context.ptr(),
                                Ref::borrowed(context)
                                    .unwrap_or_else(|| std::process::abort())
                                    .transfer(),
                            ) != 0
                        })
                    }
            })?;
            Some(state.0.swap_remove(index).1)
        });
        if let Some(old) = released {
            let context_id = old.context_id;
            drop(old);
            // SAFETY: callback retains frame and handler/API through this
            // renderer-thread call; no V8 reference or RefCell borrow escapes.
            unsafe {
                if !frame.is_null() && (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                    let api = &*(*this.cast::<Root<cef_render_process_handler_t>>()).api;
                    let _ = super::general_ipc::send(
                        api,
                        frame,
                        super::general_ipc::Message::Released {
                            context: context_id,
                            process: std::process::id() as i32,
                        },
                    );
                }
            }
        }
    });
}
unsafe extern "C" fn browser_destroyed(
    _: *mut cef_render_process_handler_t,
    browser: *mut cef_browser_t,
) {
    callback(|| {
        // SAFETY: CEF transfers one browser reference to this renderer-thread callback.
        let _browser_owner = unsafe { Ref::owned(browser) };
        // SAFETY: the callback reference above keeps the browser live for this call.
        let Some(browser) = (unsafe { browser_id(browser) }) else {
            return;
        };
        // A destroyed browser whose context release never came keeps no registration.
        // A navigation gives the document a new native browser under the same id and
        // destroys the previous one after the new context registered: a registration
        // whose context is still valid belongs to the new one.
        let removed = REGISTRATIONS.with(|state| {
            let mut state = state.borrow_mut();
            let index = state.0.iter().position(|(id, registration)| {
                *id == browser
                    // SAFETY: the retained context is live on this renderer thread;
                    // is_valid needs no entry.
                    && unsafe {
                        registration
                            .context
                            .is_valid
                            .is_none_or(|call| call(registration.context.ptr()) == 0)
                    }
            })?;
            Some(state.0.swap_remove(index).1)
        });
        // V8 handles are released outside the registry borrow.
        drop(removed);
    });
}
unsafe extern "C" fn register(
    this: *mut cef_v8_handler_t,
    name: *const cef_string_t,
    object: *mut cef_v8_value_t,
    count: usize,
    values: *const *mut cef_v8_value_t,
    retval: *mut *mut cef_v8_value_t,
    _: *mut cef_string_t,
) -> i32 {
    callback(|| {
        // SAFETY: native V8 callback runs in its entered renderer context; arguments
        // are borrowed for this call and one valid function is retained before return.
        unsafe {
            let _object_owner = Ref::owned(object);
            if is_named(name, super::graphics_v8::REPORT) {
                super::graphics_v8::report(&*(*this.cast::<Root<cef_v8_handler_t>>()).api);
                return 1;
            }
            if is_named(name, super::page_call::REPORT) {
                let arguments: Vec<_> = (0..if values.is_null() { 0 } else { count })
                    .map(|index| Ref::owned(*values.add(index)))
                    .collect();
                super::page_call::report(
                    &*(*this.cast::<Root<cef_v8_handler_t>>()).api,
                    &arguments,
                );
                return 1;
            }
            // CEF transfers every argument element independently; the pointer array
            // storage itself is borrowed. Rejecting arity still releases all elements.
            if count != 1 || values.is_null() {
                if !values.is_null() {
                    for index in 0..count {
                        drop(Ref::owned(*values.add(index)));
                    }
                }
                return 1;
            }
            let argument_owner = Ref::owned(*values);
            let api = &*(*this.cast::<Root<cef_v8_handler_t>>()).api;
            if !retval.is_null() {
                *retval = (api.cef_v8_value_create_undefined)();
            }
            let Some(function) = argument_owner.as_ref() else {
                return 1;
            };
            if !function
                .is_function
                .is_some_and(|call| call(function.ptr()) != 0)
            {
                return 1;
            }
            let Some(current) = Ref::owned((api.cef_v8_context_get_current_context)()) else {
                return 1;
            };
            // The handler has no browser argument: the entered context names it.
            let Some(browser) = current
                .get_browser
                .and_then(|call| Ref::owned(call(current.ptr())))
                .and_then(|browser| browser_id(browser.ptr()))
            else {
                return 1;
            };
            if let Some(kind) = super::media_v8::registration_kind(name) {
                let due = with_registration(browser, |registration| {
                    let registration = registration?;
                    if registration.context.is_same?(
                        registration.context.ptr(),
                        current.retained().transfer(),
                    ) == 0
                    {
                        return None;
                    }
                    let due = registration.media.register(kind, function.retained())?;
                    Some((registration.context_id, due))
                });
                match due {
                    Some((_, Due::Part(snapshot, contents))) => {
                        let _ = super::media_v8::invoke(
                            api, &current, function, kind, &snapshot, contents,
                        );
                    }
                    Some((context, Due::Held)) => {
                        if let Some(frame) = current
                            .get_frame
                            .and_then(|get| Ref::owned(get(current.ptr())))
                        {
                            media_listens(api, frame.ptr(), context);
                        }
                    }
                    None => {}
                }
                return 1;
            }
            with_registration(browser, |registration| {
                if let Some(registration) = registration
                    && registration.listener.is_none()
                    && registration.context.is_same.is_some_and(|call| {
                        call(registration.context.ptr(), current.retained().transfer()) != 0
                    })
                {
                    registration.listener = Ref::borrowed(function.ptr());
                }
            });
            1
        }
    })
}

/// Message arguments: kind, context-id, pid, generation(lo/hi), sequence(lo/hi),
/// available, absolute CLOCK_MONOTONIC deadline (double ns), then 128 L/R doubles.
pub(super) struct Envelope {
    pub kind: i32,
    pub context: i32,
    pub renderer_pid: i32,
    pub generation: u64,
    pub sequence: u64,
    pub available: bool,
    pub delay_ms: i32,
}
pub(super) unsafe fn send(
    api: &CefApi,
    frame: *mut cef_frame_t,
    envelope: Envelope,
    levels: Option<(&[f32; 128], u64)>,
) {
    // SAFETY: caller supplies the same live CEF frame contract as send_impl.
    let _ = unsafe { send_impl(api, frame, envelope, levels, false) };
}

/// Exact construction outcome; CEF's void send cannot certify IPC delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub(super) enum SendOutcome {
    MessageUnavailable,
    ArgumentsUnavailable,
    FieldsUnavailable,
    SizeRejected,
    FieldRejected,
    SendUnavailable,
    Called,
}

/// # Safety
/// Frame is a live generated frame on its required CEF thread.
pub(super) unsafe fn send_traced(
    api: &CefApi,
    frame: *mut cef_frame_t,
    envelope: Envelope,
    levels: Option<(&[f32; 128], u64)>,
) -> SendOutcome {
    // SAFETY: same live frame contract forwarded to the sole constructor.
    unsafe { send_impl(api, frame, envelope, levels, true) }
}

unsafe fn send_impl(
    api: &CefApi,
    frame: *mut cef_frame_t,
    envelope: Envelope,
    levels: Option<(&[f32; 128], u64)>,
    trace: bool,
) -> SendOutcome {
    let Envelope {
        kind,
        context,
        renderer_pid,
        generation,
        sequence,
        available,
        delay_ms,
    } = envelope;
    // SAFETY: caller supplies a live generated frame on its required CEF thread.
    // Constructors/getters return owned refs, methods copy scalar/string arguments;
    // send_process_message transfers message contents but not our retained wrapper.
    unsafe {
        let (_name_buffer, name) = text(MESSAGE);
        let Some(message) = Ref::owned((api.cef_process_message_create)(&name)) else {
            return SendOutcome::MessageUnavailable;
        };
        let Some(list) = message
            .get_argument_list
            .and_then(|call| Ref::owned(call(message.ptr())))
        else {
            return SendOutcome::ArgumentsUnavailable;
        };
        let count = if levels.is_some() {
            if trace { 139 } else { 138 }
        } else {
            9
        };
        if trace && list.set_size.is_none() {
            return SendOutcome::FieldsUnavailable;
        }
        if !list
            .set_size
            .is_some_and(|call| call(list.ptr(), count) != 0)
        {
            return SendOutcome::SizeRejected;
        }
        if trace
            && (list.set_int.is_none()
                || list.set_bool.is_none()
                || (levels.is_some() && list.set_double.is_none()))
        {
            return SendOutcome::FieldsUnavailable;
        }
        if trace
            && levels.is_some()
            && !list
                .set_bool
                .is_some_and(|set| set(list.ptr(), 138, 1) != 0)
        {
            return SendOutcome::FieldRejected;
        }
        if let Some(set) = list.set_int {
            for (index, value) in [
                kind,
                context,
                renderer_pid,
                generation as i32,
                (generation >> 32) as i32,
                sequence as i32,
                (sequence >> 32) as i32,
            ]
            .into_iter()
            .enumerate()
            {
                let accepted = set(list.ptr(), index, value);
                if trace && accepted == 0 {
                    return SendOutcome::FieldRejected;
                }
            }
        }
        if trace
            && (3..=9).contains(&kind)
            && !list
                .set_int
                .is_some_and(|set| set(list.ptr(), 8, delay_ms) != 0)
        {
            return SendOutcome::FieldRejected;
        }
        if let Some(set) = list.set_bool {
            let accepted = set(list.ptr(), 7, i32::from(available));
            if trace && accepted == 0 {
                return SendOutcome::FieldRejected;
            }
        }
        if let Some((levels, deadline)) = levels
            && let Some(set) = list.set_double
        {
            let accepted = set(list.ptr(), 8, deadline as f64);
            if trace && accepted == 0 {
                return SendOutcome::FieldRejected;
            }
            if let Some(set_int) = list.set_int {
                let accepted = set_int(list.ptr(), 137, delay_ms);
                if trace && accepted == 0 {
                    return SendOutcome::FieldRejected;
                }
            }
            for (index, level) in levels.iter().enumerate() {
                let accepted = set(list.ptr(), index + 9, f64::from(*level));
                if trace && accepted == 0 {
                    return SendOutcome::FieldRejected;
                }
            }
        }
        if let Some(send) = (*frame).send_process_message {
            send(
                frame,
                if kind == 1 { 1 } else { 0 },
                message.retained().transfer(),
            );
            SendOutcome::Called
        } else {
            SendOutcome::SendUnavailable
        }
    }
}

pub(super) unsafe fn message_list(
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
) -> Option<Ref<cef_list_value_t>> {
    // SAFETY: forward the caller's live callback-borrowed message and CEF API.
    unsafe { named_message_list(free_string, message, MESSAGE) }
}

/// # Safety
/// `name` is null or a CEF string live for this call.
unsafe fn is_named(name: *const cef_string_t, expected: &str) -> bool {
    // SAFETY: a non-null CEF string holds `length` units at a non-null `str_`.
    unsafe {
        !name.is_null()
            && (*name).length == expected.len()
            && !(*name).str_.is_null()
            && expected
                .encode_utf16()
                .eq(std::slice::from_raw_parts((*name).str_, (*name).length)
                    .iter()
                    .copied())
    }
}

pub(super) unsafe fn named_message_list(
    free_string: unsafe extern "C" fn(cef_string_userfree_utf16_t),
    message: *mut cef_process_message_t,
    expected: &str,
) -> Option<Ref<cef_list_value_t>> {
    // SAFETY: caller supplies a live callback-borrowed process message. The name
    // userfree allocation is checked and released once; argument list is owned.
    unsafe {
        let name = (*message).get_name?(message);
        if name.is_null() {
            return None;
        }
        let matches = is_named(name, expected);
        free_string(name);
        if !matches {
            return None;
        }
        Ref::owned((*message).get_argument_list?(message))
    }
}
/// Correlation only, never ACK authority or proof of native process identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct AudioTraceHeader {
    pub page: (i32, i32),
    pub generation: u64,
    pub serial: u64,
}
pub(super) fn audio_trace_header(
    count: usize,
    opt_in: bool,
    fields: [Option<i32>; 7],
) -> Option<AudioTraceHeader> {
    if count != 139 || !opt_in {
        return None;
    }
    let [
        Some(1),
        Some(context),
        Some(pid),
        Some(gl),
        Some(gh),
        Some(sl),
        Some(sh),
    ] = fields
    else {
        return None;
    };
    let serial = u64::from(sl as u32) | (u64::from(sh as u32) << 32);
    if context <= 0 || pid <= 0 || serial == 0 {
        return None;
    }
    Some(AudioTraceHeader {
        page: (context, pid),
        generation: u64::from(gl as u32) | (u64::from(gh as u32) << 32),
        serial,
    })
}
// 1=payload types,2=delay type,3=delay range,4=test withhold,5=PID mismatch.
pub(super) fn audio_early_reject(
    payload: bool,
    delay: Option<i32>,
    requested_pid: i32,
    observed_pid: i32,
) -> Option<i32> {
    if !payload {
        return Some(1);
    }
    let Some(delay) = delay else {
        return Some(2);
    };
    if i64::from(delay).abs() > 500 && delay != 501 {
        return Some(3);
    }
    if delay == 501 {
        return Some(4);
    }
    (requested_pid != observed_pid).then_some(5)
}

/// Asks the browser process to stop the words of the page, for a listener that waits.
///
/// # Safety
/// The frame is live on its renderer thread.
unsafe fn media_listens(api: &CefApi, frame: *mut cef_frame_t, context: i32) {
    let ticket = MediaTicket {
        context,
        process: std::process::id() as i32,
        // The latest snapshot is sent, whatever its revision.
        revision: 1,
    };
    // SAFETY: caller's live frame.
    unsafe {
        let _ = super::media_ipc::send(api, frame, ticket, super::media_ipc::Outgoing::Listens);
    }
}

/// Returns whether a listener waits for the words of the page to be stopped.
fn deliver_media(
    api: &CefApi,
    browser: i32,
    ticket: MediaTicket,
    snapshot: MediaSnapshot,
    words: Option<WordsStopped>,
) -> bool {
    let changed = with_registration(browser, |current| {
        let current = current.filter(|current| current.context_id == ticket.context)?;
        current.media.accept(snapshot, words)
    });
    let Some(changed) = changed else {
        return false;
    };
    let mut held = false;
    for (kind, changed) in MediaKind::ALL.into_iter().zip(changed) {
        if !changed {
            continue;
        }
        let target = with_registration(browser, |current| {
            let current = current.filter(|current| current.context_id == ticket.context)?;
            let (listener, due) = current.media.next(kind, ticket.revision)?;
            Some((current.context.retained(), listener.retained(), due))
        });
        match target {
            Some((context, listener, Due::Part(snapshot, contents))) => {
                // SAFETY: fetched this live document's retained V8 handles on the
                // renderer thread; the registry borrow ended before invoking JS.
                unsafe {
                    super::media_v8::invoke(api, &context, &listener, kind, &snapshot, contents)
                };
            }
            Some((_, _, Due::Held)) => held = true,
            None => {}
        }
    }
    held
}

unsafe extern "C" fn message_received(
    this: *mut cef_render_process_handler_t,
    browser: *mut cef_browser_t,
    frame: *mut cef_frame_t,
    source: cef_process_id_t,
    message: *mut cef_process_message_t,
) -> i32 {
    callback(|| {
        // SAFETY: CEF transfers +1 browser/frame/message references to this renderer callback;
        // self and scalar storage are borrowed.
        // V8 handles are retained only on this thread and context entry is balanced.
        unsafe {
            let _browser_owner = Ref::owned(browser);
            let _frame_owner = Ref::owned(frame);
            let _message_owner = Ref::owned(message);
            if source != 0 || message.is_null() || frame.is_null() {
                return 0;
            }
            let Some(browser) = browser_id(browser) else {
                return 0;
            };
            let api = &*(*this.cast::<Root<cef_render_process_handler_t>>()).api;
            if let Some(super::media_ipc::Message::State(ticket, snapshot, words)) =
                super::media_ipc::decode(api.cef_string_userfree_utf16_free, message, true)
            {
                if (*frame).is_main.is_some_and(|call| call(frame) != 0) {
                    let held = deliver_media(api, browser, ticket, snapshot, words);
                    let received = super::media_ipc::Outgoing::Received;
                    let _ = super::media_ipc::send(api, frame, ticket, received);
                    if held {
                        media_listens(api, frame, ticket.context);
                    }
                }
                return 1;
            }
            match super::activity_ipc::decode(api.cef_string_userfree_utf16_free, message) {
                Ok(Some(super::activity_ipc::Message::Request(ticket))) => {
                    if !(*frame).is_main.is_some_and(|call| call(frame) != 0)
                        || ticket.process != std::process::id() as i32
                    {
                        return 1;
                    }
                    let target = with_registration(browser, |current| {
                        let current = current?;
                        if current.context_id != ticket.context
                            || ticket.document < current.property_document
                            || ticket.document < current.general_document
                        {
                            return None;
                        }
                        Some((
                            current.context.retained(),
                            current.activity_witness.as_ref()?.retained(),
                        ))
                    });
                    let observed = target
                        .map(|(context, witness)| super::activity_v8::witness(&context, &witness));
                    let applied = match &observed {
                        Some(Ok(bits)) if (*bits & 4 != 0) == ticket.paused => {
                            super::activity_ipc::Proof::Matched
                        }
                        Some(Ok(_)) => super::activity_ipc::Proof::Pending,
                        Some(Err(_)) | None => super::activity_ipc::Proof::Invalid,
                    };
                    let _ = super::activity_ipc::send(
                        api,
                        frame,
                        super::activity_ipc::Message::Reply(
                            ticket,
                            applied,
                            observed.and_then(Result::ok).unwrap_or(0),
                        ),
                    );
                    return 1;
                }
                Ok(Some(_)) | Err(_) => return 1,
                Ok(None) => {}
            }
            match super::general_ipc::decode(api.cef_string_userfree_utf16_free, message) {
                Ok(Some(super::general_ipc::Message::Request(ticket))) => {
                    if !(*frame).is_main.is_some_and(|call| call(frame) != 0)
                        || ticket.process != std::process::id() as i32
                    {
                        return 1;
                    }
                    let target = with_registration(browser, |current| {
                        let current = current?;
                        if current.context_id != ticket.context
                            || ticket.document < current.general_document
                            || ticket.document < current.property_document
                        {
                            return None;
                        }
                        Some((
                            current.context.retained(),
                            current.general_applied == Some((ticket.document, ticket.fps)),
                        ))
                    });
                    let Some((context, already_applied)) = target else {
                        return 1;
                    };
                    let outcome = if already_applied {
                        crate::cef_general::Outcome::Applied
                    } else {
                        super::property_v8::apply_general(api, &context, ticket.fps)
                    };
                    // Authored getters/callback may synchronously replace context.
                    let current = with_registration(browser, |current| {
                        let Some(current) = current else {
                            return false;
                        };
                        if current.context_id != ticket.context {
                            return false;
                        }
                        current.general_document = ticket.document;
                        if outcome.delivered() {
                            current.general_applied = Some((ticket.document, ticket.fps));
                        }
                        true
                    });
                    if current {
                        let _ = super::general_ipc::send(
                            api,
                            frame,
                            super::general_ipc::Message::Reply(ticket, outcome),
                        );
                    }
                    return 1;
                }
                Ok(Some(_)) | Err(_) => return 1, // bounded UI timeout on missing ACK.
                Ok(None) => {}
            }
            match super::property_ipc::decode(api.cef_string_userfree_utf16_free, message) {
                Ok(Some(property)) => {
                    let super::property_ipc::Content::Values { bytes, words } = property.content
                    else {
                        return 1;
                    };
                    if !(*frame).is_main.is_some_and(|call| call(frame) != 0)
                        || property.ticket.process != std::process::id() as i32
                    {
                        return 1;
                    }
                    let target = with_registration(browser, |current| {
                        let current = current?;
                        if current.context_id != property.ticket.context
                            || property.ticket.document < current.property_document
                            || property.ticket.revision < current.property_applied
                        {
                            return None;
                        }
                        Some((
                            current.context.retained(),
                            current.property_document == property.ticket.document
                                && current.property_applied == property.ticket.revision,
                            current.import_bridge_ready,
                        ))
                    });
                    let Some((context, already_applied, import_bridge_ready)) = target else {
                        return 1;
                    };
                    let outcome = if !import_bridge_ready {
                        // The exact context/ticket reply keeps the initial property
                        // and capture gate closed on an installation error.
                        Ok(crate::cef_general::Outcome::Failed)
                    } else if already_applied {
                        Ok(crate::cef_general::Outcome::Applied)
                    } else {
                        super::property_v8::apply(api, &context, &bytes, words)
                    };
                    // A callback/getter may reenter and dispose/replace this context.
                    // Never acknowledge it as application to the replacement.
                    let still_current = with_registration(browser, |current| {
                        let Some(current) = current else {
                            return false;
                        };
                        if current.context_id != property.ticket.context {
                            return false;
                        }
                        current.property_document = property.ticket.document;
                        if outcome.as_ref().is_ok_and(|outcome| outcome.delivered()) {
                            current.property_applied = property.ticket.revision;
                        }
                        true
                    });
                    if still_current {
                        use super::property_ipc::Outgoing;
                        let answer = match outcome {
                            Ok(outcome) => Outgoing::Outcome(outcome),
                            Err(super::property_v8::Listens) => Outgoing::Listens,
                        };
                        let _ = super::property_ipc::send(api, frame, property.ticket, answer);
                    }
                    return 1;
                }
                Err(_) => return 1, // no ACK: UI's bounded ticket timeout faults.
                Ok(None) => {}
            }
            let Some(list) = message_list(api.cef_string_userfree_utf16_free, message) else {
                return 0;
            };
            let count = list.get_size.map(|call| call(list.ptr())).unwrap_or(0);
            let opted_in = count == 139
                && list
                    .get_type
                    .is_some_and(|call| call(list.ptr(), 138) == cef_value_type_t_VTYPE_BOOL)
                && list.get_bool.is_some_and(|call| call(list.ptr(), 138) != 0);
            let header = if opted_in {
                audio_trace_header(
                    count,
                    opted_in,
                    std::array::from_fn(|index| {
                        if index < count
                            && list.get_type.is_some_and(|call| {
                                call(list.ptr(), index) == cef_value_type_t_VTYPE_INT
                            })
                        {
                            list.get_int.map(|call| call(list.ptr(), index))
                        } else {
                            None
                        }
                    }),
                )
            } else {
                None
            };
            let early = |kind, detail| {
                if let Some(header) = header {
                    let observed_pid = std::process::id() as i32;
                    let _ = send_traced(
                        api,
                        frame,
                        Envelope {
                            kind,
                            context: header.page.0,
                            renderer_pid: header.page.1,
                            generation: header.generation,
                            sequence: header.serial,
                            available: header.page.1 == observed_pid,
                            delay_ms: if kind == 8 { observed_pid } else { detail },
                        },
                        None,
                    );
                }
            };
            early(8, 0);

            if count != 138 && count != 139 {
                return 1;
            }
            let trace = count == 139
                && list
                    .get_type
                    .is_some_and(|call| call(list.ptr(), 138) == cef_value_type_t_VTYPE_BOOL)
                && list.get_bool.is_some_and(|call| call(list.ptr(), 138) != 0);
            if count == 139 && !trace {
                return 1;
            }
            let Some(int) = list.get_int else {
                return 1;
            };
            let Some(value_type) = list.get_type else {
                return 1;
            };
            let payload_valid = int(list.ptr(), 0) == 1
                && (0..7).all(|index| value_type(list.ptr(), index) == cef_value_type_t_VTYPE_INT)
                && value_type(list.ptr(), 7) == cef_value_type_t_VTYPE_BOOL
                && (8..137)
                    .all(|index| value_type(list.ptr(), index) == cef_value_type_t_VTYPE_DOUBLE);
            let delay_ms = int(list.ptr(), 137);
            let rejection = audio_early_reject(
                payload_valid,
                (value_type(list.ptr(), 137) == cef_value_type_t_VTYPE_INT).then_some(delay_ms),
                int(list.ptr(), 2),
                std::process::id() as i32,
            );
            if let Some(reason) = rejection
                && reason != 5
            {
                early(9, reason);
                return 1;
            }
            // Keep ordinary positive-delay ordering before PID rejection unchanged.
            if delay_ms > 0 {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms as u64));
            }
            let context_id = int(list.ptr(), 1);
            if rejection == Some(5) {
                early(9, 5);
                return 1;
            }
            let generation =
                u64::from(int(list.ptr(), 3) as u32) | (u64::from(int(list.ptr(), 4) as u32) << 32);
            let sequence =
                u64::from(int(list.ptr(), 5) as u32) | (u64::from(int(list.ptr(), 6) as u32) << 32);
            // Stage receipt means the complete request passed type/PID validation.
            // Each stage is best effort; absence cannot prove queue non-entry.
            let stage = |kind, outcome| {
                if trace {
                    let _ = send_traced(
                        api,
                        frame,
                        Envelope {
                            kind,
                            context: context_id,
                            renderer_pid: std::process::id() as i32,
                            generation,
                            sequence,
                            available: outcome == SendOutcome::Called,
                            delay_ms: outcome as i32,
                        },
                        None,
                    );
                }
            };
            stage(3, SendOutcome::Called);
            let delivery = with_registration(browser, |registration| {
                let registration = registration?;
                if registration.context_id != context_id
                    || generation < registration.generation
                    || sequence <= registration.last_sequence
                {
                    return None;
                }
                registration.generation = generation;
                registration.last_sequence = sequence;
                Some((
                    registration.context.retained(),
                    registration.listener.as_ref()?.retained(),
                ))
            });
            if let Some((context, listener)) = delivery
                && context
                    .is_valid
                    .is_some_and(|call| call(context.ptr()) != 0)
                && context.enter.is_some_and(|call| call(context.ptr()) != 0)
            {
                stage(4, SendOutcome::Called); // current listener/context validated and entered
                let available = list.get_bool.is_some_and(|call| call(list.ptr(), 7) != 0);
                let deadline = list
                    .get_double
                    .map(|call| call(list.ptr(), 8))
                    .unwrap_or(0.0);
                let fresh = available && crate::audio::monotonic_nanos() as f64 <= deadline;
                if let Some(array) = Ref::owned((api.cef_v8_value_create_array)(128)) {
                    if let (Some(set), Some(get)) = (array.set_value_byindex, list.get_double) {
                        for index in 0..128 {
                            let level = if fresh {
                                get(list.ptr(), index + 9)
                            } else {
                                0.0
                            };
                            if let Some(value) = Ref::owned((api.cef_v8_value_create_double)(
                                if level.is_finite() && level >= 0.0 {
                                    level
                                } else {
                                    0.0
                                },
                            )) {
                                set(array.ptr(), index as i32, value.retained().transfer());
                            }
                        }
                    }
                    if delay_ms < 0 {
                        std::thread::sleep(std::time::Duration::from_millis(
                            i64::from(delay_ms).unsigned_abs(),
                        ));
                    }
                    // Creating128V8values can be descheduled. Recheck the original
                    // absolute deadline immediately before invoking authored JS.
                    if available
                        && crate::audio::monotonic_nanos() as f64 > deadline
                        && let Some(set) = array.set_value_byindex
                    {
                        for index in 0..128 {
                            if let Some(zero) = Ref::owned((api.cef_v8_value_create_double)(0.0)) {
                                set(array.ptr(), index, zero.transfer());
                            }
                        }
                    }
                    stage(5, SendOutcome::Called);
                    // The page goes on without this block of the spectrum.
                    let _ =
                        super::page_call::call(&context, &listener, None, array, Contents::Common);
                    stage(6, SendOutcome::Called);
                }
                if let Some(exit) = context.exit {
                    exit(context.ptr());
                }
            }
            let envelope = Envelope {
                kind: 2,
                context: context_id,
                renderer_pid: std::process::id() as i32,
                generation,
                sequence,
                available: false,
                delay_ms: 0,
            };
            if trace {
                let outcome = send_traced(api, frame, envelope, None);
                stage(7, outcome);
            } else {
                send(api, frame, envelope, None);
            }
            1
        }
    })
}
