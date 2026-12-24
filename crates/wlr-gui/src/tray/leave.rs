//! "Quit": the wallpapers go, the service stops, the window closes and the tray
//! ends last, so that nothing of Wallarium is left running (decision
//! `gui/tray-quit-leaves-nothing`).
//!
//! The tray that has quit leaves a mark in the runtime directory. The next window
//! takes it and brings the tray back, so opening Wallarium from the applications
//! menu undoes the whole of "Quit". The mark goes with the runtime directory, as a
//! rule at logout: at the next login the tray appears only if its autostart says so.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use wlr_control::discovery;

use super::Text;
use crate::{
    instance::{self, Closed},
    service::{Service, ServiceError},
    tr,
};

const MARK: &str = "tray.quit";

/// How long a stopped manager may go on answering (`launchctl bootout` does not
/// wait for its end).
const SILENCE: Duration = Duration::from_secs(3);

/// Where the tray is on its way out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Way {
    /// Nobody asked it to leave.
    #[default]
    Stays,
    /// The service stops, then the window closes.
    Leaving,
    /// Something did not end, so the tray is still here to say so.
    Failed,
}

impl Way {
    /// What the menu and the tooltip say about it.
    pub fn note(self) -> Option<Text> {
        match self {
            Self::Stays => None,
            Self::Leaving => Some(Text::Leaving),
            Self::Failed => Some(Text::NotLeft),
        }
    }

    /// The person goes on with Wallarium: the failure is no news any more.
    pub fn goes_on(&mut self) {
        if *self == Self::Failed {
            *self = Self::Stays;
        }
    }
}

/// How leaving ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// Only the tray is left, and it is to end.
    Gone,
    /// The person has opened Wallarium meanwhile: that is their last word, the
    /// service runs again and the tray stays.
    Back,
}

/// Leaves on a background thread: stops `service`, closes the window of `dir`.
/// `done` hears how it ended, or what is still running and why.
///
/// # Errors
///
/// The thread cannot be created.
pub fn leave(
    service: Option<Service>,
    dir: Option<PathBuf>,
    done: impl FnOnce(Result<Left, String>) + Send + 'static,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("leave".into())
        .spawn(move || {
            let stop = || service.as_ref().map_or(Ok(()), stop);
            let start = || service.as_ref().map_or(Ok(()), Service::start);
            done(leave_with(dir.as_deref(), stop, start));
        })
        .map(drop)
}

/// The service has stopped only once no manager answers any more.
fn stop(service: &Service) -> Result<(), ServiceError> {
    service.stop()?;
    let socket = discovery::discover(None).ok();
    if socket.is_some_and(|socket| !silent(socket.path(), SILENCE)) {
        return Err(ServiceError::StillAnswers {
            unit: service.unit().to_owned(),
        });
    }
    Ok(())
}

