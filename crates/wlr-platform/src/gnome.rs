//! GNOME on Wayland: what the engine and its GNOME Shell extension
//! (`dist/gnome/wallarium@wallarium.github.io`) say to each other.
//!
//! Mutter has no layer shell, and an ordinary client cannot go below other
//! windows. So the background is an xdg toplevel tagged with the output it
//! covers ([`window_tag`], `xdg_toplevel_tag_v1`, GNOME 49 and later), and the
//! extension turns exactly that window into a desktop window (decision
//! `platform/gnome-desktop-window-and-extension`).
//!
//! Any client can set any tag, so the display process first tells the
//! extension over the session bus which output it is about to cover
//! ([`Claim`]). The extension asks the bus daemon for the process behind the
//! caller and accepts only windows of that process, for as long as the
//! caller stays on the bus.

use std::{io, os::unix::net::UnixStream, path::Path};

use crate::{
    dbus::{Connection, METHOD_RETURN, Message, session_bus},
    desktop::connect_session_bus,
};

/// The extension's id, as `gnome-extensions` takes it.
pub(crate) const EXTENSION: &str = "wallarium@wallarium.github.io";
/// The name the extension owns on the session bus while it is enabled.
pub(crate) const NAME: &str = "io.github.wallarium.GnomeShell";
pub(crate) const PATH: &str = "/io/github/wallarium/GnomeShell";
/// The interface version is part of the name: an extension of another version
/// does not know the method and refuses.
pub(crate) const INTERFACE: &str = "io.github.wallarium.GnomeShell1";
/// Replies here are empty or one short error text.
const MAX_MESSAGE: usize = 64 * 1024;

/// Why GNOME cannot show the background.
#[derive(Debug, thiserror::Error)]
pub enum GnomeRefusal {
    /// Mutter has no `xdg_toplevel_tag_manager_v1`, which appeared in 49.
    #[error("Wallarium needs GNOME 49 or newer; this GNOME Shell is older")]
    TooOld,
    /// Nobody owns the extension's name on the session bus.
    #[error(
        "the Wallarium extension of GNOME Shell is not running; enable it with \
         `gnome-extensions enable {EXTENSION}` (right after installing it, log out and in first)"
    )]
    ExtensionMissing,
    /// The extension answered with an error.
    #[error(
        "the Wallarium extension of GNOME Shell refused the wallpaper window \
         (after an update, log out and in to load the new extension): {0}"
    )]
    Refused(String),
    /// The environment names no session bus.
    #[error("no D-Bus session bus, which the Wallarium extension of GNOME Shell is reached over")]
    NoSessionBus,
    /// The session bus failed.
    #[error("D-Bus session bus: {0}")]
    Bus(#[source] io::Error),
}

/// The tag of the background window of `output`.
pub(crate) fn window_tag(output: &str) -> String {
    format!("wallarium:{output}")
}

/// The extension's permission for this process to show the background of one
/// output. It lasts while the bus connection is open, so it is kept with the
/// window.
#[derive(Debug)]
pub(crate) struct Claim {
    _connection: UnixStream,
}

impl Claim {
    /// Asks the extension on this session's bus. Waits for at most a few
    /// bounded replies; without the extension the bus daemon answers at once.
    pub(crate) fn request(output: &str) -> Result<Self, GnomeRefusal> {
        let bus = session_bus(|name| std::env::var_os(name)).ok_or(GnomeRefusal::NoSessionBus)?;
        Self::request_at(&bus, output)
    }

    pub(crate) fn request_at(bus: &Path, output: &str) -> Result<Self, GnomeRefusal> {
        let (reply, stream) = ask(bus, (NAME, PATH, INTERFACE, "Claim"), output)?;
        if reply.kind == METHOD_RETURN {
            return Ok(Self {
                _connection: stream,
            });
        }
        Err(match reply.error_name.as_deref() {
            // The daemon's answer for a name nobody owns or can start.
            Some(
                "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner",
            ) => GnomeRefusal::ExtensionMissing,
            name => GnomeRefusal::Refused(
                reply
                    .strings()
                    .ok()
                    .and_then(|texts| texts.first().map(|text| (*text).to_owned()))
                    .or_else(|| name.map(str::to_owned))
                    .unwrap_or_else(|| "no reason given".into()),
            ),
        })
    }
}

/// Whether GNOME could show a background now: `window_tags` is whether the
/// registry had `xdg_toplevel_tag_manager_v1`. The display process finds out
/// the same by itself; this lets a request be refused before anything starts.
pub(crate) fn check(window_tags: bool) -> Result<(), GnomeRefusal> {
    if !window_tags {
        return Err(GnomeRefusal::TooOld);
    }
    let bus = session_bus(|name| std::env::var_os(name)).ok_or(GnomeRefusal::NoSessionBus)?;
    check_extension(&bus)
}

/// Whether the extension is on the bus.
fn check_extension(bus: &Path) -> Result<(), GnomeRefusal> {
    const BUS: &str = "org.freedesktop.DBus";
    let (reply, _) = ask(
        bus,
        (BUS, "/org/freedesktop/DBus", BUS, "GetNameOwner"),
        NAME,
    )?;
    if reply.kind == METHOD_RETURN {
        Ok(())
    } else {
        Err(GnomeRefusal::ExtensionMissing)
    }
}

/// One call of `(destination, path, interface, member)` with one string on a
/// new bus connection: the reply and the connection, still open.
fn ask(
    bus: &Path,
    (destination, path, interface, member): (&str, &str, &str, &str),
    argument: &str,
) -> Result<(Message, UnixStream), GnomeRefusal> {
    let stream =
        connect_session_bus(bus).map_err(|error| GnomeRefusal::Bus(io::Error::other(error)))?;
    let kept = stream.try_clone().map_err(GnomeRefusal::Bus)?;
    // Nothing stops this short exchange: its other end stays open.
    let (_open, stop) = UnixStream::pair().map_err(GnomeRefusal::Bus)?;
    let mut connection = Connection::new(stream, &stop, MAX_MESSAGE);
    let stopped = || GnomeRefusal::Bus(io::ErrorKind::Interrupted.into());
    connection
        .authenticate()
        .map_err(GnomeRefusal::Bus)?
        .ok_or_else(stopped)?;
    let reply = connection
        .call(
            destination,
            path,
            interface,
            member,
            &[argument],
            &mut |_| {},
        )
        .map_err(GnomeRefusal::Bus)?
        .ok_or_else(stopped)?;
    Ok((reply, kept))
}

#[cfg(test)]
#[path = "gnome_tests.rs"]
mod tests;
