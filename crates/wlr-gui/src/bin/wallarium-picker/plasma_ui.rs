//! "Desktop icons in KDE Plasma" in settings (`ui/plasma.slint`): carries out
//! what [`wlr_gui::plasma::Switch`] decides. Plasma is asked on one thread, one
//! step after another; the thread and the clocks end with the window.

use std::{cell::RefCell, sync::mpsc};

use slint::{ComponentHandle, Timer, TimerMode, Weak};
use wlr_control::protocol::Status;
use wlr_gui::plasma::{self, Happened, Icons, Step, Switch};

use crate::{AppWindow, PlasmaBackend};

struct Runner {
    window: Weak<AppWindow>,
    switch: Switch,
    /// Attempts of this process, to name the next.
    attempts: u32,
    plasma: mpsc::Sender<Step>,
    clock: Timer,
    look: Timer,
}

thread_local! {
    // UI thread only; set when Plasma is in the session.
    static RUNNER: RefCell<Option<Runner>> = const { RefCell::new(None) };
    // The service can be known before Plasma answers that it is there.
    static ICONS: RefCell<Option<Icons>> = const { RefCell::new(None) };
}

/// Looks for Plasma once and wires the section. An attempt that an earlier
/// window left open is found by the first count and goes on.
pub fn install(window: &AppWindow) {
    // The type and the order of the two windows are for Plasma on Wayland.
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|name| name.is_empty()) {
        return;
    }
    let weak = window.as_weak();
    let (plasma, steps) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("plasma".into())
        .spawn(move || {
            if !plasma::is_present().unwrap_or(false) {
                return;
            }
            let _ = weak.upgrade_in_event_loop(move |window| attach(&window, plasma));
            for step in steps {
                if let Some(happened) = carry_out(step) {
                    let _ = slint::invoke_from_event_loop(move || on(happened));
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("wallarium-picker: Plasma was not asked: {error}");
    }
}

fn attach(window: &AppWindow, plasma: mpsc::Sender<Step>) {
    RUNNER.set(Some(Runner {
        window: window.as_weak(),
        switch: Switch::default(),
        attempts: 0,
        plasma,
        clock: Timer::default(),
        look: Timer::default(),
    }));
    let ui = window.global::<PlasmaBackend>();
    ui.on_enable(|| on(Happened::EnablePressed));
    ui.on_restore(|| on(Happened::RestorePressed));
    ui.on_query(|| {
        with(|runner| runner.plasma.send(Step::Count));
    });
    ui.set_available(true);
    on(Happened::Status(ICONS.with_borrow(|icons| *icons)));
    with(|runner| runner.plasma.send(Step::Count));
}

/// The service's status changed; `None`: it is not there.
pub fn status(status: Option<&Status>) {
    let icons = status.map(Icons::of);
    if ICONS.replace(icons) != icons {
        on(Happened::Status(icons));
    }
}

/// A step that goes to Plasma, on the thread for it.
fn carry_out(step: Step) -> Option<Happened> {
    let quiet = |what: &str, result: Result<(), plasma::Refusal>| {
        if let Err(refusal) = result {
            eprintln!("wallarium-picker: Plasma: {what}: {}", refusal.detail());
        }
        None
    };
    match step {
        Step::Count => Some(Happened::Counted(plasma::count())),
        Step::Enable { attempt } => Some(Happened::Enabled(plasma::enable(&attempt))),
        Step::Look { attempt } => Some(Happened::Looked(plasma::look(&attempt))),
        Step::Restore { attempt } => Some(Happened::Restored(plasma::restore(attempt.as_deref()))),
        // Left open, it is found and confirmed again at the next start.
        Step::Settle { attempt } => quiet("closing the switch", plasma::settle(&attempt)),
        Step::AskService => quiet("telling the service", plasma::ask_service()),
        Step::Wait | Step::StartClock | Step::StopClock => None,
    }
}

fn on(happened: Happened) {
    with(|runner| {
        let attempts = &mut runner.attempts;
        let steps = runner.switch.on(happened, || {
            *attempts += 1;
            format!("{}-{attempts}", std::process::id())
        });
        for step in steps {
            match step {
                Step::Wait => {
                    runner
                        .look
                        .start(TimerMode::SingleShot, plasma::LOOK_AGAIN, || {
                            on(Happened::LookAgain);
                        });
                }
                Step::StartClock => {
                    runner
                        .clock
                        .start(TimerMode::SingleShot, plasma::CONFIRM, || {
                            on(Happened::TimeIsUp);
                        });
                }
                Step::StopClock => runner.clock.stop(),
                step => {
                    let _ = runner.plasma.send(step);
                }
            }
        }
        if let Some(window) = runner.window.upgrade() {
            show(&window.global::<PlasmaBackend>(), &runner.switch);
        }
    });
}

fn show(ui: &PlasmaBackend<'_>, switch: &Switch) {
    let number = |n: u32| i32::try_from(n).unwrap_or(i32::MAX);
    ui.set_icons(match switch.icons() {
        None => 0,
        Some(Icons::NoWallpaper) => 1,
        Some(Icons::Covered) => 2,
        Some(Icons::Shown) => 3,
    });
    ui.set_desktops(number(switch.desktops().total));
    ui.set_ours(number(switch.desktops().ours));
    ui.set_busy(switch.busy());
    let (code, detail) = switch
        .refusal()
        .map_or((0, ""), |refusal| (refusal.code(), refusal.detail()));
    ui.set_refusal_detail(detail.into());
    ui.set_refusal(code);
}

fn with<T>(act: impl FnOnce(&mut Runner) -> T) -> Option<T> {
    RUNNER.with_borrow_mut(|runner| runner.as_mut().map(act))
}
