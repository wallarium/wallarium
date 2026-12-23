//! Client against a scripted manager on a Unix socket in a private temp directory.

mod common;

use std::time::Duration;

use common::{TestServer, status};
use wlr_control::{
    client::{Client, ClientError, ClientOptions, Exchange},
    framing::FrameError,
    protocol::{
        Capability, ClientFrame, ErrorBody, ErrorCode, Event, Offer, OutputSet, ProtocolRange,
        Reply, Request, ServerFrame, ServerHello,
    },
};

fn options() -> ClientOptions {
    let mut options = ClientOptions::new("test-client/1");
    options.reply_wait = Duration::from_secs(3);
    options.result_wait = Duration::from_secs(3);
    options
}

fn offer(id: u64, token: u64) -> ServerFrame {
    ServerFrame::Offer {
        id,
        offer: Offer {
            token,
            meaning: "accept pending intent".into(),
        },
    }
}

fn accepted(id: u64, revision: u64) -> ServerFrame {
    ServerFrame::Result {
        id,
        reply: Reply::Accepted {
            revision,
            status: status(revision),
        },
    }
}

#[test]
fn status_round_trip() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[Capability::Status]);
        let (id, request) = peer.request();
        assert_eq!(request, Request::Status {});
        peer.send(&ServerFrame::Result {
            id,
            reply: Reply::Status(status(5)),
        });
    });
    let client = Client::new(&server.socket, options());
    match client.request(Request::Status {}).unwrap() {
        Reply::Status(status) => assert_eq!(status.revision, 5),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.finish(), 1);
}

#[test]
fn hello_reports_capabilities() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[Capability::Inspect, Capability::Fit]);
        assert!(
            peer.read().is_none(),
            "hello-only connection sends nothing more"
        );
    });
    let hello = Client::new(&server.socket, options()).hello().unwrap();
    assert!(hello.supports(&Capability::Inspect));
    assert_eq!(server.finish(), 1);
}

#[test]
fn close_before_reply_is_retried_then_accept_is_sent_once() {
    let server = TestServer::spawn(2, |index, peer| {
        peer.handshake(&[]);
        let (id, request) = peer.request();
        assert!(matches!(request, Request::Stop { .. }));
        if index == 0 {
            return; // close without a reply byte: nothing executed
        }
        peer.send(&offer(id, 42));
        match peer.read() {
            Some(ClientFrame::Accept {
                id: accept_id,
                token,
            }) => {
                assert_eq!((accept_id, token), (id, 42));
            }
            other => panic!("expected accept, got {other:?}"),
        }
        peer.send(&accepted(id, 13));
        assert!(peer.read().is_none());
    });
    let client = Client::new(&server.socket, options());
    let reply = client
        .request(Request::Stop {
            outputs: Some(OutputSet::one("DP-1").unwrap()),
        })
        .unwrap();
    assert!(matches!(reply, Reply::Accepted { revision: 13, .. }));
    assert_eq!(server.finish(), 2);
}

#[test]
fn lost_result_after_accept_is_not_retried() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&offer(id, 7));
        assert!(matches!(
            peer.read(),
            Some(ClientFrame::Accept { id: accepted, token: 7 }) if accepted == id
        ));
        // Close without the result.
    });
    let client = Client::new(&server.socket, options());
    let error = client
        .request(Request::Apply {
            config: wlr_control::protocol::DesiredConfig {
                assignments: vec![wlr_control::protocol::Assignment::new("A", "/p")],
                ..Default::default()
            },
            outputs: None,
        })
        .unwrap_err();
    assert!(
        matches!(error, ClientError::AcceptedPending { revision: 7, .. }),
        "{error:?}"
    );
    // The scripted server also counts connections that arrive afterwards.
    assert_eq!(server.finish(), 1, "no second connection after accept");
}

