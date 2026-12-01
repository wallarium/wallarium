//! Hyprland adapter of the layout signal.
//!
//! Hyprland exposes two sockets in its instance directory
//! (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE`): `.socket2.sock`
//! streams `EVENT>>DATA` lines, `.socket.sock` answers one request per
//! connection and closes it. The adapter reads the event stream and, after
//! a chunk holding an event that can move windows, asks `j/monitors` and
//! `j/clients` and classifies from them. No timer: between events the
//! thread blocks on the event socket.
//!
//! Hyprland handles `.socket.sock` synchronously and stalls while a client
//! keeps it open, so each request is bounded in time and size and its
//! connection closed right after the reply.
use std::{
    io::{ErrorKind, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

use serde_json::Value;

use super::DesktopError;
use super::coverage::{OutputView, rect};
use super::snapshot::{Desktop, MAX_OUTPUTS, MAX_WINDOWS, Sink, valid_output};

/// Largest `j/clients` reply accepted (about 1.5 KiB per window).
pub(crate) const MAX_CLIENTS_REPLY: usize = 8 << 20;
/// Largest `j/monitors` reply accepted.
pub(crate) const MAX_MONITORS_REPLY: usize = 1 << 20;
/// Event names are short ASCII words; a longer one is not a known event.
const MAX_EVENT_NAME: usize = 64;
/// One request may take this long before the session fails.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Splits the event stream into event names. Only the name before `>>` is
/// kept (at most [`MAX_EVENT_NAME`] bytes); the data, which can carry a
/// window title of any length, is skipped without buffering.
#[derive(Default)]
pub(crate) struct Lines {
    name: Vec<u8>,
    skipping: bool,
    overlong: bool,
}
impl Lines {
    pub(crate) fn feed(&mut self, bytes: &[u8], mut sink: impl FnMut(&[u8])) {
        for &byte in bytes {
            match byte {
                b'\n' => {
                    sink(if self.overlong { b"" } else { &self.name });
                    self.name.clear();
                    self.skipping = false;
                    self.overlong = false;
                }
                _ if self.skipping => {}
                b'>' => self.skipping = true,
                _ if self.name.len() == MAX_EVENT_NAME => {
                    self.overlong = true;
                    self.skipping = true;
                }
                _ => self.name.push(byte),
            }
        }
    }
}

/// Whether an event can change which windows cover an output, so the
/// layout is asked again. Titles, urgency, layers, keyboard layouts,
/// submaps and screencasts cannot. Hyprland sends no event for a resize or
/// a floating drag; `activewindow` (focus) follows most of them.
pub(crate) fn moves_windows(name: &[u8]) -> bool {
    matches!(
        name,
        b"workspace"
            | b"workspacev2"
            | b"focusedmon"
            | b"focusedmonv2"
            | b"activewindow"
            | b"activewindowv2"
            | b"fullscreen"
            | b"monitorremoved"
            | b"monitorremovedv2"
            | b"monitoradded"
            | b"monitoraddedv2"
            | b"moveworkspace"
            | b"moveworkspacev2"
            | b"activespecial"
            | b"activespecialv2"
            | b"openwindow"
            | b"closewindow"
            | b"movewindow"
            | b"movewindowv2"
            | b"changefloatingmode"
            | b"togglegroup"
            | b"moveintogroup"
            | b"moveoutofgroup"
            | b"configreloaded"
            | b"pin"
            | b"minimized"
    )
}

/// How a workspace is named in one reply: Hyprland ≥ 0.5x gives an
/// `address` (empty for none), older releases a numeric `id` (0 for no
/// special workspace) and a `name`. Monitors and clients of one reply use
/// the same form.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Address(String),
    Id(i64),
}

fn workspace_key(workspace: &Value) -> Option<Key> {
    if let Some(address) = workspace["address"].as_str() {
        return (!address.is_empty()).then(|| Key::Address(address.to_owned()));
    }
    workspace["id"].as_i64().filter(|id| *id != 0).map(Key::Id)
}

/// Fullscreen in the compositor's sense (not maximized): an integer mode
/// with the fullscreen value (2; 3 in releases where the modes were bit
/// flags), or the older boolean with `fullscreenMode` 0 (1 is maximized).
fn fullscreen(client: &Value) -> bool {
    match &client["fullscreen"] {
        Value::Number(mode) => mode.as_u64().is_some_and(|mode| mode >= 2),
        Value::Bool(true) => client["fullscreenMode"].as_u64() != Some(1),
        _ => false,
    }
}

fn pair(value: &Value) -> Option<(f64, f64)> {
    match value.as_array()?.as_slice() {
        [x, y] => Some((x.as_f64()?, y.as_f64()?)),
        _ => None,
    }
}

/// The per-output view of a `j/monitors` and a `j/clients` reply.
///
/// # Errors
/// Malformed replies or ones over the output or window bounds.
pub(crate) fn parse(monitors: &Value, clients: &Value) -> Result<Desktop, &'static str> {
    let monitors = monitors
        .as_array()
        .ok_or("Hyprland monitors are not an array")?;
    let clients = clients
        .as_array()
        .ok_or("Hyprland clients are not an array")?;
    if monitors.len() > MAX_OUTPUTS {
        return Err("Hyprland monitors exceed bound");
    }
    if clients.len() > MAX_WINDOWS {
        return Err("Hyprland clients exceed bound");
    }
    let mut views: Vec<(String, [Option<Key>; 2], OutputView)> = Vec::new();
    for monitor in monitors {
        if monitor["disabled"].as_bool() == Some(true) {
            continue;
        }
        let name = monitor["name"]
            .as_str()
            .ok_or("Hyprland monitor name missing")?;
        let number = |key: &str| {
            monitor[key]
                .as_f64()
                .ok_or("Hyprland monitor geometry missing")
        };
        let (x, y, scale) = (number("x")?, number("y")?, number("scale")?);
        let (mut width, mut height) = (number("width")? / scale, number("height")? / scale);
        // wl_output transforms 1, 3, 5 and 7 turn the mode by 90 degrees.
        let transform = monitor["transform"].as_u64().unwrap_or(0);
        if transform > 7 {
            return Err("Hyprland monitor transform invalid");
        }
        if transform % 2 == 1 {
            std::mem::swap(&mut width, &mut height);
        }
        let area = rect(x, y, width, height)
            .filter(|_| scale > 0. && width > 0. && height > 0.)
            .ok_or("Hyprland monitor geometry invalid")?;
        if !valid_output(name) || views.iter().any(|(other, ..)| other == name) {
            return Err("Hyprland monitor name invalid or repeated");
        }
        views.push((
            name.to_owned(),
            [
                workspace_key(&monitor["activeWorkspace"]),
                workspace_key(&monitor["specialWorkspace"]),
            ],
            OutputView::new(area),
        ));
    }
    for client in clients {
        if client["mapped"].as_bool() != Some(true) || client["hidden"].as_bool() == Some(true) {
            continue;
        }
        let Some(key) = workspace_key(&client["workspace"]) else {
            continue;
        };
        let mut shown = views
            .iter_mut()
            .filter(|(_, visible, _)| visible.iter().any(|v| v.as_ref() == Some(&key)))
            .peekable();
        if shown.peek().is_none() {
            continue; // On a workspace no monitor shows.
        }
        let window = pair(&client["at"])
            .zip(pair(&client["size"]))
            .and_then(|((x, y), (w, h))| rect(x, y, w, h))
            .ok_or("Hyprland client geometry malformed")?;
        let fullscreen = fullscreen(client);
        for (_, _, view) in shown {
            view.windows.push(window);
            view.fullscreen |= fullscreen;
        }
    }
    Ok(views
        .into_iter()
        .map(|(name, _, view)| (name, view))
        .collect())
}

