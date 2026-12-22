//! Layout snapshots pushed by a program inside the compositor over the D-Bus
//! session bus: the part common to the KWin script and the GNOME Shell
//! extension.
//!
//! One connection to the session bus:
//! 1. subscribe to `NameOwnerChanged` of the feed's bus name and ask its
//!    owner (the desktop may come up after the manager: then wait for it, no
//!    timer);
//! 2. let the adapter ask the owner for snapshots ([`Feed::subscribe`]);
//! 3. answer every `Snapshot(s)` call on the feed's object path and publish
//!    the parsed snapshot through the [`Sink`].
//!
//! Only the current owner of the bus name may describe the layout: the bus
//! daemon sets the sender of every message, so another session client cannot
//! pass for it; its calls get no answer and change nothing. A lost owner ends
//! the connection (every output `Unknown`).
use std::{
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::DesktopError;
use super::snapshot::Sink;
use super::window_snapshot::parse_snapshot;
use crate::dbus::{Connection, METHOD_CALL, METHOD_RETURN, Message, Next, SIGNAL, Writer, strings};

/// The method the feed calls on this connection: one JSON string.
pub(crate) const SNAPSHOT: &str = "Snapshot";
pub(crate) const BUS: &str = "org.freedesktop.DBus";
pub(crate) const BUS_PATH: &str = "/org/freedesktop/DBus";
/// Largest message accepted: a snapshot of [`super::snapshot::MAX_WINDOWS`]
/// windows at a few hundred bytes each stays below it.
const MAX_MESSAGE: usize = 4 << 20;
/// Messages kept while waiting for a reply; a flood beyond ends the
/// connection.
const MAX_QUEUED: usize = 256;
/// A subscribed feed that sends no first snapshot within this bound failed;
/// the connection is retried.
const FIRST_SNAPSHOT: Duration = Duration::from_secs(10);

/// Where a feed lives on the bus and where it delivers its snapshots.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Address {
    /// Well-known name whose owner may describe the layout.
    pub(crate) name: &'static str,
    /// Object path of this connection the snapshots are sent to.
    pub(crate) path: &'static str,
    /// Interface of the `Snapshot` call.
    pub(crate) interface: &'static str,
}

/// The adapter's side of one connection.
pub(crate) trait Feed {
    const ADDRESS: Address;

    /// Asks the current `owner` for snapshots; called once per connection.
    /// `None` on stop.
    fn subscribe(
        &mut self,
        link: &mut Link<'_, '_>,
        owner: &str,
    ) -> Result<Option<()>, DesktopError>;

    /// The owner delivered a snapshot.
    fn delivered(&mut self);

    /// The connection ends (stop or failure). Must not wait for a reply.
    fn close(self, link: &mut Link<'_, '_>, owner: Option<&str>);
}

/// The connection and the messages that arrived while a reply was awaited.
pub(crate) struct Link<'c, 's> {
    pub(crate) connection: &'c mut Connection<'s>,
    queued: Vec<Message>,
}

impl<'c, 's> Link<'c, 's> {
    pub(crate) fn new(connection: &'c mut Connection<'s>) -> Self {
        Self {
            connection,
            queued: Vec::new(),
        }
    }

    /// The next message, the ones that arrived during a call first.
    pub(crate) fn next(&mut self, deadline: Option<Instant>) -> Result<Next, DesktopError> {
        if self.queued.is_empty() {
            return Ok(self.connection.next(deadline)?);
        }
        Ok(Next::Message(self.queued.remove(0)))
    }

    /// Subscribes to the signals `rule` matches; `None` on stop.
    pub(crate) fn add_match(&mut self, rule: &str) -> Result<Option<()>, DesktopError> {
        let Some(added) = self.call(BUS, BUS_PATH, BUS, "AddMatch", &[rule])? else {
            return Ok(None);
        };
        if added.kind != METHOD_RETURN {
            return Err(DesktopError::Message("AddMatch refused".into()));
        }
        Ok(Some(()))
    }

    /// Subscribes to owner changes of the well-known `name`
    /// ([`owner_change`]) and returns its owner now (`Some(None)`: not on the
    /// bus yet). `None` on stop.
    pub(crate) fn watch_owner(
        &mut self,
        name: &str,
    ) -> Result<Option<Option<String>>, DesktopError> {
        // Subscribed before asking: no owner change falls between the two.
        let rule = format!(
            "type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{name}'"
        );
        if self.add_match(&rule)?.is_none() {
            return Ok(None);
        }
        let Some(reply) = self.call(BUS, BUS_PATH, BUS, "GetNameOwner", &[name])? else {
            return Ok(None);
        };
        // An error is `NameHasNoOwner`.
        if reply.kind != METHOD_RETURN {
            return Ok(Some(None));
        }
        match reply.strings()?.as_slice() {
            [unique] if !unique.is_empty() => Ok(Some(Some((*unique).to_owned()))),
            _ => Err(DesktopError::Message("malformed GetNameOwner reply".into())),
        }
    }

    /// Asks for the well-known `name`; while another connection has it, this
    /// one waits in the bus's queue. `None` on stop.
    pub(crate) fn own_name(&mut self, name: &str) -> Result<Option<()>, DesktopError> {
        let mut body = Writer::default();
        body.string(name);
        // No flags: do not replace an owner, stay queued.
        body.u32(0);
        match self.request(BUS, BUS_PATH, BUS, "RequestName", ("su", &body.bytes))? {
            Next::Stop => Ok(None),
            Next::Message(reply) if reply.kind == METHOD_RETURN => Ok(Some(())),
            _ => Err(DesktopError::Message(format!("no bus name {name}").into())),
        }
    }