#[test]
fn timeout_after_accept_reports_the_pending_revision() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&offer(id, 8));
        assert!(matches!(
            peer.read(),
            Some(ClientFrame::Accept { id: accepted, token: 8 }) if accepted == id
        ));
        assert!(
            peer.read().is_none(),
            "the client closes when it stops waiting"
        );
    });
    let mut options = options();
    let result_wait = Duration::from_millis(50);
    options.result_wait = result_wait;
    let client = Client::new(&server.socket, options);
    let error = client.request(Request::Stop { outputs: None }).unwrap_err();
    assert!(
        matches!(
            &error,
            ClientError::AcceptedPending { revision: 8, cause }
                if matches!(cause.as_ref(), ClientError::Timeout { wait } if *wait == result_wait)
        ),
        "{error:?}"
    );
    assert_eq!(server.finish(), 1);
}

#[test]
fn failed_accept_send_reports_a_lost_result() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&offer(id, 9));
    });
    let client = Client::new(&server.socket, options());
    let Exchange::Offered(offer) = client.begin(Request::Stop { outputs: None }).unwrap() else {
        panic!("expected an offer");
    };
    // Join the server before writing so the peer is already closed.
    assert_eq!(server.finish(), 1);
    let error = offer.accept().unwrap_err();
    assert!(
        matches!(
            &error,
            ClientError::ResultLost { cause }
                if matches!(cause.as_ref(), ClientError::Frame(FrameError::Io(_)))
        ),
        "{error:?}"
    );
}

#[test]
fn busy_is_retried_and_other_refusals_are_not() {
    let server = TestServer::spawn(3, |index, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        let error = match index {
            0 => ErrorBody::new(ErrorCode::Busy, "queue full"),
            1 => ErrorBody::new(ErrorCode::Busy, "waited too long"),
            _ => ErrorBody::new(ErrorCode::UnknownOutput, "no assignment for HDMI-A-9"),
        };
        peer.send(&ServerFrame::Error {
            id: Some(id),
            error,
        });
    });
    let client = Client::new(&server.socket, options());
    let error = client
        .request(Request::Pause {
            outputs: Some(OutputSet::one("HDMI-A-9").unwrap()),
        })
        .unwrap_err();
    match error {
        ClientError::Refused(body) => assert_eq!(body.code, ErrorCode::UnknownOutput),
        other => panic!("{other:?}"),
    }
    assert_eq!(server.finish(), 3);
}

#[test]
fn busy_handshake_until_budget_reports_unavailable() {
    let server = TestServer::spawn(usize::MAX, |_, peer| {
        assert!(matches!(peer.read(), Some(ClientFrame::Hello(_))));
        peer.send(&ServerFrame::Error {
            id: None,
            error: ErrorBody::new(ErrorCode::Busy, "control queue is full"),
        });
    });
    let mut options = options();
    options.retry_budget = Duration::from_millis(100);
    let client = Client::new(&server.socket, options);
    match client.request(Request::Status {}).unwrap_err() {
        ClientError::Unavailable { attempts, last, .. } => {
            assert!(attempts >= 2, "{attempts}");
            assert!(
                matches!(*last, ClientError::Refused(ref body) if body.code == ErrorCode::Busy)
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(server.finish() >= 2);
}

#[test]
fn reply_timeout_is_not_retried() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let _ = peer.request();
        std::thread::sleep(Duration::from_millis(400));
    });
    let mut options = options();
    options.reply_wait = Duration::from_millis(150);
    let client = Client::new(&server.socket, options);
    let error = client
        .request(Request::Resume { outputs: None })
        .unwrap_err();
    assert!(matches!(error, ClientError::Timeout { .. }), "{error:?}");
    assert_eq!(server.finish(), 1);
}

#[test]
fn failure_after_accept_is_final() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&offer(id, 1));
        assert!(matches!(peer.read(), Some(ClientFrame::Accept { .. })));
        peer.send(&ServerFrame::Error {
            id: Some(id),
            error: ErrorBody::new(ErrorCode::DurabilityUncertain, "directory sync failed"),
        });
    });
    let client = Client::new(&server.socket, options());
    let error = client
        .request(Request::Start { outputs: None })
        .unwrap_err();
    assert!(
        matches!(error, ClientError::FailedAfterAccept(ref body) if body.code == ErrorCode::DurabilityUncertain),
        "{error:?}"
    );
    assert_eq!(server.finish(), 1);
}

