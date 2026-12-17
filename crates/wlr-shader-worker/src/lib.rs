//! Isolated execution of untrusted shader compilation for the host.
//!
//! [`ShaderWorkerLauncher`] implements `wlr_content`'s [`ShaderCompileHost`]
//! boundary with a bounded pool of isolated `wlr-shader-worker` children.
//! Each child serves one request at a time over framed JSON pipes under
//! resource limits. [`worker_main`] is the child entry point.
//! Content owns the protocol and the pure compiler step; process supervision
//! lives here. Linux and macOS (the per-OS differences, notably no
//! address-space limit but a Seatbelt sandbox on macOS, are in the `unix`
//! module docs); elsewhere both sides fail closed with
//! [`ShaderHostError::Unsupported`] and no weaker fallback.

use std::path::Path;
use std::time::Instant;

use wlr_content::shader::{
    model::{CompileRequest, CompileResponse, SpikeError},
    worker::{ShaderCompileHost, ShaderHostError, ShaderWorkerCleanup},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

/// Runs compile phases in a pool of children of an explicitly trusted executable.
///
/// The executable path comes only from the host's CLI, configuration or
/// installation, never from a project or `PATH`. It may be a `/proc/HOST/fd/FD`
/// capability path; the caller keeps that descriptor alive while the launcher
/// is in use (macOS has no such path: an ordinary trusted absolute path). The
/// path is used verbatim: no normalization or sibling lookup.
#[derive(Debug)]
pub struct ShaderWorkerLauncher<'a> {
    executable: &'a Path,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pool: unix::Pool,
}

impl<'a> ShaderWorkerLauncher<'a> {
    /// Borrows the trusted worker path. A relative path or a spawn failure
    /// is reported as an ordinary material failure.
    #[must_use]
    pub fn new(executable: &'a Path) -> Self {
        Self {
            executable,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            pool: unix::Pool::default(),
        }
    }

    /// A launcher whose workers are recycled once they are `lifetime` old
    /// instead of at the age that bounds their CPU time, so a test decides
    /// whether recycling by age applies, however fast the machine runs it.
    #[cfg(all(
        feature = "test-support",
        any(target_os = "linux", target_os = "macos")
    ))]
    #[must_use]
    pub fn with_worker_lifetime(executable: &'a Path, lifetime: std::time::Duration) -> Self {
        Self {
            executable,
            pool: unix::Pool::with_worker_lifetime(lifetime),
        }
    }

    /// The exact trusted executable path this launcher spawns.
    #[must_use]
    pub fn executable(&self) -> &'a Path {
        self.executable
    }

    /// The most children this launcher runs at once: eight, or fewer when the
    /// scene-load CPU set is smaller.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[must_use]
    pub fn max_workers(&self) -> usize {
        self.pool.max_workers()
    }

    /// Closes the pool and retires its idle children. Call after all requests
    /// have joined to confirm retirement of the entire preparation.
    ///
    /// # Errors
    /// Returns one cleanup owner if any idle child's retirement is unconfirmed.
    pub fn retire(&self, deadline: Instant) -> Result<(), Box<dyn ShaderWorkerCleanup>> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.pool.retire(deadline)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = deadline;
            Ok(())
        }
    }
}

impl ShaderCompileHost for ShaderWorkerLauncher<'_> {
    fn transact(
        &self,
        request: &CompileRequest,
        deadline: Instant,
        cancel: &dyn Fn() -> bool,
    ) -> Result<CompileResponse, ShaderHostError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.pool
                .transact(self.executable, request, deadline, cancel)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (request, deadline, cancel);
            Err(ShaderHostError::Unsupported(UNSUPPORTED.into()))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const UNSUPPORTED: &str = "isolated shader worker is not implemented on this platform";

/// Entry point of the dedicated `wlr-shader-worker` binary. Applies the child
/// limits before any authored request byte is read.
///
/// The only argument is `--wlr-shader-worker-serve`. A clean EOF between
/// requests exits successfully.
///
/// # Errors
/// Reports invalid arguments, limits, IPC or request/response serialization
/// failure; on platforms without isolation, refuses before reading anything.
pub fn worker_main(args: &[String]) -> Result<(), SpikeError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        unix::worker_main(args)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = args;
        Err(SpikeError::new("worker", "unsupported", UNSUPPORTED))
    }
}

#[cfg(test)]
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}
