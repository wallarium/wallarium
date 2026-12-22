//! Script sound control over the renderer's clock socket (decision `audio/control-via-renderer-clock-socket`).
//!
//! The clock endpoint is a socket pair between the output actor and one
//! renderer; it already binds request and nonce. The renderer sends the
//! cumulative script state of a layer whenever it changes, the actor sends
//! the latest natural end of every layer. Both messages are idempotent and
//! cumulative, so a dropped or repeated datagram is repaired by the next one
//! and nothing waits: `isPlaying()` stays the worker's own state (decision `audio/isoundlayer-api`).
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    os::unix::net::UnixDatagram,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wlr_content::SoundCommand;
use wlr_script::{MAX_SOUND_VOLUME, SoundState};

use super::ipc::{ClockSocket, Identity, MAX_PACKET, closed_peer};
use crate::scene_sound_control::SceneSoundControl;

/// Renderer → actor: the cumulative state of one layer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LayerUpdate {
    pub layer: u64,
    pub state: SoundState,
}

fn header(identity: Identity) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    map.insert("sound".into(), json!(1));
    map.insert("request".into(), json!(identity.request.get()));
    map.insert("endpoint".into(), json!(identity.token()));
    map
}

fn check_header(value: &Value, identity: Identity) -> Result<()> {
    ensure!(
        value["sound"] == 1
            && value["request"] == identity.request.get()
            && value["endpoint"] == identity.token(),
        "sound endpoint identity mismatch"
    );
    Ok(())
}

pub(crate) fn encode_update(identity: Identity, update: &LayerUpdate) -> Result<Vec<u8>> {
    let mut map = header(identity);
    map.insert("layer".into(), json!(update.layer));
    map.insert("state".into(), serde_json::to_value(update.state)?);
    let bytes = serde_json::to_vec(&Value::Object(map))?;
    ensure!(bytes.len() <= MAX_PACKET, "sound update exceeds bound");
    Ok(bytes)
}

/// `None` when the datagram is not a sound update (a malformed one is an error).
pub(crate) fn parse_update(bytes: &[u8], identity: Identity) -> Result<Option<LayerUpdate>> {
    let value: Value = serde_json::from_slice(bytes)?;
    if value.get("sound").is_none() {
        return Ok(None);
    }
    check_header(&value, identity)?;
    let object = value.as_object().context("sound update object")?;
    ensure!(object.len() == 5, "invalid sound update fields");
    let layer = value["layer"].as_u64().context("sound update layer")?;
    let state: SoundState = serde_json::from_value(value["state"].clone())?;
    ensure!(
        state.volume.is_finite() && (0.0..=MAX_SOUND_VOLUME).contains(&state.volume),
        "sound update volume outside 0..{MAX_SOUND_VOLUME}"
    );
    Ok(Some(LayerUpdate { layer, state }))
}

pub(crate) fn encode_ended(identity: Identity, ended: &[(u64, u32)]) -> Result<Vec<u8>> {
    let mut map = header(identity);
    map.insert("ended".into(), json!(ended));
    let bytes = serde_json::to_vec(&Value::Object(map))?;
    ensure!(bytes.len() <= MAX_PACKET, "sound end report exceeds bound");
    Ok(bytes)
}

/// `None` when the datagram is not a sound end report (e.g. a clock snapshot).
pub(crate) fn parse_ended(bytes: &[u8], identity: Identity) -> Result<Option<Vec<(u64, u32)>>> {
    let value: Value = serde_json::from_slice(bytes)?;
    if value.get("sound").is_none() {
        return Ok(None);
    }
    check_header(&value, identity)?;
    ensure!(
        value.as_object().is_some_and(|object| object.len() == 4),
        "invalid sound end report fields"
    );
    let entries = value["ended"].as_array().context("sound end list")?;
    ensure!(entries.len() <= 64, "too many sound ends");
    entries
        .iter()
        .map(|entry| {
            let pair = entry.as_array().filter(|pair| pair.len() == 2);
            let pair = pair.context("sound end pair")?;
            Ok((
                pair[0].as_u64().context("sound end layer")?,
                u32::try_from(pair[1].as_u64().context("sound end starts")?)?,
            ))
        })
        .collect::<Result<_>>()
        .map(Some)
}

