//! Which socket the environment names. Following one is tested through its
//! users: the output watch, the idle monitor and the display hold.

use super::*;

#[test]
fn x11_display_names_a_socket_only_on_this_machine() {
    let x11 = |display, screen| Protocol::X11 { display, screen };
    for (name, socket) in [
        (":0", Some(("/tmp/.X11-unix/X0", x11(0, 0)))),
        (":12.1", Some(("/tmp/.X11-unix/X12", x11(12, 1)))),
        ("localhost:10.0", None),
        ("192.0.2.1:0", None),
        ("", None),
        ("nonsense", None),
    ] {
        let expected = socket.map(|(path, protocol)| (PathBuf::from(path), protocol));
        assert_eq!(x11_socket(name), expected, "{name}");
    }
}

#[test]
fn wayland_display_is_resolved_as_libwayland_does() {
    let socket = |vars: &[(&str, &str)]| {
        wayland_socket(|name| {
            let found = vars.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| OsString::from(value))
        })
    };
    let runtime = ("XDG_RUNTIME_DIR", "/run/user/1");
    assert_eq!(
        socket(&[("WAYLAND_DISPLAY", "wayland-1"), runtime]),
        Some("/run/user/1/wayland-1".into())
    );
    assert_eq!(socket(&[("WAYLAND_DISPLAY", "/w/s")]), Some("/w/s".into()));
    assert_eq!(socket(&[("WAYLAND_DISPLAY", "wayland-1")]), None);
    assert_eq!(socket(&[("WAYLAND_DISPLAY", ""), runtime]), None);
}

#[test]
fn an_x_server_is_told_apart_by_its_process() {
    let x11 = |pid: Option<i32>, file: Option<u64>| Identity {
        listener: pid,
        file: file.map(|inode| (1, inode)),
    };
    let own = Some(rustix::process::getpid().as_raw_pid());
    let parent = Some(rustix::process::getppid().unwrap().as_raw_pid());
    assert!(x11(own, None).is(x11(own, Some(5))), "its file is deleted");
    assert!(
        !x11(parent, None).is(x11(own, None)),
        "no file, another one"
    );
    // Socket activation, or a server in another PID namespace.
    for pid in [Some(1), None] {
        assert!(x11(pid, Some(5)).is(x11(pid, Some(5))));
        assert!(!x11(pid, Some(6)).is(x11(pid, Some(5))));
    }
}
