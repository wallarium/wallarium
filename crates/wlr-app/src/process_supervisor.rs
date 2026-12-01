//! ProcessSupervisor seam: exact-process handles for the manager and its
//! service attestation.
//!
//! The manager's own workers: an exit handle that polls readable once the
//! unreaped child exits ([`exit_handle`]: a pidfd on Linux, a `kqueue`
//! `NOTE_EXIT` on macOS) and a signal to exactly that child
//! ([`signal_child`]). Any other process (a socket peer, the service manager)
//! is pinned only on Linux (`pidfd_open`); those paths belong to the
//! user-systemd service and the legacy protocol and are refused elsewhere.
//! The manager runs on Linux and macOS (decision `platform/macos-manager`);
//! [`require_manager`] stops it on every other OS.
use std::{
    fs::File,
    os::fd::{AsFd, OwnedFd},
    path::{Path, PathBuf},
    process::Child,
};

use rustix::process::{Pid, Signal};

/// Refuses the manager and its client commands where this seam has no
/// implementation; the one check at the manager entry.
///
/// # Errors
/// Outside Linux and macOS: the manager is unsupported on this OS.
pub(crate) fn require_manager() -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!(
            "manager is not supported on {}: it has no exit handle for its workers \
             (Linux and macOS only); use the one-shot `background` command",
            std::env::consts::OS
        )
    }
}

/// A handle of the caller's own, unreaped `child` that polls readable once
/// the child exits and stays readable after it is reaped
/// (`wlr_process::exit_watch::exit_fd`).
///
/// # Errors
/// The OS refused the handle; elsewhere than Linux and macOS: unsupported.
pub(crate) fn exit_handle(child: &Child) -> std::io::Result<OwnedFd> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        wlr_process::exit_watch::exit_fd(Pid::from_child(child))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = child;
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// Sends `signal` to exactly `child`, whose [`exit_handle`] is `handle`. The
/// caller has just checked that `child` is not reaped (`try_wait` is `None`),
/// and nobody else reaps it: an unreaped child keeps its PID, so on macOS,
/// without pidfds, `kill(pid)` cannot reach another process.
pub(crate) fn signal_child(
    child: &Child,
    handle: impl AsFd,
    signal: Signal,
) -> rustix::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = child;
        rustix::process::pidfd_send_signal(handle, signal)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = handle.as_fd();
        rustix::process::kill_process(Pid::from_child(child), signal)
    }
}

/// A handle that pins `pid`, any process, and becomes readable when it exits:
/// Linux only (the user-systemd service and legacy-protocol paths).
///
/// # Errors
/// The kernel refused to open a pidfd for `pid`.
#[cfg(target_os = "linux")]
pub(crate) fn pidfd_open(pid: Pid) -> rustix::io::Result<OwnedFd> {
    rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
}

/// A manager worker retires when its manager dies: once `parent` exits, this
/// process raises SIGTERM to itself, which its termination handler turns into
/// an ordinary stop. A safety net behind the control socket's end of stream
/// (decision `platform/macos-manager`). Call after the termination handler
/// is installed.
///
/// # Errors
/// The watch cannot be set up, or `parent` is no longer this process's
/// parent (it exited before the watch: the worker must not start).
pub(crate) fn stop_with_parent(parent: Pid) -> anyhow::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let watch = wlr_process::exit_watch::ExitWatch::of_pid(parent)?;
        // Still our parent after the watch was set up: the PID named it, not
        // a reused number (a parent's exit reparents this process first).
        anyhow::ensure!(
            rustix::process::getppid() == Some(parent),
            "manager exited before its worker started watching it"
        );
        on_exit(watch, || {
            // Best effort: a failed self-signal leaves the worker to the
            // control socket's end of stream.
            let _ = rustix::process::kill_process(rustix::process::getpid(), Signal::TERM);
        })?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = parent;
        anyhow::bail!("no parent watch on this OS")
    }
}

/// Runs `action` on a background thread once `watch` reports the exit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn on_exit(
    mut watch: wlr_process::exit_watch::ExitWatch,
    action: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("worker-parent-watch".into())
        .spawn(move || {
            loop {
                match watch.wait(std::time::Duration::from_secs(3600)) {
                    Ok(true) => return action(),
                    Ok(false) => {}
                    Err(error) => {
                        eprintln!("worker: manager exit watch failed: {error}");
                        return;
                    }
                }
            }
        })?;
    Ok(())
}

