//! Layout source for compositors that describe the whole layout with
//! absolute window geometry (sway, Hyprland, KWin, GNOME, an X11 window manager
//! over EWMH), and for wlroots compositors that only list their toplevels
//! (`wlr-foreign-toplevel-management`: fullscreen per output, no geometry,
//! so never `Occluded` or `Open`). The sway, Hyprland and X11
//! adapters subscribe to the compositor's event stream and, on an event that
//! can move windows, re-query the whole layout; the KWin and GNOME adapters
//! receive a whole snapshot from their script or extension after every change. No timer: the reader
//! thread blocks on its sockets and the monitor's stop pair.
//!
//! Like the niri adapter, the thread classifies the watched outputs into a
//! reused buffer after every snapshot and wakes the manager only when that
//! classification (or the connected state) changed (decision `groups/source-dedup-revision-forwarding`). A storm
//! of events and re-queries that leaves every output as it was costs the
//! manager nothing. The classification is unfiltered; `desktop_policy`
//! applies the hide delay once.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use serde_json::{Value, json};

use super::coverage::OutputView;
use super::reconnect::Backoff;
use super::{Adapter, DesktopError, Layout, LayoutSource, Size, Visibility};

/// Outputs a snapshot may describe and a monitor may watch.
pub(crate) const MAX_OUTPUTS: usize = 32;
/// Windows a snapshot may describe in total.
pub(crate) const MAX_WINDOWS: usize = 4096;

/// One parsed layout snapshot: every output the compositor described, by
/// name. An output missing here is `Unknown`.
pub(crate) type Desktop = BTreeMap<String, OutputView>;

/// The latest picture of a connection.
#[derive(Debug, Clone, PartialEq)]
enum View {
    /// Absolute geometry of every described output.
    Geometry(Desktop),
    /// Outputs a focused fullscreen toplevel covers, and how many toplevels
    /// the compositor listed (foreign-toplevel: no geometry). Every other
    /// output is `Unknown`: whether windows cover it cannot be judged.
    Fullscreen {
        outputs: BTreeSet<String>,
        toplevels: usize,
    },
}

impl View {
    fn classify(&self, output: &str) -> Visibility {
        match self {
            Self::Geometry(desktop) => desktop
                .get(output)
                .map_or(Visibility::Unknown, OutputView::classify),
            Self::Fullscreen { outputs, .. } if outputs.contains(output) => Visibility::Fullscreen,
            Self::Fullscreen { .. } => Visibility::Unknown,
        }
    }
    fn windows(&self) -> usize {
        match self {
            Self::Geometry(desktop) => desktop.values().map(|view| view.windows.len()).sum(),
            Self::Fullscreen { toplevels, .. } => *toplevels,
        }
    }
}

/// Whether `name` can be an output name (as the policy accepts them).
pub(crate) fn valid_output(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.chars().any(char::is_control)
}

impl Adapter {
    fn name(&self) -> &'static str {
        match self {
            Self::Sway(_) => "sway",
            Self::Hyprland(_) => "hyprland",
            Self::KWin { .. } => "kwin",
            Self::Gnome(_) => "gnome",
            Self::X11(_) => "x11",
            Self::ForeignToplevel => "wlr-foreign-toplevel",
        }
    }
    /// One connection lifetime; `Ok(false)` once stopped.
    fn session(&self, stop: &UnixStream, sink: &mut Sink<'_>) -> Result<bool, DesktopError> {
        match self {
            Self::Sway(path) => super::sway::session(path, stop, sink),
            Self::Hyprland(directory) => super::hyprland::session(directory, stop, sink),
            Self::KWin { bus, runtime } => super::kwin::session(bus, runtime, stop, sink),
            Self::Gnome(bus) => super::gnome::session(bus, stop, sink),
            Self::X11(display) => super::x11::session(display, stop, sink),
            Self::ForeignToplevel => super::wlr::session(stop, sink),
        }
    }
}

/// Stream state once the first snapshot arrived.
const CONNECTED: &str = "connected";