    /// A method call whose reply is awaited; `None` on stop.
    pub(crate) fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        arguments: &[&str],
    ) -> Result<Option<Message>, DesktopError> {
        let (signature, body) = strings(arguments);
        match self.request(destination, path, interface, member, (&signature, &body))? {
            Next::Stop => Ok(None),
            Next::Message(reply) => Ok(Some(reply)),
            Next::Timeout => Err(DesktopError::Message(
                format!("D-Bus: no reply to {member}").into(),
            )),
        }
    }

    /// [`Self::call`] with a marshalled `(signature, body)`; a peer that does
    /// not answer in time is `Timeout`, not a lost connection.
    pub(crate) fn request(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        arguments: (&str, &[u8]),
    ) -> Result<Next, DesktopError> {
        let mut overflow = false;
        let queued = &mut self.queued;
        let reply = self.connection.request(
            destination,
            path,
            interface,
            member,
            arguments,
            &mut |message| {
                if queued.len() < MAX_QUEUED {
                    queued.push(message);
                } else {
                    overflow = true;
                }
            },
        )?;
        if overflow {
            return Err(DesktopError::Message(
                format!("D-Bus message flood while waiting for {member}").into(),
            ));
        }
        Ok(reply)
    }
}

/// Whether `message` is the `member` of `interface` on object `path`.
pub(crate) fn is_member(message: &Message, path: &str, interface: &str, member: &str) -> bool {
    message.path.as_deref() == Some(path)
        && message.interface.as_deref() == Some(interface)
        && message.member.as_deref() == Some(member)
}

/// The well-known name and its new owner (`None`: it left the bus) when
/// `message` is the bus daemon's `NameOwnerChanged`.
pub(crate) fn owner_change(
    message: &Message,
) -> Result<Option<(&str, Option<&str>)>, DesktopError> {
    if message.kind != SIGNAL
        || message.sender.as_deref() != Some(BUS)
        || !is_member(message, BUS_PATH, BUS, "NameOwnerChanged")
    {
        return Ok(None);
    }
    let arguments = message.strings()?;
    let [name, _, new] = arguments[..] else {
        return Err(DesktopError::Message("malformed NameOwnerChanged".into()));
    };
    Ok(Some((name, (!new.is_empty()).then_some(new))))
}

/// One connection lifetime on the session bus at `bus`; `feed` builds the
/// adapter's side from this connection's unique bus name. `Ok(false)` once
/// `stop` is shut down.
pub(crate) fn session<F: Feed>(
    bus: &Path,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
    feed: impl FnOnce(String) -> Result<F, DesktopError>,
) -> Result<bool, DesktopError> {
    let stream = super::ipc::connect_owned(bus, "D-Bus session bus")?;
    let mut connection = Connection::new(stream, stop, MAX_MESSAGE);
    let Some(unique) = connection.authenticate()? else {
        return Ok(false);
    };
    let mut feed = feed(unique)?;
    let mut link = Link::new(&mut connection);
    let mut owner = None;
    let result = watch(&mut link, &mut feed, &mut owner, sink);
    feed.close(&mut link, owner.as_deref());
    result
}

fn watch<F: Feed>(
    link: &mut Link<'_, '_>,
    feed: &mut F,
    owner: &mut Option<String>,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    let name = F::ADDRESS.name;
    // Without an owner the feed is not on the bus yet.
    let Some(current) = link.watch_owner(name)? else {
        return Ok(false);
    };
    *owner = current;
    let mut subscribed = false;
    // Until the first snapshot after a subscription: when to give up.
    let mut first_by = None;
    loop {
        if !subscribed && let Some(owner) = owner.as_deref() {
            if feed.subscribe(link, owner)?.is_none() {
                return Ok(false);
            }
            subscribed = true;
            first_by = Some(Instant::now() + FIRST_SNAPSHOT);
        }
        match link.next(first_by)? {
            Next::Stop => return Ok(false),
            Next::Timeout => {
                return Err(DesktopError::Message(
                    format!("{name} sent no layout snapshot").into(),
                ));
            }
            Next::Message(message) => {
                if handle(link.connection, feed, owner, sink, &message)? {
                    first_by = None;
                }
            }
        }
    }
}

/// Whether `message` was a snapshot from the feed's owner.
fn handle<F: Feed>(
    connection: &mut Connection<'_>,
    feed: &mut F,
    owner: &mut Option<String>,
    sink: &mut Sink<'_>,
    message: &Message,
) -> Result<bool, DesktopError> {
    let Address {
        name,
        path,
        interface,
    } = F::ADDRESS;
    if let Some((changed, new)) = owner_change(message)? {
        if changed != name {
            return Ok(false);
        }
        match owner {
            Some(owner) if Some(owner.as_str()) != new => {
                return Err(DesktopError::Message(
                    format!("{name} left the session bus").into(),
                ));
            }
            Some(_) => {}
            None => *owner = new.map(str::to_owned),
        }
        return Ok(false);
    }
    if message.kind != METHOD_CALL || !is_member(message, path, interface, SNAPSHOT) {
        return Ok(false);
    }
    sink.events(1);
    let (Some(owner), Some(sender)) = (owner, &message.sender) else {
        return Ok(false);
    };
    if owner != sender {
        return Ok(false);
    }
    let desktop = match message.strings().ok().as_deref() {
        Some([text]) => serde_json::from_str::<Value>(text)
            .map_err(|_| "layout snapshot is not JSON")
            .and_then(|root| parse_snapshot(&root)),
        _ => Err("layout snapshot is not one string"),
    };
    sink.snapshot(desktop);
    feed.delivered();
    connection.reply(message.serial, sender)?;
    Ok(true)
}

#[cfg(test)]
#[path = "fake_session_bus.rs"]
pub(crate) mod fake;
