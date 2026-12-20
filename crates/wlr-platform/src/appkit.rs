//! AppKit side of the macOS backend (decisions `platform/macos-backend-cfg-modules`, `platform/macos-output-name-localized`, `platform/macos-refresh-rate-source`, `platform/macos-display-link-frame-pacing`, `platform/macos-activation-policy`, `platform/macos-background-window-level`, `platform/macos-no-visual-withdrawal-confirm`): reading screens,
//! the background and preview windows, the display link and the event pump.
//!
//! Every `unsafe` of the backend lives here, behind safe functions that take a
//! [`MainThreadMarker`]: AppKit objects are created, used and destroyed on the
//! main thread only, which the marker proves. The loop itself
//! (`platform_macos.rs`) is safe code.
//!
//! **[not verified on a Mac]** This module was written against the Apple
//! documentation and the objc2 0.6.5 / objc2-app-kit 0.3.2 bindings and
//! type-checked with `cargo check --target aarch64-apple-darwin`; nothing here
//! has run on macOS yet. Behaviour that only a Mac can confirm is marked in the
//! comments.

use std::{
    cell::Cell,
    ptr::NonNull,
    sync::Arc,
    task::{Wake, Waker},
    time::Duration,
};

use dispatch2::DispatchQueue;
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{NSObject, NSObjectProtocol},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy,
    NSApplicationDidChangeScreenParametersNotification, NSBackingStoreType, NSColor, NSEvent,
    NSEventMask, NSEventModifierFlags, NSEventType, NSScreen, NSView, NSWindow,
    NSWindowCollectionBehavior, NSWindowDidChangeBackingPropertiesNotification,
    NSWindowDidChangeScreenNotification, NSWindowDidResizeNotification, NSWindowStyleMask,
    NSWindowWillCloseNotification,
};
use objc2_core_graphics::{
    CGDisplayCopyDisplayMode, CGDisplayMode, CGWindowLevelForKey, CGWindowLevelKey,
};
use objc2_foundation::{
    NSDate, NSDefaultRunLoopMode, NSNotification, NSNotificationCenter, NSNumber, NSPoint, NSRect,
    NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, ns_string,
};
use objc2_quartz_core::CADisplayLink;

use crate::{
    appkit_screen::{ScreenInfo, ScreenRect},
    main_release::{MainOwned, MainQueue},
};

/// `data1` of the application-defined event the display link posts to end
/// the current `nextEventMatchingMask` wait; never dispatched.
const WAKE_EVENT: isize = 0x574C_5750; // "WLWP"

/// Events dispatched per pump at most, so a flood cannot starve the loop.
const MAX_EVENTS_PER_PUMP: usize = 64;

/// The marker of the calling thread, when it is the main thread.
pub(crate) fn main_thread() -> Option<MainThreadMarker> {
    MainThreadMarker::new()
}

/// Every connected screen, in `NSScreen.screens` order (the first one is the
/// primary screen, at the origin of the global coordinate space).
pub(crate) fn screens(mtm: MainThreadMarker) -> Vec<ScreenInfo> {
    autoreleasepool(|_| {
        NSScreen::screens(mtm)
            .iter()
            .filter_map(|screen| screen_info(&screen))
            .collect()
    })
}

/// Reads one screen; a screen without a display id (none is documented, but
/// the dictionary is untyped) is skipped, since nothing could follow it.
fn screen_info(screen: &NSScreen) -> Option<ScreenInfo> {
    let display_id = display_id(screen)?;
    let frame = screen.frame();
    let mode = CGDisplayCopyDisplayMode(display_id);
    let mode = mode.as_deref();
    Some(ScreenInfo {
        display_id,
        localized_name: screen.localizedName().to_string(),
        frame: ScreenRect {
            x: frame.origin.x,
            y: frame.origin.y,
            width: frame.size.width,
            height: frame.size.height,
        },
        backing_scale: screen.backingScaleFactor(),
        mode_refresh_hz: mode.map_or(0.0, |mode| CGDisplayMode::refresh_rate(Some(mode))),
        maximum_fps: i64::try_from(screen.maximumFramesPerSecond()).unwrap_or(0),
        mode_pixels: mode.map(|mode| {
            (
                CGDisplayMode::pixel_width(Some(mode)),
                CGDisplayMode::pixel_height(Some(mode)),
            )
        }),
    })
}