#[test]
fn declined_offer_sends_no_accept() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&offer(id, 9));
        assert!(peer.read().is_none(), "connection closes without accept");
    });
    let client = Client::new(&server.socket, options());
    match client.begin(Request::Recover { outputs: None }).unwrap() {
        Exchange::Offered(pending) => {
            assert_eq!(pending.offer().token, 9);
            pending.decline();
        }
        Exchange::Done(reply) => panic!("{reply:?}"),
    }
    assert_eq!(server.finish(), 1);
}

#[test]
fn unsupported_protocol_and_missing_capability() {
    let server = TestServer::spawn(2, |index, peer| {
        if index == 0 {
            assert!(matches!(peer.read(), Some(ClientFrame::Hello(_))));
            let mut error = ErrorBody::new(
                ErrorCode::UnsupportedProtocol,
                "control protocol 3 is not supported",
            );
            error.supported = Some(ProtocolRange { min: 2, max: 2 });
            peer.send(&ServerFrame::Error { id: None, error });
        } else {
            peer.handshake(&[Capability::Status]);
            assert!(
                peer.read().is_none(),
                "request without capability is not sent"
            );
        }
    });
    let client = Client::new(&server.socket, options());
    match client.request(Request::Status {}).unwrap_err() {
        ClientError::UnsupportedProtocol { supported } => {
            assert_eq!(supported, Some(ProtocolRange { min: 2, max: 2 }));
        }
        other => panic!("{other:?}"),
    }
    match client.request(Request::ListOutputs {}).unwrap_err() {
        ClientError::MissingCapability { capability } => {
            assert_eq!(capability, Capability::ListOutputs);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(server.finish(), 2);
}

/// A hello reply the client cannot decode is an unsupported protocol. After the request is sent, a decode
/// failure is a frame error.
#[test]
fn undecodable_hello_is_unsupported_and_undecodable_reply_is_a_frame_error() {
    use std::io::Write as _;
    let server = TestServer::spawn(2, |index, peer| {
        if index == 0 {
            assert!(matches!(peer.read(), Some(ClientFrame::Hello(_))));
            peer.reader
                .get_mut()
                .write_all(b"{\"hello\":{\"protocol\":3,\"server\":\"m\",\"capabilities\":7}}\n")
                .unwrap();
            assert!(
                peer.read().is_none(),
                "request sent after incompatible hello"
            );
        } else {
            peer.handshake(&[]);
            let (id, _) = peer.request();
            peer.reader
                .get_mut()
                .write_all(
                    format!("{{\"id\":{id},\"result\":{{\"type\":\"future\"}}}}\n").as_bytes(),
                )
                .unwrap();
        }
    });
    let client = Client::new(&server.socket, options());
    let error = client
        .request(Request::Pause { outputs: None })
        .unwrap_err();
    assert!(
        matches!(error, ClientError::UnsupportedProtocol { supported: None }),
        "{error:?}"
    );
    let error = client
        .request(Request::Pause { outputs: None })
        .unwrap_err();
    assert!(
        matches!(
            error,
            ClientError::Frame(wlr_control::framing::FrameError::Decode(_))
        ),
        "{error:?}"
    );
    assert_eq!(server.finish(), 2);
}

#[test]
fn hello_with_another_protocol_version_is_unsupported() {
    let server = TestServer::spawn(1, |_, peer| {
        assert!(matches!(peer.read(), Some(ClientFrame::Hello(_))));
        peer.send(&ServerFrame::Hello(ServerHello {
            contract: wlr_control::protocol::Contract::Protocol(2),
            server: "test-manager/1".into(),
            capabilities: vec![Capability::Status],
        }));
        assert!(
            peer.read().is_none(),
            "request sent after incompatible hello"
        );
    });
    let client = Client::new(&server.socket, options());
    let error = client.request(Request::Status {}).unwrap_err();
    assert!(
        matches!(error, ClientError::UnsupportedProtocol { supported: None }),
        "{error:?}"
    );
    assert_eq!(server.finish(), 1);
}

#[test]
fn mismatched_result_type_is_a_protocol_error() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[]);
        let (id, _) = peer.request();
        peer.send(&ServerFrame::Result {
            id,
            reply: Reply::Outputs { outputs: vec![] },
        });
    });
    let client = Client::new(&server.socket, options());
    let error = client.request(Request::Status {}).unwrap_err();
    assert!(matches!(error, ClientError::Protocol(_)), "{error:?}");
    assert_eq!(server.finish(), 1);
}

