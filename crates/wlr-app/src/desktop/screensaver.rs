//! Whether the screen is locked in an X11 desktop, from its screensaver
//! service on the D-Bus session bus (decision `platform/x11-lock-logind-or-screensaver`).
//!
//! In Cinnamon, MATE and XFCE nobody sets logind's `LockedHint`; the
//! screensaver announces its state itself: `GetActive()` and the signal
//! `ActiveChanged(b)` on its well-known name. "Active" covers both the
//! blanked screen and the lock dialog; for the `locked` policy both mean
//! "the wallpaper is not seen".
//!
//! The watch uses [`wlr_platform::dbus`] for one session bus connection
//! (decision `manager/session-lock-dbus-client-reuse`). For every name in
//! [`SERVICES`] it subscribes to `NameOwnerChanged` and `ActiveChanged`,
//! asks for the current owner and calls that owner's `GetActive`.
//! A screensaver that starts later is noticed by `NameOwnerChanged` (no timer).
//! A signal counts only from the current owner of the name it is for.
//! The bus daemon sets the sender of every message, so another session
//! client cannot pass for the screensaver. An owner without `GetActive` (the inhibit-only
//! `org.freedesktop.ScreenSaver` of a power manager) is skipped until the
//! name changes hands. Several names may answer at once (xfce4-screensaver
//! owns its own and the freedesktop one): the screen is locked when any of
//! them is active.
use std::{os::unix::net::UnixStream, path::Path};

use wlr_platform::dbus::{Connection, METHOD_RETURN, Message, Next, SIGNAL};

use crate::manager_runtime::session_lock::{self, End, Publish};

const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const ACTIVE_CHANGED: &str = "ActiveChanged";

/// A screensaver's D-Bus name, object path and interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Service {
    pub(crate) name: &'static str,
    pub(crate) path: &'static str,
    pub(crate) interface: &'static str,
}

/// The screensavers watched, all on the same connection.
/// cinnamon-screensaver (`src/constants.py`), mate-screensaver and
/// xfce4-screensaver (`src/gs-listener-dbus.c`) use their own names; the
/// freedesktop name is xfce4-screensaver's second one, light-locker's and
/// KDE's [light-locker and KDE are not checked against their source].
pub(crate) const SERVICES: [Service; 4] = [
    Service {
        name: "org.cinnamon.ScreenSaver",
        path: "/org/cinnamon/ScreenSaver",
        interface: "org.cinnamon.ScreenSaver",
    },
    Service {
        name: "org.mate.ScreenSaver",
        path: "/org/mate/ScreenSaver",
        interface: "org.mate.ScreenSaver",
    },
    Service {
        name: "org.xfce.ScreenSaver",
        path: "/org/xfce/ScreenSaver",
        interface: "org.xfce.ScreenSaver",
    },
    Service {
        name: "org.freedesktop.ScreenSaver",
        path: "/org/freedesktop/ScreenSaver",
        interface: "org.freedesktop.ScreenSaver",
    },
];

/// What is known about one name of [`SERVICES`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Entry {
    /// Unique bus name of the current owner.
    owner: Option<String>,
    /// The owner's latest answer or signal.
    active: Option<bool>,
    /// The owner's `GetActive` is still to be asked.
    unread: bool,
}

/// The state of every watched name; pure, fed by the connection loop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Watch {
    entries: [Entry; SERVICES.len()],
}

impl Watch {
    /// The name `index` changed hands (`None`: nobody owns it). Whatever the
    /// previous owner said no longer counts; a new owner is asked.
    pub(crate) fn owner(&mut self, index: usize, owner: Option<&str>) {
        let entry = &mut self.entries[index];
        if entry.owner.as_deref() == owner {
            return;
        }
        *entry = Entry {
            owner: owner.map(str::to_owned),
            active: None,
            unread: owner.is_some(),
        };
    }

    /// Applies one message from the bus: a `NameOwnerChanged` from the bus
    /// daemon for a watched name, or an `ActiveChanged` from the current
    /// owner of a watched name on its path and interface. Everything else,
    /// and a malformed body, changes nothing.
    pub(crate) fn handle(&mut self, message: &Message) {
        if message.kind != SIGNAL {
            return;
        }
        let (Some(sender), Some(path), Some(interface), Some(member)) = (
            message.sender.as_deref(),
            message.path.as_deref(),
            message.interface.as_deref(),
            message.member.as_deref(),
        ) else {
            return;
        };
        if (sender, path, interface, member) == (BUS, BUS_PATH, BUS, "NameOwnerChanged") {
            if let Ok(arguments) = message.strings()
                && let [name, _, new] = arguments[..]
                && let Some(index) = SERVICES.iter().position(|service| service.name == name)
            {
                self.owner(index, Some(new).filter(|new| !new.is_empty()));
            }
            return;
        }
        if member != ACTIVE_CHANGED {
            return;
        }
        let Ok(active) = message.boolean() else {
            return;
        };
        for (service, entry) in SERVICES.iter().zip(&mut self.entries) {
            if service.path == path
                && service.interface == interface
                && entry.owner.as_deref() == Some(sender)
            {
                entry.active = Some(active);
            }
        }
    }

