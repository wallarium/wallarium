//! Trusted executable selection and owned CPU scene-preparation lifetime.

use std::{
    path::Path,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use wlr_content::{
    ContentError,
    shader::worker::{CleanupError, ShaderWorkerCleanup},
};

use crate::{
    manager::{ContentPreparation, WorkerControl},
    shader_cache::Disk,
    trusted_worker::Executable,
};

/// The shader worker of a scene preparation and the disk cache of its answers,
/// which only the process that shows scenes opens.
#[derive(Clone, Copy)]
pub(crate) struct ShaderWorker<'a> {
    pub(crate) path: &'a Path,
    pub(crate) cache: Option<&'a Disk>,
}

impl<'a> ShaderWorker<'a> {
    /// The worker without the disk cache (inspection, admission).
    pub(crate) fn uncached(path: &'a Path) -> Self {
        Self { path, cache: None }
    }
}

/// Loads a live scene with the default budget and records the image each
/// scene object produced (for user-property changes in place).
pub(crate) fn load_scene_indexed(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&Path>,
    worker: ShaderWorker<'_>,
    stop: &wlr_platform::StopToken,
    control: Option<&WorkerControl>,
    object_images: &mut Vec<Option<usize>>,
) -> Result<Option<wlr_content::Scene>> {
    prepare_scene(worker, stop, control, |options| {
        wlr_content::load_scene_from_resolved_indexed(
            resolved,
            assets,
            wlr_content::SceneCpuBudget::default(),
            Some(options),
            object_images,
        )
    })
}

pub(crate) fn capture_budget(command: &str, value: &str) -> Result<wlr_content::SceneCpuBudget> {
    anyhow::ensure!(
        command == "capture",
        "--scene-decoded-mib is only valid for capture"
    );
    Ok(wlr_content::SceneCpuBudget::from_mib(
        value
            .parse()
            .context("scene decoded MiB must be an integer")?,
    )?)
}

pub(crate) fn load_scene_with_budget(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&Path>,
    worker: ShaderWorker<'_>,
    stop: &wlr_platform::StopToken,
    control: Option<&WorkerControl>,
    budget: wlr_content::SceneCpuBudget,
) -> Result<Option<wlr_content::Scene>> {
    prepare_scene(worker, stop, control, |options| {
        wlr_content::load_scene_from_resolved_with_budget(resolved, assets, budget, Some(options))
    })
}

/// How long a scene load may run once its inputs are known.
pub(crate) const LOAD_LIMIT: Duration = Duration::from_secs(30);

