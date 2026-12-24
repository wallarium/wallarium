//! Whether the session can show a tray icon at all (decisions `gui/tray-exit-without-sni-watcher`, `gui/zbus-direct-dependency`).
//!
//! The tray is a StatusNotifierItem: it registers with
//! `org.kde.StatusNotifierWatcher` on the session bus, which the panel (KDE,
//! waybar, Dux Modular Shell, GNOME with the AppIndicator extension) owns.
//! Without that name the icon has nowhere to go: `wallarium-tray` exits with
//! [`NO_HOST_EXIT`] and the picker's settings say why.
//!
//! One D-Bus call per question, never a timer: [`probe`] asks `NameHasOwner`
//! once; [`wait_for_watcher`] waits for the `NameOwnerChanged` signal with a
//! deadline. On macOS the tray is a menu-bar item and the menu bar is always
//! there: [`probe`] answers available without asking anything. Elsewhere
//! there is no tray and [`probe`] says so.

use std::time::Duration;

/// Well-known bus name of the StatusNotifierWatcher.
pub const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// Exit code of `wallarium-tray` when the session has no StatusNotifierWatcher.
///
/// Distinct from 1 (any other failure) so a launcher or a script can treat
/// "nowhere to show the icon" as an expected outcome rather than a crash.
pub const NO_HOST_EXIT: u8 = 3;

/// Longest `--wait-for-host` accepted, in seconds.
pub const MAX_WAIT: Duration = Duration::from_secs(300);

/// What `wallarium-tray` prints when it exits with [`NO_HOST_EXIT`], in the
/// current language.
pub fn no_host_message() -> &'static str {
    crate::tr!(
        "wallarium-tray: tray icon unavailable: no StatusNotifierWatcher (org.kde.StatusNotifierWatcher) on the session bus, i.e. no panel that shows application icons. On GNOME enable the “AppIndicator and KStatusNotifierItem Support” extension. Open the picker from the applications menu: “Wallarium”."
    )
}

/// The tray-icon line in the picker's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    /// The tray icon can show: a StatusNotifierWatcher owns its name
    /// (Linux), or the menu bar (macOS).
    Available,
    /// Nobody owns the name: the tray icon cannot show in this session.
    Missing,
    /// The session bus could not be asked; the reason is for the user and the log.
    Unknown(String),
    /// No tray implementation on this OS.
    Unsupported,
}

impl HostStatus {
    /// The answer of one `NameHasOwner` call.
    #[must_use]
    pub fn from_answer(answer: Result<bool, String>) -> Self {
        match answer {
            Ok(true) => Self::Available,
            Ok(false) => Self::Missing,
            Err(reason) => Self::Unknown(reason),
        }
    }

    /// Code for `ServiceBackend.tray-host` (documented in `ui/service.slint`):
    /// 0 unsupported (line hidden), 1 available, 2 missing, 3 unknown.
    #[must_use]
    pub fn code(&self) -> i32 {
        match self {
            Self::Unsupported => 0,
            Self::Available => 1,
            Self::Missing => 2,
            Self::Unknown(_) => 3,
        }
    }

    /// Detail shown after the line (the reason of [`HostStatus::Unknown`]).
    #[must_use]
    pub fn detail(&self) -> &str {
        match self {
            Self::Unknown(reason) => reason,
            _ => "",
        }
    }
}

/// Asks the session bus once whether a StatusNotifierWatcher is there
/// (Linux); on macOS the menu bar always is.
///
/// Blocks for one round trip on Linux (connect + `NameHasOwner`); call it
/// from a background thread in a UI.
#[must_use]
pub fn probe() -> HostStatus {
    #[cfg(target_os = "linux")]
    {
        HostStatus::from_answer(linux::name_has_owner(WATCHER).map_err(|error| error.to_string()))
    }
    // `wallarium-tray` puts an `NSStatusItem` into the menu bar, which every
    // GUI session has (decision `platform/macos-tray-status-item`).
    #[cfg(target_os = "macos")]
    {
        HostStatus::Available
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        HostStatus::Unsupported
    }
}

/// Waits up to `limit` for a StatusNotifierWatcher to appear.
///
/// Subscribes to `NameOwnerChanged` for [`WATCHER`] first and only then asks
/// `NameHasOwner`, so an owner that appears in between is not missed. No polling.
///
/// # Errors
///
/// The session bus is unreachable. `Ok(false)` means the deadline passed.
#[cfg(target_os = "linux")]
pub fn wait_for_watcher(limit: Duration) -> Result<bool, zbus::Error> {
    linux::wait_for_owner(WATCHER, limit)
}