/// One request on `.socket.sock`; `None` once `stop` is shut down.
fn request(
    directory: &Path,
    command: &[u8],
    limit: usize,
    stop: &UnixStream,
) -> Result<Option<Vec<u8>>, DesktopError> {
    let mut stream =
        super::ipc::connect_owned(&directory.join(".socket.sock"), "Hyprland request socket")?;
    stream.write_all(command)?;
    let deadline = Instant::now() + REQUEST_TIMEOUT;
    let mut reply = Vec::new();
    let mut chunk = vec![0u8; 65536];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(DesktopError::Message("Hyprland request timed out".into()));
        }
        if !super::ipc::wait(stop, Some(&stream), Some(left))? {
            return Ok(None);
        }
        match stream.read(&mut chunk) {
            // Hyprland closes the connection after the reply.
            Ok(0) => return Ok(Some(reply)),
            Ok(count) => {
                if reply.len() + count > limit {
                    return Err(DesktopError::Message(
                        format!("Hyprland reply exceeds {limit} bytes").into(),
                    ));
                }
                reply.extend_from_slice(&chunk[..count]);
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// Asks for monitors and clients; the outer `None` means stopped.
fn query(
    directory: &Path,
    stop: &UnixStream,
) -> Result<Option<Result<Desktop, &'static str>>, DesktopError> {
    let Some(monitors) = request(directory, b"j/monitors", MAX_MONITORS_REPLY, stop)? else {
        return Ok(None);
    };
    let Some(clients) = request(directory, b"j/clients", MAX_CLIENTS_REPLY, stop)? else {
        return Ok(None);
    };
    let json = |bytes: &[u8]| {
        serde_json::from_slice::<Value>(bytes).map_err(|_| "Hyprland reply is not JSON")
    };
    Ok(Some(
        json(&monitors).and_then(|monitors| parse(&monitors, &json(&clients)?)),
    ))
}

/// One connection lifetime on the instance at `directory`; `Ok(false)`
/// once `stop` is shut down.
pub(crate) fn session(
    directory: &Path,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    let mut events =
        super::ipc::connect_owned(&directory.join(".socket2.sock"), "Hyprland event socket")?;
    let mut lines = Lines::default();
    let mut refresh = true;
    let mut chunk = vec![0u8; 65536];
    loop {
        if std::mem::take(&mut refresh) {
            match query(directory, stop)? {
                Some(desktop) => sink.snapshot(desktop),
                None => return Ok(false),
            }
        }
        if !super::ipc::wait(stop, Some(&events), None)? {
            return Ok(false);
        }
        let count = match events.read(&mut chunk) {
            Ok(0) => return Err(DesktopError::Message("Hyprland event socket closed".into())),
            Ok(count) => count,
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let mut seen = 0;
        lines.feed(&chunk[..count], |name| {
            seen += 1;
            refresh |= moves_windows(name);
        });
        sink.events(seen);
    }
}

#[cfg(test)]
#[path = "hyprland_tests.rs"]
pub(crate) mod tests;