/// `Ok(false)` on a full socket buffer: the caller keeps the state and retries.
pub(crate) fn send(socket: &UnixDatagram, bytes: &[u8]) -> Result<bool> {
    match socket.send(bytes) {
        Ok(count) => {
            ensure!(count == bytes.len(), "short sound datagram send");
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Sends a layer-end report, dropping it if the renderer has left or its buffer is full.
pub(super) fn send_ended(socket: &ClockSocket, bytes: &[u8]) -> Result<bool> {
    match send(socket, bytes) {
        Err(error) if error.downcast_ref::<io::Error>().is_some_and(closed_peer) => Ok(false),
        result => result,
    }
}

/// Renderer side of the endpoint: shared by the clock reader thread, which
/// stores end reports, and the scene's [`ManagedSoundControl`].
#[derive(Debug)]
pub(crate) struct WorkerLink {
    socket: UnixDatagram,
    identity: Identity,
    ended: Mutex<Vec<(u64, u32)>>,
}

impl WorkerLink {
    pub(crate) fn new(socket: UnixDatagram, identity: Identity) -> Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            identity,
            ended: Mutex::new(Vec::new()),
        })
    }
    pub(crate) fn store_ended(&self, ended: Vec<(u64, u32)>) {
        *self.ended.lock().expect("sound end table poisoned") = ended;
    }
}

/// [`SceneSoundControl`] of a renderer whose audio the output actor plays.
/// Never blocks: a full socket keeps the latest state per layer for retry.
/// It owns no endpoint: each use reads the process's current hosted sound
/// ([`crate::manager::WorkerControl::sound_link`]), so states wait while no
/// sound is hosted (parked) and go to the sound a show attached.
pub(crate) struct ManagedSoundControl {
    control: crate::manager::WorkerControl,
    /// The link the states last went to, only to tell a new hosted sound.
    link: std::sync::Weak<WorkerLink>,
    /// The latest state of every layer: a new hosted sound starts from the
    /// authored ones, so it needs them all.
    states: BTreeMap<u64, SoundState>,
    unsent: BTreeSet<u64>,
    delivered: BTreeMap<u64, u32>,
    failed: bool,
}

impl std::fmt::Debug for ManagedSoundControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedSoundControl")
            .field("unsent", &self.unsent)
            .field("delivered", &self.delivered)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl ManagedSoundControl {
    pub(crate) fn new(control: crate::manager::WorkerControl) -> Self {
        Self {
            control,
            link: std::sync::Weak::new(),
            states: BTreeMap::new(),
            unsent: BTreeSet::new(),
            delivered: BTreeMap::new(),
            failed: false,
        }
    }

    /// The current hosted sound's link; a new one knows no states and has
    /// not failed. An end is one play's, whichever sound reports it: a new
    /// sound repeats the ends it resumed from.
    fn current_link(&mut self) -> Option<Arc<WorkerLink>> {
        let link = self.control.sound_link()?;
        if !std::ptr::eq(self.link.as_ptr(), Arc::as_ptr(&link)) {
            self.link = Arc::downgrade(&link);
            self.failed = false;
            self.unsent = self.states.keys().copied().collect();
        }
        Some(link)
    }

    fn flush(&mut self) {
        let Some(link) = self.current_link() else {
            return;
        };
        if self.failed {
            return;
        }
        while let Some(&layer) = self.unsent.first() {
            let state = self.states[&layer];
            let sent = encode_update(link.identity, &LayerUpdate { layer, state })
                .and_then(|bytes| send(&link.socket, &bytes));
            match sent {
                Ok(true) => {
                    self.unsent.remove(&layer);
                }
                Ok(false) => return,
                Err(error) => {
                    // The clock reader owns endpoint failure; scripts keep running.
                    eprintln!("scene sound: control endpoint failed: {error:#}");
                    self.failed = true;
                    return;
                }
            }
        }
    }
}

impl SceneSoundControl for ManagedSoundControl {
    fn apply(&mut self, layer: u64, state: &SoundState, _commands: &[SoundCommand]) {
        // The actor derives the same commands from the cumulative states it saw.
        self.states.insert(layer, *state);
        self.unsent.insert(layer);
        self.flush();
    }

    fn take_ended(&mut self) -> Vec<(u64, u32)> {
        self.flush();
        let Some(link) = self.control.sound_link() else {
            return Vec::new();
        };
        let table = link.ended.lock().expect("sound end table poisoned");
        let mut fresh = Vec::new();
        for &(layer, starts) in table.iter() {
            if self.delivered.insert(layer, starts) != Some(starts) {
                fresh.push((layer, starts));
            }
        }
        fresh
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/sound_ipc.rs"]
mod tests;

#[cfg(test)]
#[test]
fn a_closed_renderer_drops_layer_end_reports() {
    use super::ipc::Writer;

    let identity = Identity::new(3, "0123456789abcdef0123456789abcdef").unwrap();
    let (writer, renderer) = Writer::pair(identity).unwrap();
    let bytes = encode_ended(identity, &[(178, 1)]).unwrap();
    assert!(send_ended(writer.socket(), &bytes).unwrap());

    drop(renderer);
    assert!(!send_ended(writer.socket(), &bytes).unwrap());
}
