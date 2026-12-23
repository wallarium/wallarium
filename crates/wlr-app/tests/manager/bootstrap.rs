//! CPU-only bootstrap lifecycle controls; no renderer or native audio starts.
use super::*;
use crate::manager::DescriptorError;
use std::os::unix::net::UnixDatagram;

fn exercise(run: impl FnOnce(&WorkerControl) -> Result<()>) -> (Result<()>, Value) {
    let (result, event) = exercise_receipt(run);
    assert_eq!(event["clean"], true);
    (result, event)
}

fn exercise_receipt(run: impl FnOnce(&WorkerControl) -> Result<()>) -> (Result<()>, Value) {
    let (stream, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let result = run_worker(
        stream,
        Ticket {
            request: 7,
            connection: 8,
        },
        wlr_platform::StopToken::default(),
        true,
        true,
        run,
    );
    // run_worker returned only after the actual control thread flushed and
    // joined; EOF independently verifies that it released its socket owner.
    let mut bytes = Vec::new();
    peer.take(4097).read_to_end(&mut bytes).unwrap();
    assert!(bytes.len() <= 4096 && bytes.ends_with(b"\n"));
    let last = bytes[..bytes.len() - 1]
        .split(|byte| *byte == b'\n')
        .next_back();
    let event: Value = serde_json::from_slice(last.unwrap()).unwrap();
    assert_eq!(event["event"], "retired");
    assert_eq!(event["request"], 7);
    assert_eq!(event["connection"], 8);
    (result, event)
}

#[test]
fn worker_starts_with_the_managers_desktop_mute() {
    let (result, _) = exercise(|control| {
        assert!(control.desktop_muted());
        assert!(!control.desktop_paused());
        Ok(())
    });
    result.unwrap();
}

#[test]
fn bootstrap_failure_is_bounded_and_reported_before_control_owner_joins() {
    let (result, event) = exercise(|control| {
        assert!(control.controller_audio());
        bail!("injected bootstrap: {}", "x".repeat(3000))
    });
    assert!(result.is_err());
    assert_eq!(event["ok"], false);
    let error = event["error"].as_str().unwrap();
    assert!(error.starts_with("injected bootstrap: "));
    assert_eq!(error.len(), 1024);
}

/// A worker asked to stop while it prepares ends as asked, with exit code 0:
/// a stop of the service counts any other code against the cleanup. A refusal
/// of the wallpaper, an interruption nobody asked for and a cleanup in doubt
/// stay failures.
#[test]
fn a_preparation_cut_short_by_a_stop_request_ends_as_asked() {
    use wlr_video::VideoError;

    let cancelled = || Err(VideoError::Cancelled.into());
    // As a source that keeps its failure only as text.
    let told = |control: &WorkerControl| {
        control.preparation_interrupted();
        Err(anyhow::anyhow!("media preparation cancelled"))
    };
    type Run = Box<dyn FnOnce(&WorkerControl) -> Result<()>>;
    let cases: [(&str, bool, Run, bool); 5] = [
        ("cancelled", true, Box::new(move |_| cancelled()), true),
        ("told by the source", true, Box::new(told), true),
        ("nobody asked", false, Box::new(move |_| cancelled()), false),
        (
            "refused",
            true,
            Box::new(|_| Err(VideoError::Unreadable("moov atom not found".into()).into())),
            false,
        ),
        (
            "left running",
            true,
            Box::new(|_| {
                crate::cleanup::finish(
                    Err(VideoError::Cancelled.into()),
                    Err(VideoError::Cleanup("decoder deadline".into()).into()),
                )
            }),
            false,
        ),
    ];
    for (what, asked, run, requested) in cases {
        let (result, event) = exercise(|control| {
            if asked {
                control.stop_token().stop();
            }
            run(control)
        });
        assert_eq!(result.is_ok(), requested, "{what}: {result:?}");
        assert_eq!(event["ok"], requested, "{what}");
    }
    let (result, event) = exercise_receipt(|control| {
        control.stop_token().stop();
        control.native_retiring();
        control.factory_enter()?;
        Err(VideoError::Cancelled.into())
    });
    assert!(result.is_err(), "its surface did not say goodbye");
    assert_eq!(event["clean"], false);
}

#[test]
fn partial_clock_reader_is_joined_and_socket_released_on_bootstrap_failure() {
    let (socket, peer) = UnixDatagram::pair().unwrap();
    let (result, event) = exercise(|control| {
        let identity =
            crate::managed_audio::ipc::Identity::new(7, "0123456789abcdef0123456789abcdef")?;
        let _reader =
            crate::manager::audio_clock_reader::Reader::spawn(socket, identity, control.clone())?;
        bail!("injected failure after clock reader creation")
    });
    assert!(result.is_err());
    assert_eq!(event["ok"], false);
    assert_eq!(
        event["error"],
        "injected failure after clock reader creation"
    );
    assert!(peer.send(b"x").is_err(), "owned reader endpoint leaked");
}

#[test]
fn successful_clock_reader_completion_keeps_clean_retirement_and_joins() {
    let (socket, peer) = UnixDatagram::pair().unwrap();
    let (result, event) = exercise(|control| {
        let identity =
            crate::managed_audio::ipc::Identity::new(7, "0123456789abcdef0123456789abcdef")?;
        crate::manager::audio_clock_reader::Reader::spawn(socket, identity, control.clone())?
            .finish()
    });
    result.unwrap();
    assert_eq!(event["ok"], true);
    assert_eq!(event["error"], Value::Null);
    assert!(peer.send(b"x").is_err(), "completed reader endpoint leaked");
}

/// `wallpaper-sound` changes the volume and mute the process plays at,
/// next to desktop mute (decision `audio/sound-belongs-to-wallpaper`).
#[test]
fn wallpaper_sound_command_changes_the_process_playback() {
    let (control, _events) = WorkerControl::channel(
        Ticket {
            request: 7,
            connection: 8,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control.init_wallpaper_sound(40, true);
    assert!(control.playback_muted());
    assert_eq!(control.wallpaper_gain(), 0.4);
    let sound = |sound: Value| json!({"command":"wallpaper-sound","sequence":1,"confirmation":1,"sound":sound});
    control
        .command_for_test(&sound(json!({"volume":70,"mute":false})))
        .unwrap();
    assert!(!control.playback_muted());
    assert_eq!(control.wallpaper_gain(), 0.7);
    for invalid in [
        json!({"volume":0,"mute":false}),
        json!({"volume":101,"mute":false}),
        json!({"volume":50}),
        json!({"volume":50,"mute":false,"sink":"x"}),
    ] {
        assert!(
            control.command_for_test(&sound(invalid.clone())).is_err(),
            "{invalid}"
        );
    }
    assert_eq!(control.wallpaper_gain(), 0.7);
}

/// A fake engine that takes its bootstrap the way `manager worker` does: one
/// non-peek `recvmsg` of the first byte collects the descriptors sent with
/// the frame. It saves what it was given to `endpoint-<pid>.json` in `root`:
/// the descriptor count, what its stdin is, the bootstrap, and for an audio
/// endpoint its socket type and the datagram waiting in it.
#[cfg(target_os = "linux")]
pub(super) fn endpoint_recording_engine(root: &std::path::Path) -> File {
    use std::os::unix::fs::PermissionsExt;
    let path = root.join("endpoint-engine");
    let script = "#!/usr/bin/python3\n\
         import json, os, socket, sys\n\
         args = sys.argv[1:]\n\
         path = args[args.index('--connect') + 1]\n\
         token = args[args.index('--token') + 1]\n\
         s = socket.socket(socket.AF_UNIX)\n\
         s.connect(path)\n\
         s.sendall((json.dumps({'token': token, 'pid': os.getpid()}) + '\\n').encode())\n\
         first, fds, _, _ = socket.recv_fds(s, 1, 4)\n\
         f = s.makefile('rb')\n\
         note = {'fds': len(fds), 'stdin': os.readlink('/proc/self/fd/0'),\n\
         \x20       'bootstrap': json.loads(first + f.readline())}\n\
         if fds:\n\
         \x20   e = socket.socket(fileno=fds[0])\n\
         \x20   note['datagram'] = e.type == socket.SOCK_DGRAM\n\
         \x20   e.settimeout(5)\n\
         \x20   note['received'] = e.recv(64).decode()\n\
         out = os.path.join(@ROOT@, 'endpoint-%d.json' % os.getpid())\n\
         open(out + '.tmp', 'w').write(json.dumps(note))\n\
         os.rename(out + '.tmp', out)\n\
         for line in f:\n\
         \x20   if b'\"stop\"' in line:\n\
         \x20       break\n"
        .replace("@ROOT@", &format!("{:?}", root.to_str().unwrap()));
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    File::open(&path).unwrap()
}

/// Launches one Scene worker of `fixture` through `launch_worker` with the
/// given audio endpoint and returns what the fake engine recorded.
#[cfg(target_os = "linux")]
fn launch_recorded(
    fixture: &mut super::tests::Fixture,
    hosted: bool,
    receiver: Option<UnixDatagram>,
) -> Result<Value> {
    let assignment = fixture.scene_assignment("A");
    fixture.install(vec![assignment.clone()]);
    let server = &mut fixture.server;
    server.engine = endpoint_recording_engine(&fixture.root);
    let ticket = Ticket {
        request: 41,
        connection: 0,
    };
    let token = "0123456789abcdef0123456789abcdef";
    server.recovery.register(&assignment, ticket)?;
    let config = Config {
        assignments: vec![assignment.clone()],
    };
    let message = json!({"config":serde_json::from_slice::<Value>(&config.encode()?)?,
        "audio":crate::config::WallpaperAudio::default().value(),
        "request":ticket.request,"connection":ticket.connection,"controller_audio":hosted,
        "audio_endpoint":hosted.then_some(token)});
    let (worker, resume) = server.launch_worker(
        &assignment,
        ticket,
        token,
        message,
        receiver,
        owned_scope::LaunchSource::Exec,
    )?;
    assert!(
        resume.position.is_zero() && resume.layers.is_none(),
        "new content"
    );
    let path = fixture
        .root
        .join(format!("endpoint-{}.json", worker.owned.id()));
    fixture.server.candidates.insert("A".into(), worker);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "the engine recorded no bootstrap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

/// The audio endpoint travels with the bootstrap over the control socket
/// (issue #6): stdin is `/dev/null`, exactly one descriptor arrives with the
/// first byte, and it is the working clock socket.
#[cfg(target_os = "linux")]
#[test]
fn hosted_launch_sends_the_audio_endpoint_with_the_bootstrap() {
    let mut fixture = super::tests::Fixture::new();
    let (clock, receiver) = UnixDatagram::pair().unwrap();
    clock.send(b"clock").unwrap();
    let note = launch_recorded(&mut fixture, true, Some(receiver)).unwrap();
    assert_eq!(note["stdin"], "/dev/null", "{note}");
    assert_eq!(note["fds"], 1, "{note}");
    assert_eq!(note["datagram"], true, "{note}");
    assert_eq!(note["received"], "clock", "{note}");
    assert_eq!(note["bootstrap"]["controller_audio"], true, "{note}");
}

#[cfg(target_os = "linux")]
#[test]
fn launch_without_hosted_audio_sends_no_descriptor() {
    let mut fixture = super::tests::Fixture::new();
    let note = launch_recorded(&mut fixture, false, None).unwrap();
    assert_eq!(note["stdin"], "/dev/null", "{note}");
    assert_eq!(note["fds"], 0, "{note}");
}

/// An endpoint without `controller_audio` in the bootstrap (or the reverse)
/// is the manager's own inconsistency: refused before any process starts.
#[cfg(target_os = "linux")]
#[test]
fn launch_refuses_an_endpoint_that_disagrees_with_the_bootstrap() {
    for (hosted, receiver) in [(false, Some(UnixDatagram::pair().unwrap().1)), (true, None)] {
        let mut fixture = super::tests::Fixture::new();
        let error = launch_recorded(&mut fixture, hosted, receiver).unwrap_err();
        assert!(format!("{error:#}").contains("audio endpoint"), "{error:#}");
        assert!(fixture.server.candidates.is_empty());
    }
}

// The bootstrap wire: the endpoint rides on the frame's first byte.

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

fn bootstrap_frame(hosted: bool, padding: usize) -> Vec<u8> {
    encode_frame(
        &json!({"controller_audio":hosted,"audio_endpoint":hosted.then_some(TOKEN),
            "padding":"p".repeat(padding)}),
        WORKER_BOOTSTRAP_BYTES,
    )
    .unwrap()
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// What a worker reads from `peer` as its bootstrap.
fn take_bootstrap(peer: &mut UnixStream) -> Result<(Value, Vec<OwnedFd>)> {
    receive_descriptor_frame_until(peer, DescriptorFrame::Bootstrap, soon(), None)
}

/// The refusal the bootstrap's [`crate::manager::audio_endpoint`] gives, as its typed error.
fn refusal(input: &Value, descriptors: Vec<OwnedFd>) -> DescriptorError {
    let error = bootstrap_audio_endpoint(input, TOKEN, descriptors).unwrap_err();
    *error
        .downcast_ref::<DescriptorError>()
        .unwrap_or_else(|| panic!("untyped refusal: {error:#}"))
}

/// The bootstrap's clock endpoint, as the worker takes it.
fn bootstrap_audio_endpoint(
    input: &Value,
    token: &str,
    descriptors: Vec<OwnedFd>,
) -> Result<Option<UnixDatagram>> {
    crate::manager::audio_endpoint(DescriptorFrame::Bootstrap, input, token, descriptors)
}

/// A sender other than the manager's: `frame` with all of `descriptors`.
fn send_with_descriptors(
    stream: &UnixStream,
    frame: &[u8],
    descriptors: &[std::os::fd::BorrowedFd<'_>],
) {
    use rustix::net;
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
    let mut control = net::SendAncillaryBuffer::new(&mut space);
    assert!(control.push(net::SendAncillaryMessage::ScmRights(descriptors)));
    let sent = net::sendmsg(
        stream,
        &[std::io::IoSlice::new(frame)],
        &mut control,
        net::SendFlags::empty(),
    )
    .unwrap();
    assert_eq!(sent, frame.len());
}

#[test]
fn endpoint_arrives_with_the_bootstrap_and_works() {
    use std::os::fd::{AsFd, AsRawFd};
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (clock, endpoint) = UnixDatagram::pair().unwrap();
    crate::manager::write_bounded_with(
        &stream,
        &bootstrap_frame(true, 0),
        Some(endpoint.as_fd()),
        soon(),
    )
    .unwrap();
    drop(endpoint); // The manager keeps no copy.
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(input["controller_audio"], true);
    assert_eq!(descriptors.len(), 1);
    // Close-on-exec as it arrives: no exec child of the worker holds the clock.
    assert!(
        rustix::io::fcntl_getfd(&descriptors[0])
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", "test -d /dev/fd && test ! -e \"/dev/fd/$1\"", "sh"])
        .arg(descriptors[0].as_raw_fd().to_string())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "an exec child retained the clock endpoint"
    );
    let socket = bootstrap_audio_endpoint(&input, TOKEN, descriptors)
        .unwrap()
        .expect("hosted audio endpoint");
    clock.send(b"tick").unwrap();
    let mut buffer = [0; 8];
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let count = socket.recv(&mut buffer).unwrap();
    assert_eq!(&buffer[..count], b"tick");
}

#[test]
fn bootstrap_without_hosted_audio_has_no_endpoint() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    crate::manager::write_bounded(&stream, &bootstrap_frame(false, 0), soon()).unwrap();
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert!(descriptors.is_empty());
    assert!(
        bootstrap_audio_endpoint(&input, TOKEN, descriptors)
            .unwrap()
            .is_none()
    );
}

#[test]
fn hosted_bootstrap_without_its_endpoint_is_refused() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    crate::manager::write_bounded(&stream, &bootstrap_frame(true, 0), soon()).unwrap();
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(
        refusal(&input, descriptors),
        DescriptorError::Missing(DescriptorFrame::Bootstrap)
    );
}

#[test]
fn hosted_bootstrap_with_two_descriptors_is_refused() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (_clock, endpoint) = UnixDatagram::pair().unwrap();
    let (_other, second) = UnixDatagram::pair().unwrap();
    send_with_descriptors(
        &stream,
        &bootstrap_frame(true, 0),
        &[endpoint.as_fd(), second.as_fd()],
    );
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(
        refusal(&input, descriptors),
        DescriptorError::Extra(DescriptorFrame::Bootstrap, 2)
    );
}

#[test]
fn more_descriptors_than_room_are_refused_as_truncated() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    // Well past the room for two (alignment may leave space for a few more).
    let pairs: Vec<_> = (0..16).map(|_| UnixDatagram::pair().unwrap()).collect();
    let descriptors: Vec<_> = pairs.iter().map(|(_, end)| end.as_fd()).collect();
    send_with_descriptors(&stream, &bootstrap_frame(true, 0), &descriptors);
    let error = take_bootstrap(&mut peer).unwrap_err();
    assert_eq!(
        error.downcast_ref::<DescriptorError>(),
        Some(&DescriptorError::Truncated(DescriptorFrame::Bootstrap)),
        "{error:#}"
    );
}