/// This process's own executable, held open so that a later spawn runs
/// exactly this file: `/proc/self/exe` on Linux, the path the OS reports for
/// this process on macOS (checked again by [`pinned_exec_path`]).
pub(crate) fn open_own_executable() -> std::io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        File::open("/proc/self/exe")
    }
    #[cfg(target_os = "macos")]
    {
        File::open(std::env::current_exe()?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// A path that spawns exactly the held `file` (not whatever its name points to
/// now). Valid only while `file` stays open. Linux: the process-fd path.
/// macOS has no exec by descriptor: the file's current path (`F_GETPATH`)
/// under the same ownership rule as a worker executable
/// ([`worker_exec_path`]), and only while that path still names `file`.
/// **[not verified on a Mac]**
///
/// # Errors
/// macOS: the path fails the ownership rule or names another file now;
/// other systems: unsupported.
pub(crate) fn pinned_exec_path(file: &File) -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        Ok(PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            file.as_raw_fd()
        )))
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(
            rustix::fs::getpath(file)?.into_bytes(),
        ));
        worker_exec_path(&path, file)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = file;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no pinned spawn path for an executable on this OS",
        ))
    }
}

/// The spawn path of a trusted worker executable, held as `file` after
/// opening `path`: the pinned process-fd path on Linux; on macOS `path`
/// itself once replacing it is reserved to root and the current user
/// (decision `platform/macos-worker-path-trust`). Valid only while `file`
/// stays open.
///
/// # Errors
/// macOS: `path` fails the ownership rule or no longer names the held file;
/// elsewhere without a pinned path: unsupported.
pub(crate) fn worker_exec_path(path: &Path, file: &File) -> std::io::Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let host = std::env::current_exe()?;
        owned_exec_path(path, file, wlr_host_env::bundle_root(&host))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        pinned_exec_path(file)
    }
}

/// The spawn path of a system without exec-by-descriptor: `path` itself once
/// replacing it needs root or the current user, and it still names `file`.
/// Inside the running app bundle the bundle rule applies (`/Applications` is
/// writable by the admin group), elsewhere the owned-install rule.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "the macOS spawn path; tested on every Unix")
)]
fn owned_exec_path(path: &Path, file: &File, bundle: Option<&Path>) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let user = rustix::process::geteuid().as_raw();
    let trusted = match bundle.filter(|bundle| path.starts_with(bundle)) {
        Some(bundle) => {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| std::io::Error::other("worker name is not UTF-8"))?;
            let found = wlr_host_env::TrustedExecutable::verify_bundled(bundle, name, user)
                .map_err(std::io::Error::other)?;
            if found.path() != path {
                return Err(std::io::Error::other(format!(
                    "bundled worker {} is shadowed by {}",
                    path.display(),
                    found.path().display()
                )));
            }
            found
        }
        None => wlr_host_env::TrustedExecutable::verify_owned(path, user)
            .map_err(std::io::Error::other)?,
    };
    let named = std::fs::metadata(trusted.target())?;
    let held = file.metadata()?;
    if (named.dev(), named.ino()) != (held.dev(), held.ino()) {
        return Err(std::io::Error::other(format!(
            "worker {} was replaced while it was being verified",
            path.display()
        )));
    }
    Ok(trusted.target().to_path_buf())
}

/// Whether `magic` (the first four bytes) starts a native executable of this
/// OS: ELF on Linux; thin 64-bit or universal Mach-O on macOS
/// (decision `platform/macos-worker-macho-magic`).
pub(crate) fn native_executable_magic(magic: [u8; 4]) -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        elf_magic(magic)
    }
    #[cfg(target_os = "macos")]
    {
        macho_magic(magic)
    }
}

#[cfg_attr(
    target_os = "macos",
    allow(dead_code, reason = "the non-macOS magic; tested everywhere")
)]
fn elf_magic(magic: [u8; 4]) -> bool {
    magic == *b"\x7fELF"
}

/// `MH_MAGIC_64` (0xfeedfacf, `<mach-o/loader.h>`) in the little-endian byte
/// order of both Apple architectures, or `FAT_MAGIC` (0xcafebabe,
/// `<mach-o/fat.h>`), which is always big-endian. 32-bit `MH_MAGIC` is refused
/// (macOS 10.15+ cannot run it), so is `FAT_MAGIC_64` (no Apple toolchain
/// emits it for executables).
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "the macOS magic; tested everywhere")
)]
fn macho_magic(magic: [u8; 4]) -> bool {
    u32::from_le_bytes(magic) == 0xfeed_facf || u32::from_be_bytes(magic) == 0xcafe_babe
}

#[cfg(test)]
#[path = "process_supervisor_tests.rs"]
mod tests;