/// `deviceDescription["NSScreenNumber"]`, the screen's `CGDirectDisplayID`
/// (documented since macOS 10.0; `NSScreen.CGDirectDisplayID` is newer).
fn display_id(screen: &NSScreen) -> Option<u32> {
    let description = screen.deviceDescription();
    let number = description.objectForKey(ns_string!("NSScreenNumber"))?;
    let number = number.downcast::<NSNumber>().ok()?;
    Some(number.unsignedIntValue())
}

fn screen_by_id(mtm: MainThreadMarker, display_id: u32) -> Option<Retained<NSScreen>> {
    NSScreen::screens(mtm)
        .iter()
        .find(|screen| self::display_id(screen) == Some(display_id))
}

/// Which activation policy a run asks for (decision `platform/macos-activation-policy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activation {
    /// Background: no Dock icon, no menu bar, never activated by the window
    /// (it ignores the mouse).
    Accessory,
    /// Preview: an ordinary application window that can take focus.
    Regular,
}

/// The shared `NSApplication`, prepared for a manually pumped event loop.
pub(crate) struct App {
    mtm: MainThreadMarker,
    app: Retained<NSApplication>,
}

thread_local! {
    /// `finishLaunching` runs once per process: a later run (reconnection,
    /// a second `run` call) reuses the launched application.
    static LAUNCHED: Cell<bool> = const { Cell::new(false) };
}

impl App {
    /// Sets the activation policy and finishes launching (once per process);
    /// `NSApplication.run` is never called: `pump` drives the event queue.
    pub(crate) fn new(mtm: MainThreadMarker, activation: Activation) -> Result<Self, &'static str> {
        let app = NSApplication::sharedApplication(mtm);
        let policy = match activation {
            Activation::Accessory => NSApplicationActivationPolicy::Accessory,
            Activation::Regular => NSApplicationActivationPolicy::Regular,
        };
        if !app.setActivationPolicy(policy) {
            return Err("NSApplication refused the activation policy");
        }
        if !LAUNCHED.with(|launched| launched.replace(true)) {
            app.finishLaunching();
        }
        Ok(Self { mtm, app })
    }

    pub(crate) fn mtm(&self) -> MainThreadMarker {
        self.mtm
    }

    /// Brings a preview to the front; unbundled processes are not activated
    /// on launch. [not verified on a Mac]
    pub(crate) fn activate(&self) {
        #[allow(deprecated)] // `activate` (macOS 14) does not force activation.
        self.app.activateIgnoringOtherApps(true);
    }

    /// Waits for events at most `wait` (`None`: until an event) and
    /// dispatches every queued one.
    ///
    /// The wait runs the main run loop in the default mode, so the display
    /// link, notification callbacks and main-queue jobs run inside it; they
    /// post a wake event to end the wait early. Bounded: at most
    /// [`MAX_EVENTS_PER_PUMP`] events per call.
    pub(crate) fn pump(&self, wait: Option<Duration>) {
        autoreleasepool(|_| {
            // SAFETY: NSDefaultRunLoopMode is an immutable constant NSString
            // exported by Foundation, valid for the whole process.
            let mode = unsafe { NSDefaultRunLoopMode };
            let mut until = wait.map_or_else(NSDate::distantFuture, |wait| {
                NSDate::dateWithTimeIntervalSinceNow(wait.as_secs_f64())
            });
            for _ in 0..MAX_EVENTS_PER_PUMP {
                let Some(event) = self.app.nextEventMatchingMask_untilDate_inMode_dequeue(
                    NSEventMask::Any,
                    Some(&until),
                    mode,
                    true,
                ) else {
                    break;
                };
                until = NSDate::distantPast();
                let wake = event.r#type() == NSEventType::ApplicationDefined
                    && event.data1() == WAKE_EVENT;
                if !wake {
                    self.app.sendEvent(&event);
                }
            }
        });
    }
}

/// Flags the AppKit callbacks raise for the loop to read.
#[derive(Debug, Default)]
pub(crate) struct ObserverFlags {
    frame: Cell<bool>,
    screens: Cell<bool>,
    window: Cell<bool>,
    closed: Cell<bool>,
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - The class does not implement Drop; its ivars are plain Cells.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WallariumAppKitObserver"]
    #[ivars = ObserverFlags]
    struct Observer;

    impl Observer {
        /// Display-link callback: one frame permission, like a Wayland frame
        /// callback. The link is paused again until the loop asks for the
        /// next callback (decision `platform/macos-display-link-frame-pacing`). Never panics (runs inside AppKit).
        // SAFETY: the selector takes one object argument and returns void.
        #[unsafe(method(displayLinkFired:))]
        fn display_link_fired(&self, link: &CADisplayLink) {
            link.setPaused(true);
            self.ivars().frame.set(true);
            post_wake(self.mtm());
        }