/// Registers this process's tray item again with a panel that has just
/// become able to show items (decision `gui/tray-repeats-changes`).
///
/// A panel can own [`WATCHER`] before anything in it shows items, and Waybar
/// loses an item registered in between: its host lists the registered items,
/// then announces itself and only after that listens for new ones. The
/// announcement (`StatusNotifierHostRegistered`) is the sign to register
/// again. A panel that already shows the item ignores a repetition.
#[cfg(target_os = "linux")]
pub use linux::Registration;

#[cfg(target_os = "linux")]
mod linux {
    use std::{sync::mpsc, time::Duration};

    use zbus::{
        blocking::{Connection, Proxy, fdo::DBusProxy},
        names::BusName,
        proxy::CacheProperties,
    };

    use super::WATCHER;

    /// See [`super::Registration`].
    pub struct Registration {
        watcher: Proxy<'static>,
        item: String,
    }

    impl Registration {
        /// Watches for hosts of the item with bus name `item`; `on_host` runs
        /// on a thread of its own for each. One sign per host announced from
        /// now on; `item` need not exist yet.
        ///
        /// # Errors
        /// The session bus is unreachable or refuses the subscription.
        pub fn watch(
            item: String,
            on_host: impl Fn() + Send + 'static,
        ) -> Result<Self, zbus::Error> {
            let connection = Connection::session()?;
            // Built without asking the panel anything: it may not run yet.
            let watcher: Proxy = zbus::blocking::proxy::Builder::new(&connection)
                .destination(WATCHER)?
                .path("/StatusNotifierWatcher")?
                .interface(WATCHER)?
                .cache_properties(CacheProperties::No)
                .build()?;
            let hosts = watcher.receive_signal("StatusNotifierHostRegistered")?;
            std::thread::Builder::new()
                .name("tray-hosts".into())
                .spawn(move || hosts.for_each(|_| on_host()))?;
            Ok(Self { watcher, item })
        }

        /// Registers the item once more. Does not wait for the panel.
        ///
        /// # Errors
        /// The session bus is unreachable.
        pub fn again(&self) -> Result<(), zbus::Error> {
            self.watcher
                .call_noreply("RegisterStatusNotifierItem", &self.item.as_str())
        }
    }

    pub fn name_has_owner(name: &str) -> Result<bool, zbus::Error> {
        let connection = Connection::session()?;
        let bus = DBusProxy::new(&connection)?;
        Ok(bus.name_has_owner(BusName::try_from(name)?)?)
    }

    pub fn wait_for_owner(name: &str, limit: Duration) -> Result<bool, zbus::Error> {
        let connection = Connection::session()?;
        let bus = DBusProxy::new(&connection)?;
        let changes = bus.receive_name_owner_changed_with_args(&[(0, name)])?;
        if bus.name_has_owner(BusName::try_from(name)?)? {
            return Ok(true);
        }
        // The blocking iterator has no deadline: it runs on its own thread and
        // the answer comes back over a channel. On timeout the thread is left
        // blocked; the caller exits right after.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let appeared = changes
                .into_iter()
                .any(|signal| signal.args().is_ok_and(|args| args.new_owner.is_some()));
            let _ = tx.send(appeared);
        });
        Ok(rx.recv_timeout(limit).unwrap_or(false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_answer_gives_one_status_line() {
        let available = HostStatus::from_answer(Ok(true));
        assert_eq!(available, HostStatus::Available);
        assert_eq!((available.code(), available.detail()), (1, ""));

        let missing = HostStatus::from_answer(Ok(false));
        assert_eq!(missing, HostStatus::Missing);
        assert_eq!((missing.code(), missing.detail()), (2, ""));

        let unknown = HostStatus::from_answer(Err("no session bus".into()));
        assert_eq!((unknown.code(), unknown.detail()), (3, "no session bus"));

        assert_eq!(
            (
                HostStatus::Unsupported.code(),
                HostStatus::Unsupported.detail()
            ),
            (0, "")
        );
    }

    #[test]
    fn no_host_message_says_what_happened_and_what_to_do() {
        // Tests keep the default language, so the message is the English msgid.
        let english = no_host_message();
        let russian = crate::i18n::translate_in(crate::i18n::Language::Russian, english);
        for (message, needles) in [
            (english, ["applications menu", "Wallarium"]),
            (russian, ["меню приложений", "Wallarium"]),
        ] {
            for needle in [
                "StatusNotifierWatcher",
                "AppIndicator and KStatusNotifierItem Support",
            ]
            .into_iter()
            .chain(needles)
            {
                assert!(
                    message.contains(needle),
                    "missing {needle:?} in {message:?}"
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_menu_bar_is_always_a_host() {
        assert_eq!(probe(), HostStatus::Available);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    #[test]
    fn other_systems_have_no_tray() {
        assert_eq!(probe(), HostStatus::Unsupported);
    }
}
