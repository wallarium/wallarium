//! The tray on macOS: an item in the menu bar (`NSStatusItem` + `NSMenu`),
//! decision `platform/macos-tray-status-item`.
//!
//! The menu lines and manager actions come from [`wlr_gui::tray::menu`], shared
//! with the Linux StatusNotifierItem.
//!
//! - **Main thread** — AppKit: the status item, its menu and the click target
//!   are created and changed on the main thread only, which
//!   [`MainThreadMarker`] proves. The main thread sits in `NSApplication.run`.
//! - **Controller thread** — the manager link and the decisions, the loop of
//!   `linux.rs`: link events and menu clicks come in over one channel; after
//!   each change the controller computes a [`MenuBarView`] (plain data) and
//!   hands it to the main thread with `dispatch_async` on the main queue.
//!   The main queue is served by the main run loop in the common modes, so a
//!   new state shows even while the menu is open. [not verified on a Mac]
//! - **Clicks** — every action item has the same target ([`MenuTarget`]) and
//!   selector; its tag indexes a line in the current [`MenuBarView`]. The
//!   shared menu resolves the action for that index.
//! - **Service** — "Start the service" / "Turn the service off completely"
//!   through the launchd adapter (`wlr_gui::service`, decision
//!   `platform/macos-launchd-service`), present only when its capability is
//!   available, enabled as [`ServiceView`] decides, as on Linux. The state
//!   comes from facts: the manager link, finished actions, and a `launchctl
//!   print` when the menu opens (`menuWillOpen:` of the menu's delegate, at
//!   most every 2 s), never from a timer. Decision
//!   `platform/macos-tray-service-items`.
//!
//! Differences from Linux, on purpose:
//!
//! - A click on the item opens the menu (the macOS convention for menu-bar
//!   items); "Choose wallpaper" is its first line. Linux opens the
//!   picker on a left click.
//! - The icon is an SF Symbol per state, not the application icon with a
//!   badge (see [`crate::menu_bar::Icon`]); no spinner animation while the
//!   manager rebuilds, a static "rebuilding" symbol instead.
//! - No `--wait-for-host`: the menu bar is always there.
//!
//! **[not verified on a Mac]** Written against the Apple documentation and the
//! objc2 0.6.5 / objc2-app-kit 0.3.2 bindings (the versions wlr-platform uses),
//! type-checked with `tools/cross/check.sh`; it has never run on macOS.
//! Things to check first on real hardware are marked like this one: the item
//! appears without a Dock icon, the menu opens and its actions reach the
//! manager, the icon changes with the state while the menu is open, the
//! start of the service brings the link back, and "Quit" stops the service
//! (`launchctl bootout`), closes the window and ends the process with exit code 0.

use std::{
    cell::RefCell,
    path::PathBuf,
    process::{Command, ExitCode},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use anyhow::Context;
use dispatch2::DispatchQueue;
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType,
    NSImage, NSMenu, NSMenuDelegate, NSMenuItem, NSStatusBar, NSStatusItem,
    NSVariableStatusItemLength,
};
use objc2_foundation::{NSPoint, NSString, ns_string};
use wlr_gui::{
    instance,
    link::{LinkEvent, ManagerLink},
    service::{
        self, Action as ServiceAction, Outcome, Service, ServiceCapability, ServiceError,
        ServiceView,
    },
    tray::{
        Action as TrayAction, Summary, Text,
        leave::{self, Left, Way},
        menu::{self, Click, Effect, Line},
    },
};

use crate::menu_bar::MenuBarView;

const USAGE: &str = "\
usage: wallarium-tray [--socket PATH]

Shows an item for the live wallpapers in the macOS menu bar.

  --socket PATH  manager control socket (default: $WLR_CONTROL_SOCKET,
                 then $TMPDIR/wallarium/manager.sock)
  WLR_GUI_BIN     path of wallarium-picker (default: next to this binary)

Exit codes: 0 “Quit” in the menu, 1 any error.
";

/// The shortest gap between two service queries on menu opening, as on Linux.
const QUERY_INTERVAL: Duration = Duration::from_secs(2);

