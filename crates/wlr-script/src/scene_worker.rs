//! One-shot supervised child for a scene snapshot: prepare, run the given
//! ticks, return the validated outcome. The host owns the wall deadline and
//! kills/reaps the child; the child owns the JS budgets.
use std::{
    io::{self, Read, Write},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use wlr_process::supervisor::Supervised;

use serde::{Deserialize, Serialize};

use crate::{SceneError, SceneLimits, SceneOutcome, SceneSetup, SceneTick, SceneVm};

const MAX_REQUEST: usize = 16 * 1024 * 1024;
const MAX_RESPONSE: usize = 9 * 1024 * 1024;
/// Upper bound of simulated frames in one snapshot.
pub const MAX_SNAPSHOT_TICKS: usize = 3600;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Job {
    setup: SceneSetup,
    ticks: Vec<SceneTick>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "lowercase")]
enum Reply {
    Outcome(SceneOutcome),
    Unsupported(String),
    Invalid(String),
    Budget,
    Memory,
    Engine,
}

/// Failure of a supervised scene snapshot or live scene worker.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SceneWorkerError {
    /// The child refused or failed the scripts.
    Script(SceneError),
    InvalidExecutable,
    InvalidInput,
    Spawn,
    Timeout,
    /// The child exited, closed a pipe or sent a malformed reply.
    Protocol,
    /// A live worker already has a request in flight.
    Busy,
}
impl std::fmt::Display for SceneWorkerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Script(error) => error.fmt(f),
            Self::InvalidExecutable => f.write_str("script worker path must be absolute"),
            Self::InvalidInput => f.write_str("scene snapshot input exceeds limits"),
            Self::Spawn => f.write_str("script worker could not be started"),
            Self::Timeout => f.write_str("scene snapshot exceeded its wall deadline"),
            Self::Protocol => f.write_str("script worker protocol failure"),
            Self::Busy => f.write_str("script worker request already in flight"),
        }
    }
}
impl std::error::Error for SceneWorkerError {}

/// Runs `setup` and `ticks` in a fresh child and returns the final outcome.
/// Blocks the calling thread for at most `deadline`; the child is always
/// killed and reaped before return.
pub fn run_scene_snapshot(
    executable: &Path,
    setup: &SceneSetup,
    ticks: &[SceneTick],
    deadline: Duration,
) -> Result<SceneOutcome, SceneWorkerError> {
    if !executable.is_absolute() {
        return Err(SceneWorkerError::InvalidExecutable);
    }
    if ticks.len() > MAX_SNAPSHOT_TICKS {
        return Err(SceneWorkerError::InvalidInput);
    }
    let request = serde_json::to_vec(&Job {
        setup: setup.clone(),
        ticks: ticks.to_vec(),
    })
    .map_err(|_| SceneWorkerError::InvalidInput)?;
    if request.is_empty() || request.len() > MAX_REQUEST {
        return Err(SceneWorkerError::InvalidInput);
    }
    let mut child = Supervised::spawn_piped(
        Command::new(executable)
            .arg("--scene-snapshot")
            .env("TZ", "UTC"),
        &super::worker::SNAPSHOT_PROFILE,
    )
    .map_err(|_| SceneWorkerError::Spawn)?;
    let mut stdin = child.take_stdin().ok_or(SceneWorkerError::Protocol)?;
    let mut stdout = child.take_stdout().ok_or(SceneWorkerError::Protocol)?;
    // Blocking pipe IO lives on two helper threads; killing the child closes
    // both pipes, so neither thread can outlive the reap below.
    let writer = thread::spawn(move || -> io::Result<()> {
        stdin.write_all(&(request.len() as u32).to_le_bytes())?;
        stdin.write_all(&request)?;
        stdin.flush()
    });
    let reader = thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&mut stdout)
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let end = Instant::now() + deadline;
    // The exit wakes the wait at once (pidfd/kqueue); the child stays unreaped
    // until the group kill below, which also covers a timed-out child.
    let timed_out = loop {
        match child.wait_exit(end.saturating_duration_since(Instant::now())) {
            Ok(true) => break false,
            Ok(false) if Instant::now() >= end => break true,
            Ok(false) => (),
            Err(_) => break true,
        }
    };
    let _ = child.kill_and_reap();
    let written = writer.join().map_err(|_| SceneWorkerError::Protocol)?;
    let response = reader.join().map_err(|_| SceneWorkerError::Protocol)?;
    if timed_out {
        return Err(SceneWorkerError::Timeout);
    }
    let response = response.map_err(|_| SceneWorkerError::Protocol)?;
    if written.is_err() && response.is_empty() {
        return Err(SceneWorkerError::Protocol);
    }
    decode_reply(&response)
}

fn decode_reply(bytes: &[u8]) -> Result<SceneOutcome, SceneWorkerError> {
    if bytes.len() < 4 || bytes.len() > MAX_RESPONSE {
        return Err(SceneWorkerError::Protocol);
    }
    let length = u32::from_le_bytes(
        bytes[..4]
            .try_into()
            .map_err(|_| SceneWorkerError::Protocol)?,
    ) as usize;
    if length != bytes.len() - 4 {
        return Err(SceneWorkerError::Protocol);
    }
    let reply: Reply =
        serde_json::from_slice(&bytes[4..]).map_err(|_| SceneWorkerError::Protocol)?;
    match reply {
        Reply::Outcome(outcome) => Ok(outcome),
        Reply::Unsupported(name) => Err(SceneWorkerError::Script(SceneError::Unsupported(
            super::scene::sanitize_api(&name),
        ))),
        Reply::Invalid(_) => Err(SceneWorkerError::Script(SceneError::Invalid(
            "rejected by script worker",
        ))),
        Reply::Budget => Err(SceneWorkerError::Script(SceneError::BudgetExceeded)),
        Reply::Memory => Err(SceneWorkerError::Script(SceneError::MemoryLimit)),
        Reply::Engine => Err(SceneWorkerError::Script(SceneError::Engine)),
    }
}

/// Child entry point: exactly one request, one reply, then exit.
pub fn run_scene_worker_stdio() -> io::Result<()> {
    super::worker::child_containment(&super::worker::SNAPSHOT_PROFILE)?;
    let mut stdin = io::stdin().lock();
    let mut header = [0; 4];
    stdin.read_exact(&mut header)?;
    let length = u32::from_le_bytes(header) as usize;
    if length == 0 || length > MAX_REQUEST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; length];
    stdin.read_exact(&mut bytes)?;
    let reply = match serde_json::from_slice::<Job>(&bytes) {
        Ok(job) if job.ticks.len() <= MAX_SNAPSHOT_TICKS => run_job(&job),
        _ => Reply::Invalid("request".into()),
    };
    let body = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    if body.len() + 4 > MAX_RESPONSE {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&(body.len() as u32).to_le_bytes())?;
    stdout.write_all(&body)?;
    stdout.flush()
}

fn run_job(job: &Job) -> Reply {
    let result = (|| {
        let mut vm = SceneVm::prepare(&job.setup, SceneLimits::default())?;
        for tick in &job.ticks {
            vm.tick(tick)?;
        }
        vm.outcome()
    })();
    match result {
        Ok(outcome) => Reply::Outcome(outcome),
        Err(SceneError::Unsupported(name)) => Reply::Unsupported(name),
        Err(SceneError::Invalid(what)) => Reply::Invalid(what.into()),
        Err(SceneError::BudgetExceeded) => Reply::Budget,
        Err(SceneError::MemoryLimit) => Reply::Memory,
        Err(SceneError::Engine) => Reply::Engine,
    }
}
