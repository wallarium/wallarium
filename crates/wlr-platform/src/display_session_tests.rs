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

#[test]
fn the_server_of_a_display_is_the_process_that_listens() {
    let dir = std::env::temp_dir().join(format!("wlr-ds-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s");
    let server = |path: &Path| {
        DisplaySession::connect(path.to_owned(), Protocol::Wayland).map(|session| session.server())
    };
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert_eq!(server(&path).unwrap(), Some(rustix::process::getpid()));
    drop(listener);
    assert!(matches!(server(&path), Err(DisplayError::Gone(_))));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn dead(path: &Path) -> bool {
    matches!(
        DisplaySession::connect(path.to_owned(), Protocol::Wayland),
        Err(DisplayError::Gone(_))
    )
}

/// This process listens itself: it lives, whatever it answers.
#[test]
fn a_display_that_answers_leaves_the_desktop_whole() {
    use std::io::{Read as _, Write as _};

    let dir = std::env::temp_dir().join(format!("wlr-dw-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("s");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let witness = |protocol| {
        Arc::new(
            DisplayWitness::of(DisplaySession::connect(path.clone(), protocol).unwrap()).unwrap(),
        )
    };
    let soon = || Instant::now() + Duration::from_millis(50);
    for protocol in [
        Protocol::Wayland,
        Protocol::X11 {
            display: 0,
            screen: 0,
        },
    ] {
        let witness = witness(protocol);
        assert_eq!(witness.ask().answer(soon()), DesktopEnd::Unknown, "silent");
        let question = witness.ask();
        // The connections before this one ask nothing or were given up.
        let mut asked = loop {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0; 12];
            if stream.read_exact(&mut bytes).is_ok() {
                stream.set_nonblocking(true).unwrap();
                if !matches!(stream.read(&mut [0; 1]), Ok(0)) {
                    break stream;
                }
            }
        };
        asked.write_all(b"?").unwrap();
        assert_eq!(question.answer(soon()), DesktopEnd::Whole);
        let question = witness.ask();
        drop(listener.accept().unwrap());
        assert_eq!(question.answer(soon()), DesktopEnd::Unknown, "closed");
    }
    drop(listener);
    assert!(dead(&path));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A server that is not a child of this process, as every compositor.
#[test]
fn a_display_server_that_ended_tells_how() {
    let dir = std::env::temp_dir().join(format!("wlr-de-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (end, expected) in [
        ("sys.exit(0)", DesktopEnd::Whole),
        ("os.kill(os.getpid(), 6)", DesktopEnd::Crashed),
        ("os.kill(os.getpid(), 9)", DesktopEnd::Unknown),
    ] {
        let path = dir.join("s");
        let server = format!(
            "import os,resource,socket,sys\n\
             resource.setrlimit(resource.RLIMIT_CORE,(0,0))\n\
             s=socket.socket(socket.AF_UNIX);s.bind({path:?});s.listen(8)\n\
             print(flush=True);sys.stdin.read(1);{end}"
        );
        let mut parent = std::process::Command::new("sh")
            .args(["-c", r#"exec 3<&0; python3 -c "$1" <&3 & "#, "sh", &server])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 1];
        std::io::Read::read_exact(parent.stdout.as_mut().unwrap(), &mut ready).unwrap();
        let witness = Arc::new(
            DisplayWitness::of(DisplaySession::connect(path.clone(), Protocol::Wayland).unwrap())
                .unwrap(),
        );
        std::io::Write::write_all(parent.stdin.as_mut().unwrap(), b"x").unwrap();
        parent.wait().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dead(&path) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let told = witness.ask().answer(deadline);
        // Before Linux 6.15 the kernel keeps nothing.
        assert!(told == expected || told == DesktopEnd::Unknown, "{told:?}");
        std::fs::remove_file(&path).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