/// How long a new tray waits for one that is just leaving, as on Linux.
const LEAVING: Duration = Duration::from_secs(5);

/// What reaches the controller thread.
enum Message {
    Link(Box<LinkEvent>),
    Menu(TrayAction),
    /// The menu is about to show: refresh the service state (user action, no timer).
    MenuOpened,
    Service(ServiceAction),
    ServiceDone(ServiceAction, Result<Outcome, ServiceError>),
    /// The way out has ended: well, or with what is still running.
    Left(Result<Left, String>),
}

pub fn run() -> anyhow::Result<ExitCode> {
    let mut socket: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = Some(args.next().context("--socket needs a path")?.into()),
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "--version" => {
                println!("wallarium-tray {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            other => anyhow::bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }

    // `main` runs on the process's main thread, the only one AppKit accepts.
    let mtm = MainThreadMarker::new().context("wallarium-tray must run on the main thread")?;

    // The language the picker saved; the tray reads it once, at start.
    let prefs = wlr_gui::settings_keeper::read_prefs();
    wlr_gui::i18n::set_language(prefs.language.resolve());

    let app = NSApplication::sharedApplication(mtm);
    // Accessory: no Dock icon and no application menu, as for the background
    // windows of wlr-platform (decision `platform/macos-activation-policy`).
    // [not verified on a Mac]
    if !app.setActivationPolicy(NSApplicationActivationPolicy::Accessory) {
        anyhow::bail!("NSApplication refused the Accessory activation policy");
    }

    let named = service::manager_is_named(socket.as_deref());
    let _only = match instance::dir() {
        // A tray for a manager of its own stands beside the user's.
        Some(dir) if !named => match leave::only(&dir, LEAVING) {
            Ok(Some(only)) => Some(only),
            Ok(None) => {
                eprintln!("wallarium-tray: the icon is there already");
                return Ok(ExitCode::SUCCESS);
            }
            Err(error) => {
                eprintln!("wallarium-tray: another icon would go unnoticed: {error}");
                None
            }
        },
        _ => None,
    };
    let service = match service::capability() {
        ServiceCapability::Available(_) if named => None,
        ServiceCapability::Available(service) => Some(service),
        ServiceCapability::Unavailable { reason, .. } => {
            eprintln!("wallarium-tray: service control unavailable: {reason}");
            None
        }
    };

    let (tx, rx) = mpsc::channel::<Message>();
    let item = MenuBarItem::new(mtm, tx.clone());
    let view = service.as_ref().map(|_| ServiceView::default());
    item.show(MenuBarView::of(
        &Summary::offline(),
        view.as_ref(),
        Way::default(),
    ));
    TRAY.with_borrow_mut(|tray| *tray = Some(item));

    let link_tx = tx.clone();
    let link = ManagerLink::start(
        socket,
        concat!("wallarium-tray/", env!("CARGO_PKG_VERSION")),
        move |event| {
            let _ = link_tx.send(Message::Link(Box::new(event)));
        },
    )
    .context("starting the manager link")?;
    let controller = std::thread::Builder::new()
        .name("tray-controller".into())
        .spawn(move || control(&rx, &tx, &link, service.as_ref()))
        .context("starting the tray controller thread")?;

    // Returns after `stop_app`, which the controller asks for on "Quit".
    // [not verified on a Mac]
    app.run();

    // Takes the item down on the main thread before the controller is joined
    // (it has left its loop already, nothing dispatches any more).
    drop(TRAY.with_borrow_mut(Option::take));
    if controller.join().is_err() {
        anyhow::bail!("the tray controller thread panicked");
    }
    Ok(ExitCode::SUCCESS)
}

/// The controller loop: the manager link, the menu actions and the service,
/// as in `linux.rs`. Every change goes to the main thread as one
/// [`MenuBarView`]. Ends on "Quit" by stopping the application.
fn control(
    rx: &Receiver<Message>,
    tx: &Sender<Message>,
    link: &ManagerLink,
    service: Option<&Service>,
) {
    // The latest manager snapshot only, no history; kept because a service
    // message changes the menu without a new snapshot.
    let mut summary = Summary::offline();
    let mut view = service.map(|_| ServiceView::default());
    let mut way = Way::default();
    let mut last_query: Option<Instant> = None;
    while let Ok(message) = rx.recv() {
        match message {
            Message::Link(event) => match *event {
                LinkEvent::Status(current) => {
                    if summary.mood.is_offline() {
                        way.goes_on();
                    }
                    summary = Summary::of(&current);
                    if let Some(view) = &mut view {
                        view.connection(true);
                    }
                }
                LinkEvent::Offline(failure) => {
                    summary = Summary::offline_of(wlr_gui::link::Offline::of(&failure));
                    if let Some(view) = &mut view {
                        view.connection(false);
                    }
                }
                LinkEvent::Done {
                    result: Err(failure),
                    ..
                } => {
                    eprintln!("wallarium-tray: {}", failure.message);
                    continue;
                }
                _ => continue,
            },
            Message::Menu(action) => match menu::effect(action) {
                Effect::OpenPicker(page) => {
                    open_gui(page);
                    way.goes_on();
                }
                Effect::Manager(request) => {
                    link.send(request);
                    way.goes_on();
                }
                Effect::Quit => {
                    if way == Way::Leaving {
                        continue;
                    }
                    let left_tx = tx.clone();
                    match leave::leave(service.cloned(), instance::dir(), move |left| {
                        let _ = left_tx.send(Message::Left(left));
                    }) {
                        Ok(()) => way = Way::Leaving,
                        Err(error) => eprintln!("wallarium-tray: {error}"),
                    }
                }
            },
            Message::Left(left) => match left {
                Ok(Left::Gone) => break,
                Ok(Left::Back) => way = Way::Stays,
                Err(why) => {
                    eprintln!("wallarium-tray: {why}");
                    way = Way::Failed;
                }
            },
            Message::MenuOpened => {
                let (Some(service), Some(state)) = (service, &mut view) else {
                    continue;
                };
                let fresh = last_query.is_some_and(|at| at.elapsed() < QUERY_INTERVAL);
                if fresh || !state.may_query() {
                    continue;
                }
                last_query = Some(Instant::now());
                // Not marked busy: a click on start/stop right after opening
                // the menu must work.
                run_service(service, ServiceAction::Query, tx);
                continue;
            }
            Message::Service(action) => {
                let (Some(service), Some(state)) = (service, &mut view) else {
                    continue;
                };
                if state.busy.is_some() || !run_service(service, action, tx) {
                    continue;
                }
                state.begin(action);
                way.goes_on();
            }
            Message::ServiceDone(action, result) => {
                let Some(state) = &mut view else { continue };
                if let Some(error) = state.finish(action, result) {
                    eprintln!("wallarium-tray: {error}");
                }
            }
        }
        let shown = MenuBarView::of(&summary, view.as_ref(), way);
        DispatchQueue::main().exec_async(move || {
            TRAY.with_borrow(|tray| {
                if let Some(tray) = tray {
                    tray.show(shown);
                }
            });
        });
    }
    DispatchQueue::main().exec_async(stop_app);
}

/// Runs `action` off the controller loop; the result comes back as a message.
fn run_service(service: &Service, action: ServiceAction, tx: &Sender<Message>) -> bool {
    let tx = tx.clone();
    match service.spawn(action, move |result| {
        let _ = tx.send(Message::ServiceDone(action, result));
    }) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("wallarium-tray: {error}");
            false
        }
    }
}

