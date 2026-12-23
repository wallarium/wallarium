//! Waiting for a manager's socket to appear.
#![cfg(unix)]

mod common;

use std::{
    fs,
    os::unix::net::UnixListener,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use common::TempDir;
use wlr_control::socket_watch::{SocketWatch, Waited, Waker};

/// Far beyond every wait here, below the test runner's own limit.
const GUARD: Duration = Duration::from_secs(60);
/// Time for the waiting thread to fall asleep; a wait that has not begun yet
/// must end the same way, so a slow machine only makes a test weaker.
const ASLEEP: Duration = Duration::from_millis(200);

/// Waits for `socket` in a thread; the wait's end and how long after `change` it came.
fn after(socket: PathBuf, change: impl FnOnce()) -> (Waited, Duration) {
    let watch = SocketWatch::new(&socket);
    let waiting = thread::spawn(move || {
        let waited = watch.wait(Some(GUARD), &Waker::new().unwrap());
        (waited, Instant::now())
    });
    thread::sleep(ASLEEP);
    assert!(!waiting.is_finished(), "nothing has appeared yet");
    let changed = Instant::now();
    change();
    let (waited, ended) = waiting.join().unwrap();
    (waited, ended.saturating_duration_since(changed))
}

/// Below the period on which an unwatched path is looked at (5 s).
#[cfg(target_os = "linux")]
const AT_ONCE: Duration = Duration::from_secs(3);
#[cfg(not(target_os = "linux"))]
const AT_ONCE: Duration = Duration::from_secs(30);

#[test]
fn a_socket_is_noticed_through_directories_created_on_the_way() {
    let root = TempDir::new();
    let directory = root.path().join("runtime/wallarium");
    let socket = directory.join("manager.sock");
    let (waited, late) = after(socket.clone(), || {
        fs::create_dir_all(&directory).unwrap();
        thread::sleep(Duration::from_millis(50));
        // Not what is waited for.
        fs::write(directory.join("other"), b"").unwrap();
        fs::remove_dir_all(&directory).unwrap();
        fs::create_dir(&directory).unwrap();
        thread::sleep(Duration::from_millis(50));
        std::mem::forget(UnixListener::bind(&socket).unwrap());
    });
    assert_eq!(waited, Waited::Appeared);
    assert!(late < AT_ONCE, "{late:?}");
}

/// What a crashed manager left does not end the wait, its replacement does,
/// also one that came before the wait began.
#[test]
fn only_another_entry_ends_the_wait() {
    let root = TempDir::new();
    let socket = root.path().join("manager.sock");
    drop(UnixListener::bind(&socket).unwrap());
    let replace = || {
        let fresh = root.path().join("fresh");
        std::mem::forget(UnixListener::bind(&fresh).unwrap());
        fs::rename(&fresh, &socket).unwrap();
    };
    let watch = SocketWatch::new(&socket);
    let waker = Waker::new().unwrap();
    assert_eq!(
        watch.wait(Some(Duration::from_millis(50)), &waker),
        Waited::Elapsed
    );
    let (waited, late) = after(socket.clone(), replace);
    assert_eq!(waited, Waited::Appeared);
    assert!(late < AT_ONCE, "{late:?}");

    let watch = SocketWatch::new(&socket);
    replace();
    assert_eq!(watch.wait(Some(GUARD), &waker), Waited::Appeared);

    // A link to nowhere is no socket yet.
    let watch = SocketWatch::new(&socket);
    fs::remove_file(&socket).unwrap();
    std::os::unix::fs::symlink("nowhere", &socket).unwrap();
    assert_eq!(
        watch.wait(Some(Duration::from_millis(50)), &waker),
        Waited::Elapsed
    );
}

/// A link the user keeps, whose target comes later, through directories that do
/// not exist yet and a link among them.
#[test]
fn a_new_target_of_a_standing_link_ends_the_wait() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new();
    let link = root.path().join("my.sock");
    let real = root.path().join("real");
    symlink("run/wallarium/manager.sock", &link).unwrap();
    symlink(&real, root.path().join("run")).unwrap();
    let socket = real.join("wallarium/manager.sock");
    let bind = || {
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        std::mem::forget(UnixListener::bind(&socket).unwrap());
    };
    for _ in 0..2 {
        let (waited, late) = after(link.clone(), bind);
        assert_eq!(waited, Waited::Appeared);
        assert!(late < AT_ONCE, "{late:?}");
        fs::remove_file(&socket).unwrap();
    }
    // Links in a circle lead nowhere, and the wait does not spin over them.
    let circle = root.path().join("circle");
    symlink("circle", &circle).unwrap();
    let watch = SocketWatch::new(&circle);
    let waited = watch.wait(Some(Duration::from_millis(50)), &Waker::new().unwrap());
    assert_eq!(waited, Waited::Elapsed);
}

/// A directory far above is renamed and another one takes its place.
#[test]
fn a_replaced_directory_above_is_followed() {
    let root = TempDir::new();
    let home = root.path().join("home");
    let socket = home.join("run/wallarium/manager.sock");
    let directory = socket.parent().unwrap();
    fs::create_dir_all(directory).unwrap();
    let (waited, late) = after(socket.clone(), || {
        fs::rename(&home, root.path().join("old")).unwrap();
        thread::sleep(Duration::from_millis(50));
        fs::create_dir_all(directory).unwrap();
        thread::sleep(Duration::from_millis(50));
        std::mem::forget(UnixListener::bind(&socket).unwrap());
    });
    assert_eq!(waited, Waited::Appeared);
    assert!(late < AT_ONCE, "{late:?}");
}

/// A directory that cannot be read cannot be watched either: the path is
/// looked at now and then.
#[test]
fn a_socket_is_found_where_nothing_can_be_watched() {
    use std::os::unix::fs::PermissionsExt;

    let root = TempDir::new();
    let directory = root.path().join("closed");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o300)).unwrap();
    let socket = directory.join("manager.sock");
    let (waited, _) = after(socket.clone(), || {
        std::mem::forget(UnixListener::bind(&socket).unwrap());
    });
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(waited, Waited::Appeared);
}

#[test]
fn a_wake_up_ends_the_wait_and_is_kept_for_the_next_one() {
    let root = TempDir::new();
    let socket = root.path().join("manager.sock");
    let waker = Arc::new(Waker::new().unwrap());
    let waiting = {
        let (watch, waker) = (SocketWatch::new(&socket), Arc::clone(&waker));
        thread::spawn(move || watch.wait(Some(GUARD), &waker))
    };
    thread::sleep(ASLEEP);
    waker.wake();
    assert_eq!(waiting.join().unwrap(), Waited::Woken);

    for _ in 0..100_000 {
        waker.wake();
    }
    let short = Duration::from_millis(20);
    assert_eq!(
        SocketWatch::new(&socket).wait(Some(GUARD), &waker),
        Waited::Woken
    );
    assert_eq!(
        waker.wait(short),
        Waited::Elapsed,
        "one wait takes them all"
    );
    waker.wake();
    assert_eq!(waker.wait(GUARD), Waited::Woken);
}
