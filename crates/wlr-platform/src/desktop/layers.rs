//! What other programs draw in the background layer of one output, for
//! compositors that tell (Hyprland, niri).
//!
//! Every layer-shell compositor keeps the surfaces of a layer in the order they
//! came, so the background of a program that starts after the wallpaper covers
//! it. A thread of the display process asks for the layer and wakes the
//! platform loop when the wallpaper is covered or stops being covered. It blocks
//! on its sockets; nothing wakes it while the desktop is still.
//!
//! - Hyprland announces layer surfaces on its event socket: the layer is asked
//!   for after each announcement.
//! - niri has no such event: the layer is asked for after its events about
//!   windows and workspaces, which a panel that comes or goes causes too, and
//!   when the loop wants it ([`LayerWatch::check`]).
use std::{
    io::{ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::Waker,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use super::{Adapter, DesktopError, LayoutEndpoint, hyprland, ipc, niri};
use super::{coverage::Rect, reconnect};
use crate::compositor::{DEFAULT_NAMESPACE, INPUT_NAMESPACE};

/// One surface of a layer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayerSurface {
    pub(crate) namespace: String,
    /// Its rectangle in logical pixels, where the compositor tells it.
    pub(crate) area: Option<Rect>,
}

/// Where the wallpaper stands in the background layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LayerPlace {
    /// It has no surface there.
    Absent,
    /// No other background is above it.
    OnTop,
    /// The surface with this namespace is above it.
    Covered { by: String },
}

impl LayerPlace {
    /// The place in a layer given bottom to top.
    ///
    /// Another wallpaper surface of this engine counts as the wallpaper: while
    /// one replaces the other both are there, and the newer belongs on top. A
    /// surface that leaves a part of the wallpaper uncovered is not a
    /// background; one of unknown size counts as one.
    pub(crate) fn of(layer: &[LayerSurface]) -> Self {
        let Some(own) = layer
            .iter()
            .rposition(|surface| surface.namespace == DEFAULT_NAMESPACE)
        else {
            return Self::Absent;
        };
        let covers = |above: &LayerSurface| match (above.area, layer[own].area) {
            (Some(above), Some(own)) => {
                above.0 <= own.0 && above.1 <= own.1 && above.2 >= own.2 && above.3 >= own.3
            }
            _ => true,
        };
        layer[own + 1..]
            .iter()
            .rfind(|surface| surface.namespace != INPUT_NAMESPACE && covers(surface))
            .map_or(Self::OnTop, |surface| Self::Covered {
                by: surface.namespace.clone(),
            })
    }
}

/// Whom to ask about layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LayerEndpoint {
    /// Hyprland's instance directory.
    Hyprland(PathBuf),
    /// niri's IPC socket.
    Niri(PathBuf),
}

impl LayerEndpoint {
    /// The compositors that tell about layers; sway's IPC does not know them.
    pub(crate) fn of(ipc: &LayoutEndpoint) -> Option<Self> {
        match ipc {
            LayoutEndpoint::Niri(socket) => Some(Self::Niri(socket.clone())),
            LayoutEndpoint::Snapshot(Adapter::Hyprland(directory)) => {
                Some(Self::Hyprland(directory.clone()))
            }
            LayoutEndpoint::Snapshot(_) => None,
        }
    }

    fn background_layer(
        &self,
        output: &str,
        stop: &UnixStream,
    ) -> Result<Option<Vec<LayerSurface>>, DesktopError> {
        match self {
            Self::Hyprland(directory) => hyprland::background_layer(directory, output, stop),
            Self::Niri(socket) => niri::background_layer(socket, output, stop),
        }
    }
}

/// What the thread and the loop share.
#[derive(Debug, Default)]
struct Shared {
    /// Grows with every [`LayerWatch::check`].
    asked: AtomicU64,
    /// The latest place and the check it answers.
    place: Mutex<Option<(u64, LayerPlace)>>,
}

/// The running watch; dropping it ends the thread.
#[derive(Debug)]
pub(crate) struct LayerWatch {
    stop: UnixStream,
    ask: UnixStream,
    join: Option<JoinHandle<()>>,
    shared: Arc<Shared>,
}