/// Starts the picker on `page`; a running picker shows itself instead
/// (single instance: `$TMPDIR/wallarium/gui.sock`).
fn open_gui(page: &str) {
    let program = std::env::var_os("WLR_GUI_BIN")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|exe| exe.with_file_name("wallarium-picker"))
        });
    let Some(program) = program else {
        eprintln!("wallarium-tray: cannot locate wallarium-picker");
        return;
    };
    match Command::new(&program).arg("--page").arg(page).spawn() {
        // Reap the picker when it exits so it does not stay a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(error) => eprintln!("wallarium-tray: starting {}: {error}", program.display()),
    }
}

thread_local! {
    /// The menu-bar item, on the main thread only: blocks dispatched to the
    /// main queue reach it here. `None` before `run` sets it up and after the
    /// application stopped.
    static TRAY: RefCell<Option<MenuBarItem>> = const { RefCell::new(None) };
}

/// Ivars of [`MenuTarget`]: where clicks go and what the menu shows now.
struct TargetState {
    tx: Sender<Message>,
    /// The view the `NSMenu` was last filled from: tags index its entries.
    view: RefCell<Option<MenuBarView>>,
}

define_class!(
    // SAFETY:
    // - NSObject has no subclassing requirements.
    // - The class does not implement Drop; its ivars drop with it.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WallariumTrayMenuTarget"]
    #[ivars = TargetState]
    struct MenuTarget;

    impl MenuTarget {
        /// The action of every action item. Runs inside AppKit, so it must
        /// not panic: the borrow is shared and `show` never holds one across
        /// a call back into AppKit.
        // SAFETY: the selector takes the sending NSMenuItem and returns void.
        #[unsafe(method(itemClicked:))]
        fn item_clicked(&self, item: &NSMenuItem) {
            let action = self
                .ivars()
                .view
                .borrow()
                .as_ref()
                .and_then(|view| view.action(item.tag()));
            let message = match action {
                Some(Click::Tray(action)) => Message::Menu(action),
                Some(Click::Service(action)) => Message::Service(action),
                None => return,
            };
            let _ = self.ivars().tx.send(message);
        }
    }

    // SAFETY: NSObjectProtocol has no safety requirements.
    unsafe impl NSObjectProtocol for MenuTarget {}

    // SAFETY: the one method below has the signature the protocol declares.
    unsafe impl NSMenuDelegate for MenuTarget {
        /// The menu is about to open: the controller may ask `launchctl` for
        /// the service state. Only sends on a channel; never panics.
        /// [not verified on a Mac]
        // SAFETY: the selector takes the opening NSMenu and returns void.
        #[unsafe(method(menuWillOpen:))]
        fn menu_will_open(&self, _menu: &NSMenu) {
            let _ = self.ivars().tx.send(Message::MenuOpened);
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, tx: Sender<Message>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetState {
            tx,
            view: RefCell::new(None),
        });
        // SAFETY: NSObject's init has this signature and returns the object.
        unsafe { msg_send![super(this), init] }
    }
}

