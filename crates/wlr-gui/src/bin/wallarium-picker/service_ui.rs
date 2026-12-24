//! The manager's OS service in the window (`ui/service.slint`): «Запустить сервис»
//! in the offline banner and the «Сервис обоев» card in settings, with the line
//! saying whether this session can show the tray icon (decision `gui/tray-exit-without-sni-watcher`).
//!
//! Kept apart from the controller in `app.rs`: it only needs the window and
//! the toasts. The link notices a started service by its socket.

use std::sync::atomic::{AtomicBool, Ordering};

use slint::{ComponentHandle, Weak};
use wlr_gui::{
    service::{
        self, Action, Outcome, Service, ServiceCapability, ServiceError, ServiceView, UnitState,
    },
    tr,
    tray_host::{self, HostStatus},
};
use wlr_host_env::{InstallSource, ServiceStart};

use crate::{AppWindow, ServiceBackend, app};

/// Probes the capability once and wires the service callbacks. With `start_service` a
/// service that is off is started for the window that opens: whoever opens
/// Wallarium wants it to run, also after “Quit” in the tray.
pub fn install(window: &AppWindow, start_service: bool) {
    let ui = window.global::<ServiceBackend>();
    let weak = window.as_weak();
    ui.on_probe_tray_host(move || probe_tray_host(weak.clone()));
    let service = match service::capability() {
        ServiceCapability::Available(service) => service,
        ServiceCapability::Unavailable { key, reason, field } => {
            eprintln!("wallarium-picker: service control unavailable: {reason}");
            ui.set_available(false);
            let (kind, detail) = match ServiceStart::of_this_host() {
                ServiceStart::Command(command) => (0, command),
                ServiceStart::NotInstalled => (1, String::new()),
                ServiceStart::Unknown(error) => (2, error.to_string()),
            };
            ui.set_start_kind(kind);
            ui.set_start_detail(detail.into());
            ui.set_reason_key(key.index());
            ui.set_reason_field(field.unwrap_or_default().into());
            ui.set_reason(reason.into());
            return;
        }
    };
    ui.set_available(true);
    ui.set_unit(service.unit().into());
    let path = service.install_path().display();
    ui.set_install_source(
        match service.install_source() {
            InstallSource::User => tr!("{} — the user's file", path),
            InstallSource::System => tr!("{} — the package's file", path),
        }
        .into(),
    );
    let controller = Controller {
        window: window.as_weak(),
        service,
    };
    let start = controller.clone();
    ui.on_start(move || start.run(Action::Start));
    let stop = controller.clone();
    ui.on_stop(move || stop.run(Action::Stop));
    let query = controller.clone();
    ui.on_query(move || query.run(Action::Query));
    ui.on_offline(move |was_online| {
        VIEW.with_borrow_mut(|view| view.connection(false));
        // A service that goes while the window is open was turned off, or has failed.
        if start_service && !was_online {
            controller.start_if_off();
        }
        if let Some(window) = controller.window.upgrade() {
            show(&window);
        }
    });
}

/// A tray-host probe is on its way (the settings page was reopened quickly).
static PROBING: AtomicBool = AtomicBool::new(false);

/// One `NameHasOwner` off the UI thread; the answer goes to `ServiceBackend`.
fn probe_tray_host(window: Weak<AppWindow>) {
    if PROBING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("tray-host".into())
        .spawn(move || {
            let status = tray_host::probe();
            PROBING.store(false, Ordering::Release);
            if let HostStatus::Unknown(reason) = &status {
                eprintln!("wallarium-picker: tray host check failed: {reason}");
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window.upgrade() {
                    let ui = window.global::<ServiceBackend>();
                    ui.set_tray_host(status.code());
                    ui.set_tray_host_detail(status.detail().into());
                }
            });
        });
    if let Err(error) = spawned {
        PROBING.store(false, Ordering::Release);
        eprintln!("wallarium-picker: tray host check not started: {error}");
    }
}

