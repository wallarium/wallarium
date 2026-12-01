//! Persistent supervised scene runtime: one child per scene session that keeps
//! its [`SceneVm`] across ticks and answers every request with a
//! [`SceneDelta`] (what changed in the cumulative [`SceneOutcome`] since the
//! previous reply). The host side never blocks: requests and replies move
//! through nonblocking pipes, one request in flight at a time.
//!
//! Live playback and capture use this same worker; capture only waits for each
//! reply before rendering, live playback applies a reply to its next frame.
use std::{
    io::{self, Read, Write},
    path::Path,
    process::Command,
    time::Instant,
};

use serde::{Deserialize, Serialize};
use wlr_process::supervisor::Supervised;

use crate::{
    LayerOutcome, ProgramOutcome, SceneError, SceneLimits, SceneOutcome, SceneSetup, SceneTick,
    SceneVm, SceneWorkerError,
};

const MAX_REQUEST: usize = 16 * 1024 * 1024;
const MAX_RESPONSE: usize = 9 * 1024 * 1024;
/// Maximum bytes per pipe I/O call.
const POLL_CHUNK: usize = 256 * 1024;
/// Maximum reason length in a retirement diagnostic, before escaping.
const MAX_RETIRE_REASON_CHARS: usize = 512;

/// Changes of the cumulative scene outcome since the previous reply. The first
/// reply (after preparation) carries every layer and program.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SceneDelta {
    /// `(index, state)` of every layer whose outcome differs; appended
    /// (script-created) layers appear here first time with their index.
    pub layers: Vec<(u32, LayerOutcome)>,
    /// New draw order, only when it changed.
    pub order: Option<Vec<u32>>,
    pub programs: Vec<(u32, ProgramOutcome)>,
    /// Whole diagnostic list, only when it changed.
    pub diagnostics: Option<Vec<String>>,
}

impl SceneDelta {
    /// Difference from `previous` (or everything, without one) to `next`.
    #[must_use]
    pub fn between(previous: Option<&SceneOutcome>, next: &SceneOutcome) -> Self {
        let index = |i: usize| u32::try_from(i).expect("outcome counts are bounded");
        let layers = next
            .layers
            .iter()
            .enumerate()
            .filter(|(i, layer)| previous.and_then(|p| p.layers.get(*i)) != Some(*layer))
            .map(|(i, layer)| (index(i), layer.clone()))
            .collect();
        let programs = next
            .programs
            .iter()
            .enumerate()
            .filter(|(i, program)| previous.and_then(|p| p.programs.get(*i)) != Some(*program))
            .map(|(i, program)| (index(i), program.clone()))
            .collect();
        Self {
            layers,
            order: (previous.map(|p| &p.order) != Some(&next.order)).then(|| next.order.clone()),
            programs,
            diagnostics: (previous.map(|p| &p.diagnostics) != Some(&next.diagnostics))
                .then(|| next.diagnostics.clone()),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
            && self.order.is_none()
            && self.programs.is_empty()
            && self.diagnostics.is_none()
    }
}

/// What one accepted delta changed, for the host's render-state update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeltaEffect {
    /// Layers whose property changes differ (indices into the outcome).
    pub layers: Vec<usize>,
    /// A layer was created or destroyed, or the draw order changed.
    pub structural: bool,
    /// Programs whose liveness or detached value changed.
    pub programs: Vec<usize>,
    /// Diagnostics appended by this delta.
    pub diagnostics: Vec<String>,
}

/// Cumulative outcome merged from deltas: the host's copy, and the scene VM's
/// record of what it last reported. A delta is checked entry by entry before
/// it is merged in place.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneState {
    outcome: SceneOutcome,
    authored: usize,
    programs: usize,
    /// Per authored layer: a sound layer. `None` on the host, which does not
    /// know layer kinds (sound state of other layers is ignored there).
    sound_layers: Option<Vec<bool>>,
}