#[test]
fn subscription_reports_lagged_then_snapshot_and_ends_on_close() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[Capability::Subscribe]);
        let (_, request) = peer.request();
        assert_eq!(request, Request::Subscribe { pictures: false });
        for event in [
            Event::Snapshot {
                seq: 1,
                status: status(1),
            },
            Event::StatusChanged {
                seq: 2,
                status: status(2),
            },
            Event::Lagged {},
            Event::Snapshot {
                seq: 9,
                status: status(9),
            },
        ] {
            peer.send(&ServerFrame::Event(event));
        }
    });
    let client = Client::new(&server.socket, options());
    let events: Vec<Event> = client
        .subscribe()
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let kinds: Vec<_> = events
        .iter()
        .map(|event| match event {
            Event::Snapshot { seq, .. } => format!("snapshot {seq}"),
            Event::StatusChanged { seq, .. } => format!("changed {seq}"),
            Event::Lagged {} => "lagged".into(),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(kinds, ["snapshot 1", "changed 2", "lagged", "snapshot 9"]);
    assert_eq!(server.finish(), 1);
}

/// A newer manager of the same protocol: what this release does not know is
/// skipped, the rest works.
#[test]
fn a_newer_manager_is_understood_as_far_as_it_is_known() {
    use std::io::Write as _;
    let server = TestServer::spawn(1, |_, peer| {
        assert!(matches!(peer.read(), Some(ClientFrame::Hello(_))));
        let mut raw = |line: &str| {
            let stream = peer.reader.get_mut();
            stream.write_all(format!("{line}\n").as_bytes()).unwrap();
        };
        raw(
            r#"{"hello":{"protocol":3,"server":"m/2","capabilities":["mind-reading","subscribe"]}}"#,
        );
        let _ = peer.request();
        let snapshot = |seq| {
            ServerFrame::Event(Event::Snapshot {
                seq,
                status: status(seq),
            })
        };
        peer.send(&snapshot(1));
        let stream = peer.reader.get_mut();
        stream
            .write_all(b"{\"event\":{\"type\":\"weather-changed\",\"sky\":{\"clouds\":3}}}\n")
            .unwrap();
        peer.send(&snapshot(2));
    });
    let client = Client::new(&server.socket, options());
    let seqs: Vec<_> = client
        .subscribe()
        .unwrap()
        .map(|event| match event.unwrap() {
            Event::Snapshot { seq, .. } => seq,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(seqs, [1, 2]);
    assert_eq!(server.finish(), 1);
}

#[test]
fn subscription_closer_ends_iteration_from_another_thread() {
    let server = TestServer::spawn(1, |_, peer| {
        peer.handshake(&[Capability::Subscribe]);
        let _ = peer.request();
        peer.send(&ServerFrame::Event(Event::Snapshot {
            seq: 1,
            status: status(1),
        }));
        // Keep the connection open until the client shuts it down.
        assert!(peer.read().is_none());
    });
    let client = Client::new(&server.socket, options());
    let mut subscription = client.subscribe().unwrap();
    assert!(matches!(
        subscription.next(),
        Some(Ok(Event::Snapshot { .. }))
    ));
    let closer = subscription.closer().unwrap();
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        closer.close().unwrap();
    });
    assert!(subscription.next().is_none());
    handle.join().unwrap();
    assert_eq!(server.finish(), 1);
}

#[test]
fn subscribe_through_begin_is_refused() {
    let client = Client::new("/nonexistent/manager.sock", options());
    assert!(matches!(
        client.begin(Request::Subscribe { pictures: false }),
        Err(ClientError::UseSubscribe)
    ));
}

/// An absent manager has one typed error, whatever is left of its socket; a
/// full backlog of a live one is not that.
#[test]
fn only_an_absent_manager_is_not_running() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = common::TempDir::new();
    let mut options = options();
    options.retry_budget = Duration::from_millis(50);
    let missing = dir.path().join("missing/manager.sock");
    let dead = dir.path().join("dead.sock");
    drop(UnixListener::bind(&dead).unwrap());
    let link = dir.path().join("link.sock");
    std::os::unix::fs::symlink(dir.path().join("gone.sock"), &link).unwrap();
    for socket in [missing, dead, link] {
        let client = Client::new(&socket, options.clone());
        for error in [
            client.request(Request::Status {}).unwrap_err(),
            client.subscribe().unwrap_err(),
            client
                .quiesce(std::time::Instant::now() + Duration::from_secs(5))
                .unwrap_err(),
        ] {
            assert!(
                matches!(&error, ClientError::NotRunning { path, .. } if *path == socket),
                "{error:?}"
            );
        }
    }

    // Told not to wait for it, the client answers from the first attempt.
    let mut at_once = options.clone();
    at_once.retry_missing = false;
    at_once.first_retry_pause = Duration::from_secs(3600);
    at_once.retry_budget = Duration::from_secs(7200);
    assert!(matches!(
        Client::new(dir.path().join("gone.sock"), at_once).hello(),
        Err(ClientError::NotRunning { .. })
    ));

    // A socket that refuses may be about to listen: that is waited for.
    {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, bind, listen, socket};
        let path = dir.path().join("starting.sock");
        let starting = socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        bind(&starting, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        let mut patient = options.clone();
        patient.retry_missing = false;
        patient.retry_budget = Duration::from_secs(10);
        let client = Client::new(&path, patient);
        let attempt = std::thread::spawn(move || client.hello());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!attempt.is_finished(), "refused, not absent");
        listen(&starting, 1).unwrap();
        let (peer, _) = UnixListener::from(starting).accept().unwrap();
        // Connected; it goes away without an answer.
        std::fs::remove_file(&path).unwrap();
        drop(peer);
        assert!(attempt.join().unwrap().is_err());
    }

    // Linux refuses a connection over the backlog with EAGAIN.
    if cfg!(target_os = "linux") {
        let busy = dir.path().join("busy.sock");
        let listener = UnixListener::bind(&busy).unwrap();
        rustix::net::listen(&listener, 0).unwrap();
        let _waiting = UnixStream::connect(&busy).unwrap();
        let error = Client::new(&busy, options)
            .request(Request::Status {})
            .unwrap_err();
        assert!(
            matches!(&error, ClientError::Unavailable { last, .. }
                if matches!(**last, ClientError::Connect { .. })),
            "{error:?}"
        );
    }
}