#[derive(Default)]
struct Shared {
    adapter: &'static str,
    epoch: u64,
    state: &'static str,
    /// Events received and layout queries answered in this connection;
    /// diagnostics only, they never wake anybody.
    events: u64,
    snapshots: u64,
    /// Latest snapshot; `None` before the first one, after a lost stream
    /// or after a malformed one (`fault`).
    view: Option<View>,
    fault: Option<&'static str>,
    /// Watched outputs and the logical sizes the manager knows (status
    /// only). Classification needs only the name: the snapshot carries the
    /// compositor's own output rectangle, so an output the manager has no
    /// size for yet (the worker re-configured an unchanged surface and did
    /// not re-report its geometry, seen live under sway 1.12) is still judged.
    outputs: BTreeMap<String, Option<Size>>,
    /// Published classification, one entry per watched output in `outputs`
    /// order; meaningful only while `classified`.
    raw: Vec<Visibility>,
    classified: bool,
    /// Grows with every change of the published classification only.
    revision: u64,
}
impl Shared {
    fn connected(&self) -> bool {
        self.state == CONNECTED
    }
    fn classify(&self, output: &str) -> Visibility {
        match (self.outputs.get(output), &self.view) {
            (Some(_), Some(view)) => view.classify(output),
            _ => Visibility::Unknown,
        }
    }
    /// Re-classifies the watched outputs into `raw` in place; true (and a
    /// new revision) when the published result changed.
    fn reclassify(&mut self) -> bool {
        let connected = self.connected();
        let mut changed = connected != self.classified || self.raw.len() != self.outputs.len();
        let mut raw = std::mem::take(&mut self.raw);
        raw.resize(self.outputs.len(), Visibility::Unknown);
        if connected {
            for (slot, name) in raw.iter_mut().zip(self.outputs.keys()) {
                let next = self.classify(name);
                changed |= std::mem::replace(slot, next) != next;
            }
        }
        self.raw = raw;
        self.classified = connected;
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
        changed
    }
    fn visibility(&self) -> Option<BTreeMap<String, Visibility>> {
        self.classified.then(|| {
            self.outputs
                .keys()
                .cloned()
                .zip(self.raw.iter().copied())
                .collect()
        })
    }
    fn status(&self) -> Value {
        let outputs: serde_json::Map<String, Value> = self
            .outputs
            .iter()
            .zip(&self.raw)
            .map(|((name, size), raw)| {
                let raw = if self.classified {
                    *raw
                } else {
                    Visibility::Unknown
                };
                (
                    name.clone(),
                    json!({"raw":raw.as_str(),"logical":size.map(|size| [size.width, size.height])}),
                )
            })
            .collect();
        json!({"adapter":self.adapter,"epoch":self.epoch,"revision":self.revision,
            "stream":self.state,"events":self.events,"snapshots":self.snapshots,
            "windows":self.view.as_ref().map_or(0, View::windows),
            "outputs":outputs,"fault":self.fault,
            "fallback":"unknown layout counts as open (full rate); manual pause preserved"})
    }
}

/// Where a session reports what it saw. Every call takes the shared lock
/// once; only a changed classification wakes the manager.
pub(crate) struct Sink<'a> {
    shared: &'a Mutex<Shared>,
    notify: &'a dyn Fn(&'static str, bool),
}
impl Sink<'_> {
    /// `count` compositor events arrived (diagnostics only).
    pub(crate) fn events(&mut self, count: u64) {
        if count > 0 {
            let mut shared = self.shared.lock().expect("layout snapshot poisoned");
            shared.events = shared.events.saturating_add(count);
        }
    }
    /// A layout query was answered: a parsed snapshot, or why it was
    /// refused (every output is `Unknown` until the next good one).
    pub(crate) fn snapshot(&mut self, desktop: Result<Desktop, &'static str>) {
        self.view(desktop.map(View::Geometry));
    }
    /// The toplevel list changed (foreign-toplevel): the outputs a focused
    /// fullscreen toplevel covers and how many toplevels there are.
    pub(crate) fn fullscreen(&mut self, outputs: &BTreeSet<String>, toplevels: usize) {
        self.view(Ok(View::Fullscreen {
            outputs: outputs.clone(),
            toplevels,
        }));
    }
    fn view(&mut self, view: Result<View, &'static str>) {
        let mut shared = self.shared.lock().expect("layout snapshot poisoned");
        shared.snapshots = shared.snapshots.saturating_add(1);
        match view {
            Ok(view) => {
                shared.view = Some(view);
                shared.fault = None;
            }
            Err(fault) => {
                shared.view = None;
                shared.fault = Some(fault);
            }
        }
        shared.state = CONNECTED;
        let changed = shared.reclassify();
        drop(shared);
        (self.notify)(CONNECTED, changed);
    }
}