impl SceneState {
    /// Builds the state from the first reply, which must be complete.
    ///
    /// # Errors
    /// Incomplete or invalid first reply.
    pub fn initial(
        delta: SceneDelta,
        authored: usize,
        programs: usize,
    ) -> Result<Self, SceneError> {
        let mut state = Self {
            outcome: SceneOutcome {
                layers: Vec::new(),
                order: Vec::new(),
                programs: Vec::new(),
                diagnostics: Vec::new(),
            },
            authored,
            programs,
            sound_layers: None,
        };
        let complete = delta.order.is_some()
            && delta.diagnostics.is_some()
            && delta
                .layers
                .iter()
                .enumerate()
                .all(|(i, (id, _))| *id as usize == i)
            && delta
                .programs
                .iter()
                .enumerate()
                .all(|(i, (id, _))| *id as usize == i);
        if !complete {
            return Err(SceneError::Invalid("first scene delta incomplete"));
        }
        state.apply(delta)?;
        Ok(state)
    }

    #[must_use]
    pub fn outcome(&self) -> &SceneOutcome {
        &self.outcome
    }

    /// State of a VM from its first, already validated outcome.
    pub(crate) fn from_outcome(
        outcome: SceneOutcome,
        authored: usize,
        programs: usize,
        sound_layers: Vec<bool>,
    ) -> Self {
        Self {
            outcome,
            authored,
            programs,
            sound_layers: Some(sound_layers),
        }
    }

    /// Drops the entries of `raw` that equal the current state, merges the
    /// rest and returns them: the difference from the previous state to the
    /// new one, as [`SceneDelta::between`] would compute it from both.
    ///
    /// # Errors
    /// As [`apply`](Self::apply); on error the state is unchanged.
    pub(crate) fn merge(&mut self, raw: SceneDelta) -> Result<SceneDelta, SceneError> {
        let current = &self.outcome;
        let delta = SceneDelta {
            layers: raw
                .layers
                .into_iter()
                .filter(|(i, layer)| current.layers.get(*i as usize) != Some(layer))
                .collect(),
            order: raw.order.filter(|order| *order != current.order),
            programs: raw
                .programs
                .into_iter()
                .filter(|(i, program)| current.programs.get(*i as usize) != Some(program))
                .collect(),
            diagnostics: raw
                .diagnostics
                .filter(|diagnostics| *diagnostics != current.diagnostics),
        };
        self.apply(delta.clone())?;
        Ok(delta)
    }

    /// Merges and validates one delta in place; on error the state is
    /// unchanged. Only the entries of the delta are checked: the rest of the
    /// state passed the same checks when it arrived. The draw order is
    /// checked again when it, a layer's `destroyed` or the layer count changes.
    ///
    /// # Errors
    /// Indices out of range, not ascending or not contiguous, and any entry
    /// that makes the merged outcome invalid.
    pub fn apply(&mut self, delta: SceneDelta) -> Result<DeltaEffect, SceneError> {
        self.check(&delta)?;
        let mut effect = DeltaEffect::default();
        let first = self.outcome.layers.is_empty();
        let next = &mut self.outcome;
        for (index, layer) in delta.layers {
            let index = index as usize;
            if let Some(old) = next.layers.get_mut(index) {
                if old.created != layer.created || old.destroyed != layer.destroyed {
                    effect.structural = true;
                }
                *old = layer;
            } else {
                if layer.created.is_some() {
                    effect.structural = true;
                }
                next.layers.push(layer);
            }
            effect.layers.push(index);
        }
        if let Some(order) = delta.order {
            if order != next.order {
                effect.structural = true;
            }
            next.order = order;
        }
        for (index, program) in delta.programs {
            let index = index as usize;
            if let Some(old) = next.programs.get_mut(index) {
                *old = program;
            } else {
                next.programs.push(program);
            }
            effect.programs.push(index);
        }
        if let Some(diagnostics) = delta.diagnostics {
            let known = next.diagnostics.len();
            effect.diagnostics = diagnostics.iter().skip(known).cloned().collect();
            next.diagnostics = diagnostics;
        }
        if first {
            // The first state establishes identity, not a structural change.
            effect.structural = false;
        }
        Ok(effect)
    }