impl LayerWatch {
    /// Watches the background layer of `output`; `wake` is woken when
    /// [`Self::take`] has something new.
    pub(crate) fn start(
        endpoint: LayerEndpoint,
        output: String,
        wake: Waker,
    ) -> Result<Self, DesktopError> {
        let (stop, read_stop) = UnixStream::pair()?;
        let (ask, asked) = UnixStream::pair()?;
        ask.set_nonblocking(true)?;
        asked.set_nonblocking(true)?;
        let shared = Arc::new(Shared::default());
        let published = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("background-layer".into())
            .spawn(move || {
                let mut last = LayerPlace::Absent;
                let mut publish = |check, place: LayerPlace| {
                    // A covered wallpaper is news every time: the last raise
                    // did not help, or another one is due.
                    let news = place != last || matches!(place, LayerPlace::Covered { .. });
                    last = place.clone();
                    if news {
                        *published.place.lock().expect("layer place poisoned") =
                            Some((check, place));
                        wake.wake_by_ref();
                    }
                };
                let mut failing = false;
                reconnect::run(
                    &read_stop,
                    reconnect::Backoff::DEFAULT,
                    |_state, _epoch| {},
                    |_epoch| {
                        let ended = session(
                            &endpoint,
                            &output,
                            &read_stop,
                            &asked,
                            &published.asked,
                            &mut publish,
                        );
                        if let Err(error) = &ended
                            && !std::mem::replace(&mut failing, true)
                        {
                            eprintln!("background layer of {output} is not watched: {error}");
                        }
                        ended
                    },
                );
            })?;
        Ok(Self {
            stop,
            ask,
            join: Some(join),
            shared,
        })
    }

    /// Asks for the layer now. Answers to earlier questions no longer count.
    pub(crate) fn check(&self) {
        self.shared.asked.fetch_add(1, Ordering::AcqRel);
        // A full socket already holds a question the thread has not read.
        let _ = (&self.ask).write(&[0]);
    }

    /// The latest place not taken yet.
    pub(crate) fn take(&self) -> Option<LayerPlace> {
        let latest = self
            .shared
            .place
            .lock()
            .expect("layer place poisoned")
            .take();
        latest
            .filter(|(check, _)| *check == self.shared.asked.load(Ordering::Acquire))
            .map(|(_, place)| place)
    }
}

impl Drop for LayerWatch {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// When the next question is due after events.
///
/// Hyprland announces a surface when it is there: asked at once. niri's events
/// only hint at one, may come before it and in floods while a window is dragged:
/// asked once they pause for [`Hints::PAUSE`], at the latest [`Hints::FLOOD`]
/// after the first.
#[derive(Debug, Default)]
struct Hints {
    first: Option<Instant>,
    latest: Option<Instant>,
}

impl Hints {
    const PAUSE: Duration = Duration::from_millis(500);
    const FLOOD: Duration = Duration::from_secs(2);

    fn hint(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.latest = Some(now);
    }

    fn due(&self) -> Option<Instant> {
        Some((self.latest? + Self::PAUSE).min(self.first? + Self::FLOOD))
    }
}

/// One connection lifetime; `Ok(false)` once `stop` is shut down.
fn session(
    endpoint: &LayerEndpoint,
    output: &str,
    stop: &UnixStream,
    asked: &UnixStream,
    checks: &AtomicU64,
    publish: &mut dyn FnMut(u64, LayerPlace),
) -> Result<bool, DesktopError> {
    // Connected before the first question, so nothing is missed between them.
    let (mut events, mut names) = match endpoint {
        LayerEndpoint::Hyprland(directory) => (
            hyprland::connect_events(directory)?,
            hyprland::event_names(),
        ),
        LayerEndpoint::Niri(socket) => (niri::connect(socket)?, niri::event_names()),
    };
    let mut chunk = [0u8; 4096];
    let mut hints = Hints::default();
    let mut due = true;
    loop {
        if std::mem::take(&mut due) {
            hints = Hints::default();
            let check = checks.load(Ordering::Acquire);
            let Some(layer) = endpoint.background_layer(output, stop)? else {
                return Ok(false);
            };
            publish(check, LayerPlace::of(&layer));
        }
        let left = hints
            .due()
            .map(|at| at.saturating_duration_since(Instant::now()));
        let Some([question, event]) = ipc::wait_any(stop, [Some(asked), Some(&events)], left)?
        else {
            return Ok(false);
        };
        if question {
            due |= read(&mut &*asked, &mut chunk)? > 0;
        }
        if event {
            let count = read(&mut events, &mut chunk)?;
            names.feed(&chunk[..count], |name| match endpoint {
                LayerEndpoint::Hyprland(_) => due |= hyprland::changes_layers(name),
                LayerEndpoint::Niri(_) if niri::may_change_layers(name) => {
                    hints.hint(Instant::now());
                }
                LayerEndpoint::Niri(_) => {}
            });
        }
        due |= hints.due().is_some_and(|at| at <= Instant::now());
    }
}

/// Reads what is there: 0 when nothing is after all.
fn read(stream: &mut impl Read, chunk: &mut [u8]) -> Result<usize, DesktopError> {
    match stream.read(chunk) {
        Ok(0) => Err(DesktopError::Message("event socket closed".into())),
        Ok(count) => Ok(count),
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
            Ok(0)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[path = "layers_tests.rs"]
mod tests;
