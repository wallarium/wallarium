use std::{
    fs::{self, File},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use super::{elf_magic, macho_magic, owned_exec_path};

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("wlr-app-exec-path-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir(&root).expect("scratch directory");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("scratch mode");
        Self(root)
    }

    fn executable(&self, relative: &str) -> PathBuf {
        let path = self.0.join(relative);
        let parent = path.parent().expect("parent");
        fs::create_dir_all(parent).expect("parent directories");
        fs::write(&path, b"\xcf\xfa\xed\xfe").expect("executable");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("executable mode");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn macho_magic_takes_thin_64_bit_and_universal_only() {
    assert!(
        macho_magic([0xcf, 0xfa, 0xed, 0xfe]),
        "MH_MAGIC_64 on arm64/x86_64"
    );
    assert!(macho_magic([0xca, 0xfe, 0xba, 0xbe]), "FAT_MAGIC");
    assert!(!macho_magic([0xce, 0xfa, 0xed, 0xfe]), "32-bit MH_MAGIC");
    assert!(
        !macho_magic([0xfe, 0xed, 0xfa, 0xcf]),
        "big-endian MH_MAGIC_64"
    );
    assert!(!macho_magic([0xca, 0xfe, 0xba, 0xbf]), "FAT_MAGIC_64");
    assert!(!macho_magic(*b"\x7fELF"));
    assert!(!macho_magic(*b"#!/b"), "a script names its own interpreter");
    assert!(elf_magic(*b"\x7fELF"));
    assert!(!elf_magic([0xcf, 0xfa, 0xed, 0xfe]));
}

#[test]
fn owned_worker_path_is_spawned_as_verified() {
    let scratch = Scratch::new("owned");
    let worker = scratch.executable("bin/worker");
    let held = File::open(&worker).expect("held worker");
    assert_eq!(
        owned_exec_path(&worker, &held, None).expect("trusted"),
        worker
    );
}

#[test]
fn worker_replaced_after_opening_is_refused() {
    let scratch = Scratch::new("replaced");
    let worker = scratch.executable("bin/worker");
    let held = File::open(&worker).expect("held worker");
    let other = scratch.executable("bin/other");
    fs::rename(&other, &worker).expect("replace worker");
    let error = owned_exec_path(&worker, &held, None).expect_err("a different inode");
    assert!(error.to_string().contains("replaced"), "{error}");
}

#[test]
fn worker_under_a_group_writable_directory_is_refused() {
    let scratch = Scratch::new("writable");
    let worker = scratch.executable("bin/worker");
    let bin = worker.parent().expect("bin");
    fs::set_permissions(bin, fs::Permissions::from_mode(0o770)).expect("group-writable");
    let held = File::open(&worker).expect("held worker");
    assert!(owned_exec_path(&worker, &held, None).is_err());
}

#[test]
fn bundled_worker_follows_the_bundle_rule_and_its_search_order() {
    let scratch = Scratch::new("bundle");
    let bundle: &Path = &scratch.0.join("Wallarium.app");
    let main = scratch.executable("Wallarium.app/Contents/MacOS/wlr-shader-worker");
    let shadowed = scratch.executable("Wallarium.app/Contents/Helpers/wlr-shader-worker");
    let held = File::open(&main).expect("held worker");
    assert_eq!(
        owned_exec_path(&main, &held, Some(bundle)).expect("bundled"),
        main
    );
    let held = File::open(&shadowed).expect("held worker");
    let error = owned_exec_path(&shadowed, &held, Some(bundle)).expect_err("shadowed");
    assert!(error.to_string().contains("shadowed"), "{error}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sleeper() -> std::process::Child {
    std::process::Command::new("/bin/sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("spawn sleep")
}

/// The manager's worker handle: the signal reaches exactly the unreaped
/// child, and its exit handle polls readable afterwards.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn signal_child_stops_the_child_and_its_exit_handle_turns_readable() {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut child = sleeper();
    let handle = super::exit_handle(&child).expect("exit handle");
    assert!(child.try_wait().expect("try_wait").is_none());
    super::signal_child(&child, &handle, rustix::process::Signal::TERM).expect("signal");
    let mut fds = [PollFd::new(&handle, PollFlags::IN)];
    let ready = poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        }),
    )
    .expect("poll");
    let status = child.wait().expect("reap");
    assert_eq!(ready, 1, "the exit handle turns readable");
    assert!(fds[0].revents().contains(PollFlags::IN));
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

/// A worker refuses to start when the PID it would watch is not its parent:
/// the watch would follow another process.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn stop_with_parent_refuses_a_process_that_is_not_the_parent() {
    let mut child = sleeper();
    let error = super::stop_with_parent(rustix::process::Pid::from_child(&child))
        .expect_err("a child is not our parent");
    assert!(
        error
            .to_string()
            .contains("before its worker started watching"),
        "{error:#}"
    );
    child.kill().expect("kill our own child");
    child.wait().expect("reap");
}

/// The parent watch runs its action once the watched process exits.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn parent_watch_acts_once_the_watched_process_exits() {
    let mut child = sleeper();
    let watch =
        wlr_process::exit_watch::ExitWatch::of_pid(rustix::process::Pid::from_child(&child))
            .expect("watch");
    let (sender, receiver) = std::sync::mpsc::channel();
    super::on_exit(watch, move || sender.send(()).expect("receiver alive")).expect("thread");
    assert!(
        receiver
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err(),
        "no action while the process lives"
    );
    child.kill().expect("kill our own child");
    receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("action after the exit");
    child.wait().expect("reap");
}

/// The service attestation handle pins any PID on Linux and polls readable on exit.
#[cfg(target_os = "linux")]
#[test]
fn pidfd_open_polls_readable_after_exit() {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .expect("child");
    let pid = rustix::process::Pid::from_child(&child);
    let handle = super::pidfd_open(pid).unwrap_or_else(|error| {
        child.wait().expect("reap");
        panic!("opening pidfd for child {pid:?}: {error}");
    });
    let mut fds = [PollFd::new(&handle, PollFlags::IN)];
    let ready = poll(
        &mut fds,
        Some(&Timespec {
            tv_sec: 10,
            tv_nsec: 0,
        }),
    )
    .expect("poll");
    child.wait().expect("reap");
    assert_eq!(ready, 1, "readable after exit");
    assert!(fds[0].revents().contains(PollFlags::IN));
}