    /// Every rule of `SceneOutcome::validate` that `delta` can break.
    fn check(&self, delta: &SceneDelta) -> Result<(), SceneError> {
        let current = &self.outcome;
        let sound_layers = self.sound_layers.as_deref();
        let mut layers = current.layers.len();
        let mut previous = None;
        let mut order_affected = delta.order.is_some();
        for (index, layer) in &delta.layers {
            let index = *index as usize;
            if previous.is_some_and(|previous| index <= previous) {
                return Err(SceneError::Invalid("scene delta layer order"));
            }
            previous = Some(index);
            match current.layers.get(index) {
                Some(old) => order_affected |= old.destroyed != layer.destroyed,
                None if index == layers => {
                    layers += 1;
                    order_affected = true;
                }
                None => return Err(SceneError::Invalid("scene delta layer index")),
            }
            crate::scene::validate_layer_outcome(index, layer, self.authored, sound_layers)?;
        }
        let mut programs = current.programs.len();
        let mut previous = None;
        for (index, program) in &delta.programs {
            let index = *index as usize;
            if previous.is_some_and(|previous| index <= previous) {
                return Err(SceneError::Invalid("scene delta program order"));
            }
            previous = Some(index);
            if index == programs {
                programs += 1;
            } else if index > programs {
                return Err(SceneError::Invalid("scene delta program index"));
            }
            crate::scene::validate_program(program)?;
        }
        crate::scene::validate_counts(layers, self.authored, programs, self.programs)?;
        if order_affected {
            let order = delta.order.as_deref().unwrap_or(&current.order);
            crate::scene::validate_order(order, layers, |id| {
                match delta.layers.binary_search_by_key(&id, |(i, _)| *i as usize) {
                    Ok(at) => delta.layers[at].1.destroyed,
                    Err(_) => current.layers[id].destroyed,
                }
            })?;
        }
        match &delta.diagnostics {
            Some(diagnostics) => crate::scene::validate_diagnostics(diagnostics),
            None => Ok(()),
        }
    }
}