/// Reuses one trusted executable, bounded preparation and owned retirement path.
pub(crate) fn prepare_scene<T>(
    worker: ShaderWorker<'_>,
    stop: &wlr_platform::StopToken,
    control: Option<&WorkerControl>,
    load: impl FnOnce(&wlr_content::SceneLoadOptions<'_>) -> std::result::Result<T, ContentError>,
) -> Result<Option<T>> {
    prepare_scene_until(
        worker,
        stop,
        control,
        ContentPreparation::Scene,
        Instant::now() + LOAD_LIMIT,
        load,
    )
}

/// [`prepare_scene`] whose preparation, and every shader request in it,
/// ends at `deadline`; `preparation` tells the manager what runs in it.
pub(crate) fn prepare_scene_until<T>(
    worker: ShaderWorker<'_>,
    stop: &wlr_platform::StopToken,
    control: Option<&WorkerControl>,
    preparation: ContentPreparation,
    deadline: Instant,
    load: impl FnOnce(&wlr_content::SceneLoadOptions<'_>) -> std::result::Result<T, ContentError>,
) -> Result<Option<T>> {
    if stop.is_stopped() {
        return Ok(None);
    }
    let executable = Executable::open(worker.path).context("pinning trusted shader worker")?;
    if let Some(control) = control
        && let Err(error) = control.content_preparing(preparation)
    {
        control.content_retired(); // No child was authorized after a failed notification.
        return Err(error);
    }
    let cancel = || stop.is_stopped();
    // The launcher spawns the pinned procfd path verbatim; `executable` outlives it.
    let launcher = wlr_shader_worker::ShaderWorkerLauncher::new(executable.path());
    let cached = crate::shader_cache::host(&launcher, &executable, worker.cache);
    let options = wlr_content::SceneLoadOptions {
        shader_host: &cached,
        deadline,
        cancel: &cancel,
    };
    let result = load(&options);
    let result = with_pool_retirement(result, launcher.retire(Instant::now() + RETIRE_WAIT));
    // Still unconfirmed: fail without reporting the retirement clean.
    let result = retire_preparation(result, control, stop, RETIRE_WAIT)?;
    if let Some(control) = control {
        control.content_retired(); // Every ordinary result guarantees no unreaped child.
    }
    if stop.is_stopped() {
        return Ok(None); // Cancellation is ordinary only after proven owned retirement.
    }
    let scene = result.context("preparing scene with the trusted CPU shader worker")?;
    Ok(Some(scene))
}

/// How long a preparation retries an unconfirmed shader worker retirement
/// before it fails with the owner retained.
pub(crate) const RETIRE_WAIT: Duration = Duration::from_secs(5);

/// Shader worker owners whose retirement stayed unconfirmed past
/// [`RETIRE_WAIT`]. Dropping one is not a retirement, so they are kept for the
/// life of the process; the worker is in recovery (`cleanup-unconfirmed`).
static UNCONFIRMED: Mutex<Vec<Box<dyn ShaderWorkerCleanup>>> = Mutex::new(Vec::new());

#[derive(Debug)]
struct PreparationCleanup([Box<dyn ShaderWorkerCleanup>; 2]);

impl ShaderWorkerCleanup for PreparationCleanup {
    fn retry_retire(&mut self, deadline: Instant) -> std::result::Result<(), CleanupError> {
        let [request, pool] = &mut self.0;
        request
            .retry_retire(deadline)
            .and(pool.retry_retire(deadline))
    }
}

enum PreparationResult<T> {
    Retired(Result<T, ContentError>),
    CleanupUnconfirmed {
        asset: String,
        reason: String,
        cleanup: Box<dyn ShaderWorkerCleanup>,
        load_error: Option<ContentError>,
    },
}

fn with_pool_retirement<T>(
    result: Result<T, ContentError>,
    retirement: Result<(), Box<dyn ShaderWorkerCleanup>>,
) -> PreparationResult<T> {
    let pool_reason = "idle shader worker retirement was not confirmed";
    match (result, retirement) {
        (
            Err(ContentError::ShaderWorkerCleanupUnconfirmed {
                asset,
                mut reason,
                mut cleanup,
                load_error,
            }),
            retirement,
        ) => {
            if let Err(pool) = retirement {
                reason = format!("{reason}; {pool_reason}");
                cleanup = Box::new(PreparationCleanup([cleanup, pool]));
            }
            PreparationResult::CleanupUnconfirmed {
                asset,
                reason,
                cleanup,
                load_error: load_error.map(|error| *error),
            }
        }
        (result, Ok(())) => PreparationResult::Retired(result),
        (result, Err(cleanup)) => {
            let load_error = result.err();
            let reason = match &load_error {
                Some(error) => format!("{pool_reason}; original load failure: {error}"),
                None => pool_reason.into(),
            };
            PreparationResult::CleanupUnconfirmed {
                asset: "scene preparation".into(),
                reason,
                cleanup,
                load_error,
            }
        }
    }
}

/// Shared cleanup owner for every shader-backed CPU scene preparation result.
///
/// An unconfirmed retirement is reported (`cleanup-unconfirmed`) and retried
/// for at most `wait`, or until `stop`. Confirmation returns the original
/// load error when available, or reports an ordinary retirement failure.
/// If retirement remains unconfirmed, the owner stays in [`UNCONFIRMED`]
/// and the outer error reports that recovery is still pending.
fn retire_preparation<T>(
    result: PreparationResult<T>,
    control: Option<&WorkerControl>,
    stop: &wlr_platform::StopToken,
    wait: Duration,
) -> Result<Result<T, ContentError>> {
    let (asset, reason, mut cleanup, load_error) = match result {
        PreparationResult::Retired(result) => return Ok(result),
        PreparationResult::CleanupUnconfirmed {
            asset,
            reason,
            cleanup,
            load_error,
        } => (asset, reason, cleanup, load_error),
    };
    // Never stringify/drop the owned guard or issue a terminal ACK on this path.
    let report = control.map_or(Ok(()), |control| control.cleanup_unconfirmed(&reason));
    eprintln!("shader worker cleanup unconfirmed; retaining recovery owner: {reason}");
    let deadline = Instant::now() + wait;
    loop {
        let now = Instant::now();
        if cleanup
            .retry_retire(deadline.min(now + Duration::from_millis(100)))
            .is_ok()
        {
            let error = load_error.unwrap_or_else(|| ContentError::Invalid {
                asset,
                reason: format!("{reason}; owned shader worker retirement later confirmed"),
            });
            return Ok(Err(error));
        }
        let now = Instant::now();
        if now >= deadline || stop.is_stopped() {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(250)));
    }
    UNCONFIRMED
        .lock()
        .expect("unconfirmed shader worker owners poisoned")
        .push(cleanup);
    let error = anyhow::anyhow!(
        "shader worker cleanup unconfirmed for {asset}: {reason}; owner retained for recovery"
    );
    Err(match report {
        Ok(()) => error,
        Err(failure) => error.context(format!("cleanup-unconfirmed report failed: {failure:#}")),
    })
}

#[cfg(test)]
#[path = "../tests/shader_host/inode.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/shader_host/retire.rs"]
mod retire_tests;

#[cfg(test)]
#[path = "../tests/shader_host/script_init.rs"]
mod script_init_tests;