/// Pinned `quiesce` (decision `protocol/v1-quiesce-pinned-pidfd`) against a scripted manager that runs in
/// this test process: the pinned peer is the test itself and never exits
/// (pidfd on Linux, the polled PID on other Unix).
#[cfg(unix)]
mod quiesce {
    use std::time::{Duration, Instant};

    use super::{TestServer, options};
    use crate::common::Peer;
    use wlr_control::{
        client::{Client, ClientError},
        protocol::{ClientFrame, ErrorBody, ErrorCode, Offer, Reply, Request, ServerFrame},
    };

    fn quiesced(id: u64, from_revision: u64, revision: u64) -> ServerFrame {
        ServerFrame::Result {
            id,
            reply: Reply::Quiesced {
                state_present: true,
                from_revision,
                revision,
            },
        }
    }

    /// Serves one quiesce: offer, exactly one matching accept, then `result`.
    fn serve(result: ServerFrame) -> TestServer {
        TestServer::spawn(1, move |_, peer| {
            peer.handshake(&[]);
            let (id, request) = peer.request();
            assert_eq!(request, Request::Quiesce {});
            peer.send(&ServerFrame::Offer {
                id,
                offer: Offer {
                    token: 9,
                    meaning: "quiesce-request".into(),
                },
            });
            assert!(matches!(
                peer.read(),
                Some(ClientFrame::Accept { id: accept, token: 9 }) if accept == id
            ));
            let mut result = result.clone();
            if let ServerFrame::Result { id: reply_id, .. } = &mut result {
                *reply_id = id;
            }
            peer.send(&result);
            assert!(peer.read().is_none(), "nothing after the result");
        })
    }