/// Time zone seen by `Date` local-time methods in the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptZone {
    /// Deterministic capture: `TZ=UTC`.
    Utc,
    /// Live playback: the host's `TZ`, or the system zone when unset.
    Host,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Request {
    Setup(SceneSetup),
    Tick(SceneTick),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Reply {
    Delta(SceneDelta),
    Unsupported(String),
    Invalid(String),
    Budget,
    Memory,
    Engine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Preparing,
    Idle,
    Ticking,
    Faulted,
}

/// Host end of one persistent scene child.
/// A terminal fault hands the child off for background reaping. Dropping a
/// worker that still owns its child kills and reaps it synchronously.
#[derive(Debug)]
pub struct SceneLiveWorker {
    child: Option<Supervised>,
    state: State,
    request: Vec<u8>,
    written: usize,
    response: Vec<u8>,
    sent: Instant,
    fault: Option<SceneWorkerError>,
}

impl SceneLiveWorker {
    /// Starts the child and queues preparation (eval, `init`,
    /// `applyUserProperties`). The first [`poll`](Self::poll) result is the
    /// complete initial delta.
    ///
    /// # Errors
    /// Relative executable, oversized setup, spawn or pipe setup failure.
    pub fn spawn(
        executable: &Path,
        setup: &SceneSetup,
        zone: ScriptZone,
    ) -> Result<Self, SceneWorkerError> {
        if !executable.is_absolute() {
            return Err(SceneWorkerError::InvalidExecutable);
        }
        let request = encode(&Request::Setup(setup.clone()))?;
        let mut command = Command::new(executable);
        command.arg("--scene-live");
        match zone {
            ScriptZone::Utc => {
                command.env("TZ", "UTC");
            }
            ScriptZone::Host => {
                // Without TZ the C library reads the system zone file.
                if let Some(zone) = std::env::var_os("TZ").filter(|z| z.len() <= 256) {
                    command.env("TZ", zone);
                }
            }
        }
        let child = Supervised::spawn_piped(&mut command, &super::worker::LIVE_PROFILE)
            .map_err(|_| SceneWorkerError::Spawn)?;
        let mut worker = Self {
            child: Some(child),
            state: State::Preparing,
            request,
            written: 0,
            response: Vec::new(),
            sent: Instant::now(),
            fault: None,
        };
        worker
            .child
            .as_mut()
            .ok_or(SceneWorkerError::Protocol)?
            .set_pipes_nonblocking()
            .map_err(|_| SceneWorkerError::Spawn)?;
        Ok(worker)
    }

    /// True when a new tick may be queued.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.state == State::Idle
    }

    /// When the request in flight (preparation or tick) was queued.
    #[must_use]
    pub fn busy_since(&self) -> Option<Instant> {
        matches!(self.state, State::Preparing | State::Ticking).then_some(self.sent)
    }

    /// Queues one tick and starts writing it. [`poll`](Self::poll) finishes the
    /// write if needed and returns the reply.
    ///
    /// # Errors
    /// [`SceneWorkerError::Busy`] while a request is in flight. Returns an
    /// encoding error, a stored fault, or a terminal pipe error.
    pub fn tick(&mut self, tick: &SceneTick) -> Result<(), SceneWorkerError> {
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        if self.state != State::Idle {
            return Err(SceneWorkerError::Busy);
        }
        self.request = encode(&Request::Tick(tick.clone()))?;
        self.written = 0;
        self.response.clear();
        self.state = State::Ticking;
        self.sent = Instant::now();
        self.write_request_chunk()
            .inspect_err(|error| self.retire(error.clone()))
    }

    /// Moves bounded bytes in both directions without blocking and returns a
    /// completed reply. A fault is terminal and kills the child.
    ///
    /// # Errors
    /// Script refusal or failure, pipe/protocol failure.
    pub fn poll(&mut self) -> Result<Option<SceneDelta>, SceneWorkerError> {
        if let Some(fault) = &self.fault {
            return Err(fault.clone());
        }
        if !matches!(self.state, State::Preparing | State::Ticking) {
            return Ok(None);
        }
        match self.poll_inner() {
            Ok(reply) => Ok(reply),
            Err(error) => {
                self.retire(error.clone());
                Err(error)
            }
        }
    }

    /// Saves the first fault and closes the pipes. Kills the child's process
    /// group and hands off the child for reaping without waiting. Reports an
    /// unconfirmed group shutdown to stderr. Later [`tick`](Self::tick) and
    /// [`poll`](Self::poll) calls return the saved fault.
    pub fn retire(&mut self, error: SceneWorkerError) {
        if self.state == State::Faulted {
            return;
        }
        self.state = State::Faulted;
        self.fault = Some(error);
        self.request = Vec::new();
        self.response = Vec::new();
        if let Some(mut child) = self.child.take() {
            drop(child.take_stdin());
            drop(child.take_stdout());
            let pid = child.id();
            #[cfg(all(test, target_os = "linux"))]
            let diagnostic_sender = tests::RETIRE_DIAGNOSTIC_SENDER.take();
            child.reap_in_background(move |result| {
                let message = result.err().map(|error| {
                    let reason: String = error.reason().chars().take(MAX_RETIRE_REASON_CHARS).collect();
                    format!("scene worker: process group shutdown unconfirmed (pid/pgid {pid}): {reason:?}")
                });
                #[cfg(all(test, target_os = "linux"))]
                if let Some(sender) = diagnostic_sender {
                    let _ = sender.send(message);
                    return;
                }
                if let Some(message) = message {
                    eprintln!("{message}");
                }
            });
        }
    }

    fn write_request_chunk(&mut self) -> Result<(), SceneWorkerError> {
        if self.written < self.request.len() {
            let end = (self.written + POLL_CHUNK).min(self.request.len());
            let stdin = self
                .child
                .as_mut()
                .and_then(Supervised::stdin_mut)
                .ok_or(SceneWorkerError::Protocol)?;
            match stdin.write(&self.request[self.written..end]) {
                Ok(0) => return Err(SceneWorkerError::Protocol),
                Ok(n) => self.written += n,
                Err(e) if would_block(&e) => {}
                Err(_) => return Err(SceneWorkerError::Protocol),
            }
        }
        Ok(())
    }

    fn poll_inner(&mut self) -> Result<Option<SceneDelta>, SceneWorkerError> {
        self.write_request_chunk()?;
        let stdout = self
            .child
            .as_mut()
            .and_then(Supervised::stdout_mut)
            .ok_or(SceneWorkerError::Protocol)?;
        let mut buffer = vec![0; POLL_CHUNK];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => return Err(SceneWorkerError::Protocol),
                Ok(n) => {
                    self.response.extend_from_slice(&buffer[..n]);
                    if self.response.len() > MAX_RESPONSE + 4 {
                        return Err(SceneWorkerError::Protocol);
                    }
                    if frame_complete(&self.response)? {
                        break;
                    }
                }
                Err(e) if would_block(&e) => return Ok(None),
                Err(_) => return Err(SceneWorkerError::Protocol),
            }
        }
        if self.written < self.request.len() {
            // A reply before the whole request was read is a protocol error.
            return Err(SceneWorkerError::Protocol);
        }
        let body = std::mem::take(&mut self.response);
        let reply: Reply =
            serde_json::from_slice(&body[4..]).map_err(|_| SceneWorkerError::Protocol)?;
        let delta = match reply {
            Reply::Delta(delta) => delta,
            Reply::Unsupported(name) => {
                return Err(SceneWorkerError::Script(SceneError::Unsupported(
                    crate::scene::sanitize_api(&name),
                )));
            }
            Reply::Invalid(_) => {
                return Err(SceneWorkerError::Script(SceneError::Invalid(
                    "rejected by script worker",
                )));
            }
            Reply::Budget => return Err(SceneWorkerError::Script(SceneError::BudgetExceeded)),
            Reply::Memory => return Err(SceneWorkerError::Script(SceneError::MemoryLimit)),
            Reply::Engine => return Err(SceneWorkerError::Script(SceneError::Engine)),
        };
        self.request.clear();
        self.written = 0;
        self.state = State::Idle;
        Ok(Some(delta))
    }
}

