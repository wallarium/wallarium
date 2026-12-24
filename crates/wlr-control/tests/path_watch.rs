//! Waiting for a change at a path.
#![cfg(target_os = "linux")]

mod common;

use std::{
    fs,
    io::Write,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use common::TempDir;
use wlr_control::path_watch::{PathWatch, Waited, Waker};

/// Far beyond every wait here.
const GUARD: Duration = Duration::from_secs(60);
/// Below the period on which an unwatched path is looked at (5 s).
const AT_ONCE: Duration = Duration::from_secs(3);
/// Long enough to see that nothing is reported.
const QUIET: Duration = Duration::from_millis(200);

/// Makes `change` while a thread waits, and checks that it is reported at once
/// and only once.
#[track_caller]
fn noticed(path: &Path, change: impl FnOnce()) {
    let mut watch = PathWatch::of_contents(path);
    let waiting = thread::spawn(move || {
        let waker = Waker::new().unwrap();
        let waited = watch.wait(Some(GUARD), &waker);
        let at = Instant::now();
        while watch.wait(Some(QUIET), &waker) == Waited::Changed {}
        assert_eq!(
            watch.wait(Some(QUIET), &waker),
            Waited::Elapsed,
            "quiet again"
        );
        (waited, at)
    });
    thread::sleep(QUIET);
    assert!(!waiting.is_finished());
    change();
    let changed = Instant::now();
    let (waited, at) = waiting.join().unwrap();
    assert_eq!(waited, Waited::Changed);
    assert!(at.saturating_duration_since(changed) < AT_ONCE);
}

#[test]
fn every_way_to_save_is_noticed() {
    let root = TempDir::new();
    let path = root.path().join("config.toml");
    // It appears, with its directory.
    let nested = root.path().join("a/b/config.toml");
    noticed(&nested, || {
        fs::create_dir_all(nested.parent().unwrap()).unwrap();
        fs::write(&nested, "x").unwrap();
    });
    noticed(&path, || fs::write(&path, "one").unwrap());
    noticed(&path, || fs::write(&path, "two").unwrap());
    noticed(&path, || {
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"three").unwrap();
    });
    noticed(&path, || {
        let fresh = root.path().join("fresh");
        fs::write(&fresh, "four").unwrap();
        fs::rename(&fresh, &path).unwrap();
    });
    noticed(&path, || {
        fs::rename(&path, root.path().join("config.toml~")).unwrap();
        fs::write(&path, "five").unwrap();
    });
    noticed(&path, || {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
    });
    noticed(&path, || fs::remove_file(&path).unwrap());
}

#[test]
fn a_change_behind_links_is_noticed() {
    let root = TempDir::new();
    let dotfiles = root.path().join("dotfiles");
    fs::create_dir(&dotfiles).unwrap();
    for name in ["one.toml", "two.toml"] {
        fs::write(dotfiles.join(name), name).unwrap();
    }
    symlink(&dotfiles, root.path().join("config")).unwrap();
    symlink("one.toml", dotfiles.join("config.toml")).unwrap();
    let path = root.path().join("config/config.toml");
    noticed(&path, || {
        fs::write(dotfiles.join("one.toml"), "new").unwrap()
    });
    noticed(&path, || {
        fs::remove_file(dotfiles.join("config.toml")).unwrap();
        symlink("two.toml", dotfiles.join("config.toml")).unwrap();
    });
    noticed(&path, || {
        fs::remove_file(root.path().join("config")).unwrap();
        fs::create_dir(root.path().join("config")).unwrap();
    });
}

#[test]
fn what_does_not_concern_the_file_does_not_end_the_wait() {
    let root = TempDir::new();
    let path = root.path().join("config.toml");
    fs::write(&path, "text").unwrap();
    let mut watch = PathWatch::of_contents(&path);
    let waker = Waker::new().unwrap();
    fs::write(root.path().join("other"), "x").unwrap();
    fs::read(&path).unwrap();
    assert_eq!(watch.wait(Some(QUIET), &waker), Waited::Elapsed);
    // Nothing tells this save from the last one but its event, as with two
    // saves within one tick of a coarse clock.
    drop(fs::OpenOptions::new().append(true).open(&path).unwrap());
    assert_eq!(watch.wait(Some(GUARD), &waker), Waited::Changed);
    assert_eq!(watch.wait(Some(QUIET), &waker), Waited::Elapsed);
    waker.wake();
    assert_eq!(watch.wait(Some(GUARD), &waker), Waited::Woken);
    // A change made before the wait is not missed.
    fs::write(&path, "new").unwrap();
    assert_eq!(watch.wait(Some(GUARD), &waker), Waited::Changed);
}