/// The status item, its menu and the click target, owned by the main thread.
struct MenuBarItem {
    mtm: MainThreadMarker,
    status_item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    target: Retained<MenuTarget>,
}

impl MenuBarItem {
    fn new(mtm: MainThreadMarker, tx: Sender<Message>) -> Self {
        let target = MenuTarget::new(mtm, tx);
        let menu =
            NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(Text::Title.get()));
        // Notes stay disabled and actions enabled as set, not by AppKit's
        // validation.
        menu.setAutoenablesItems(false);
        // The delegate is a weak reference: the target is owned by this
        // struct (`Retained<MenuTarget>`), and Drop clears the delegate
        // before releasing it.
        menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        let status_item =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        status_item.setMenu(Some(&menu));
        Self {
            mtm,
            status_item,
            menu,
            target,
        }
    }

    /// Shows `view`: icon and tooltip always, the menu lines only when they
    /// changed.
    fn show(&self, view: MenuBarView) {
        if let Some(button) = self.status_item.button(self.mtm) {
            match symbol_image(view.icon.symbol) {
                Some(image) => {
                    // Template: drawn in the menu bar's colour (light, dark,
                    // highlighted). [not verified on a Mac]
                    image.setTemplate(true);
                    button.setImage(Some(&image));
                    button.setTitle(ns_string!(""));
                }
                // Before macOS 11, or a symbol this system does not have.
                None => {
                    button.setImage(None);
                    button.setTitle(&NSString::from_str(view.icon.fallback));
                }
            }
            button.setAppearsDisabled(view.icon.dimmed);
            button.setToolTip(Some(&NSString::from_str(&view.tooltip)));
        }
        let state = self.target.ivars();
        let rebuild = state
            .view
            .borrow()
            .as_ref()
            .is_none_or(|shown| !shown.same_menu(&view));
        if rebuild {
            self.fill_menu(&view);
        }
        state.view.replace(Some(view));
    }

    /// Replaces the menu lines with those of `view`. The action of a line is
    /// looked up by its tag (the index) when it is clicked.
    fn fill_menu(&self, view: &MenuBarView) {
        let mtm = self.mtm;
        self.menu.removeAllItems();
        for (index, line) in view.menu.lines.iter().enumerate() {
            // A menu has a dozen lines; an impossible overflow maps to a tag
            // that names no line.
            let tag = isize::try_from(index).unwrap_or(isize::MAX);
            let item = match *line {
                Line::Separator => NSMenuItem::separatorItem(mtm),
                Line::Note(text) => {
                    let item = menu_item(mtm, text.get(), None);
                    item.setEnabled(false);
                    item
                }
                Line::Item { label, enabled, .. } => {
                    let item = self.action_item(label, tag);
                    item.setEnabled(enabled);
                    item
                }
            };
            self.menu.addItem(&item);
        }
    }

    /// A clickable line titled `title` whose click reports `tag`.
    fn action_item(&self, title: &str, tag: isize) -> Retained<NSMenuItem> {
        let item = menu_item(self.mtm, title, Some(sel!(itemClicked:)));
        let target: &AnyObject = &self.target;
        // SAFETY: `target` is a MenuTarget, the class that implements
        // `itemClicked:`, the item's action (the "correct type" setTarget
        // asks for). `NSMenuItem.target` is a weak reference: the item does
        // not keep the target alive and AppKit may keep the item itself
        // longer than our menu does, so no claim is made about when items
        // die. The target lives as long as this struct's
        // `Retained<MenuTarget>`, i.e. for the whole life of the menu.
        unsafe { item.setTarget(Some(target)) };
        item.setTag(tag);
        item
    }
}

