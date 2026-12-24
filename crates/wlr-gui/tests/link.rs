//! The manager link against a scripted manager: online, events, commands, offline.

use std::{
    io::Write,
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{
        Capability, ClientFrame, DesktopMode, DesktopPolicyStatus, Event, Reply, Request,
        ServerFrame, ServerHello, Status,
    },
};
use wlr_gui::link::{FailureKind, LinkEvent, ManagerLink, REQUIRED_CAPABILITIES};

fn status(revision: u64) -> Status {
    Status {
        wallpapers: Vec::new(),
        revision,
        durability_unknown: false,
        previous_owner_unconfirmed: false,
        last_error: None,
        desktop_policy: DesktopPolicyStatus {
            mode: DesktopMode::Off,
        },
        outputs: Vec::new(),
        settings: wlr_control::protocol::ManagerSettings::default(),
        config: None,
        installation: Default::default(),
        diagnostics: None,
    }
}

/// Serves connections until `stop` is received; subscriptions stay open until then.
fn serve(listener: UnixListener, stop: mpsc::Receiver<()>) {
    listener.set_nonblocking(true).expect("nonblocking");
    let mut subscribers: Vec<UnixStream> = Vec::new();
    loop {
        if stop.try_recv().is_ok() {
            return; // dropping subscribers closes them
        }
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking");
                let mut writer = stream.try_clone().expect("clone");
                let mut reader = FrameReader::new(stream);
                let Ok(Some(ClientFrame::Hello(_))) = reader.read::<ClientFrame>() else {
                    continue;
                };
                write_frame(
                    &mut writer,
                    &ServerFrame::Hello(ServerHello {
                        contract: wlr_control::protocol::Contract::PROTOCOL,
                        server: "scripted/1".into(),
                        capabilities: REQUIRED_CAPABILITIES.to_vec(),
                    }),
                )
                .expect("hello");
                let Ok(Some(ClientFrame::Request { id, request })) = reader.read::<ClientFrame>()
                else {
                    continue;
                };
                let frame = match request {
                    Request::Subscribe { .. } => {
                        write_frame(
                            &mut writer,
                            &ServerFrame::Event(Event::Snapshot {
                                seq: 1,
                                status: status(7),
                            }),
                        )
                        .expect("snapshot");
                        subscribers.push(writer);
                        continue;
                    }
                    Request::ListOutputs {} => ServerFrame::Result {
                        id,
                        reply: Reply::Outputs {
                            outputs: Vec::new(),
                        },
                    },
                    Request::Pause { .. } | Request::Status {} => ServerFrame::Result {
                        id,
                        reply: Reply::Status(status(8)),
                    },
                    _ => continue,
                };
                write_frame(&mut writer, &frame).expect("reply");
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn next(events: &mpsc::Receiver<LinkEvent>, want: impl Fn(&LinkEvent) -> bool) -> LinkEvent {
    loop {
        let event = events
            .recv_timeout(Duration::from_secs(10))
            .expect("expected event did not arrive");
        if want(&event) {
            return event;
        }
    }
}

#[test]
fn online_events_commands_and_offline() {
    let dir = std::env::temp_dir().join(format!("wlr-gui-link-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    let socket: PathBuf = dir.join("manager.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket).expect("bind");
    let (stop_tx, stop_rx) = mpsc::channel();
    let server = thread::spawn(move || serve(listener, stop_rx));

    let (tx, events) = mpsc::channel();
    let link = ManagerLink::start(Some(socket.clone()), "test/1", move |event| {
        let _ = tx.send(event);
    })
    .expect("start");

    next(
        &events,
        |e| matches!(e, LinkEvent::Online { hello, .. } if hello.server == "scripted/1"),
    );
    next(&events, |e| matches!(e, LinkEvent::Outputs { .. }));
    next(
        &events,
        |e| matches!(e, LinkEvent::Status(s) if s.revision == 7),
    );

    let ticket = link.send(Request::Pause { outputs: None });
    let done = next(&events, |e| matches!(e, LinkEvent::Done { .. }));
    let LinkEvent::Done {
        ticket: got,
        result,
        ..
    } = done
    else {
        unreachable!("filtered above");
    };
    assert_eq!(got, ticket);
    assert!(matches!(result, Ok(Reply::Status(s)) if s.revision == 8));

    stop_tx.send(()).expect("stop");
    server.join().expect("server");
    let _ = std::fs::remove_file(&socket);
    let offline = next(&events, |e| matches!(e, LinkEvent::Offline(_)));
    let LinkEvent::Offline(failure) = offline else {
        unreachable!("filtered above");
    };
    assert!(
        matches!(
            failure.kind,
            FailureKind::Unavailable | FailureKind::NotRunning
        ),
        "{failure:?}"
    );
    // The first report may still be about the closed connection; the next
    // attempt finds nobody.
    next(&events, |e| {
        matches!(e, LinkEvent::Offline(failure)
            if wlr_gui::link::Offline::of(failure) == wlr_gui::link::Offline::NotRunning)
    });
    drop(link);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A protocol mismatch gets a dedicated offline banner.
#[test]
fn an_unsupported_protocol_reads_as_a_manager_of_another_version() {
    use wlr_control::client::ClientError;
    use wlr_gui::link::{Failure, Offline};
    let failure = Failure::from(ClientError::UnsupportedProtocol { supported: None });
    assert_eq!(
        failure.code,
        Some(wlr_control::protocol::ErrorCode::UnsupportedProtocol)
    );
    assert_eq!(Offline::of(&failure), Offline::OtherVersion);
    assert_eq!(Offline::of(&failure).code(), 3);
    let text = include_str!("../ui/app.slint");
    let msgid =
        "The app and wallpaper service versions do not match. Restart the app after updating.";
    assert!(
        text.contains(&format!("Backend.offline-kind == 3 ? @tr(\"{msgid}\")")),
        "the banner of kind 3"
    );
    let russian = wlr_gui::i18n::translate_in(wlr_gui::i18n::Language::Russian, msgid);
    assert!(
        russian.starts_with("Версии приложения и службы обоев"),
        "{russian}"
    );
    // A plain refusal stays «lost connection».
    let lost = Failure::from(ClientError::ClosedBeforeReply);
    assert_eq!(Offline::of(&lost), Offline::Lost);
}

#[test]
fn an_undecodable_handshake_reads_as_a_manager_of_another_version() {
    use wlr_control::client::{Client, ClientError, ClientOptions};
    use wlr_gui::link::{Failure, Offline};

    let socket = std::env::temp_dir().join(format!("wlr-gui-hello-{}.sock", std::process::id()));
    let listener = UnixListener::bind(&socket).expect("bind");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("connect");
        let mut reader = FrameReader::new(&mut stream);
        assert!(matches!(
            reader.read::<ClientFrame>().expect("hello frame"),
            Some(ClientFrame::Hello(_))
        ));
        stream.write_all(b"\"unexpected frame\"\n").expect("reply");
    });
    let client = Client::new(socket.clone(), ClientOptions::new("test/1"));
    let result = client.hello();
    server.join().expect("server");
    std::fs::remove_file(socket).expect("remove socket");
    let error = result.expect_err("invalid handshake");
    assert!(
        matches!(&error, ClientError::UnsupportedProtocol { supported: None }),
        "{error:?}"
    );
    let failure = Failure::from(error);
    assert_eq!(Offline::of(&failure), Offline::OtherVersion);
}

#[test]
fn hello_without_a_required_capability_never_goes_online() {
    use wlr_control::protocol::ErrorCode;
    use wlr_gui::link::Offline;

    let socket = std::env::temp_dir().join(format!(
        "wlr-gui-incomplete-hello-{}.sock",
        std::process::id()
    ));
    let listener = UnixListener::bind(&socket).expect("bind");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("connect");
        let mut reader = FrameReader::new(&mut stream);
        assert!(matches!(
            reader.read::<ClientFrame>().unwrap(),
            Some(ClientFrame::Hello(_))
        ));
        write_frame(
            &mut stream,
            &ServerFrame::Hello(ServerHello {
                contract: wlr_control::protocol::Contract::PROTOCOL,
                server: "incomplete/2".into(),
                capabilities: REQUIRED_CAPABILITIES
                    .into_iter()
                    .filter(|c| *c != Capability::Settings)
                    .collect(),
            }),
        )
        .unwrap();
    });
    let (tx, events) = mpsc::channel();
    let link = ManagerLink::start(Some(socket.clone()), "test/1", move |event| {
        let _ = tx.send(event);
    })
    .unwrap();

    assert!(matches!(
        events.recv_timeout(Duration::from_secs(10)).unwrap(),
        LinkEvent::Connecting
    ));
    let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
    let LinkEvent::Offline(failure) = event else {
        panic!("incomplete hello must go offline, got {event:?}");
    };
    assert_eq!(failure.code, Some(ErrorCode::UnsupportedProtocol));
    assert_eq!(Offline::of(&failure), Offline::OtherVersion);
    drop(link);
    server.join().unwrap();
    std::fs::remove_file(socket).unwrap();
}