pub(crate) struct Monitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<Shared>>,
}
impl Monitor {
    /// Watches the compositor behind `adapter` on one thread. `wake` is
    /// woken only when the published classification (or the connected
    /// state) changes.
    pub(crate) fn start(adapter: Adapter, wake: std::task::Waker) -> Result<Self, DesktopError> {
        Self::spawn(
            adapter,
            Some(wake),
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn spawn(
        adapter: Adapter,
        wake: Option<std::task::Waker>,
        #[cfg(test)] observed: Option<std::sync::mpsc::SyncSender<&'static str>>,
    ) -> Result<Self, DesktopError> {
        let (stop, read_stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(Shared {
            adapter: adapter.name(),
            state: "disabled",
            ..Shared::default()
        }));
        let published = Arc::clone(&latest);
        let join = thread::Builder::new()
            .name(format!("{}-layout", adapter.name()))
            .spawn(move || {
                let notify = |_state: &'static str, changed: bool| {
                    if changed && let Some(wake) = &wake {
                        wake.wake_by_ref();
                    }
                    #[cfg(test)]
                    if let Some(observed) = &observed {
                        let _ = observed.try_send(_state);
                    }
                };
                // A lost or new stream forgets the layout at once.
                let publish = |state: &'static str, epoch: u64| {
                    let mut shared = published.lock().expect("layout snapshot poisoned");
                    shared.epoch = epoch;
                    shared.state = state;
                    shared.view = None;
                    shared.fault = None;
                    shared.events = 0;
                    shared.snapshots = 0;
                    let changed = shared.reclassify();
                    drop(shared);
                    notify(state, changed);
                };
                super::reconnect::run(&read_stop, Backoff::DEFAULT, publish, |_epoch| {
                    let mut sink = Sink {
                        shared: &published,
                        notify: &notify,
                    };
                    adapter.session(&read_stop, &mut sink)
                });
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
        })
    }
}

impl LayoutSource for Monitor {
    fn changed_since(&self, seen: Option<(u64, u64)>) -> Option<Layout> {
        let shared = self.latest.lock().expect("layout snapshot poisoned");
        let current = (shared.epoch, shared.revision);
        (seen != Some(current)).then(|| Layout {
            epoch: current.0,
            revision: current.1,
            visibility: shared.visibility(),
        })
    }
    fn status(&self) -> Value {
        self.latest
            .lock()
            .expect("layout snapshot poisoned")
            .status()
    }
    fn set_outputs(&self, outputs: &BTreeMap<String, Option<Size>>) {
        let mut shared = self.latest.lock().expect("layout snapshot poisoned");
        if shared.outputs == *outputs {
            return;
        }
        // An invalid name or a 33rd output is never watched: it stays
        // `Unknown` (open), and the policy refuses such names anyway.
        shared.outputs = outputs
            .iter()
            .filter(|(name, _)| valid_output(name))
            .take(MAX_OUTPUTS)
            .map(|(name, size)| (name.clone(), size.filter(|size| size.valid())))
            .collect();
        // The watched set changed: publish a new revision even when the
        // values line up, since they now belong to other names. The caller
        // reads it right after, so nobody needs waking.
        if !shared.reclassify() {
            shared.revision = shared.revision.saturating_add(1);
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Foreign-toplevel (no geometry): a focused fullscreen toplevel on an
    /// output makes it `Fullscreen`; every other output is `Unknown`, never
    /// `Open` — whether windows cover it cannot be judged.
    #[test]
    fn desktop_foreign_toplevel_fullscreen_output_is_covered_and_others_unknown() {
        let view = View::Fullscreen {
            outputs: BTreeSet::from(["DP-1".to_owned()]),
            toplevels: 3,
        };
        assert_eq!(view.classify("DP-1"), Visibility::Fullscreen);
        assert_eq!(view.classify("HDMI-A-1"), Visibility::Unknown);
        assert_eq!(view.windows(), 3);
        // Through the monitor's shared state: only watched outputs, and only
        // while connected.
        let shared = Mutex::new(Shared {
            adapter: Adapter::ForeignToplevel.name(),
            state: "connecting",
            outputs: BTreeMap::from([("DP-1".to_owned(), None), ("HDMI-A-1".to_owned(), None)]),
            ..Shared::default()
        });
        let notify = |_: &'static str, _: bool| {};
        let mut sink = Sink {
            shared: &shared,
            notify: &notify,
        };
        sink.fullscreen(&BTreeSet::from(["DP-1".to_owned(), "eDP-1".to_owned()]), 2);
        let shared = shared.into_inner().unwrap();
        assert_eq!(
            shared.visibility(),
            Some(BTreeMap::from([
                ("DP-1".to_owned(), Visibility::Fullscreen),
                ("HDMI-A-1".to_owned(), Visibility::Unknown),
            ]))
        );
        assert_eq!(shared.status()["adapter"], "wlr-foreign-toplevel");
        assert_eq!(shared.status()["windows"], 2);
    }
}