impl Drop for MenuBarItem {
    fn drop(&mut self) {
        // Runs on the main thread (the item lives in its thread-local).
        self.menu.removeAllItems();
        self.menu.setDelegate(None);
        self.status_item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.status_item);
    }
}

/// The SF Symbol `name`, labelled for accessibility with the tray title.
fn symbol_image(name: &str) -> Option<Retained<NSImage>> {
    // `+[NSImage imageWithSystemSymbolName:accessibilityDescription:]` is
    // macOS 11+; on an older system the call raises an exception instead of
    // answering nil. Apple Silicon always runs 11+, an Intel build may not.
    let available = NSImage::class()
        .metaclass()
        .responds_to(sel!(imageWithSystemSymbolName:accessibilityDescription:));
    if !available {
        return None;
    }
    NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str(name),
        Some(&NSString::from_str(Text::Title.get())),
    )
}

/// A menu line with `title`; `action` is `None` (an inactive note) or
/// `itemClicked:`.
fn menu_item(mtm: MainThreadMarker, title: &str, action: Option<Sel>) -> Retained<NSMenuItem> {
    // SAFETY: `action` is None or `itemClicked:`, a valid selector that
    // MenuTarget implements; the key equivalent is an empty string (none).
    unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            ns_string!(""),
        )
    }
}

/// Ends `NSApplication.run` (main queue). `stop:` takes effect only after the
/// next event is handled and a dispatched block is not an event, so an empty
/// application-defined event follows it (winit and glfw do the same).
/// [not verified on a Mac]
fn stop_app() {
    let Some(mtm) = MainThreadMarker::new() else {
        // The main queue runs on the main thread; nothing to do otherwise.
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.stop(None);
    let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
        NSEventType::ApplicationDefined,
        NSPoint::new(0.0, 0.0),
        NSEventModifierFlags::empty(),
        0.0,
        0,
        None,
        0,
        0,
        0,
    );
    if let Some(event) = event {
        app.postEvent_atStart(&event, false);
    }
}