#[test]
fn descriptor_without_hosted_audio_is_refused() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (_clock, endpoint) = UnixDatagram::pair().unwrap();
    crate::manager::write_bounded_with(
        &stream,
        &bootstrap_frame(false, 0),
        Some(endpoint.as_fd()),
        soon(),
    )
    .unwrap();
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(
        refusal(&input, descriptors),
        DescriptorError::Unexpected(DescriptorFrame::Bootstrap, 1)
    );
}

#[test]
fn endpoint_that_is_not_a_datagram_socket_is_refused() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (_other, not_datagram) = UnixStream::pair().unwrap();
    crate::manager::write_bounded_with(
        &stream,
        &bootstrap_frame(true, 0),
        Some(not_datagram.as_fd()),
        soon(),
    )
    .unwrap();
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(
        refusal(&input, descriptors),
        DescriptorError::NotDatagram(DescriptorFrame::Bootstrap)
    );
}

#[test]
fn endpoint_with_a_wrong_nonce_is_refused() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (_clock, endpoint) = UnixDatagram::pair().unwrap();
    crate::manager::write_bounded_with(
        &stream,
        &bootstrap_frame(true, 0),
        Some(endpoint.as_fd()),
        soon(),
    )
    .unwrap();
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    let error = bootstrap_audio_endpoint(&input, "fedcba9876543210fedcba9876543210", descriptors)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("clock bootstrap nonce mismatch"),
        "{error:#}"
    );
}