    /// The next owner whose `GetActive` is to be asked: the index of its
    /// name and its unique name.
    pub(crate) fn unread(&self) -> Option<(usize, String)> {
        self.entries.iter().enumerate().find_map(|(index, entry)| {
            entry
                .owner
                .as_ref()
                .filter(|_| entry.unread)
                .map(|owner| (index, owner.clone()))
        })
    }

    /// The answer of `owner` to `GetActive` for the name `index`; ignored
    /// when the name changed hands meanwhile. An error reply or another
    /// body (no such method: an inhibit-only service) leaves the name
    /// without a value until its next owner.
    pub(crate) fn answered(&mut self, index: usize, owner: &str, reply: &Message) {
        let entry = &mut self.entries[index];
        if entry.owner.as_deref() != Some(owner) {
            return;
        }
        entry.unread = false;
        entry.active = (reply.kind == METHOD_RETURN)
            .then(|| reply.boolean().ok())
            .flatten();
    }

    /// The screen is locked when any screensaver is active, unlocked when
    /// one answered and none is active, unknown without an answer.
    pub(crate) fn active(&self) -> Option<bool> {
        let mut known = self.entries.iter().filter_map(|entry| entry.active);
        let first = known.next()?;
        Some(first || known.any(|active| active))
    }

    /// Watch state for status: `screensaver` while some screensaver
    /// answers, `no-screensaver` while none does.
    pub(crate) fn state(&self) -> &'static str {
        if self.active().is_some() {
            "screensaver"
        } else {
            "no-screensaver"
        }
    }
}

/// The match rules of one name: its owner changes and its `ActiveChanged`.
pub(crate) fn rules(service: &Service) -> [String; 2] {
    let Service {
        name,
        path,
        interface,
    } = service;
    [
        format!(
            "type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{name}'"
        ),
        format!(
            "type='signal',sender='{name}',path='{path}',interface='{interface}',member='{ACTIVE_CHANGED}'"
        ),
    ]
}

/// One connection to the session bus at `bus`, published until stop or
/// failure.
pub(crate) fn connect_and_watch(bus: &Path, stop: &UnixStream, publish: Publish<'_>) -> End {
    let Ok(stream) = UnixStream::connect(bus) else {
        return End::Retry("no-bus");
    };
    let mut connection = Connection::new(stream, stop, session_lock::MAX_MESSAGE);
    match session(&mut connection, publish) {
        Ok(end) => end,
        Err(_) => End::Retry("failed"),
    }
}

fn session(connection: &mut Connection<'_>, publish: Publish<'_>) -> std::io::Result<End> {
    if connection.authenticate()?.is_none() {
        return Ok(End::Stop);
    }
    let mut watch = Watch::default();
    // Subscribed before asking: no change falls between the two. Messages
    // that arrive while waiting for a reply are older than the reply and
    // are applied first, in arrival order.
    for service in &SERVICES {
        for rule in rules(service) {
            let Some(added) =
                connection.call(BUS, BUS_PATH, BUS, "AddMatch", &[&rule], &mut |message| {
                    watch.handle(&message);
                })?
            else {
                return Ok(End::Stop);
            };
            if added.kind != METHOD_RETURN {
                return Err(std::io::Error::other("D-Bus: AddMatch refused"));
            }
        }
    }
    for (index, service) in SERVICES.iter().enumerate() {
        let Some(reply) = connection.call(
            BUS,
            BUS_PATH,
            BUS,
            "GetNameOwner",
            &[service.name],
            &mut |message| watch.handle(&message),
        )?
        else {
            return Ok(End::Stop);
        };
        // An error (`NameHasNoOwner`): that screensaver is not running.
        if reply.kind == METHOD_RETURN
            && let Ok(owner) = reply.strings()
            && let [owner] = owner[..]
            && !owner.is_empty()
        {
            watch.owner(index, Some(owner));
        }
    }
    loop {
        while let Some((index, owner)) = watch.unread() {
            let service = &SERVICES[index];
            let Some(reply) = connection.call(
                &owner,
                service.path,
                service.interface,
                "GetActive",
                &[],
                &mut |message| watch.handle(&message),
            )?
            else {
                return Ok(End::Stop);
            };
            watch.answered(index, &owner, &reply);
        }
        publish(watch.active(), watch.state());
        match connection.next(None)? {
            Next::Stop => return Ok(End::Stop),
            Next::Timeout => {}
            Next::Message(message) => watch.handle(&message),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/manager/desktop_screensaver.rs"]
mod tests;
