//! "Desktop icons in KDE Plasma" in settings (`ui/plasma.slint`,
//! [`wlr_gui::plasma`]). Plasma is asked off the UI thread, one question at a
//! time. A switch counts only once the service reports the icons above the
//! wallpaper; if it does not in [`CONFIRM`], the desktops get their previous
//! types back.

use std::{cell::RefCell, time::Duration};

use slint::{ComponentHandle, Timer, TimerMode, Weak};
use wlr_control::protocol::Status;
use wlr_gui::plasma::{self, Desktops, Icons, Refusal};

use crate::{AppWindow, PlasmaBackend};

/// Longest wait for the service to see the type on the desktops: Plasma loads
/// it and maps its windows anew, then the service asks and orders them.
const CONFIRM: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Plasma was told; the service has not seen the type yet.
    Confirming {
        attempt: String,
    },
    /// Plasma is working on it.
    Asked {
        busy: i32,
    },
}

struct Switch {
    window: Weak<AppWindow>,
    phase: Phase,
    /// `None` without the service.
    icons: Option<Icons>,
    attempts: u32,
    deadline: Timer,
}

thread_local! {
    // UI thread only; set when Plasma is in the session.
    static SWITCH: RefCell<Option<Switch>> = const { RefCell::new(None) };
    static ICONS: RefCell<Option<Icons>> = const { RefCell::new(None) };
}

/// Looks for Plasma once and wires the section.
pub fn install(window: &AppWindow) {
    // The type and the order of the two windows are for Plasma on Wayland.
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|name| name.is_empty()) {
        return;
    }
    let weak = window.as_weak();
    ask(
        || plasma::is_present().unwrap_or(false),
        move |present| {
            if let Some(window) = weak.upgrade().filter(|_| present) {
                attach(&window);
            }
        },
    );
}

fn attach(window: &AppWindow) {
    SWITCH.set(Some(Switch {
        window: window.as_weak(),
        phase: Phase::Idle,
        icons: ICONS.with_borrow(|icons| *icons),
        attempts: 0,
        deadline: Timer::default(),
    }));
    let ui = window.global::<PlasmaBackend>();
    ui.on_enable(enable);
    ui.on_restore(restore);
    ui.on_query(query);
    ui.set_available(true);
    show();
    query();
}

/// The service's status changed; `None`: it is not there.
pub fn status(status: Option<&Status>) {
    let icons = status.map(Icons::of);
    ICONS.set(icons);
    let confirmed = with(|switch| {
        switch.icons = icons;
        let done = icons == Some(Icons::Shown) && matches!(switch.phase, Phase::Confirming { .. });
        if done {
            switch.deadline.stop();
            switch.phase = Phase::Idle;
        }
        done
    });
    show();
    if confirmed == Some(true) {
        query();
    }
}

fn enable() {
    let Some(attempt) = start(1, |switch| {
        switch.attempts += 1;
        format!("{}-{}", std::process::id(), switch.attempts)
    }) else {
        return;
    };
    let token = attempt.clone();
    ask(
        move || plasma::enable(&token),
        move |result| match result {
            Err(refusal) => finish(Some(refusal)),
            Ok(()) => {
                with(|switch| {
                    switch.phase = Phase::Confirming { attempt };
                    switch
                        .deadline
                        .start(TimerMode::SingleShot, CONFIRM, take_back);
                });
                // The service may have been quicker than Plasma's answer.
                let icons = ICONS.with_borrow(|icons| *icons);
                if icons == Some(Icons::Shown) {
                    with(|switch| switch.deadline.stop());
                    finish(None);
                }
            }
        },
    );
}

/// Nobody saw the type on the desktops in time.
fn take_back() {
    let Some(Some(attempt)) = with(|switch| {
        let Phase::Confirming { attempt } = &switch.phase else {
            return None;
        };
        let attempt = attempt.clone();
        switch.phase = Phase::Asked { busy: 1 };
        Some(attempt)
    }) else {
        return;
    };
    ask(
        move || plasma::restore(Some(&attempt)),
        |result| {
            finish(Some(match result {
                Ok(()) => Refusal::NotShown,
                Err(failed) => Refusal::NotRestored(failed.detail().to_owned()),
            }));
        },
    );
}

fn restore() {
    if start(2, |_| ()).is_none() {
        return;
    }
    ask(
        || plasma::restore(None),
        |result| {
            finish(
                result
                    .err()
                    .map(|failed| Refusal::NotRestored(failed.detail().to_owned())),
            );
        },
    );
}

fn query() {
    ask(plasma::count, |desktops| match desktops {
        Ok(desktops) => count(desktops),
        Err(refusal) => eprintln!("wallarium-picker: Plasma's desktops: {}", refusal.detail()),
    });
}

fn count(desktops: Desktops) {
    ui(|ui| {
        ui.set_desktops(i32::try_from(desktops.total).unwrap_or(i32::MAX));
        ui.set_ours(i32::try_from(desktops.ours).unwrap_or(i32::MAX));
    });
}

/// Leaves the idle phase for a request; `None` while another one runs.
fn start<T>(busy: i32, prepare: impl FnOnce(&mut Switch) -> T) -> Option<T> {
    let prepared = with(|switch| {
        (switch.phase == Phase::Idle).then(|| {
            switch.phase = Phase::Asked { busy };
            prepare(switch)
        })
    })??;
    ui(|ui| ui.set_refusal(0));
    show();
    Some(prepared)
}

fn finish(refusal: Option<Refusal>) {
    with(|switch| switch.phase = Phase::Idle);
    if let Some(refusal) = refusal {
        eprintln!("wallarium-picker: Plasma's desktop icons: {refusal:?}");
        ui(|ui| {
            ui.set_refusal_detail(refusal.detail().into());
            ui.set_refusal(refusal.code());
        });
    }
    show();
    query();
}

fn show() {
    let Some((busy, block)) = with(|switch| {
        let busy = match switch.phase {
            Phase::Idle => 0,
            Phase::Confirming { .. } => 1,
            Phase::Asked { busy } => busy,
        };
        let block = match switch.icons {
            None => 1,
            Some(Icons::NoWallpaper) => 2,
            Some(Icons::Covered | Icons::Shown) => 0,
        };
        (busy, block)
    }) else {
        return;
    };
    ui(|ui| {
        ui.set_busy(busy);
        ui.set_block(block);
    });
}

fn with<T>(act: impl FnOnce(&mut Switch) -> T) -> Option<T> {
    SWITCH.with_borrow_mut(|switch| switch.as_mut().map(act))
}

fn ui(act: impl FnOnce(&PlasmaBackend<'_>)) {
    if let Some(window) = with(|switch| switch.window.upgrade()).flatten() {
        act(&window.global::<PlasmaBackend>());
    }
}

/// Runs `question` on its own thread and `answer` with its result on the UI
/// thread.
fn ask<T: Send + 'static>(
    question: impl FnOnce() -> T + Send + 'static,
    answer: impl FnOnce(T) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("plasma".into())
        .spawn(move || {
            let result = question();
            let _ = slint::invoke_from_event_loop(move || answer(result));
        });
    if let Err(error) = spawned {
        eprintln!("wallarium-picker: Plasma was not asked: {error}");
        with(|switch| switch.phase = Phase::Idle);
        show();
    }
}