        // SAFETY: notification selectors take the NSNotification and return void.
        #[unsafe(method(screensChanged:))]
        fn screens_changed(&self, _notification: &NSNotification) {
            self.ivars().screens.set(true);
            post_wake(self.mtm());
        }

        // SAFETY: as above.
        #[unsafe(method(windowChanged:))]
        fn window_changed(&self, _notification: &NSNotification) {
            self.ivars().window.set(true);
            post_wake(self.mtm());
        }

        // SAFETY: as above.
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.ivars().closed.set(true);
            post_wake(self.mtm());
        }
    }

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for Observer {}
);

/// Ends the current `nextEventMatchingMask` wait (glfw's
/// `glfwPostEmptyEvent` does the same). Failure only delays the frame to the
/// end of the bounded wait.
fn post_wake(mtm: MainThreadMarker) {
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        0.0,
        0,
        None,
        0,
        WAKE_EVENT,
        0,
    );
    if let Some(event) = event {
        NSApplication::sharedApplication(mtm).postEvent_atStart(&event, false);
    }
}

/// Ends the main thread's event wait from any thread: a main-queue job, run
/// inside [`App::pump`], posts the wake event (`StopToken::stop` on macOS).
struct MainQueueWake;

impl Wake for MainQueueWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        DispatchQueue::main().exec_async(|| {
            if let Some(mtm) = MainThreadMarker::new() {
                post_wake(mtm);
            }
        });
    }
}

/// The waker [`crate::StopToken`] uses to end the AppKit loop's wait.
pub(crate) fn stop_waker() -> Waker {
    Waker::from(Arc::new(MainQueueWake))
}

/// The run's observer: screen-parameter changes for the whole run, window
/// notifications and the display link of the current window.
pub(crate) struct Events {
    observer: Retained<Observer>,
}

impl Events {
    /// Registers for `NSApplicationDidChangeScreenParametersNotification`.
    pub(crate) fn new(mtm: MainThreadMarker) -> Self {
        let observer = Observer::alloc(mtm).set_ivars(ObserverFlags::default());
        // SAFETY: NSObject's init has this signature and returns the object.
        let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
        // SAFETY: the observer implements `screensChanged:` with the
        // notification signature; it is removed in Drop before release; the
        // name is an immutable constant exported by AppKit.
        unsafe {
            NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
                &observer,
                sel!(screensChanged:),
                Some(NSApplicationDidChangeScreenParametersNotification),
                None,
            );
        }
        Self { observer }
    }

    pub(crate) fn take_frame(&self) -> bool {
        self.observer.ivars().frame.take()
    }

    pub(crate) fn take_screens(&self) -> bool {
        self.observer.ivars().screens.take()
    }

    pub(crate) fn take_window(&self) -> bool {
        self.observer.ivars().window.take()
    }

    pub(crate) fn take_closed(&self) -> bool {
        self.observer.ivars().closed.take()
    }

    /// Forgets flags of a window that is gone, before the next one exists.
    pub(crate) fn reset_window(&self) {
        let flags = self.observer.ivars();
        flags.frame.set(false);
        flags.window.set(false);
        flags.closed.set(false);
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        // SAFETY: the observer was registered by `new`; removing it is valid
        // whether or not any registration remains.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.observer) };
    }
}

/// The two window roles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Borderless, `kCGDesktopWindowLevel`, on every Space, click-through.
    Background,
    /// Titled, closable, resizable ordinary window.
    Preview,
}

/// What the AppKit objects behind a target are; owned through
/// [`MainOwned`] so the target can be `Send + Sync` for wgpu while the
/// objects are only touched and released on the main thread.
struct Owned {
    window: Retained<NSWindow>,
    view: Retained<NSView>,
}

impl Drop for Owned {
    fn drop(&mut self) {
        // Runs on the main thread (MainOwned), inline or from the main
        // queue. The GPU surface is gone (it held the last but one owner), so
        // nothing draws into the view. Ordering out twice is harmless:
        // `hide_window` may have done it already.
        self.window.orderOut(None);
        self.window.close();
    }
}

/// [`Owned`], movable to the main queue for its release.
struct MainThreadOwned(Owned);

