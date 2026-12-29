//! niri adapter of the layout signal: a read-only bounded EventStream
//! subscription feeding the per-output visibility detector (`layout`).
//!
//! The reader thread classifies the watched outputs after every chunk of
//! events into a reused buffer and wakes the manager only when that
//! classification (or the connected state) changed: the noisy EventStream
//! (window drags, resizes, focus) costs the manager nothing while the result
//! stays the same. The classification is published unfiltered;
//! `desktop_policy` applies the hide delay once.
#[path = "niri_layout.rs"]
pub(crate) mod layout;

#[cfg(test)]
use std::sync::mpsc;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{ErrorKind, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use self::layout::Detector;
use super::ipc::{EventNames, LastRequest, wait};
use super::layers::LayerSurface;
use super::reconnect::Backoff;
use super::{DesktopError, Size, Visibility};

const LIMIT: usize = 1 << 20;
/// Stream diagnostics; they change on every event and never wake anybody.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) epoch: u64,
    pub(crate) state: &'static str,
    pub(crate) windows: usize,
    pub(crate) workspaces: usize,
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            state: "disabled",
            windows: 0,
            workspaces: 0,
        }
    }
}
impl Snapshot {
    pub(crate) fn value(&self, revision: u64) -> Value {
        json!({"epoch":self.epoch,"revision":revision,"stream":self.state,"windows":self.windows,"workspaces":self.workspaces,"fallback":"unknown layout counts as open (full rate); manual pause preserved"})
    }
    fn connected(&self) -> bool {
        self.state == CONNECTED
    }
}
/// Stream state once both initial snapshots arrived.
const CONNECTED: &str = "connected";
/// Published state shared by the reader thread and the manager.
#[derive(Default)]
struct Shared {
    snapshot: Snapshot,
    detector: Detector,
    /// Published classification, one entry per watched output in
    /// `detector.outputs()` order; meaningful only while `classified`.
    raw: Vec<Visibility>,
    /// Whether `raw` holds a connected classification.
    classified: bool,
    /// Grows with every change of the published classification only.
    revision: u64,
}
impl Shared {
    fn publish(&mut self, state: &'static str, decoder: Option<&Decoder>, epoch: u64) {
        self.snapshot = Snapshot {
            epoch,
            state,
            windows: decoder
                .and_then(|d| d.windows.as_ref())
                .map_or(0, BTreeSet::len),
            workspaces: decoder
                .and_then(|d| d.workspaces.as_ref())
                .map_or(0, BTreeSet::len),
        };
    }
    /// Re-classifies the watched outputs into `raw` in place; true (and a
    /// new revision) when the published result changed. No allocation unless
    /// the watched set grew.
    fn reclassify(&mut self) -> bool {
        let connected = self.snapshot.connected();
        let Self {
            detector,
            raw,
            classified,
            revision,
            ..
        } = self;
        let watched = detector.outputs();
        let mut changed = connected != *classified || raw.len() != watched.len();
        raw.resize(watched.len(), Visibility::Unknown);
        if connected {
            for (slot, name) in raw.iter_mut().zip(watched.keys()) {
                let next = detector.classify(name);
                changed |= std::mem::replace(slot, next) != next;
            }
        }
        *classified = connected;
        if changed {
            *revision = revision.saturating_add(1);
        }
        changed
    }
    /// Visibility for the policy: unfiltered, `None` while not connected.
    fn visibility(&self) -> Option<BTreeMap<String, Visibility>> {
        self.classified.then(|| {
            self.detector
                .outputs()
                .keys()
                .cloned()
                .zip(self.raw.iter().copied())
                .collect()
        })
    }
    fn status(&self) -> Value {
        let mut value = self.snapshot.value(self.revision);
        let outputs: serde_json::Map<String, Value> = self
            .detector
            .outputs()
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
        value["outputs"] = Value::Object(outputs);
        value["fault"] = json!(self.detector.fault());
        value
    }
}
#[derive(Default)]
struct Decoder {
    bytes: Vec<u8>,
    handled: bool,
    windows: Option<BTreeSet<u64>>,
    workspaces: Option<BTreeSet<u64>>,
}
impl Decoder {
    /// Frames `bytes` into events; every event after the handshake also goes
    /// to `sink` (the visibility detector).
    fn feed(&mut self, bytes: &[u8], mut sink: impl FnMut(&Value)) -> Result<(), DesktopError> {
        if self.bytes.len() + bytes.len() > LIMIT {
            return Err(DesktopError::Message("niri event exceeds 1MiB".into()));
        }
        self.bytes.extend_from_slice(bytes);
        while let Some(end) = self.bytes.iter().position(|b| *b == b'\n') {
            let event: Value = serde_json::from_slice(&self.bytes[..end])?;
            self.bytes.drain(..=end);
            if !self.handled {
                if event != json!({"Ok":"Handled"}) {
                    return Err(DesktopError::Message("niri refused EventStream".into()));
                }
                self.handled = true;
                continue;
            }
            let object = event
                .as_object()
                .ok_or(DesktopError::Message("invalid niri event".into()))?;
            if object.len() != 1 {
                return Err(DesktopError::Message("ambiguous niri event".into()));
            }
            let (kind, value) = object.iter().next().expect("one event");
            match kind.as_str() {
                "WindowsChanged" => {
                    self.windows = Some(ids(&value["windows"], 4096)?);
                }
                "WorkspacesChanged" => {
                    self.workspaces = Some(ids(&value["workspaces"], 256)?);
                }
                "WindowOpenedOrChanged" => {
                    if let Some(windows) = &mut self.windows {
                        windows.insert(
                            value["window"]["id"]
                                .as_u64()
                                .ok_or(DesktopError::Message("niri window id missing".into()))?,
                        );
                        if windows.len() > 4096 {
                            return Err(DesktopError::Message("niri window bound exceeded".into()));
                        }
                    }
                }
                "WindowClosed" => {
                    if let Some(windows) = &mut self.windows {
                        let id = value["id"]
                            .as_u64()
                            .ok_or(DesktopError::Message("niri closed id missing".into()))?;
                        windows.remove(&id);
                    }
                }
                _ => {} // Layout and other events only matter to the detector.
            }
            sink(&event);
        }
        Ok(())
    }
    fn ready(&self) -> bool {
        self.handled && self.windows.is_some() && self.workspaces.is_some()
    }
}
fn ids(value: &Value, limit: usize) -> Result<BTreeSet<u64>, DesktopError> {
    let values = value
        .as_array()
        .ok_or(DesktopError::Message("niri snapshot must be array".into()))?;
    if values.len() > limit {
        return Err(DesktopError::Message(
            "niri snapshot count exceeds bound".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    for value in values {
        let id = value["id"]
            .as_u64()
            .ok_or(DesktopError::Message("niri snapshot id missing".into()))?;
        if !ids.insert(id) {
            return Err(DesktopError::Message("duplicate niri snapshot id".into()));
        }
    }
    Ok(ids)
}
/// Connects to the event stream.
pub(crate) fn connect(path: &Path) -> Result<UnixStream, DesktopError> {
    let mut stream = super::ipc::connect_owned(path, "NIRI_SOCKET")?;
    stream.write_all(b"\"EventStream\"\n")?;
    Ok(stream)
}
/// The names in the event stream: a line is `{"NAME":DATA}`.
pub(crate) fn event_names() -> EventNames {
    EventNames::until(b':')
}

/// Whether an event may come with a change of the layers. niri announces no
/// layer surface, but a panel that comes or goes moves the windows, and what is
/// seen of the wallpaper changes with windows and workspaces.
pub(crate) fn may_change_layers(name: &[u8]) -> bool {
    name.starts_with(b"{\"Window") || name.starts_with(b"{\"Workspace")
}

/// The surfaces of the background layer of `output`, bottom to top; `None`
/// once `stop` is shut down. niri lists the surfaces of an output in the order
/// they stand, without their sizes.
pub(crate) fn background_layer(
    socket: &Path,
    output: &str,
    stop: &UnixStream,
) -> Result<Option<Vec<LayerSurface>>, DesktopError> {
    let Some(reply) = super::ipc::request(
        socket,
        "NIRI_SOCKET",
        b"\"Layers\"\n",
        LastRequest::Announced,
        LIMIT,
        stop,
    )?
    else {
        return Ok(None);
    };
    parse_layers(&serde_json::from_slice(&reply)?, output).map(Some)
}

/// The background layer of `output` in the reply to `Layers`.
fn parse_layers(reply: &Value, output: &str) -> Result<Vec<LayerSurface>, DesktopError> {
    let malformed = || DesktopError::Message("niri layers malformed".into());
    reply["Ok"]["Layers"]
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .filter(|surface| surface["output"] == output && surface["layer"] == "Background")
        .map(|surface| {
            Ok(LayerSurface {
                namespace: surface["namespace"]
                    .as_str()
                    .ok_or_else(malformed)?
                    .to_owned(),
                area: None,
            })
        })
        .collect()
}

pub(crate) struct Monitor {
    stop: UnixStream,
    join: Option<JoinHandle<()>>,
    latest: Arc<Mutex<Shared>>,
}
impl Monitor {
    /// Reads the niri socket at `socket` on one thread. `wake` is woken only
    /// when the published classification (or the connected state) changes.
    pub(crate) fn start(socket: PathBuf, wake: std::task::Waker) -> Result<Self, DesktopError> {
        Self::spawn(
            Some(socket),
            Some(wake),
            #[cfg(test)]
            None,
        )
    }
    /// A monitor reading the niri socket at `path`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn spawn_at(path: PathBuf, wake: Option<std::task::Waker>) -> Self {
        Self::spawn(
            Some(path),
            wake,
            #[cfg(test)]
            None,
        )
        .expect("spawning the niri test monitor")
    }
    fn spawn(
        path: Option<PathBuf>,
        wake: Option<std::task::Waker>,
        #[cfg(test)] observed: Option<mpsc::SyncSender<&'static str>>,
    ) -> Result<Self, DesktopError> {
        let (stop, read_stop) = UnixStream::pair()?;
        stop.set_nonblocking(true)?;
        let latest = Arc::new(Mutex::new(Shared::default()));
        let published = Arc::clone(&latest);
        let join = thread::Builder::new()
            .name("niri-desktop-policy".into())
            .spawn(move || {
                // Only a changed classification wakes the manager; the test
                // observer sees every stream state.
                let notify = |_state: &'static str, changed: bool| {
                    if changed && let Some(wake) = &wake {
                        wake.wake_by_ref();
                    }
                    #[cfg(test)]
                    if let Some(observed) = &observed {
                        let _ = observed.try_send(_state);
                    }
                };
                // A lost or new stream forgets the layout mirror at once.
                let publish = |state, epoch| {
                    let mut shared = published.lock().expect("niri snapshot poisoned");
                    shared.detector.disconnect();
                    shared.publish(state, None, epoch);
                    let changed = shared.reclassify();
                    drop(shared);
                    notify(state, changed);
                };
                super::reconnect::run(&read_stop, Backoff::DEFAULT, publish, |epoch| {
                    let mut stream = connect(
                        path.as_deref()
                            .ok_or(DesktopError::Message("NIRI_SOCKET is absent".into()))?,
                    )?;
                    let mut decoder = Decoder::default();
                    let initial = Instant::now() + Duration::from_secs(2);
                    let mut chunk = [0u8; 65536];
                    loop {
                        let timeout = (!decoder.ready())
                            .then(|| initial.saturating_duration_since(Instant::now()));
                        if timeout.is_some_and(|duration| duration.is_zero()) {
                            return Err(DesktopError::Message(
                                "niri initial snapshots timed out".into(),
                            ));
                        }
                        if !wait(&read_stop, Some(&stream), timeout)? {
                            return Ok(false);
                        }
                        match stream.read(&mut chunk) {
                            Ok(0) => {
                                return Err(DesktopError::Message("niri stream closed".into()));
                            }
                            Ok(count) => {
                                let mut shared = published.lock().expect("niri snapshot poisoned");
                                let Shared { detector, .. } = &mut *shared;
                                decoder.feed(&chunk[..count], |event| {
                                    detector.on_event(event);
                                })?;
                                let state = if decoder.ready() {
                                    CONNECTED
                                } else {
                                    "initializing"
                                };
                                shared.publish(state, Some(&decoder), epoch);
                                let changed = shared.reclassify();
                                drop(shared);
                                notify(state, changed);
                            }
                            Err(error)
                                if matches!(
                                    error.kind(),
                                    ErrorKind::WouldBlock | ErrorKind::Interrupted
                                ) => {}
                            Err(error) => return Err(error.into()),
                        }
                    }
                });
            })?;
        Ok(Self {
            stop,
            join: Some(join),
            latest,
        })
    }
}
/// Raw per-output classification; the hide delay is the policy's.
impl super::LayoutSource for Monitor {
    fn changed_since(&self, seen: Option<(u64, u64)>) -> Option<super::Layout> {
        let shared = self.latest.lock().expect("niri snapshot poisoned");
        let current = (shared.snapshot.epoch, shared.revision);
        (seen != Some(current)).then(|| super::Layout {
            epoch: current.0,
            revision: current.1,
            visibility: shared.visibility(),
        })
    }
    fn status(&self) -> Value {
        self.latest.lock().expect("niri snapshot poisoned").status()
    }
    fn set_outputs(&self, outputs: &BTreeMap<String, Option<Size>>) {
        let mut shared = self.latest.lock().expect("niri snapshot poisoned");
        if shared.detector.outputs() == outputs {
            return;
        }
        let stale: Vec<String> = shared
            .detector
            .outputs()
            .keys()
            .filter(|name| !outputs.contains_key(*name))
            .cloned()
            .collect();
        for name in stale {
            shared.detector.remove_output(&name);
        }
        for (name, size) in outputs {
            // An invalid name or a 33rd output is never watched: it stays
            // `Unknown` (open), and the policy refuses such names anyway.
            let _ = shared.detector.set_output(name, *size);
        }
        // The watched set changed (names or sizes): publish a new revision
        // even when the values line up, since they now belong to other
        // names. The caller reads it right after, so nobody needs waking.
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
    use std::{fs, os::unix::net::UnixListener};
    #[test]
    fn desktop_niri_owned_reader_stop_interrupts_idle_poll_and_reconnect_wait() {
        let directory =
            std::env::temp_dir().join(format!("wlr-desktop-niri-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let path = directory.join("ipc");
        let listener = UnixListener::bind(&path).unwrap();
        let peer = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(60)))
                .unwrap();
            let mut request = [0u8; 14];
            peer.read_exact(&mut request).unwrap();
            assert_eq!(&request, b"\"EventStream\"\n");
            peer.write_all(b"{\"Ok\":\"Handled\"}\n{\"WindowsChanged\":{\"windows\":[]}}\n{\"WorkspacesChanged\":{\"workspaces\":[]}}\n").unwrap();
            let mut eof = [0];
            assert_eq!(peer.read(&mut eof).unwrap(), 0);
        });
        let (observed, states) = mpsc::sync_channel(16);
        let monitor = Monitor::spawn(Some(path.clone()), None, Some(observed)).unwrap();
        while states.recv_timeout(Duration::from_secs(60)).unwrap() != CONNECTED {}
        let begin = Instant::now();
        drop(monitor);
        assert!(
            begin.elapsed() < Duration::from_secs(1),
            "Stop wakes idle socket poll"
        );
        peer.join().unwrap();
        fs::remove_file(path).unwrap();
        let (observed, states) = mpsc::sync_channel(16);
        let monitor = Monitor::spawn(Some(directory.join("absent")), None, Some(observed)).unwrap();
        while states.recv_timeout(Duration::from_secs(60)).unwrap() != "disconnected" {}
        let begin = Instant::now();
        drop(monitor);
        assert!(
            begin.elapsed() < Duration::from_secs(1),
            "Stop wakes reconnect wait without another attempt"
        );
        assert!(states.try_iter().all(|state| state != "connecting"));
        fs::remove_dir(directory).unwrap();
    }
    /// Counts wake-ups like the manager loop's eventfd would see them.
    #[derive(Default)]
    struct Wakes(std::sync::atomic::AtomicUsize);
    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    impl Wakes {
        fn count(&self) -> usize {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn desktop_niri_wakes_only_when_the_classification_changes() {
        use super::super::LayoutSource;
        use layout::fixtures::{tiled, workspace};
        let directory = std::env::temp_dir().join(format!(
            "wlr-desktop-niri-dedup-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("ipc");
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let (send, lines) = mpsc::channel::<String>();
        let peer = thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let mut request = [0u8; 14];
            peer.read_exact(&mut request).unwrap();
            let workspaces = json!({"WorkspacesChanged":{"workspaces":[
                workspace(1, "A", true, None),
                workspace(2, "A", false, None),
            ]}});
            peer.write_all(
                format!("{{\"Ok\":\"Handled\"}}\n{workspaces}\n{{\"WindowsChanged\":{{\"windows\":[]}}}}\n")
                    .as_bytes(),
            )
            .unwrap();
            for line in lines {
                peer.write_all(line.as_bytes()).unwrap();
            }
            let mut eof = [0];
            let _ = peer.read(&mut eof);
        });
        let wakes = Arc::new(Wakes::default());
        let monitor = Monitor::spawn(
            Some(path.clone()),
            Some(std::task::Waker::from(Arc::clone(&wakes))),
            None,
        )
        .unwrap();
        let size = Size {
            width: 1920.,
            height: 1080.,
        };
        monitor.set_outputs(&BTreeMap::from([("A".to_owned(), Some(size))]));
        // The revision and the classification come from one reading: the stream
        // may publish between two.
        let mut seen = None;
        wait_until("connected and classified open", || {
            let Some(layout) = monitor.changed_since(None) else {
                return false;
            };
            seen = Some((layout.epoch, layout.revision));
            layout.visibility == Some(BTreeMap::from([("A".to_owned(), Visibility::Open)]))
        });
        // The stream wakes after it publishes. Once it has read one more event,
        // the wake for the classification is counted.
        let quiet = tiled(9, 2, 9, (900., 1000.));
        send.send(format!(
            "{}\n",
            json!({"WindowOpenedOrChanged":{"window":quiet}})
        ))
        .unwrap();
        wait_until("one more event read", || monitor.status()["windows"] == 1);
        let settled = wakes.count();
        assert!(settled >= 1, "connecting with a classification wakes once");
        // A storm on the inactive workspace and focus/layout churn: the
        // stream keeps moving, the classification of A does not.
        let mut storm = String::new();
        for id in 10..210u64 {
            let window = tiled(id, 2, id, (900., 1000.));
            storm.push_str(&format!(
                "{}\n",
                json!({"WindowOpenedOrChanged":{"window":window}})
            ));
            storm.push_str(&format!("{}\n", json!({"WindowFocusChanged":{"id":id}})));
            storm.push_str(&format!(
                "{}\n",
                json!({"WindowLayoutsChanged":{"changes":[[id,window["layout"]]]}})
            ));
            if id % 2 == 0 {
                storm.push_str(&format!("{}\n", json!({"WindowClosed":{"id":id}})));
            }
        }
        // The count passes its last value before the storm ends; one more window
        // marks the end.
        let mark = tiled(300, 2, 300, (900., 1000.));
        storm.push_str(&format!(
            "{}\n",
            json!({"WindowOpenedOrChanged":{"window":mark}})
        ));
        send.send(storm).unwrap();
        wait_until("storm consumed", || monitor.status()["windows"] == 102);
        assert_eq!(
            wakes.count(),
            settled,
            "unchanged classification never wakes"
        );
        assert_eq!(
            monitor.changed_since(seen),
            None,
            "and publishes no revision"
        );
        // A fullscreen window on the active workspace changes it: one wake.
        let window = tiled(1, 1, 1, (1920., 1080.));
        send.send(format!(
            "{}\n{}\n",
            json!({"WindowOpenedOrChanged":{"window":window}}),
            json!({"WorkspaceActiveWindowChanged":{"workspace_id":1,"active_window_id":1}})
        ))
        .unwrap();
        wait_until("fullscreen published", || {
            monitor
                .changed_since(seen)
                .and_then(|layout| layout.visibility)
                == Some(BTreeMap::from([("A".to_owned(), Visibility::Fullscreen)]))
        });
        wait_until("the change wakes", || wakes.count() > settled);
        drop(send);
        drop(monitor);
        peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
    /// Audit p1: three lost connections in a row used to end the source for
    /// good ("reconnect-exhausted"); occluded and fullscreen then stayed off
    /// until the manager restarted. The source keeps reconnecting and a
    /// connection after the drops publishes a fresh classification.
    #[test]
    fn desktop_niri_reconnects_after_repeated_drops_with_a_fresh_snapshot() {
        use super::super::LayoutSource;
        let directory = std::env::temp_dir().join(format!(
            "wlr-desktop-niri-drops-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("ipc");
        let _ = fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let peer = thread::spawn(move || {
            // Three drops: accept, read the request, close.
            for _ in 0..3 {
                let (mut peer, _) = listener.accept().unwrap();
                let mut request = [0u8; 14];
                peer.read_exact(&mut request).unwrap();
            }
            let (mut peer, _) = listener.accept().unwrap();
            let mut request = [0u8; 14];
            peer.read_exact(&mut request).unwrap();
            peer.write_all(b"{\"Ok\":\"Handled\"}\n{\"WindowsChanged\":{\"windows\":[]}}\n{\"WorkspacesChanged\":{\"workspaces\":[]}}\n").unwrap();
            let mut eof = [0];
            let _ = peer.read(&mut eof);
        });
        let monitor = Monitor::spawn_at(path.clone(), None);
        monitor.set_outputs(&BTreeMap::from([(
            "A".to_owned(),
            Some(Size {
                width: 1920.,
                height: 1080.,
            }),
        )]));
        let deadline = Instant::now() + Duration::from_secs(30);
        let layout = loop {
            let layout = monitor.changed_since(None).unwrap();
            if layout.visibility.is_some() {
                break layout;
            }
            assert!(
                Instant::now() < deadline,
                "no snapshot after the drops: {}",
                monitor.status()
            );
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(layout.epoch, 4, "the fourth connection answered");
        assert_eq!(monitor.status()["stream"], CONNECTED);
        // niri has no workspace on A: the detector cannot judge it.
        assert_eq!(
            layout.visibility,
            Some(BTreeMap::from([("A".to_owned(), Visibility::Unknown)]))
        );
        drop(monitor);
        peer.join().unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn desktop_niri_stream_bounds_and_initial_snapshots_never_invent_fullscreen() {
        let mut decoder = Decoder::default();
        decoder
            .feed(
                b"{\"Ok\":\"Handled\"}\n{\"WorkspacesChanged\":{\"workspaces\":[{\"id\":0}]}}\n",
                |_| {},
            )
            .unwrap();
        assert!(!decoder.ready());
        decoder.feed(b"{\"WindowsChanged\":{\"windows\":[{\"id\":0,\"layout\":{\"window_size\":[1920,1080]}}]}}\n", |_| {}).unwrap();
        assert!(decoder.ready());
        decoder
            .feed(
                b"{\"WindowClosed\":{\"id\":0}}\n{\"FutureEvent\":{}}\n",
                |_| {},
            )
            .unwrap();
        assert!(decoder.windows.unwrap().is_empty());
        let mut decoder = Decoder::default();
        assert!(decoder.feed(&vec![b'x'; LIMIT + 1], |_| {}).is_err());
        let mut decoder = Decoder::default();
        assert!(
            decoder
                .feed(b"{\"Err\":\"unsupported\"}\n", |_| {})
                .is_err()
        );
    }
}