    #[test]
    fn a_quiesced_result_without_the_pinned_process_exit_is_not_certified() {
        let server = serve(quiesced(0, 8, 9));
        let client = Client::new(&server.socket, options());
        let began = Instant::now();
        let error = client
            .quiesce(began + Duration::from_millis(400))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ClientError::NotQuiesced("manager did not exit before the deadline")
            ),
            "{error:?}"
        );
        assert!(began.elapsed() >= Duration::from_millis(400));
        assert_eq!(server.finish(), 1, "accept is never retried");
    }

    #[test]
    fn an_invalid_revision_transition_is_not_certified() {
        let server = serve(quiesced(0, 8, 10));
        let client = Client::new(&server.socket, options());
        let error = client
            .quiesce(Instant::now() + Duration::from_secs(3))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ClientError::NotQuiesced("invalid quiesce revision transition")
            ),
            "{error:?}"
        );
        assert_eq!(server.finish(), 1);
    }

    /// Serves one quiesce up to `accept`; then `after_accept` runs on the
    /// connection (send the result late, or hold it open silently).
    fn serve_accepted(after_accept: impl Fn(u64, &mut Peer) + Send + 'static) -> TestServer {
        TestServer::spawn(1, move |_, peer| {
            peer.handshake(&[]);
            let (id, request) = peer.request();
            assert_eq!(request, Request::Quiesce {});
            peer.send(&ServerFrame::Offer {
                id,
                offer: Offer {
                    token: 9,
                    meaning: "quiesce-request".into(),
                },
            });
            assert!(matches!(
                peer.read(),
                Some(ClientFrame::Accept { id: accept, token: 9 }) if accept == id
            ));
            after_accept(id, peer);
        })
    }

    /// Live 2026-11-23 13:34: an accepted Shared quiesce whose durable save
    /// stalled on a loaded disk answered after the client's per-reply cap;
    /// the client reported the result "lost" and the unit failed. The
    /// result is awaited for the whole deadline (here the cap is 100 ms, the
    /// result comes at 400 ms): it arrives, and only the pinned process (this
    /// test, which never exits) keeps the stop uncertified.
    #[test]
    fn a_slow_result_after_accept_is_awaited_until_the_deadline() {
        let server = serve_accepted(|id, peer| {
            std::thread::sleep(Duration::from_millis(400));
            peer.send(&quiesced(id, 8, 9));
            assert!(peer.read().is_none(), "nothing after the result");
        });
        let mut options = options();
        options.quiesce_wait = Duration::from_millis(100);
        let client = Client::new(&server.socket, options);
        let began = Instant::now();
        let error = client
            .quiesce(began + Duration::from_millis(1500))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ClientError::NotQuiesced("manager did not exit before the deadline")
            ),
            "the late result was received: {error:?}"
        );
        assert_eq!(server.finish(), 1);
    }

    /// A manager still retiring when the deadline runs out (alive, no result
    /// yet) is not certified, and is not reported as a lost result.
    #[test]
    fn a_manager_still_retiring_at_the_deadline_is_not_a_lost_result() {
        let server = serve_accepted(|_, peer| {
            assert!(peer.read().is_none(), "the client gives up and closes");
        });
        let client = Client::new(&server.socket, options());
        let began = Instant::now();
        let error = client
            .quiesce(began + Duration::from_millis(400))
            .unwrap_err();
        assert!(
            matches!(
                error,
                ClientError::NotQuiesced(
                    "manager accepted quiesce and is still retiring at the deadline; not certified"
                )
            ),
            "{error:?}"
        );
        assert!(began.elapsed() >= Duration::from_millis(400));
        assert_eq!(server.finish(), 1);
    }

    #[test]
    fn a_refusal_keeps_its_code_and_sends_no_accept() {
        let server = TestServer::spawn(1, |_, peer| {
            peer.handshake(&[]);
            let (id, _) = peer.request();
            peer.send(&ServerFrame::Error {
                id: Some(id),
                error: ErrorBody::new(
                    ErrorCode::NotSupported,
                    "Shared quiesce requires attested current service ExecStop",
                ),
            });
            assert!(peer.read().is_none(), "no accept after a refusal");
        });
        let client = Client::new(&server.socket, options());
        match client
            .quiesce(Instant::now() + Duration::from_secs(3))
            .unwrap_err()
        {
            ClientError::Refused(error) => assert_eq!(error.code, ErrorCode::NotSupported),
            other => panic!("{other:?}"),
        }
        assert_eq!(server.finish(), 1);
    }
}