// SAFETY: the AppKit objects inside are touched only through
// `WindowHandleOwner::get`, which takes a MainThreadMarker, and are dropped
// by `MainOwned<_, AppKitMain>` either inline when `is_main` holds or in a
// job of the main dispatch queue, which runs on the main thread. Moving the
// `Retained` pointers to another thread without touching them neither
// retains, releases nor messages the objects.
unsafe impl Send for MainThreadOwned {}

/// The main dispatch queue, which AppKit's main thread drains whenever it
/// runs its run loop: inside `Application::pump` (`nextEventMatchingMask`)
/// while `run` loops, or later. A release queued after the last pump waits
/// for the next one; if the process exits first, the window goes with it
/// (decision `platform/macos-target-release-never-waits`).
struct AppKitMain;

impl MainQueue for AppKitMain {
    fn is_main(&self) -> bool {
        MainThreadMarker::new().is_some()
    }

    fn post(&self, job: Box<dyn FnOnce() + Send>) {
        DispatchQueue::main().exec_async(job);
    }
}

/// The window and view a [`crate::NativeTarget`] owns on macOS.
pub(crate) struct WindowHandleOwner {
    owned: MainOwned<MainThreadOwned, AppKitMain>,
    /// The content view, for `AppKitWindowHandle`; valid while `owned` lives.
    view: NonNull<NSView>,
}

impl std::fmt::Debug for WindowHandleOwner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppKitWindow").finish_non_exhaustive()
    }
}

// SAFETY: `view` is only ever read as an address for raw-window-handle (never
// dereferenced here); the objects themselves sit in a MainOwned, which
// releases them on the main thread without waiting for it.
unsafe impl Send for WindowHandleOwner {}
// SAFETY: as above; shared access never touches the objects.
unsafe impl Sync for WindowHandleOwner {}

impl WindowHandleOwner {
    /// The content view address for `AppKitWindowHandle`.
    pub(crate) fn ns_view(&self) -> NonNull<std::ffi::c_void> {
        self.view.cast()
    }

    /// The marker proves the caller is on the main thread, the only thread
    /// that may touch the objects.
    fn get(&self, _mtm: MainThreadMarker) -> &Owned {
        &self.owned.get().0
    }

    pub(crate) fn window(&self, mtm: MainThreadMarker) -> &NSWindow {
        &self.get(mtm).window
    }
}

/// Creates the window of `role` covering `frame` (global AppKit points) and
/// shows it; registers the window notifications on `events`.
///
/// Background (decision `platform/macos-background-window-level`, [not verified on a Mac]): borderless, level
/// `CGWindowLevelForKey(kCGDesktopWindowLevelKey)` (below Finder's desktop
/// icons), `canJoinAllSpaces | stationary | ignoresCycle |
/// fullScreenAuxiliary`, `ignoresMouseEvents`, no shadow, opaque black,
/// `canHide = NO`, ordered front without activating the application.
pub(crate) fn create_window(
    mtm: MainThreadMarker,
    events: &Events,
    role: Role,
    frame: ScreenRect,
    title: &str,
) -> WindowHandleOwner {
    autoreleasepool(|_| {
        let style = match role {
            Role::Background => NSWindowStyleMask::Borderless,
            Role::Preview => {
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable
            }
        };
        let rect = ns_rect(frame);
        // SAFETY: released-when-closed is turned off right below, before the
        // window can be closed; ownership stays with the returned Retained.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                rect,
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: the window is owned by `Owned`, never by AppKit's close.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setOpaque(true);
        window.setBackgroundColor(Some(&NSColor::blackColor()));
        match role {
            Role::Background => {
                window.setLevel(CGWindowLevelForKey(CGWindowLevelKey::DesktopWindowLevelKey) as isize);
                window.setCollectionBehavior(
                    NSWindowCollectionBehavior::CanJoinAllSpaces
                        | NSWindowCollectionBehavior::Stationary
                        | NSWindowCollectionBehavior::IgnoresCycle
                        | NSWindowCollectionBehavior::FullScreenAuxiliary,
                );
                window.setIgnoresMouseEvents(true);
                window.setHasShadow(false);
                window.setCanHide(false);
                window.setFrame_display(rect, false);
            }
            Role::Preview => {
                window.setTitle(&NSString::from_str(title));
                window.center();
            }
        }
        let view = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(NSPoint::new(0.0, 0.0), rect.size),
        );
        window.setContentView(Some(&view));
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: immutable notification-name constants exported by AppKit,
        // valid for the whole process.
        let names = unsafe {
            [
                (NSWindowWillCloseNotification, sel!(windowWillClose:)),
                (NSWindowDidResizeNotification, sel!(windowChanged:)),
                (
                    NSWindowDidChangeBackingPropertiesNotification,
                    sel!(windowChanged:),
                ),
                (NSWindowDidChangeScreenNotification, sel!(windowChanged:)),
            ]
        };
        for (name, selector) in names {
            // SAFETY: the observer implements the selector with the
            // notification signature; it is removed for this window by
            // `forget_window` before the window is released.
            unsafe {
                center.addObserver_selector_name_object(
                    &events.observer,
                    selector,
                    Some(name),
                    Some(&window),
                );
            }
        }
        match role {
            Role::Background => window.orderFrontRegardless(),
            Role::Preview => window.makeKeyAndOrderFront(None),
        }
        let view_ptr = NonNull::from(&*view);
        WindowHandleOwner {
            owned: MainOwned::new(MainThreadOwned(Owned { window, view }), AppKitMain),
            view: view_ptr,
        }
    })
}

