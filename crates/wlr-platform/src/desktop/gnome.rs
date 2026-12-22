//! GNOME adapter of the layout signal.
//!
//! Mutter shows its windows to no other process: `org.gnome.Shell.Introspect`
//! answers only the desktop portals and has no positions, and there is no
//! foreign-toplevel protocol. The engine's GNOME Shell extension, which GNOME
//! needs anyway to place the background window (`crate::gnome`), reads the
//! layout inside the Shell and hands over the same snapshot as the KWin
//! script, without titles or application names.
//!
//! The connection is the common one of [`super::shell_feed`]; to subscribe,
//! this adapter calls `WatchLayout` on the extension, which then sends its
//! snapshots to the caller until the caller leaves the bus.
use std::{os::unix::net::UnixStream, path::Path};

use super::DesktopError;
use super::shell_feed::{Address, Feed, Link};
use super::snapshot::Sink;
use crate::dbus::METHOD_RETURN;
use crate::gnome;

/// The extension's bus name and where it delivers its snapshots.
pub(crate) const EXTENSION: Address = Address {
    name: gnome::NAME,
    path: "/io/github/wallarium/GnomeLayout",
    interface: "io.github.wallarium.GnomeLayout1",
};

struct Extension;

/// One connection lifetime on the session bus at `bus`; `Ok(false)` once
/// `stop` is shut down.
pub(crate) fn session(
    bus: &Path,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    super::shell_feed::session(bus, stop, sink, |_unique| Ok(Extension))
}

impl Feed for Extension {
    const ADDRESS: Address = EXTENSION;

    fn subscribe(
        &mut self,
        link: &mut Link<'_, '_>,
        owner: &str,
    ) -> Result<Option<()>, DesktopError> {
        let Some(reply) = link.call(owner, gnome::PATH, gnome::INTERFACE, "WatchLayout", &[])?
        else {
            return Ok(None);
        };
        if reply.kind != METHOD_RETURN {
            return Err(DesktopError::Message(
                "the GNOME Shell extension refused WatchLayout".into(),
            ));
        }
        Ok(Some(()))
    }

    fn delivered(&mut self) {}

    /// Leaving the bus ends the subscription.
    fn close(self, _: &mut Link<'_, '_>, _: Option<&str>) {}
}

#[cfg(test)]
#[path = "gnome_tests.rs"]
mod tests;