fn frame_complete(response: &[u8]) -> Result<bool, SceneWorkerError> {
    let Some(header) = response.get(..4) else {
        return Ok(false);
    };
    let length =
        u32::from_le_bytes(header.try_into().map_err(|_| SceneWorkerError::Protocol)?) as usize;
    if length == 0 || length > MAX_RESPONSE || response.len() > length + 4 {
        return Err(SceneWorkerError::Protocol);
    }
    Ok(response.len() == length + 4)
}

impl Drop for SceneLiveWorker {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill_and_reap();
        }
    }
}

fn would_block(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

fn encode(request: &Request) -> Result<Vec<u8>, SceneWorkerError> {
    let body = serde_json::to_vec(request).map_err(|_| SceneWorkerError::InvalidInput)?;
    if body.is_empty() || body.len() > MAX_REQUEST {
        return Err(SceneWorkerError::InvalidInput);
    }
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// Child entry point: one setup, then any number of ticks until EOF. A script
/// failure is replied once and ends the child.
pub fn run_scene_live_stdio() -> io::Result<()> {
    super::worker::child_containment(&super::worker::LIVE_PROFILE)?;
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut vm: Option<SceneVm> = None;
    loop {
        let mut header = [0; 4];
        match stdin.read_exact(&mut header) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let length = u32::from_le_bytes(header) as usize;
        if length == 0 || length > MAX_REQUEST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = vec![0; length];
        stdin.read_exact(&mut bytes)?;
        let result = match (serde_json::from_slice::<Request>(&bytes), vm.as_mut()) {
            (Ok(Request::Setup(setup)), None) => SceneVm::prepare(&setup, SceneLimits::default())
                .and_then(|mut prepared| {
                    let delta = prepared.delta()?;
                    vm = Some(prepared);
                    Ok(delta)
                }),
            (Ok(Request::Tick(tick)), Some(vm)) => vm.tick(&tick).and_then(|()| vm.delta()),
            _ => Err(SceneError::Invalid("request")),
        };
        let (reply, failed) = match result {
            Ok(delta) => (Reply::Delta(delta), false),
            Err(SceneError::Unsupported(name)) => (Reply::Unsupported(name), true),
            Err(SceneError::Invalid(what)) => (Reply::Invalid(what.into()), true),
            Err(SceneError::BudgetExceeded) => (Reply::Budget, true),
            Err(SceneError::MemoryLimit) => (Reply::Memory, true),
            Err(SceneError::Engine) => (Reply::Engine, true),
        };
        let body = serde_json::to_vec(&reply).map_err(io::Error::other)?;
        if body.len() + 4 > MAX_RESPONSE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        stdout.write_all(&(body.len() as u32).to_le_bytes())?;
        stdout.write_all(&body)?;
        stdout.flush()?;
        if failed {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[path = "scene_live_tests.rs"]
mod tests;