/// Stops the window notifications of `owner` on `events`; called before the
/// loop drops its last owner.
pub(crate) fn forget_window(mtm: MainThreadMarker, events: &Events, owner: &WindowHandleOwner) {
    // SAFETY: removes only registrations made by `create_window` for this
    // window; valid whether or not they still exist.
    unsafe {
        NSNotificationCenter::defaultCenter().removeObserver_name_object(
            &events.observer,
            None,
            Some(owner.window(mtm)),
        );
    }
    events.reset_window();
}

/// Takes the window off screen now, while its objects may outlive the
/// loop's reference (another owner of the target releases them later).
pub(crate) fn hide_window(mtm: MainThreadMarker, owner: &WindowHandleOwner) {
    owner.window(mtm).orderOut(None);
}

/// Moves a background window onto `frame` and reasserts its level (a Space
/// or display change may have re-stacked it [not verified on a Mac]).
pub(crate) fn place(mtm: MainThreadMarker, owner: &WindowHandleOwner, frame: ScreenRect) {
    let window = owner.window(mtm);
    window.setLevel(CGWindowLevelForKey(CGWindowLevelKey::DesktopWindowLevelKey) as isize);
    window.setFrame_display(ns_rect(frame), true);
}

/// Size in points of the content view and the window's backing scale.
pub(crate) fn content_geometry(
    mtm: MainThreadMarker,
    owner: &WindowHandleOwner,
) -> (f64, f64, f64) {
    let owned = owner.get(mtm);
    let size = owned.view.frame().size;
    (size.width, size.height, owned.window.backingScaleFactor())
}

/// The display the window is on now (a preview can be dragged between screens).
pub(crate) fn window_display(mtm: MainThreadMarker, owner: &WindowHandleOwner) -> Option<u32> {
    owner
        .window(mtm)
        .screen()
        .and_then(|screen| display_id(&screen))
}

/// The screen with `display_id`, re-read now.
pub(crate) fn screen(mtm: MainThreadMarker, display_id: u32) -> Option<ScreenInfo> {
    autoreleasepool(|_| screen_by_id(mtm, display_id).and_then(|screen| screen_info(&screen)))
}

/// A paused `NSView` display link (macOS 14+) whose callback raises the frame
/// flag of `events` once and pauses it again (decision `platform/macos-display-link-frame-pacing`).
pub(crate) struct DisplayLink {
    link: Retained<CADisplayLink>,
}

impl DisplayLink {
    /// `None` before macOS 14 (`-[NSView displayLinkWithTarget:selector:]`
    /// is missing); the run then fails closed.
    pub(crate) fn new(
        mtm: MainThreadMarker,
        events: &Events,
        owner: &WindowHandleOwner,
    ) -> Option<Self> {
        let view = &owner.get(mtm).view;
        if !view.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
            return None;
        }
        // SAFETY: the target implements `displayLinkFired:` taking the link;
        // the link retains its target until `invalidate` (Drop).
        let link = unsafe {
            view.displayLinkWithTarget_selector(&events.observer, sel!(displayLinkFired:))
        };
        link.setPaused(true);
        // SAFETY: the main run loop and the common-modes constant are valid
        // for the process; the link is invalidated (removed) in Drop.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        Some(Self { link })
    }

    /// Asks for one callback at the next refresh of the view's display, as
    /// `wl_surface.frame` does.
    pub(crate) fn request(&self) {
        self.link.setPaused(false);
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.link.invalidate();
    }
}

fn ns_rect(frame: ScreenRect) -> NSRect {
    NSRect::new(
        NSPoint::new(frame.x, frame.y),
        NSSize::new(frame.width, frame.height),
    )
}