fn leave_with(
    dir: Option<&Path>,
    stop: impl FnOnce() -> Result<(), ServiceError>,
    start: impl FnOnce() -> Result<(), ServiceError>,
) -> Result<Left, String> {
    let still_open = |error: io::Error| tr!("the window did not close: {}", error);
    let window = dir.map_or(Ok(None), instance::window).map_err(still_open)?;
    if let Err(error) = stop() {
        // A window that opens meanwhile starts the service, which cancels the stop:
        // no failure, but the person's last word.
        let opened = dir.and_then(|dir| instance::window(dir).ok().flatten());
        if opened.is_none() || opened == window {
            return Err(error.to_string());
        }
        start().map_err(|error| error.to_string())?;
        return Ok(Left::Back);
    }
    let Some(dir) = dir else {
        return Ok(Left::Gone);
    };
    // Before the window closes: one that opens right after it has to find the mark.
    if let Err(error) = std::fs::write(dir.join(MARK), "") {
        eprintln!("wallarium-tray: the next window will not bring the icon back: {error}");
    }
    match instance::close(dir, window) {
        Ok(Closed::Gone) => Ok(Left::Gone),
        Ok(Closed::Another) => {
            start().map_err(|error| error.to_string())?;
            // Without the mark the new window has started a tray of its own.
            Ok(if take(dir) { Left::Back } else { Left::Gone })
        }
        Err(error) => {
            take(dir);
            Err(still_open(error))
        }
    }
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

/// The right to be the tray of this user; it is given back when the process ends.
#[derive(Debug)]
pub struct Only {
    #[cfg(unix)]
    _lock: std::fs::File,
}

/// Becomes the only tray of `dir`: “Quit” promises that nothing stays, and a second
/// icon would. A tray that is just leaving is waited for up to `limit`. `None`:
/// another one stays. The mark of the last “Quit” is taken: no window needs to
/// bring a tray back now.
///
/// # Errors
///
/// The directory cannot be used.
#[cfg(unix)]
pub fn only(dir: &Path, limit: Duration) -> io::Result<Option<Only>> {
    use rustix::fs::{FlockOperation, flock};
    use std::os::unix::fs::OpenOptionsExt;

    instance::ensure_private_dir(dir)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("tray.lock"))?;
    // At once: a window that opens while this tray waits must not start one more.
    take(dir);
    let lock = match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => lock,
        Err(rustix::io::Errno::WOULDBLOCK) => {
            let (tx, free) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .name("tray-lock".into())
                .spawn(move || {
                    if flock(&lock, FlockOperation::LockExclusive).is_ok() {
                        // Nobody waits any more: the lock goes with the file.
                        let _ = tx.send(lock);
                    }
                })?;
            match free.recv_timeout(limit) {
                Ok(lock) => lock,
                Err(_) => return Ok(None),
            }
        }
        Err(errno) => return Err(errno.into()),
    };
    Ok(Some(Only { _lock: lock }))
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
    // Nor does it write to that terminal: once it is closed, writing fails.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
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
    use std::{cell::Cell, sync::mpsc};

    use super::*;
    use crate::{
        instance::{Instance, Launch, Message},
        test_support::TempDir,
    };

    fn window(dir: &Path) -> mpsc::Receiver<Message> {
        let Ok(Instance::Primary(window)) = instance::acquire(dir, &Launch::default()) else {
            panic!("the first window");
        };
        let (tx, told) = mpsc::channel();
        window
            .serve(move |message| {
                let _ = tx.send(message);
            })
            .expect("serves");
        told
    }

    fn failure() -> ServiceError {
        ServiceError::StillAnswers {
            unit: "test.service".into(),
        }
    }

    #[test]
    fn the_next_window_brings_the_tray_back_once() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        instance::ensure_private_dir(&dir).expect("the directory");
        let left = leave_with(Some(&dir), || Ok(()), || panic!("nobody came back"));
        assert_eq!(left, Ok(Left::Gone));
        assert!(take(&dir), "the next window brings the tray back");
        assert!(!take(&dir), "one tray is enough");
    }

    /// The window of this test is this process, so it cannot go: as one that hangs.
    #[test]
    fn a_window_that_stays_is_said() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let told = window(&dir);
        let left = leave_with(Some(&dir), || Ok(()), || panic!("nobody came back"));
        assert!(left.is_err_and(|why| why.contains("still open")));
        assert_eq!(told.try_recv(), Ok(Message::Quit));
        assert!(!take(&dir), "the tray is still here");
    }

    /// A window of an earlier version does not know the word: it closes the
    /// connection and not itself.
    #[test]
    fn a_window_that_does_not_understand_is_not_taken_for_closed() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        instance::ensure_private_dir(&dir).expect("the directory");
        let socket = dir.join(instance::SOCKET_FILE);
        let listener = std::os::unix::net::UnixListener::bind(socket).expect("a socket");
        std::thread::spawn(move || listener.incoming().for_each(drop));
        // It drops some connections before the word is written, and some after.
        for _ in 0..200 {
            let process = rustix::process::getpid().as_raw_nonzero().get();
            let error = instance::close(&dir, Some(process)).expect_err("it is open");
            assert_eq!(error.to_string(), "the window is still open");
        }
    }

    #[test]
    fn a_window_opened_while_leaving_is_the_last_word() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let started = Cell::new(0);
        let start = || {
            started.set(started.get() + 1);
            Ok(())
        };
        let mut told = None;
        let opens = || {
            told = Some(window(&dir));
            Ok(())
        };
        assert_eq!(leave_with(Some(&dir), opens, start), Ok(Left::Back));
        assert_eq!(started.get(), 1, "its service runs again");
        assert!(!take(&dir), "this tray is the one");
        let told = told.expect("the window");
        assert!(told.try_recv().is_err(), "nobody closed it");
    }

    /// The start by the new window cancels the stop, which systemd calls a failure.
    #[test]
    fn a_stop_canceled_by_a_new_window_is_no_failure() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let started = Cell::new(0);
        let start = || {
            started.set(started.get() + 1);
            Ok(())
        };
        let mut told = None;
        let canceled = || {
            told = Some(window(&dir));
            Err(failure())
        };
        assert_eq!(leave_with(Some(&dir), canceled, start), Ok(Left::Back));
        assert_eq!(started.get(), 1, "its service runs");
        let told = told.expect("the window");
        assert!(told.try_recv().is_err(), "nobody closed it");
    }

    #[test]
    fn a_service_that_stays_keeps_the_window() {
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let told = window(&dir);
        let left = leave_with(Some(&dir), || Err(failure()), || Ok(()));
        assert_eq!(left, Err(failure().to_string()));
        assert!(told.try_recv().is_err(), "nobody closed it");
        assert!(!take(&dir));
    }

    #[test]
    fn there_is_one_tray_and_the_next_waits_for_its_end() {
        const SOON: Duration = Duration::from_millis(50);
        let root = TempDir::new();
        let dir = root.path().join("rt");
        let first = only(&dir, SOON).expect("the lock").expect("the first");
        std::fs::write(dir.join(MARK), "").expect("a mark");
        assert!(
            only(&dir, SOON).expect("the lock").is_none(),
            "a second one"
        );
        assert!(!take(&dir), "a tray that waits has taken the mark");
        let (_open, never) = mpsc::channel::<()>();
        let ending = std::thread::spawn(move || {
            let _ = never.recv_timeout(SOON);
            drop(first);
        });
        let next = only(&dir, Duration::from_secs(20)).expect("the lock");
        assert!(next.is_some(), "the first has ended");
        ending.join().expect("the first tray");
    }

    #[test]
    fn a_manager_that_goes_on_answering_is_noticed() {
        const SOON: Duration = Duration::from_millis(50);
        let root = TempDir::new();
        let socket = root.path().join("s");
        assert!(silent(&socket, SOON), "none");
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("a socket");
        assert!(!silent(&socket, SOON));
        drop(listener);
        assert!(silent(&socket, SOON), "gone");
    }

    #[test]
    fn a_failure_is_forgotten_when_the_person_goes_on() {
        let mut way = Way::Failed;
        way.goes_on();
        assert_eq!(way, Way::Stays);
        let mut way = Way::Leaving;
        way.goes_on();
        assert_eq!(way, Way::Leaving, "it is still on its way");
    }
}
