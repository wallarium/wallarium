//! What the systemd and launchd adapters share: the service name from the
//! installation file, and one call of the trusted tool under a deadline.

use std::{
    io::Read,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use wlr_host_env::{InstallCandidates, InstallError, SelectedInstall};

use super::{ServiceCapability, ServiceError};
use crate::tr;

/// What an adapter found: its handle and the installation file that named the
/// service, or the unavailable capability saying why not.
pub(super) type Found<B> = Result<(B, SelectedInstall), ServiceCapability>;

/// Most bytes kept from each output stream of the tool.
const MAX_OUTPUT_BYTES: u64 = 16 << 10;

/// The service name (`service_unit`) of the chosen installation file and that
/// file; otherwise the unavailable capability saying why.
pub(super) fn installed_unit(
    candidates: &InstallCandidates,
) -> Result<(String, SelectedInstall), ServiceCapability> {
    let loaded = candidates
        .load()
        .map_err(|error| ServiceCapability::Unavailable {
            key: crate::errors::install_key(&error),
            reason: install_reason(&error),
            field: crate::errors::install_field(&error).map(str::to_owned),
        })?;
    let install = loaded.selected;
    let Some(unit) = loaded.record.service_unit() else {
        return Err(ServiceCapability::unavailable(tr!(
            "{} names no service (service_unit: null) — the engine was installed without one",
            install.path.display()
        )));
    };
    Ok((unit.to_owned(), install))
}

/// The reason line of an installation error: for "no file" the translated text
/// users already know (it is the whole message), else the reader's own text
/// with the path and the field, shown under "Details".
fn install_reason(error: &InstallError) -> String {
    match error {
        InstallError::NotFound { searched } => tr!(
            "no installation file (looked for: {}) — the service is unknown (install the engine with tools/package.py gui-install or a package)",
            searched
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => error.to_string(),
    }
}

/// A finished call of the tool.
pub(super) struct Finished {
    pub(super) status: ExitStatus,
    pub(super) stdout: String,
    pub(super) stderr: String,
}

impl Finished {
    /// [`ServiceError::Failed`] for `verb` on `unit`: the exit status and the
    /// first lines of the error output.
    pub(super) fn failure(&self, verb: &'static str, unit: &str) -> ServiceError {
        let first: Vec<&str> = self
            .stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(3)
            .collect();
        let code = self.status.code().map_or_else(
            || tr!("ended by a signal").to_owned(),
            |c| tr!("code {}", c),
        );
        ServiceError::Failed {
            verb,
            unit: unit.to_owned(),
            detail: if first.is_empty() {
                code
            } else {
                format!("{} ({code})", first.join(" "))
            },
        }
    }
}

/// Runs `program args` with no input and waits for it until `deadline`; past
/// it the child is killed and [`ServiceError::Timeout`] names `verb` and the
/// action's whole `timeout`.
pub(super) fn run_tool(
    program: &Path,
    args: &[&str],
    verb: &'static str,
    deadline: Instant,
    timeout: Duration,
) -> Result<Finished, ServiceError> {
    let spawn_error = |source| ServiceError::Spawn {
        program: program.to_owned(),
        source,
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(spawn_error)?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => {
                // Our own child, by its handle: never a process found by name.
                let _ = child.kill();
                let _ = child.wait();
                return Err(match result {
                    Err(source) => spawn_error(source),
                    Ok(_) => ServiceError::Timeout { verb, timeout },
                });
            }
        }
    };
    Ok(Finished {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// Reads up to [`MAX_OUTPUT_BYTES`] of a pipe on its own thread (a full pipe
/// would otherwise block the child past its deadline).
fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let mut pipe = pipe.take(MAX_OUTPUT_BYTES);
            let _ = pipe.read_to_end(&mut bytes);
            // Keep reading past the cap so the child never blocks on a full pipe.
            let _ = std::io::copy(&mut pipe.into_inner(), &mut std::io::sink());
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// A stand-in for the tool in tests: logs its arguments, then runs `body`.
///
/// The executable is never opened for writing in this process. Tests run on
/// parallel threads of one process, and a `fork` on another thread inherits
/// every open descriptor until its `exec`; a write descriptor to the script
/// inherited that way makes our `exec` of it fail with `ETXTBSY`. So the text
/// goes to a plain data file and a child process (`install`) creates the
/// executable: its write descriptor lives only in that child.
///
/// Returns the script and the log of calls, one line per call.
#[cfg(test)]
pub(super) fn mock_tool(
    dir: &Path,
    name: &str,
    body: &str,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let log = dir.join(format!("{name}.log"));
    let text = dir.join(format!("{name}.txt"));
    std::fs::write(
        &text,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{body}\n",
            log.display()
        ),
    )
    .expect("write mock text");
    let script = dir.join(name);
    let status = Command::new("install")
        .args(["-m", "0700", "--"])
        .args([&text, &script])
        .status()
        .expect("run install");
    assert!(status.success(), "install mock: {status}");
    (script, log)
}
