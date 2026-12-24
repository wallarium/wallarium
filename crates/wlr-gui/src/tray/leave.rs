//! "Quit": the wallpapers go, the service stops, the window closes and the tray
//! ends last, so that nothing of Wallarium is left running (decision
//! `gui/tray-quit-leaves-nothing`).
//!
//! The tray that has quit leaves a mark in the runtime directory. The next window
//! takes it and brings the tray back, so opening Wallarium from the applications
//! menu undoes the whole of "Quit". The mark does not outlive the session: at the
//! next login the tray appears only if its autostart says so.

use std::{
    io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use wlr_control::discovery;

use crate::{
    instance,
    service::{Outcome, Service, ServiceError},
};

const MARK: &str = "tray.quit";

/// How long a stopped manager may go on answering (`launchctl bootout` does not
/// wait for its end).
const SILENCE: Duration = Duration::from_secs(3);

/// Stops the service on a background thread; `done` hears a success only once no
/// manager answers any more.
///
/// # Errors
///
/// The thread cannot be created.
pub fn stop(
    service: &Service,
    done: impl FnOnce(Result<Outcome, ServiceError>) + Send + 'static,
) -> Result<(), ServiceError> {
    let unit = service.unit().to_owned();
    service.spawn(crate::service::Action::Stop, move |result| {
        done(result.and_then(|outcome| {
            let socket = discovery::discover(None).ok();
            if socket.is_some_and(|socket| !silent(socket.path(), SILENCE)) {
                return Err(ServiceError::StillAnswers { unit });
            }
            Ok(outcome)
        }));
    })
}

/// Whether no manager answers at `socket`; one that is on its way out has `limit`
/// to close the connection.
#[cfg(unix)]
fn silent(socket: &Path, limit: Duration) -> bool {
    use std::{io::Read, os::unix::net::UnixStream};

    let Ok(mut manager) = UnixStream::connect(socket) else {
        return true;
    };
    if manager.set_read_timeout(Some(limit)).is_ok() {
        // It says nothing before we do: this ends with the connection or the limit.
        let _ = manager.read(&mut [0]);
    }
    UnixStream::connect(socket).is_err()
}

#[cfg(not(unix))]
fn silent(_socket: &Path, _limit: Duration) -> bool {
    true
}

/// The last steps of a tray that quits: the window closes, and the next one is
/// told to bring the tray back.
pub fn finish(dir: Option<&Path>) {
    let Some(dir) = dir else { return };
    if let Err(error) = instance::close(dir) {
        eprintln!("wallarium-tray: closing the window: {error}");
    }
    if let Err(error) = std::fs::write(dir.join(MARK), "") {
        eprintln!("wallarium-tray: the next window will not bring the icon back: {error}");
    }
}

/// A tray has started: no window needs to bring one back.
pub fn returned(dir: Option<&Path>) {
    if let Some(dir) = dir {
        take(dir);
    }
}

/// Whether there was a mark; it is gone now, so only one caller hears of it.
fn take(dir: &Path) -> bool {
    match std::fs::remove_file(dir.join(MARK)) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            eprintln!("wallarium: {}: {error}", dir.join(MARK).display());
            false
        }
    }
}

/// Starts the tray again if the user has quit it, from a window that opens.
pub fn bring_back(dir: &Path) {
    if !take(dir) {
        return;
    }
    let Some(program) = tray_program() else {
        eprintln!("wallarium-picker: cannot locate wallarium-tray");
        return;
    };
    let mut command = Command::new(&program);
    // It stays when the window's terminal or launcher ends its own processes.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    match command.stdin(std::process::Stdio::null()).spawn() {
        // Reaped if it ends before the window does.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(error) => eprintln!("wallarium-picker: starting {}: {error}", program.display()),
    }
}

/// The tray of the same installation as this window.
fn tray_program() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.with_file_name(format!("wallarium-tray{}", std::env::consts::EXE_SUFFIX)))
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::{
        instance::{Instance, Launch, Message},
        test_support::TempDir,
    };

    #[test]
    fn quitting_closes_the_window_and_the_next_one_brings_the_tray_back_once() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let Ok(Instance::Primary(window)) = instance::acquire(&dir, &Launch::default()) else {
            panic!("the first window");
        };
        let (tx, told) = mpsc::channel();
        window
            .serve(move |message| tx.send(message).expect("the test"))
            .expect("serves");
        // A window that hears the message and stays is waited for and not lied about.
        let error = instance::close(&dir).expect_err("the window of this test stays");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert_eq!(told.try_recv(), Ok(Message::Quit));

        finish(Some(&dir));
        assert!(take(&dir), "the next window brings the tray back");
        assert!(!take(&dir), "one tray is enough");
        finish(Some(&dir));
        returned(Some(&dir));
        assert!(!take(&dir), "the tray has started by itself");
    }

    #[test]
    fn without_a_window_there_is_nothing_to_close() {
        let root = TempDir::new();
        assert!(instance::close(root.path()).is_ok(), "never opened");
        let dir = root.path().join("rt");
        drop(instance::acquire(&dir, &Launch::default()).expect("a window"));
        assert!(instance::close(&dir).is_ok(), "closed");
    }

    #[test]
    fn a_manager_that_goes_on_answering_is_noticed() {
        let root = TempDir::new();
        let socket = root.path().join("s");
        assert!(silent(&socket, Duration::from_millis(50)), "none");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
        assert!(!silent(&socket, Duration::from_millis(50)));
        drop(listener);
        assert!(silent(&socket, Duration::from_millis(50)), "gone");
    }
}