/// Whether a service in this state is started for the window that opens.
fn starts(state: &Outcome) -> bool {
    // One that is on its way out has been left before this window came; the start
    // waits for its end.
    matches!(
        state,
        Outcome::State(UnitState::Inactive | UnitState::Deactivating)
    )
}

#[derive(Clone)]
struct Controller {
    window: Weak<AppWindow>,
    service: Service,
}

thread_local! {
    // UI thread only: the window's view of the service.
    static VIEW: std::cell::RefCell<ServiceView> = std::cell::RefCell::new(ServiceView::default());
}

impl Controller {
    /// Starts the service unless it runs, is on its way or has failed: a failed one
    /// waits for the person, who then sees the reason.
    fn start_if_off(&self) {
        let controller = self.clone();
        let asked = self.service.spawn(Action::Query, move |state| {
            if state.is_ok_and(|state| starts(&state)) {
                let _ = slint::invoke_from_event_loop(move || controller.run(Action::Start));
            }
        });
        if let Err(error) = asked {
            eprintln!("wallarium-picker: {error}");
        }
    }

    fn run(&self, action: Action) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let allowed = VIEW.with_borrow(|view| match action {
            Action::Query => view.may_query(),
            _ => view.busy.is_none(),
        });
        if !allowed {
            return;
        }
        let weak = self.window.clone();
        let spawned = self.service.spawn(action, move |result| {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    finished(&window, action, result);
                }
            });
        });
        match spawned {
            Ok(()) => {
                // A query is not "busy": start/stop right after opening the page must work.
                if action != Action::Query {
                    VIEW.with_borrow_mut(|view| view.begin(action));
                }
                show(&window);
            }
            Err(error) => toast_error(&window, &error.to_string()),
        }
    }
}

fn finished(window: &AppWindow, action: Action, result: Result<Outcome, ServiceError>) {
    let error = VIEW.with_borrow_mut(|view| view.finish(action, result));
    show(window);
    let ui = window.global::<ServiceBackend>();
    match (action, error) {
        // A failed query only leaves the state unknown; the user did not ask to act.
        (Action::Query, Some(error)) => eprintln!("wallarium-picker: {error}"),
        (_, Some(error)) => toast_error(window, &error),
        (Action::Start, None) => {
            let label = ui.get_started_label().to_string();
            app::with_app(move |app| app.toast(1, 0, &label, ""));
        }
        (Action::Stop, None) => {
            let label = ui.get_stopped_label().to_string();
            app::with_app(move |app| app.toast(1, 0, &label, ""));
        }
        (Action::Query, None) => {}
    }
}

fn toast_error(window: &AppWindow, detail: &str) {
    let label = window
        .global::<ServiceBackend>()
        .get_failed_label()
        .to_string();
    let detail = detail.to_owned();
    app::with_app(move |app| app.toast(2, 0, &label, &detail));
}

/// Pushes the view into `ServiceBackend` (codes documented in `ui/service.slint`).
fn show(window: &AppWindow) {
    let (state, busy) = VIEW.with_borrow(|view| {
        let state = match &view.state {
            None | Some(UnitState::Other(_)) => 0,
            Some(UnitState::Active) => 1,
            Some(UnitState::Inactive) => 2,
            Some(UnitState::Failed) => 3,
            Some(UnitState::Activating) => 4,
            Some(UnitState::Deactivating) => 5,
        };
        let busy = match view.busy {
            Some(Action::Start) => 1,
            Some(Action::Stop) => 2,
            _ => 0,
        };
        (state, busy)
    });
    let ui = window.global::<ServiceBackend>();
    ui.set_state(state);
    ui.set_busy(busy);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_window_starts_a_service_that_is_off_and_nothing_else() {
        for state in [UnitState::Inactive, UnitState::Deactivating] {
            assert!(starts(&Outcome::State(state)));
        }
        for state in [
            UnitState::Active,
            UnitState::Activating,
            UnitState::Failed,
            UnitState::Other("maintenance".into()),
        ] {
            assert!(!starts(&Outcome::State(state.clone())), "{state:?}");
        }
    }
}
