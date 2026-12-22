//! The event loop of a watcher with its own Wayland connection: dispatches
//! one queue until the watcher is stopped, ends by itself or loses the
//! connection.

use smithay_client_toolkit::reexports::{
    calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
    calloop_wayland_source::WaylandSource,
};
use std::{cell::Cell, io, ops::ControlFlow, os::unix::net::UnixStream, rc::Rc};
use wayland_client::{Connection, EventQueue};

/// Dispatches `queue` into `state`, calling `after` once per wake-up, until
/// `stop` becomes readable or `after` breaks. Between events the thread
/// sleeps without a timeout. Nothing is dispatched after that.
///
/// # Errors
/// The connection or the local event loop failed.
pub(crate) fn run<S: 'static>(
    connection: &Connection,
    queue: EventQueue<S>,
    stop: &UnixStream,
    state: &mut S,
    mut after: impl FnMut(&mut S) -> ControlFlow<()>,
) -> io::Result<()> {
    let mut events = EventLoop::<S>::try_new()?;
    WaylandSource::new(connection.clone(), queue)
        .insert(events.handle())
        .map_err(|error| io::Error::from(error.error))?;
    let stopped = Rc::new(Cell::new(false));
    let seen = Rc::clone(&stopped);
    events
        .handle()
        .insert_source(
            Generic::new(stop.try_clone()?, Interest::READ, Mode::Level),
            move |_, _, _| {
                seen.set(true);
                Ok(PostAction::Remove)
            },
        )
        .map_err(|error| io::Error::from(error.error))?;
    loop {
        events.dispatch(None, state)?;
        if stopped.get() || after(state).is_break() {
            return Ok(());
        }
    }
}
