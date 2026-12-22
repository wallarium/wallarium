//! User idle state in GNOME from Mutter's idle monitor on the session bus,
//! the counterpart of `ext-idle-notify` (which Mutter does not have), run by
//! [`super::IdleWatch`].
//!
//! Mutter keeps the watches: `AddIdleWatch` fires every time the user has
//! been idle for the timeout and, like `ext-idle-notify` v1, respects idle
//! inhibitors; `AddUserActiveWatch` fires once on the next input and is added
//! after each idle. Both answer with an id and fire as the signal
//! `WatchFired(id)`, which Mutter sends to this connection only. Between them
//! the thread sleeps: no timer, no polling.
use std::{os::unix::net::UnixStream, path::Path, time::Duration};

use super::idle_watch::Ended;
use crate::dbus::{Connection, METHOD_RETURN, Message, Next, SIGNAL, Writer};

pub(crate) const NAME: &str = "org.gnome.Mutter.IdleMonitor";
pub(crate) const PATH: &str = "/org/gnome/Mutter/IdleMonitor/Core";
const BUS: &str = "org.freedesktop.DBus";
const MAX_MESSAGE: usize = 64 * 1024;
/// Signals kept while waiting for a reply; a flood beyond ends the watch.
const MAX_QUEUED: usize = 64;

/// Mutter's watches of one connection.
struct Watches<'c, 's> {
    connection: &'c mut Connection<'s>,
    /// Unique name of Mutter: only its signals count.
    owner: String,
    queued: Vec<Message>,
}

impl Watches<'_, '_> {
    /// Adds a watch and returns its id; `None` on stop.
    fn add(&mut self, member: &str, signature: &str, body: &[u8]) -> Result<Option<u32>, Ended> {
        let queued = &mut self.queued;
        let mut flood = false;
        let reply = self
            .connection
            .call_with_body(
                (&self.owner, PATH, NAME, member),
                (signature, body),
                &mut |message| {
                    if queued.len() < MAX_QUEUED {
                        queued.push(message);
                    } else {
                        flood = true;
                    }
                },
            )
            .map_err(|_| "disconnected")?;
        if flood {
            return Err("disconnected");
        }
        match reply {
            None => Ok(None),
            Some(reply) if reply.kind == METHOD_RETURN => {
                reply.uint32().map(Some).map_err(|_| "unavailable")
            }
            Some(_) => Err("unavailable"),
        }
    }

    /// The id of the next fired watch; `None` on stop.
    fn fired(&mut self) -> Result<Option<u32>, Ended> {
        loop {
            let message = if self.queued.is_empty() {
                match self.connection.next(None).map_err(|_| "disconnected")? {
                    Next::Stop => return Ok(None),
                    Next::Timeout => continue,
                    Next::Message(message) => message,
                }
            } else {
                self.queued.remove(0)
            };
            if message.kind == SIGNAL
                && message.sender.as_deref() == Some(&self.owner)
                && message.interface.as_deref() == Some(NAME)
                && message.member.as_deref() == Some("WatchFired")
            {
                return message.uint32().map(Some).map_err(|_| "disconnected");
            }
        }
    }
}

/// One connection lifetime on the session bus at `bus`; `Ok(())` on stop.
pub(crate) fn session(
    bus: &Path,
    timeout: Duration,
    stop: &UnixStream,
    publish: &dyn Fn(Option<bool>, &'static str),
) -> Result<(), Ended> {
    let stream = super::connect_session_bus(bus).map_err(|_| "unavailable")?;
    let mut connection = Connection::new(stream, stop, MAX_MESSAGE);
    if connection
        .authenticate()
        .map_err(|_| "unavailable")?
        .is_none()
    {
        return Ok(());
    }
    let Some(owner) = connection
        .call(
            BUS,
            "/org/freedesktop/DBus",
            BUS,
            "GetNameOwner",
            &[NAME],
            &mut |_| {},
        )
        .map_err(|_| "unavailable")?
    else {
        return Ok(());
    };
    let owner = match owner.strings().as_deref() {
        Ok([owner]) if owner.starts_with(':') => (*owner).to_owned(),
        _ => return Err("unavailable"),
    };
    let mut watches = Watches {
        connection: &mut connection,
        owner,
        queued: Vec::new(),
    };
    let mut interval = Writer::default();
    interval.u64(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
    // A user already idle for longer fires it at once.
    let Some(idle) = watches.add("AddIdleWatch", "t", &interval.bytes)? else {
        return Ok(());
    };
    publish(Some(false), "connected");
    let mut active = None;
    while let Some(id) = watches.fired()? {
        if id == idle {
            publish(Some(true), "connected");
            if active.is_none() {
                match watches.add("AddUserActiveWatch", "", &[])? {
                    None => return Ok(()),
                    added => active = added,
                }
            }
        } else if active == Some(id) {
            active = None;
            publish(Some(false), "connected");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "mutter_idle_tests.rs"]
mod tests;
