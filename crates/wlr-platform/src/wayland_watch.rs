//! The event loop of a watcher with its own Wayland connection: dispatches
//! one queue until the watcher is stopped, ends by itself or loses the
//! connection; and what the end of a connection means ([`closed`]).

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};
use smithay_client_toolkit::reexports::{
    calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
    calloop_wayland_source::WaylandSource,
};
use std::{
    cell::Cell,
    io,
    ops::ControlFlow,
    os::{fd::AsFd, unix::net::UnixStream},
    rc::Rc,
    time::{Duration, Instant},
};
use wayland_client::{Connection, EventQueue, backend::WaylandError};

use crate::display_session::Lost;

/// Whether `error` says that the compositor closed the connection. Its
/// refusals are something else: a protocol error, or for an error of
/// `wl_display` itself an I/O error of another kind (libwayland reports
/// EINVAL, ENOMEM or EFAULT there).
pub(crate) fn closed(error: &WaylandError) -> bool {
    use io::ErrorKind;
    matches!(error, WaylandError::Io(error) if matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof
    ))
}

/// Whether the server has closed its end of `connection` by now. The kernel
/// knows as soon as it happens, before anybody has read it. Never waits.
pub(crate) fn hung_up(connection: &impl AsFd) -> bool {
    let mut ends = [PollFd::new(connection, PollFlags::empty())];
    poll(&mut ends, Some(&Timespec::default())).is_ok()
        && ends[0].revents().contains(PollFlags::HUP)
}

/// How `connection`, on which something failed, was lost.
pub(crate) fn lost(connection: &Connection) -> Lost {
    match connection.backend().last_error() {
        Some(error) if closed(&error) => Lost::Closed,
        _ => Lost::Refused,
    }
}

/// Sleeps for `duration`; false if `stop` became readable meanwhile.
pub(crate) fn pause(stop: &UnixStream, duration: Duration) -> io::Result<bool> {
    let until = Instant::now() + duration;
    loop {
        let left = Timespec::try_from(until.saturating_duration_since(Instant::now()))
            .map_err(io::Error::other)?;
        match poll(&mut [PollFd::new(stop, PollFlags::IN)], Some(&left)) {
            Ok(0) => return Ok(true),
            Ok(_) => return Ok(false),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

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
