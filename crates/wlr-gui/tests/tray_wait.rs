//! The tray binary on a private session bus: the panel's StatusNotifierWatcher
//! appears after the tray, has no host yet, and restarts.
#![cfg(target_os = "linux")]

use std::{
    fs::DirBuilder,
    io::{BufRead, BufReader},
    os::unix::{fs::DirBuilderExt, net::UnixListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use wlr_gui::tray_host::{NO_HOST_EXIT, WATCHER};
use zbus::blocking::{Connection, connection, fdo::DBusProxy};

const LIMIT: Duration = Duration::from_secs(20);

/// A child this test started; killed and reaped on drop.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Bus {
    directory: PathBuf,
    address: String,
    _daemon: Reaped,
}

impl Bus {
    fn start(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("wlr-tray-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("test directory");
        let mut daemon = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!(
                "--address=unix:path={}",
                directory.join("bus").display()
            ))
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs");
        let stdout = daemon.stdout.take().expect("piped stdout");
        let daemon = Reaped(daemon);
        let mut address = String::new();
        BufReader::new(stdout)
            .read_line(&mut address)
            .expect("dbus-daemon prints its address");
        Self {
            directory,
            address: address.trim().to_owned(),
            _daemon: daemon,
        }
    }

    fn tray(&self) -> Command {
        let mut command = Command::new(Path::new(env!("CARGO_BIN_EXE_wallarium-tray")));
        command
            .env("DBUS_SESSION_BUS_ADDRESS", &self.address)
            .env("XDG_RUNTIME_DIR", &self.directory)
            .env("XDG_CONFIG_HOME", &self.directory)
            .env("XDG_DATA_HOME", &self.directory)
            .env("HOME", &self.directory)
            .env_remove("WLR_CONTROL_SOCKET");
        command
    }

    /// Where the tray looks for the manager.
    fn manager_socket(&self) -> UnixListener {
        let directory = self.directory.join("wallarium");
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .expect("manager directory");
        UnixListener::bind(directory.join("manager.sock")).expect("manager socket")
    }

    fn connect(&self) -> Connection {
        connection::Builder::address(self.address.as_str())
            .and_then(connection::Builder::build)
            .expect("private bus")
    }

    /// A panel that owns the watcher name and whose host has not registered yet.
    fn panel(&self, items: &mpsc::Sender<String>) -> Connection {
        connection::Builder::address(self.address.as_str())
            .and_then(|bus| bus.serve_at("/StatusNotifierWatcher", Watcher(items.clone())))
            .and_then(|bus| bus.name(WATCHER))
            .and_then(connection::Builder::build)
            .expect("fake panel")
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

struct Watcher(mpsc::Sender<String>);

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, service: String) {
        let _ = self.0.send(service);
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        false
    }
}

#[test]
fn a_waiting_tray_registers_with_a_late_panel_and_again_after_its_restart() {
    let bus = Bus::start("late");
    let (linked, settled) = mpsc::channel();
    let manager = bus.manager_socket();
    // The first refusal gives the icon its state; the next attempt comes
    // later, when the icon is up.
    thread::spawn(move || {
        let refused = manager.accept().and_then(|_| manager.accept());
        linked.send(refused.map(drop))
    });
    let observer = bus.connect();
    let mut connections = DBusProxy::new(&observer)
        .and_then(|proxy| proxy.receive_name_owner_changed())
        .expect("NameOwnerChanged");
    let _tray = Reaped(
        bus.tray()
            .args(["--wait-for-host", "60"])
            .spawn()
            .expect("tray starts"),
    );
    // The tray is on the bus while nobody owns the watcher name.
    connections.next().expect("the tray connects");

    let (items, registered) = mpsc::channel();
    let panel = bus.panel(&items);
    let first = registered
        .recv_timeout(LIMIT)
        .expect("the tray registers with the late panel");
    // Only now does ksni surely watch the panel's name.
    settled
        .recv_timeout(LIMIT)
        .expect("the tray keeps its icon while the panel has no host yet")
        .expect("manager socket accepts");
    panel.close().expect("the panel quits");

    let panel = bus.panel(&items);
    let again = registered
        .recv_timeout(LIMIT)
        .expect("the tray registers with the restarted panel");
    assert_eq!(first, again);

    // The panel can show items only now and may have missed the registration.
    panel
        .emit_signal(
            None::<zbus::names::BusName>,
            "/StatusNotifierWatcher",
            WATCHER,
            "StatusNotifierHostRegistered",
            &(),
        )
        .expect("the panel announces its host");
    for repeat in ["at once", "a second later"] {
        let missed = registered.recv_timeout(LIMIT);
        assert_eq!(missed.as_ref(), Ok(&first), "{repeat}");
    }
}

#[test]
fn without_waiting_a_session_without_a_panel_is_the_no_host_exit() {
    let bus = Bus::start("none");
    let status = bus.tray().status().expect("tray starts");
    assert_eq!(status.code(), Some(i32::from(NO_HOST_EXIT)));
}