/// A descriptor that did not come with the bootstrap's first byte is never
/// the endpoint: the bootstrap counts as without one, and the plain reads of
/// later frames let the kernel close it.
#[test]
fn descriptor_after_the_first_byte_is_not_an_endpoint() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let (clock, endpoint) = UnixDatagram::pair().unwrap();
    crate::manager::write_bounded(&stream, &bootstrap_frame(true, 0), soon()).unwrap();
    crate::manager::write_bounded_with(
        &stream,
        b"{\"command\":\"desktop-pause\"}\n",
        Some(endpoint.as_fd()),
        soon(),
    )
    .unwrap();
    drop(endpoint);
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    assert_eq!(
        refusal(&input, descriptors),
        DescriptorError::Missing(DescriptorFrame::Bootstrap)
    );
    assert_eq!(
        receive(&mut peer, WORKER_COMMAND_BYTES).unwrap()["command"],
        "desktop-pause"
    );
    assert!(clock.send(b"x").is_err(), "the late descriptor stayed open");
}

/// A bootstrap larger than the socket buffers leaves in several sends; the
/// endpoint still arrives with its first byte, exactly once.
#[test]
fn endpoint_survives_a_bootstrap_sent_in_parts() {
    use std::os::fd::AsFd;
    let (stream, mut peer) = UnixStream::pair().unwrap();
    rustix::net::sockopt::set_socket_send_buffer_size(&stream, 4096).unwrap();
    rustix::net::sockopt::set_socket_recv_buffer_size(&peer, 4096).unwrap();
    let (clock, endpoint) = UnixDatagram::pair().unwrap();
    let padding = 256 * 1024;
    let writer = std::thread::spawn(move || {
        crate::manager::write_bounded_with(
            &stream,
            &bootstrap_frame(true, padding),
            Some(endpoint.as_fd()),
            soon(),
        )
        .map(|()| stream)
    });
    let (input, descriptors) = take_bootstrap(&mut peer).unwrap();
    let _stream = writer.join().unwrap().unwrap();
    assert_eq!(input["padding"].as_str().unwrap().len(), padding);
    let socket = bootstrap_audio_endpoint(&input, TOKEN, descriptors)
        .unwrap()
        .expect("hosted audio endpoint");
    clock.send(b"tick").unwrap();
    let mut buffer = [0; 8];
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let count = socket.recv(&mut buffer).unwrap();
    assert_eq!(&buffer[..count], b"tick");
}
