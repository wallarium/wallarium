use std::{io::Read as _, sync::mpsc};

use super::super::art::tests::TempDir;
use super::*;
use crate::media::Snapshot;
use zbus::zvariant::{Array, Dict, ObjectPath};

const NAME: &str = "org.mpris.MediaPlayer2.alpha";
const OLD: &str = ":1.4";
const NEW: &str = ":1.5";
const COVER_TEST_WAIT: Duration = Duration::from_secs(15);

#[test]
fn closing_mpris_detaches_a_stuck_observer_at_the_deadline() {
    let (stop, mut peer) = UnixStream::pair().unwrap();
    let (release, blocked) = mpsc::channel::<()>();
    let (observed, eof) = mpsc::channel();
    let worker = thread::spawn(move || {
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        observed.send(()).unwrap();
        let _ = blocked.recv();
    });
    let source = Source::with_thread(stop, worker);
    let (report, outcome) = mpsc::channel();
    let bound = crate::thread_stop::OBSERVER_CLOSE_BOUND;
    thread::spawn(move || {
        let start = Instant::now();
        let detached = source.close(start + bound);
        let _ = report.send((detached, start.elapsed()));
    });

    let limit = bound + Duration::from_secs(1);
    let result = outcome.recv_timeout(limit);
    drop(release);
    let (detached, elapsed) = result.expect("MPRIS close is bounded");
    assert!(detached);
    assert!((bound..limit).contains(&elapsed), "{elapsed:?}");
    eof.recv_timeout(Duration::from_secs(1))
        .expect("closing the stop socket wakes its peer");
}

#[test]
fn oversized_player_body_is_bounded_before_buffering() {
    use std::{os::unix::net::UnixListener, process::Command};

    const OBSERVER: &str = "WALLARIUM_TEST_MPRIS_OBSERVER";
    if std::env::var_os(OBSERVER).is_some() {
        let result = zbus::block_on(future::or(
            async {
                let mut core = Core::default();
                let mut backoff = CALL_LIMIT;
                observe(
                    &mut core,
                    &Slot::default(),
                    Waker::noop(),
                    &mut None,
                    &mut None,
                    &mut backoff,
                )
                .await
            },
            async {
                Timer::after(Duration::from_secs(6)).await;
                bail!("observer stayed connected")
            },
        ));
        let error = result.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<zbus::Error>(), Some(zbus::Error::InputOutput(error))
                if error.kind() == io::ErrorKind::InvalidData),
            "{error:#}"
        );
        return;
    }

    // Use the normal session observer with a private bus address in the child.
    let directory = TempDir::new();
    let path = directory.path().join("bus");
    let listener = Async::new(UnixListener::bind(&path).unwrap()).unwrap();
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut observer = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::oversized_player_body_is_bounded_before_buffering"),
        ])
        .env(OBSERVER, "1")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", path.display()),
        )
        .spawn()
        .unwrap();
    let result = zbus::block_on(future::or(
        async {
            let (socket, _) = listener.accept().await?;
            serve_body_limit_test(socket).await
        },
        async {
            Timer::after(Duration::from_secs(4)).await;
            bail!("observer did not close the socket after the oversized header")
        },
    ));
    let status = observer.wait().unwrap();
    result.unwrap();
    assert!(status.success());
}

#[test]
fn unsupported_bus_transport_disables_media_without_reconnecting() {
    use std::{net::TcpListener, process::Command};

    const OBSERVER: &str = "WALLARIUM_TEST_MPRIS_UNSUPPORTED_TRANSPORT";
    if std::env::var_os(OBSERVER).is_some() {
        let slot = Slot::default();
        let stopped = zbus::block_on(future::or(
            async {
                Timer::after(Duration::from_secs(2)).await;
                false
            },
            async {
                watch(&slot, Waker::noop(), None).await;
                true
            },
        ));
        assert!(stopped, "observer kept retrying an unsupported transport");
        let slot = slot.lock().expect("MPRIS snapshot poisoned");
        let update = &slot.as_ref().expect("observer did not publish").update;
        assert_eq!(update.snapshot, Snapshot::default());
        assert!(update.thumbnail.is_none());
        assert!(update.previous_thumbnail_id.is_none());
        return;
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let address = format!("tcp:host=127.0.0.1,port={port}");
    let (_, module) = module_path!().split_once("::").unwrap();
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::unsupported_bus_transport_disables_media_without_reconnecting"),
            "--nocapture",
        ])
        .env(OBSERVER, "1")
        .env("DBUS_SESSION_BUS_ADDRESS", &address)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        result.status.success(),
        "{}\n{stderr}",
        String::from_utf8_lossy(&result.stdout),
    );
    let warnings: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("manager MPRIS:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{stderr}");
    assert!(warnings[0].contains("Unix session bus socket"), "{stderr}");
    assert!(!stderr.contains(&address), "{stderr}");
    assert!(matches!(
        listener.accept(),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock
    ));
}

async fn serve_body_limit_test(mut socket: Async<UnixStream>) -> Result<()> {
    use futures_lite::io::{AsyncReadExt, AsyncWriteExt};
    use zbus::connection::{
        Socket,
        socket::{ReadHalf, WriteHalf},
    };

    async fn auth_line(socket: &mut Async<UnixStream>) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let mut byte = [0];
        while byte[0] != b'\n' {
            socket.read_exact(&mut byte).await?;
            line.push(byte[0]);
        }
        Ok(line)
    }

    async fn call(socket: &mut impl ReadHalf, member: &str) -> Result<Message> {
        let message = socket
            .receive_message(0, &mut Vec::new(), &mut Vec::new())
            .await?;
        assert_eq!(message.header().member().unwrap().as_str(), member);
        Ok(message)
    }

    assert!(
        auth_line(&mut socket)
            .await?
            .starts_with(b"\0AUTH EXTERNAL ")
    );
    socket
        .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
        .await?;
    let mut line = auth_line(&mut socket).await?;
    if line == b"NEGOTIATE_UNIX_FD\r\n" {
        socket.write_all(b"AGREE_UNIX_FD\r\n").await?;
        line = auth_line(&mut socket).await?;
    }
    assert_eq!(line, b"BEGIN\r\n");
    let (mut read, mut write) = socket.split().take();
    let hello = call(&mut read, "Hello").await?;
    write
        .send_message(&Message::method_return(&hello.header())?.build(&":1.42")?)
        .await?;
    for _ in 0..3 {
        let subscribe = call(&mut read, "AddMatch").await?;
        write
            .send_message(&Message::method_return(&subscribe.header())?.build(&())?)
            .await?;
    }
    let list = call(&mut read, "ListNames").await?;

    const LIMIT: usize = 256 * 1024;
    const HEADER: usize = 16;
    let player_signal = |len| {
        let values = Properties::from([("Extra", Value::Array(Array::from(vec![0u8; len])))]);
        Message::signal(PATH, PROPERTIES, "PropertiesChanged")?
            .sender(OLD)?
            .endian(zbus::zvariant::Endian::Big)
            .build(&(PLAYER, values, Vec::<&str>::new()))
    };
    let overhead = player_signal(0)?.body().len();
    let at_limit = player_signal(LIMIT - overhead)?;
    assert_eq!(at_limit.body().len(), LIMIT);
    write.send_message(&at_limit).await?;

    let mut names = vec![BUS; LIMIT / BUS.len()];
    names.push(NAME);
    let list_reply = Message::method_return(&list.header())?
        .sender(BUS)?
        .build(&names)?;
    assert!(list_reply.body().len() > LIMIT);
    write.send_message(&list_reply).await?;
    // The following request proves both messages passed the reader in order.
    call(&mut read, "GetNameOwner").await?;

    let mut oversized: [u8; HEADER] = at_limit.data()[..HEADER].try_into()?;
    oversized[4..8].copy_from_slice(&u32::try_from(LIMIT + 1)?.to_be_bytes());
    let mut sent = 0;
    while sent < HEADER {
        let written = write.sendmsg(&oversized[sent..], &[]).await?;
        assert_ne!(written, 0);
        sent += written;
    }
    // The byte count bounds what the observer can consume before closing.
    assert_eq!(sent, HEADER);
    // zbus reports end of stream as BrokenPipe.
    let eof = read.recvmsg(&mut [0]).await;
    assert!(
        matches!(&eof, Err(error) if error.kind() == io::ErrorKind::BrokenPipe),
        "{eof:?}"
    );
    Ok(())
}

fn metadata(entries: impl IntoIterator<Item = (&'static str, Value<'static>)>) -> Value<'static> {
    let mut dict = Dict::new(&Signature::Str, &Signature::Variant);
    for (key, value) in entries {
        dict.append(Value::from(key), Value::Value(Box::new(value)))
            .unwrap();
    }
    Value::Dict(dict)
}

fn values(title: &str) -> PlayerValues {
    PlayerValues {
        status: Some(Playback::Playing),
        metadata: Some(Metadata {
            title: title.into(),
            length: Some(Duration::from_secs(90)),
            ..Metadata::default()
        }),
        ..PlayerValues::default()
    }
}

fn cover_values(title: &str, path: &Path) -> PlayerValues {
    let mut values = values(title);
    values.metadata.as_mut().unwrap().art_url = Some(format!("file://{}", path.display()));
    values
}

/// The observe loop's wake deadline with discovery settled, a position read
/// in flight and no cover loads: only the core's own timers remain.
fn loop_wake(core: &Core) -> Option<Instant> {
    core.observer_wake_by(None, true, [None, None])
}

fn appear(core: &mut Core, now: Instant) -> Read {
    core.event(
        Event::Enumerated {
            name: NAME,
            owner: OLD,
        },
        now,
    )
    .unwrap()
}

#[test]
fn decodes_metadata_arrays_object_path_and_signed_length_from_variants() {
    let input = Properties::from([
        ("PlaybackStatus", Value::from("Playing")),
        (
            "Metadata",
            metadata([
                (
                    "mpris:trackid",
                    Value::ObjectPath(ObjectPath::try_from("/track/one").unwrap()),
                ),
                ("xesam:title", Value::from(" Song ")),
                (
                    "xesam:artist",
                    Value::Array(Array::from(vec![" One ", "Two"])),
                ),
                ("xesam:album", Value::from("Album")),
                (
                    "xesam:albumArtist",
                    Value::Array(Array::from(vec!["Three", "Four"])),
                ),
                (
                    "xesam:genre",
                    Value::Array(Array::from(vec!["Jazz", "Soul"])),
                ),
                ("mpris:length", Value::I64(12_000_000)),
                ("mpris:artUrl", Value::from("file:///cover.png")),
                ("unknown", Value::Bool(true)),
            ]),
        ),
        ("Position", Value::I64(1_250_000)),
        ("Rate", Value::F64(1.5)),
        ("Volume", Value::Bool(true)),
    ]);
    // Exercise the same in-memory body decoding the adapter uses for GetAll.
    let message = Message::method_call(PATH, "Fake")
        .unwrap()
        .build(&input)
        .unwrap();
    let body = message.body();
    let decoded = decode(&body.deserialize::<Properties<'_>>().unwrap());
    assert_eq!(decoded.status, Some(Playback::Playing));
    assert_eq!(decoded.position, Some(Duration::from_millis(1250)));
    assert_eq!(decoded.rate, Some(1.5));
    let track = decoded.metadata.as_ref().unwrap();
    assert_eq!(track.track_id.as_deref(), Some("/track/one"));
    assert_eq!(track.length, Some(Duration::from_secs(12)));
    assert_eq!(track.art_url.as_deref(), Some("file:///cover.png"));

    let now = Instant::now();
    let mut core = Core::default();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: decoded,
        },
        now,
    );
    let snapshot = core.publication(now).unwrap().update.snapshot;
    assert_eq!(snapshot.properties.title, "Song");
    assert_eq!(snapshot.properties.artist, "One, Two");
    assert_eq!(snapshot.properties.album_title, "Album");
    assert_eq!(snapshot.properties.album_artist, "Three, Four");
    assert_eq!(snapshot.properties.genres, "Jazz, Soul");
    let timeline = snapshot.timeline.unwrap();
    assert_eq!(
        (timeline.position, timeline.duration, timeline.rate),
        (1.25, 12.0, 1.5)
    );
}

#[test]
fn decodes_only_string_cover_addresses_within_the_byte_limit() {
    for (wire_value, expected) in [
        (Value::I64(5), None),
        (
            Value::from("x".repeat(MAX_ART_URL_BYTES)),
            Some(MAX_ART_URL_BYTES),
        ),
        (Value::from("é".repeat(1 + MAX_ART_URL_BYTES / 2)), None),
    ] {
        let decoded = decode(&Properties::from([(
            "Metadata",
            metadata([("mpris:artUrl", wire_value)]),
        )]));
        assert_eq!(
            decoded.metadata.unwrap().art_url.as_deref().map(str::len),
            expected
        );
    }
}

#[test]
fn a_cover_for_a_superseded_url_cannot_publish_or_consume_an_id() {
    assert_superseded_cover_is_dropped("second.png");
}

#[test]
fn a_cover_for_a_superseded_track_at_the_same_url_cannot_publish_or_consume_an_id() {
    assert_superseded_cover_is_dropped("first.png");
}

fn assert_superseded_cover_is_dropped(second_filename: &str) {
    let directory = TempDir::new();
    let mut store = Store::open(directory.path()).unwrap();
    let now = Instant::now();
    let mut core = Core::default();
    let make_values = |title: &str, filename: &str, channel: u8| {
        let path = directory.path().join(filename);
        image::RgbaImage::from_pixel(2, 2, image::Rgba([channel, 0, 0, 255]))
            .save(&path)
            .unwrap();
        cover_values(title, &path)
    };

    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: make_values("First", "first.png", 127),
        },
        now,
    );
    let initial = core.publication(now).unwrap().update;
    assert_eq!(initial.snapshot.properties.title, "First");
    assert_eq!(initial.thumbnail, None);
    let (old_generation, old_cover) = load_pending_cover(&mut core);

    core.event(
        Event::Changed {
            owner: OLD,
            values: make_values("Second", second_filename, 255),
            invalidated: &[],
        },
        now,
    );
    let second = core.publication(now).unwrap().update;
    assert_eq!(second.snapshot.properties.title, "Second");
    assert!(second.revision > initial.revision);
    assert_eq!(second.thumbnail, None);

    core.art.reply(old_generation, old_cover, &mut store);
    assert!(core.publication(now).is_none());
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut store);
    let with_cover = core.publication(now).unwrap().update;
    assert!(with_cover.revision > second.revision);
    assert_eq!(with_cover.thumbnail.unwrap().id, 1);
    assert_eq!(with_cover.thumbnail.unwrap().colors[0], [255, 0, 0]);
    assert!(
        !serde_json::to_string(&with_cover)
            .unwrap()
            .contains("file://")
    );
}

#[test]
fn a_new_track_id_reloads_the_cover_at_the_same_url() {
    assert_cover_reloads(|track| Metadata {
        track_id: Some(format!("/track/{track}")),
        title: "Same title".into(),
        ..Metadata::default()
    });
}

#[test]
fn track_metadata_reloads_the_cover_at_the_same_url_without_a_track_id() {
    assert_cover_reloads(|track| Metadata {
        title: track.into(),
        ..Metadata::default()
    });
    assert_cover_reloads(|track| Metadata {
        artists: vec![track.into()],
        ..Metadata::default()
    });
    assert_cover_reloads(|track| Metadata {
        album: track.into(),
        ..Metadata::default()
    });
}

fn assert_cover_reloads(track: impl Fn(&str) -> Metadata) {
    let directory = TempDir::new();
    let mut store = Store::open(directory.path()).unwrap();
    let path = directory.path().join("cover.png");
    let save = |color| {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(&path)
            .unwrap();
    };
    let track_values = |name: &str| PlayerValues {
        status: Some(Playback::Playing),
        metadata: Some(Metadata {
            art_url: Some(format!("file://{}", path.display())),
            length: Some(Duration::from_secs(90)),
            ..track(name)
        }),
        ..PlayerValues::default()
    };
    let now = Instant::now();
    let mut core = Core::default();

    save([255, 0, 0, 255]);
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: track_values("First"),
        },
        now,
    );
    let (first_generation, first_cover) = load_pending_cover(&mut core);
    core.art.reply(first_generation, first_cover, &mut store);
    let red = core.publication(now).unwrap().update.thumbnail.unwrap();
    assert_eq!(red.colors[0], [255, 0, 0]);

    save([0, 0, 255, 255]);
    core.event(
        Event::Changed {
            owner: OLD,
            values: track_values("Second"),
            invalidated: &[],
        },
        now,
    );
    assert_eq!(core.publication(now).unwrap().update.thumbnail, Some(red));
    let (second_generation, second_cover) = load_pending_cover(&mut core);
    assert!(second_generation > first_generation);
    core.art.reply(second_generation, second_cover, &mut store);
    let updated = core.publication(now).unwrap();
    let blue = updated.update.thumbnail.unwrap();
    assert_ne!(blue.id, red.id);
    assert_eq!(blue.colors[0], [0, 0, 255]);

    let ticket = core
        .event(
            Event::Changed {
                owner: OLD,
                values: PlayerValues::default(),
                invalidated: &["Metadata"],
            },
            now,
        )
        .unwrap();
    core.event(
        Event::Reply {
            ticket,
            values: track_values("Second"),
        },
        now,
    );
    assert!(core.art.pending.is_none());
    assert_eq!(core.art.generation, second_generation);
    assert!(core.publication(now).is_none());

    let mut delivery = media::Delivery::default();
    delivery.receive(updated);
    delivery.pending(now).commit();

    core.event(
        Event::Changed {
            owner: OLD,
            values: track_values("First"),
            invalidated: &[],
        },
        now,
    );
    let changed = core.publication(now).unwrap();
    assert_eq!(changed.update.thumbnail, Some(blue));
    delivery.receive(changed);
    assert!(
        !delivery
            .pending(now)
            .events()
            .iter()
            .any(|event| { matches!(event, media::Event::Thumbnail { .. }) })
    );

    let (generation, same_png) = load_pending_cover(&mut core);
    assert!(generation > second_generation);
    core.art.reply(generation, same_png, &mut store);
    assert_eq!(core.art.thumbnail, Some(blue));
    assert!(core.publication(now).is_none());
}

#[test]
fn late_cover_rewrite_refreshes_current_track() {
    use std::{
        fs,
        sync::atomic::{AtomicUsize, Ordering},
    };

    let directory = TempDir::new();
    let path = directory.path().join("cover.png");
    let replacement = directory.path().join("replacement.png");
    let replace = |pixel| {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(pixel))
            .save(&replacement)
            .unwrap();
        fs::rename(&replacement, &path).unwrap();
    };
    let track_values = |title: &str, id: &str| {
        let mut values = cover_values(title, &path);
        values.metadata.as_mut().unwrap().track_id = Some(id.into());
        values
    };
    let reads = Arc::new(AtomicUsize::new(0));
    let load = {
        let reads = Arc::clone(&reads);
        Arc::new(move |path: &Path| {
            reads.fetch_add(1, Ordering::Relaxed);
            art::load(path)
        })
    };
    let (mut loader, tasks) = queued_cover_loader(directory.path(), load);
    let tick = |loader: &mut ArtLoader, core: &mut Core, at| {
        tick_cover_loader(loader, core, &tasks, at);
    };

    let mut core = Core::default();
    let red = [255, 0, 0, 255];
    let blue = [0, 0, 255, 255];
    replace(red);
    let first = Instant::now();
    let ticket = appear(&mut core, first);
    core.event(
        Event::Reply {
            ticket,
            values: track_values("A", "/track/a"),
        },
        first,
    );
    tick(&mut loader, &mut core, first);
    let cover_a = core.publication(first).unwrap().update.thumbnail.unwrap();

    let second = first + Duration::from_secs(1);
    core.event(
        Event::Changed {
            owner: OLD,
            values: track_values("B", "/track/b"),
            invalidated: &[],
        },
        second,
    );
    tick(&mut loader, &mut core, second);
    let track_b = core.publication(second).unwrap().update;
    assert_eq!(track_b.snapshot.properties.title, "B");
    assert_eq!(track_b.thumbnail, Some(cover_a));
    assert_eq!(
        art::read_thumbnail(directory.path(), cover_a.id)
            .unwrap()
            .rgba,
        red.repeat(4)
    );
    assert_eq!(reads.load(Ordering::Relaxed), 2);

    let unchanged_at = second + Duration::from_millis(250);
    tick(&mut loader, &mut core, unchanged_at);
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    assert!(core.publication(unchanged_at).is_none());

    replace(blue);
    let refreshed_at = second + Duration::from_millis(500);
    tick(&mut loader, &mut core, refreshed_at);
    let refreshed = core
        .publication(refreshed_at)
        .expect("the file rewrite must publish without an MPRIS signal")
        .update;
    assert_eq!(refreshed.snapshot.properties.title, "B");
    let cover_b = refreshed.thumbnail.unwrap();
    assert_ne!(cover_b.id, cover_a.id);
    assert_eq!(
        art::read_thumbnail(directory.path(), cover_b.id)
            .unwrap()
            .rgba,
        blue.repeat(4)
    );
    assert_eq!(reads.load(Ordering::Relaxed), 3);

    fs::copy(&path, &replacement).unwrap();
    fs::rename(&replacement, &path).unwrap();
    let identical_at = second + Duration::from_secs(1);
    tick(&mut loader, &mut core, identical_at);
    assert_eq!(reads.load(Ordering::Relaxed), 4);
    assert_eq!(core.art.thumbnail, Some(cover_b));
    assert!(core.publication(identical_at).is_none());

    let late_at = second + Duration::from_millis(2001);
    replace(red);
    tick(&mut loader, &mut core, late_at);
    assert_eq!(reads.load(Ordering::Relaxed), 4);
    assert_eq!(core.art.thumbnail, Some(cover_b));
    assert!(core.publication(late_at).is_none());
}

#[test]
fn slow_first_cover_read_keeps_refresh_window() {
    let directory = TempDir::new();
    let path = directory.path().join("cover.png");
    let (mut loader, tasks) = queued_cover_loader(directory.path(), Arc::new(art::load));
    let mut core = Core::default();
    replace_cover(&path, [255, 0, 0, 255]);

    // The old deadline has passed on both the observer and worker clocks.
    let ready_at = Instant::now();
    let changed_at = ready_at - Duration::from_millis(2100);
    let first = changed_at - Duration::from_secs(1);
    let ticket = appear(&mut core, first);
    core.event(
        Event::Reply {
            ticket,
            values: track_cover_values("A", "/track/a", &path),
        },
        first,
    );
    tick_cover_loader(&mut loader, &mut core, &tasks, first);
    let cover_a = core.publication(first).unwrap().update.thumbnail.unwrap();
    assert_eq!(cover_a.colors[0], [255, 0, 0]);

    core.event(
        Event::Changed {
            owner: OLD,
            values: track_cover_values("B", "/track/b", &path),
            invalidated: &[],
        },
        changed_at,
    );
    let track_b = core.publication(changed_at).unwrap().update;
    assert_eq!(track_b.snapshot.properties.title, "B");
    assert_eq!(track_b.thumbnail, Some(cover_a));
    loader.start_pending(&mut core.art, changed_at);
    let first_read = tasks.try_recv().unwrap();

    let rewrite_at = changed_at + Duration::from_millis(500);
    loader.start_pending(&mut core.art, rewrite_at);
    assert!(tasks.try_recv().is_err());
    assert_eq!(loader.refresh_due(&core.art), None);

    first_read
        .run(|| {
            // The file changes after the old image is read and before the reply is ready.
            replace_cover(&path, [0, 0, 255, 255]);
            ready_at
        })
        .unwrap()
        .notify();
    let observed_at = ready_at + Duration::from_millis(100);
    loader.expire(&mut core.art, observed_at);
    assert_eq!(core.art.thumbnail, Some(cover_a));
    assert!(core.publication(observed_at).is_none());

    let refresh_at = ready_at + Duration::from_millis(250);
    assert_eq!(loader.refresh_due(&core.art), Some(refresh_at));
    tick_cover_loader(&mut loader, &mut core, &tasks, refresh_at);
    let refreshed = core
        .publication(refresh_at)
        .expect("the scheduled check must publish the rewritten cover")
        .update;
    assert_eq!(refreshed.snapshot.properties.title, "B");
    let cover_b = refreshed.thumbnail.unwrap();
    assert_ne!(cover_b.id, cover_a.id);
    assert_eq!(cover_b.colors[0], [0, 0, 255]);
}

#[test]
fn track_change_that_switches_owner_opens_refresh_window() {
    let directory = TempDir::new();
    let path = directory.path().join("cover.png");
    let (mut loader, tasks) = queued_cover_loader(directory.path(), Arc::new(art::load));
    let mut core = Core::default();
    replace_cover(&path, [255, 0, 0, 255]);

    let first = Instant::now();
    for (name, owner, title, id) in [
        (NAME, OLD, "X", "/track/two"),
        ("org.mpris.MediaPlayer2.beta", NEW, "Y", "/track/one"),
    ] {
        let ticket = core
            .event(Event::Enumerated { name, owner }, first)
            .unwrap();
        core.event(
            Event::Reply {
                ticket,
                values: track_cover_values(title, id, &path),
            },
            first,
        );
    }
    assert_eq!(core.players.playing_owner(), Some(OLD));
    tick_cover_loader(&mut loader, &mut core, &tasks, first);
    let track_x = core.publication(first).unwrap().update;
    assert_eq!(track_x.snapshot.properties.title, "X");

    let changed_at = first + Duration::from_secs(1);
    core.event(
        Event::Changed {
            owner: NEW,
            values: track_cover_values("Y next", "/track/two", &path),
            invalidated: &[],
        },
        changed_at,
    );
    assert_eq!(core.players.playing_owner(), Some(NEW));
    tick_cover_loader(&mut loader, &mut core, &tasks, changed_at);
    let track_y = core.publication(changed_at).unwrap().update;
    assert_eq!(track_y.snapshot.properties.title, "Y next");
    let cover_y = track_y.thumbnail.unwrap();
    assert_eq!(cover_y.colors[0], [255, 0, 0]);

    replace_cover(&path, [0, 0, 255, 255]);
    let refresh_at = changed_at + Duration::from_millis(250);
    assert_eq!(loader.refresh_due(&core.art), Some(refresh_at));
    tick_cover_loader(&mut loader, &mut core, &tasks, refresh_at);
    let refreshed = core
        .publication(refresh_at)
        .expect("the file rewrite must publish without an MPRIS signal")
        .update;
    assert_eq!(refreshed.snapshot.properties.title, "Y next");
    let rewritten = refreshed.thumbnail.unwrap();
    assert_ne!(rewritten.id, cover_y.id);
    assert_eq!(rewritten.colors[0], [0, 0, 255]);
}

fn track_cover_values(title: &str, id: &str, path: &Path) -> PlayerValues {
    let mut values = cover_values(title, path);
    values.metadata.as_mut().unwrap().track_id = Some(id.into());
    values
}

fn replace_cover(path: &Path, pixel: [u8; 4]) {
    let replacement = path.with_extension("replacement.png");
    image::RgbaImage::from_pixel(2, 2, image::Rgba(pixel))
        .save(&replacement)
        .unwrap();
    fs::rename(replacement, path).unwrap();
}

fn queued_cover_loader(
    directory: &Path,
    load: Arc<LoadCover>,
) -> (ArtLoader, mpsc::Receiver<ArtLoad>) {
    let (spawn, tasks) = mpsc::channel();
    let loader = ArtLoader::with_spawn(directory, load, move |task| {
        spawn.send(task).unwrap();
        Ok(())
    })
    .unwrap();
    (loader, tasks)
}

fn tick_cover_loader(
    loader: &mut ArtLoader,
    core: &mut Core,
    tasks: &mpsc::Receiver<ArtLoad>,
    at: Instant,
) {
    loader.start_pending(&mut core.art, at);
    if let Ok(task) = tasks.try_recv() {
        task.run(|| at).unwrap().notify();
    }
    loader.expire(&mut core.art, at);
}

fn load_pending_cover(core: &mut Core) -> (u64, Result<Cover>) {
    let request = core.art.pending.take().expect("a cover load was queued");
    (request.generation, art::load(&request.path))
}

fn wait_for_cover_reply(loader: &ArtLoader) -> ArtReply {
    zbus::block_on(future::or(loader.reply(), async {
        Timer::after(COVER_TEST_WAIT).await;
        panic!("timed out waiting for a cover reply")
    }))
}

fn ready_cover_loader(directory: &Path, path: &Path) -> ArtLoader {
    image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
        .save(path)
        .unwrap();
    let cover = art::load(path).unwrap();
    ArtLoader::new(
        directory,
        Arc::new(move |_: &Path| {
            Ok(Cover {
                colors: cover.colors,
                width: cover.width,
                height: cover.height,
                rgba: cover.rgba.clone(),
                png: cover.png.clone(),
            })
        }),
    )
    .unwrap()
}

#[test]
fn cover_ready_before_deadline_is_published_after_deadline() {
    let directory = TempDir::new();
    let path = directory.path().join("cover.png");
    let mut loader = ready_cover_loader(directory.path(), &path);
    let mut core = Core::default();
    let now0 = Instant::now();
    let ticket = appear(&mut core, now0);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Track", &path),
        },
        now0,
    );
    assert_eq!(core.publication(now0).unwrap().update.thumbnail, None);
    loader.start_pending(&mut core.art, now0);

    let reply = wait_for_cover_reply(&loader);
    let now = now0 + ART_LOAD_TIMEOUT + Duration::from_millis(100);
    loader.complete(reply, &mut core.art);
    loader.expire(&mut core.art, now);

    let thumbnail = core.publication(now).unwrap().update.thumbnail.unwrap();
    assert_eq!(thumbnail.colors[0], [255, 0, 0]);
    assert!(!loader.has_jobs());
}

#[test]
fn cover_ready_before_deadline_survives_delayed_wake() {
    let directory = TempDir::new();
    let previous = directory.path().join("previous.png");
    let replacement = directory.path().join("replacement.png");
    for (path, color) in [
        (&previous, [255, 0, 0, 255]),
        (&replacement, [0, 0, 255, 255]),
    ] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let started_at = Instant::now();
    let ready_at = started_at + Duration::from_millis(4_900);
    let expires_at = started_at + Duration::from_millis(5_100);
    let (send_wake, delayed_wake) = mpsc::channel();
    let mut loader = ArtLoader::with_spawn(directory.path(), Arc::new(art::load), move |task| {
        let replies = task.run(|| ready_at).expect("loader is still alive");
        send_wake.send(replies).unwrap();
        Ok(())
    })
    .unwrap();
    let mut core = Core::default();
    let ticket = appear(&mut core, started_at);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Previous", &previous),
        },
        started_at,
    );
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut loader.store);
    let previous = core
        .publication(started_at)
        .unwrap()
        .update
        .thumbnail
        .unwrap();

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("Replacement", &replacement),
            invalidated: &[],
        },
        started_at,
    );
    assert_eq!(
        core.publication(started_at).unwrap().update.thumbnail,
        Some(previous)
    );
    loader.start_pending(&mut core.art, started_at);
    let replies = delayed_wake.try_recv().unwrap();

    loader.expire(&mut core.art, expires_at);
    let thumbnail = core
        .publication(expires_at)
        .and_then(|received| received.update.thumbnail)
        .expect("the ready replacement must publish before the wake");
    assert_eq!(thumbnail.id, previous.id + 1);
    assert_eq!(thumbnail.colors[0], [0, 0, 255]);
    assert!(!loader.has_jobs());

    replies.notify();
    loader.expire(&mut core.art, expires_at);
    assert!(core.publication(expires_at).is_none());
    assert!(!loader.has_jobs());
}

#[test]
fn cover_ready_after_deadline_is_discarded_and_releases_slot() {
    let directory = TempDir::new();
    let path = directory.path().join("cover.png");
    let mut loader = ready_cover_loader(directory.path(), &path);
    let Some(started_at) = Instant::now().checked_sub(ART_LOAD_TIMEOUT + Duration::from_secs(1))
    else {
        // An instant far enough in the past is required to force a late reply.
        return;
    };
    let mut core = Core::default();
    let ticket = appear(&mut core, started_at);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Previous", &path),
        },
        started_at,
    );
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut loader.store);
    let previous = core.publication(started_at).unwrap().update.thumbnail;
    assert!(previous.is_some());

    let late_path = directory.path().join("late.png");
    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("Late", &late_path),
            invalidated: &[],
        },
        started_at,
    );
    let pending = core.publication(started_at).unwrap().update;
    assert_eq!(pending.thumbnail, previous);
    loader.start_pending(&mut core.art, started_at);

    let reply = wait_for_cover_reply(&loader);
    assert!(reply.cover.is_ok());
    let now = Instant::now();
    loader.complete(reply, &mut core.art);
    loader.expire(&mut core.art, now);
    assert_eq!(core.art.thumbnail, None);
    assert_eq!(core.publication(now).unwrap().update.thumbnail, None);
    assert!(!loader.has_jobs());

    let next_path = directory.path().join("next.png");
    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("Next", &next_path),
            invalidated: &[],
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    assert_eq!(loader.deadline(), Some(now + ART_LOAD_TIMEOUT));
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    assert!(core.publication(now).unwrap().update.thumbnail.is_some());
    assert!(!loader.has_jobs());
}

#[test]
fn ready_cover_reply_releases_slot_on_any_wake() {
    let directory = TempDir::new();
    let first = directory.path().join("first.png");
    let second = directory.path().join("second.png");
    for path in [&first, &second] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .save(path)
            .unwrap();
    }
    let (finished, finishes) = mpsc::channel();
    let load = Arc::new(move |path: &Path| {
        let cover = art::load(path)?;
        finished.send(path.to_owned())?;
        Ok(cover)
    });
    let mut loader = ArtLoader::new(directory.path(), load).unwrap();
    let mut core = Core::default();
    let now = Instant::now();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("First", &first),
        },
        now,
    );
    assert_eq!(core.publication(now).unwrap().update.thumbnail, None);
    loader.start_pending(&mut core.art, now);
    assert_eq!(finishes.recv_timeout(COVER_TEST_WAIT).unwrap(), first);

    let wait_until = Instant::now() + COVER_TEST_WAIT;
    while loader.has_jobs() && Instant::now() < wait_until {
        loader.expire(&mut core.art, now);
        thread::yield_now();
    }
    assert!(
        !loader.has_jobs(),
        "the ready cover reply still holds a slot"
    );
    let thumbnail = core.publication(now).unwrap().update.thumbnail.unwrap();
    assert_eq!(thumbnail.colors[0], [255, 0, 0]);

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("Second", &second),
            invalidated: &[],
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    assert_eq!(loader.deadline(), Some(now + ART_LOAD_TIMEOUT));
    assert_eq!(finishes.recv_timeout(COVER_TEST_WAIT).unwrap(), second);
}

#[test]
fn cover_spawn_failure_only_drops_the_failed_request() {
    let directory = TempDir::new();
    let previous = directory.path().join("previous.png");
    let a = directory.path().join("a.png");
    let b = directory.path().join("b.png");
    for (path, color) in [
        (&previous, [255, 0, 0, 255]),
        (&a, [0, 255, 0, 255]),
        (&b, [0, 0, 255, 255]),
    ] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let mut fail_first_spawn = true;
    let mut loader = ArtLoader::with_spawn(directory.path(), Arc::new(art::load), move |task| {
        if std::mem::take(&mut fail_first_spawn) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        ArtLoader::spawn_cover(task)
    })
    .unwrap();
    let mut core = Core::default();
    let now = Instant::now();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Previous", &previous),
        },
        now,
    );
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut loader.store);
    let previous = core.publication(now).unwrap().update.thumbnail.unwrap();

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("A", &a),
            invalidated: &[],
        },
        now,
    );
    assert_eq!(core.art.thumbnail, Some(previous));
    loader.start_pending(&mut core.art, now);
    let failed = core.publication(now).unwrap().update;
    assert_eq!(failed.snapshot.properties.title, "A");
    assert_eq!(failed.thumbnail, None);
    // The loader and its store survive, so the shown cover stays the previous one.
    assert_eq!(failed.previous_thumbnail_id, Some(previous.id));
    assert!(core.art.pending.is_none());
    assert!(!loader.has_jobs());
    let stored = art::read_thumbnail(directory.path(), previous.id).unwrap();
    assert_eq!(&stored.rgba[..4], &[255, 0, 0, 255]);

    // Keep the job deadline beyond the reply wait even with delayed thread scheduling.
    let now = Instant::now() + COVER_TEST_WAIT;
    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("B", &b),
            invalidated: &[],
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    assert!(loader.has_jobs());
    let reply = wait_for_cover_reply(&loader);
    assert_eq!(reply.id, 0);
    loader.complete(reply, &mut core.art);
    let published = core.publication(now).unwrap().update;
    assert_eq!(published.snapshot.properties.title, "B");
    let thumbnail = published.thumbnail.unwrap();
    assert_eq!(thumbnail.id, previous.id + 1);
    assert_eq!(published.previous_thumbnail_id, Some(previous.id));
    assert_eq!(thumbnail.colors[0], [0, 0, 255]);
    let stored = art::read_thumbnail(directory.path(), thumbnail.id).unwrap();
    assert_eq!(&stored.rgba[..4], &[0, 0, 255, 255]);
    assert!(!loader.has_jobs());
}

#[test]
fn stalled_cover_does_not_block_next_track() {
    let directory = TempDir::new();
    let a = directory.path().join("a.png");
    let b = directory.path().join("b.png");
    for (path, color) in [(&a, [255, 0, 0, 255]), (&b, [0, 0, 255, 255])] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let (started, starts) = mpsc::channel();
    let (release_a, wait_a) = mpsc::channel();
    let wait_a = Mutex::new(wait_a);
    let load = Arc::new(move |path: &Path| {
        started.send(path.to_owned())?;
        if path.ends_with("a.png") {
            wait_a.lock().unwrap().recv()?;
        }
        art::load(path)
    });
    let mut loader = ArtLoader::new(directory.path(), load).unwrap();
    let mut core = Core::default();
    let now = Instant::now();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("A", &a),
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    assert_eq!(starts.recv_timeout(COVER_TEST_WAIT).unwrap(), a);
    let deadline = now + ART_LOAD_TIMEOUT;
    assert_eq!(loader.deadline(), Some(deadline));

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("B", &b),
            invalidated: &[],
        },
        now,
    );
    let without_cover = core.publication(now).unwrap().update;
    assert_eq!(without_cover.snapshot.properties.title, "B");
    assert_eq!(without_cover.thumbnail, None);
    loader.start_pending(&mut core.art, now);
    assert_eq!(core.art.pending.as_ref().unwrap().path, b);
    assert_eq!(loader.deadline(), Some(deadline));

    let now = deadline + Duration::from_millis(1);
    loader.expire(&mut core.art, now);
    loader.start_pending(&mut core.art, now);
    assert_eq!(starts.recv_timeout(COVER_TEST_WAIT).unwrap(), b);
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    let published = core.publication(now).unwrap().update;
    let thumbnail = published.thumbnail.unwrap();
    assert_eq!(published.snapshot.properties.title, "B");
    assert_eq!(thumbnail.id, 1);
    assert_eq!(thumbnail.colors[0], [0, 0, 255]);
    assert!(loader.has_jobs());

    release_a.send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    assert!(reply.cover.is_ok());
    loader.complete(reply, &mut core.art);
    assert_eq!(core.art.thumbnail, Some(thumbnail));
    assert!(core.publication(now).is_none());
    assert!(!loader.has_jobs());
}

#[test]
fn abandoned_cover_loads_are_capped() {
    let directory = TempDir::new();
    let latest = directory.path().join("Latest.png");
    image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
        .save(&latest)
        .unwrap();
    let (started, starts) = mpsc::channel();
    let load = Arc::new(move |path: &Path| {
        let (release, wait) = mpsc::channel();
        started.send((path.to_owned(), release))?;
        wait.recv()?;
        if path.ends_with("0.png") {
            panic!("simulated cover loader panic");
        }
        art::load(path)
    });
    let mut loader = ArtLoader::new(directory.path(), load).unwrap();
    let mut core = Core::default();
    let mut now = Instant::now();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Initial", &latest),
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    let (_, release) = starts.recv_timeout(COVER_TEST_WAIT).unwrap();
    release.send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    assert!(core.publication(now).unwrap().update.thumbnail.is_some());

    let change_track = |core: &mut Core, title: &str, path: &Path, now: Instant| {
        core.event(
            Event::Changed {
                owner: OLD,
                values: cover_values(title, path),
                invalidated: &[],
            },
            now,
        );
    };

    let mut releases = VecDeque::new();
    for index in 0..MAX_ABANDONED_ART_LOADS {
        let title = index.to_string();
        let path = directory.path().join(format!("{title}.png"));
        change_track(&mut core, &title, &path, now);
        loader.start_pending(&mut core.art, now);
        let (started_path, release) = starts.recv_timeout(COVER_TEST_WAIT).unwrap();
        assert_eq!(started_path, path);
        releases.push_back(release);
        now += ART_LOAD_TIMEOUT;
        loader.expire(&mut core.art, now);
        assert_eq!(core.publication(now).unwrap().update.thumbnail, None);
    }

    for title in ["Waiting", "Latest"] {
        let path = directory.path().join(format!("{title}.png"));
        change_track(&mut core, title, &path, now);
        loader.start_pending(&mut core.art, now);
        assert_eq!(loader.deadline(), None);
        assert_eq!(core.art.pending.as_ref().unwrap().path, path);
        let published = core.publication(now).unwrap().update;
        assert_eq!(published.snapshot.properties.title, title);
        assert_eq!(published.thumbnail, None);
    }

    releases.pop_front().unwrap().send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    assert!(reply.cover.is_err());
    loader.complete(reply, &mut core.art);
    loader.start_pending(&mut core.art, now);
    let (started_path, release_latest) = starts.recv_timeout(COVER_TEST_WAIT).unwrap();
    assert_eq!(started_path, latest);
    assert!(core.art.pending.is_none());

    drop(releases.pop_front().unwrap());
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    assert_eq!(loader.deadline(), Some(now + ART_LOAD_TIMEOUT));

    now += ART_LOAD_TIMEOUT;
    loader.expire(&mut core.art, now);
    release_latest.send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    assert!(reply.cover.is_ok());
    loader.complete(reply, &mut core.art);
    assert_eq!(core.art.thumbnail, None);
    assert!(core.publication(now).is_none());

    while let Some(release) = releases.pop_front() {
        drop(release);
        let reply = wait_for_cover_reply(&loader);
        loader.complete(reply, &mut core.art);
    }
    assert!(!loader.has_jobs());
}

#[test]
fn ready_bus_signal_wins_over_ready_cover() {
    let directory = TempDir::new();
    let a = directory.path().join("a.png");
    let b = directory.path().join("b.png");
    let c = directory.path().join("c.png");
    for (path, color) in [
        (&a, [255, 0, 0, 255]),
        (&b, [0, 255, 0, 255]),
        (&c, [0, 0, 255, 255]),
    ] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let now = Instant::now();
    let mut loader = ArtLoader::with_spawn(directory.path(), Arc::new(art::load), move |task| {
        task.run(|| now).unwrap().notify();
        Ok(())
    })
    .unwrap();
    let mut core = Core::default();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("A", &a),
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    loader.expire(&mut core.art, now);
    let shown = core.publication(now).unwrap().update.thumbnail.unwrap();
    assert_eq!(shown.colors[0], [255, 0, 0]);

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("B", &b),
            invalidated: &[],
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    assert!(loader.has_jobs());
    let cover_ready = loader
        .replies
        .ready
        .lock()
        .unwrap()
        .front()
        .is_some_and(|reply| matches!(reply.cover.as_ref(), Ok(Some(_))));
    assert!(cover_ready, "cover B must be ready before input selection");

    let properties = Properties::from([(
        "Metadata",
        metadata([("xesam:title", Value::from("No cover"))]),
    )]);
    let signal = Message::signal(PATH, PROPERTIES, "PropertiesChanged")
        .unwrap()
        .sender(OLD)
        .unwrap()
        .build(&(PLAYER, properties, Vec::<&str>::new()))
        .unwrap();
    let input = zbus::block_on(next_input(future::ready(Ok(Some(signal))), Some(&loader))).unwrap();
    let Input::Bus(Some(signal)) = input else {
        panic!("expected the ready bus signal before the ready cover reply");
    };
    zbus::block_on(handle_bus_message(
        &mut core,
        Some(&mut loader),
        now,
        async |core| {
            let header = signal.header();
            let body = signal.body();
            let (_, properties, invalidated) =
                body.deserialize::<(&str, Properties<'_>, Vec<&str>)>()?;
            core.event(
                Event::Changed {
                    owner: header.sender().unwrap().as_str(),
                    values: decode(&properties),
                    invalidated: &invalidated,
                },
                now,
            );
            Ok(false)
        },
    ))
    .unwrap();

    assert!(
        !loader.has_jobs(),
        "the bus handler must release the cover slot"
    );
    // The superseded cover B never enters the store, so A stays its current cover.
    let stored = loader
        .store
        .retained_files()
        .map(|file| file.map(|file| file.id()));
    assert_eq!(stored, [Some(shown.id), None]);
    let without_cover = core.publication(now).unwrap().update;
    assert_eq!(without_cover.snapshot.properties.title, "No cover");
    assert_eq!(without_cover.thumbnail, None);
    assert_eq!(without_cover.previous_thumbnail_id, Some(shown.id));

    core.event(
        Event::Changed {
            owner: OLD,
            values: cover_values("C", &c),
            invalidated: &[],
        },
        now,
    );
    loader.start_pending(&mut core.art, now);
    let input = zbus::block_on(future::poll_once(next_input(
        future::pending(),
        Some(&loader),
    )));
    let Some(Ok(Input::Art(reply))) = input else {
        panic!("expected the ready cover reply while the bus was pending");
    };
    loader.complete(reply, &mut core.art);
    loader.expire(&mut core.art, now);
    let update = core.publication(now).unwrap().update;
    let thumbnail = update.thumbnail.unwrap();
    assert_eq!(thumbnail.colors[0], [0, 0, 255]);
    // No ID was spent on the unpublished cover B.
    assert_eq!(thumbnail.id, shown.id + 1);
    assert_eq!(update.previous_thumbnail_id, Some(shown.id));
    let stored = loader
        .store
        .retained_files()
        .map(|file| file.map(|file| file.id()));
    assert_eq!(stored, [Some(thumbnail.id), Some(shown.id)]);
    art::read_thumbnail(directory.path(), shown.id).expect("cover A must remain readable");
}

#[test]
fn publication_burst_keeps_last_with_bounded_wakes() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::Wake,
    };

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    let (source, slot) = Source::fake();
    let count = Arc::new(WakeCount::default());
    let wake = Waker::from(Arc::clone(&count));
    let mut core = Core::default();
    let start = Instant::now();
    let deadline = start + Duration::from_millis(100);

    let ticket = appear(&mut core, start);
    core.event(
        Event::Reply {
            ticket,
            values: values("Track 1"),
        },
        start,
    );
    core.publish(start, &slot, &wake);
    let first = source.snapshot_since(0).unwrap().update;
    assert_eq!(first.snapshot.properties.title, "Track 1");
    assert_eq!(count.0.load(Ordering::Relaxed), 1);

    for index in 2..=1000 {
        let now = start + Duration::from_micros(index * 99);
        core.event(
            Event::Changed {
                owner: OLD,
                values: values(&format!("Track {index}")),
                invalidated: &[],
            },
            now,
        );
        core.publish(now, &slot, &wake);
    }

    core.publish(deadline - Duration::from_micros(1), &slot, &wake);
    assert_eq!(count.0.load(Ordering::Relaxed), 1, "wakes during the burst");
    assert!(source.snapshot_since(first.revision).is_none());
    assert_eq!(loop_wake(&core), Some(deadline));

    core.publish(deadline, &slot, &wake);
    assert_eq!(loop_wake(&core), None);
    let last = source.snapshot_since(first.revision).unwrap().update;
    assert_eq!(last.revision, first.revision + 1);
    assert_eq!(last.snapshot.properties.title, "Track 1000");
    assert_eq!(last.snapshot.playback, Playback::Playing);
    assert_eq!(count.0.load(Ordering::Relaxed), 2);

    let after_quiet = deadline + Duration::from_millis(100);
    core.event(
        Event::Changed {
            owner: OLD,
            values: values("After quiet"),
            invalidated: &[],
        },
        after_quiet,
    );
    core.publish(after_quiet, &slot, &wake);
    let next = source.snapshot_since(last.revision).unwrap().update;
    assert_eq!(next.snapshot.properties.title, "After quiet");
    assert_eq!(count.0.load(Ordering::Relaxed), 3);
}

#[test]
fn published_cover_pair_remains_readable_during_rotation() {
    let directory = TempDir::new();
    let mut store = Store::open(directory.path()).unwrap();
    let (source, slot) = Source::fake();
    let wake = Waker::noop();
    let mut now = Instant::now();
    let mut core = Core::default();
    let mut initial = Some(appear(&mut core, now));
    let mut install = |core: &mut Core, title: &str, pixel: [u8; 4], now: Instant| {
        let path = directory.path().join(format!("{title}.png"));
        image::RgbaImage::from_pixel(2, 2, image::Rgba(pixel))
            .save(&path)
            .unwrap();
        let values = cover_values(title, &path);
        let event = match initial.take() {
            Some(ticket) => Event::Reply { ticket, values },
            None => Event::Changed {
                owner: OLD,
                values,
                invalidated: &[],
            },
        };
        core.event(event, now);
        let (generation, cover) = load_pending_cover(core);
        core.art.reply(generation, cover, &mut store);
        core.art.thumbnail.unwrap().id
    };
    let assert_pair = |snapshot: &Received, ids: [u64; 2], pixels: [[u8; 4]; 2]| {
        assert_eq!(snapshot.update.thumbnail.unwrap().id, ids[0]);
        assert_eq!(snapshot.update.previous_thumbnail_id, Some(ids[1]));
        for (id, pixel) in ids.into_iter().zip(pixels) {
            let rgba = art::read_thumbnail(directory.path(), id)
                .ok()
                .map(|image| image.rgba);
            assert_eq!(rgba, Some(pixel.repeat(4)), "cover {id}");
        }
    };

    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    let blue = [0, 0, 255, 255];
    let a = install(&mut core, "A", red, now);
    core.publish(now, &slot, wake);
    now += Duration::from_millis(100);
    let b = install(&mut core, "B", green, now);
    core.publish(now, &slot, wake);

    now += Duration::from_millis(50);
    install(&mut core, "Skipped", [255, 255, 0, 255], now);
    core.publish(now, &slot, wake);
    let c = install(&mut core, "C", blue, now);
    assert!(art::read_thumbnail(directory.path(), c).is_ok());
    core.publish(now, &slot, wake);
    let before = source.snapshot_since(0).unwrap();
    assert_pair(&before, [b, a], [green, red]);

    now += Duration::from_millis(50);
    core.publish(now, &slot, wake);
    let after = source.snapshot_since(before.update.revision).unwrap();
    assert_pair(&after, [c, b], [blue, green]);
    assert_pair(&before, [b, a], [green, red]);
    drop(before);
    assert!(art::read_thumbnail(directory.path(), a).is_err());
}

#[test]
fn publications_keep_the_last_distinct_cover_that_is_still_stored() {
    let directory = TempDir::new();
    let mut store = Store::open(directory.path()).unwrap();
    let a = directory.path().join("a.png");
    let b = directory.path().join("b.png");
    let unreadable = directory.path().join("missing.png");
    for (path, color) in [(&a, [255, 0, 0, 255]), (&b, [0, 255, 0, 255])] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let track = |title, path: Option<&Path>| {
        let mut values = values(title);
        values.metadata.as_mut().unwrap().art_url =
            path.map(|path| format!("file://{}", path.display()));
        values
    };
    let now = Instant::now();
    let mut core = Core::default();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: track("A", Some(&a)),
        },
        now,
    );
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut store);
    let publish_pair = |core: &mut Core| {
        let update = core.publication(now).unwrap().update;
        (
            update.thumbnail.map(|thumbnail| thumbnail.id),
            update.previous_thumbnail_id,
        )
    };
    assert_eq!(publish_pair(&mut core), (Some(1), None));

    for (title, path, expected) in [
        ("B", Some(&b), (Some(2), Some(1))),
        ("B again", Some(&b), (Some(2), Some(1))),
        ("No cover", None, (None, Some(2))),
        ("B returns", Some(&b), (Some(2), Some(1))),
        ("A returns", Some(&a), (Some(3), Some(2))),
        ("Unreadable cover", Some(&unreadable), (None, Some(3))),
    ] {
        core.event(
            Event::Changed {
                owner: OLD,
                values: track(title, path.map(PathBuf::as_path)),
                invalidated: &[],
            },
            now,
        );
        if path.is_some() {
            let (generation, cover) = load_pending_cover(&mut core);
            core.art.reply(generation, cover, &mut store);
        }
        assert_eq!(publish_pair(&mut core), expected, "{title}");
        for id in [expected.0, expected.1].into_iter().flatten() {
            assert!(
                art::read_thumbnail(directory.path(), id).is_ok(),
                "{title}, cover {id}"
            );
        }
    }
}

#[test]
fn abandoned_cover_limit_clears_previous_thumbnail_until_latest_load_finishes() {
    let directory = TempDir::new();
    let initial = directory.path().join("initial.png");
    let latest = directory.path().join("latest.png");
    for (path, color) in [(&initial, [255, 0, 0, 255]), (&latest, [0, 0, 255, 255])] {
        image::RgbaImage::from_pixel(2, 2, image::Rgba(color))
            .save(path)
            .unwrap();
    }
    let (started, starts) = mpsc::channel();
    let load = Arc::new(move |path: &Path| {
        let (release, wait) = mpsc::channel();
        started.send((path.to_owned(), release))?;
        wait.recv()?;
        art::load(path)
    });
    let mut loader = ArtLoader::new(directory.path(), load).unwrap();
    let mut core = Core::default();
    // Allow for scheduling delays when comparing worker replies to simulated deadlines.
    let mut now = Instant::now() + COVER_TEST_WAIT;
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: cover_values("Initial", &initial),
        },
        now,
    );
    let (generation, cover) = load_pending_cover(&mut core);
    core.art.reply(generation, cover, &mut loader.store);
    let previous = core.publication(now).unwrap().update.thumbnail.unwrap();

    let change_track = |core: &mut Core, title: &str, path: &Path, now: Instant| {
        core.event(
            Event::Changed {
                owner: OLD,
                values: cover_values(title, path),
                invalidated: &[],
            },
            now,
        );
    };

    let mut releases = VecDeque::new();
    for index in 0..MAX_ABANDONED_ART_LOADS {
        let title = format!("Stalled {index}");
        let path = directory.path().join(format!("stalled-{index}.png"));
        change_track(&mut core, &title, &path, now);
        loader.start_pending(&mut core.art, now);
        let (started_path, release) = starts.recv_timeout(COVER_TEST_WAIT).unwrap();
        assert_eq!(started_path, path);
        releases.push_back(release);
        let published = core.publication(now).unwrap().update;
        assert_eq!(published.snapshot.properties.title, title);
        assert_eq!(published.thumbnail, Some(previous));

        let title = format!("Waiting {index}");
        let path = directory.path().join(format!("waiting-{index}.png"));
        let deadline = now + ART_LOAD_TIMEOUT;
        let before_deadline = deadline - Duration::from_millis(1);
        change_track(&mut core, &title, &path, before_deadline);
        loader.expire(&mut core.art, before_deadline);
        loader.start_pending(&mut core.art, before_deadline);
        assert_eq!(loader.deadline(), Some(deadline));
        assert_eq!(core.art.pending.as_ref().unwrap().path, path);
        let published = core.publication(before_deadline).unwrap().update;
        assert_eq!(published.snapshot.properties.title, title);
        assert_eq!(published.thumbnail, Some(previous));

        // On a bus wake, expiry runs before a new track change replaces the queued request.
        now = deadline;
        loader.expire(&mut core.art, now);
        assert_eq!(loader.deadline(), None);
        assert_eq!(core.art.thumbnail, Some(previous));
    }

    change_track(&mut core, "Latest", &latest, now);
    loader.start_pending(&mut core.art, now);
    assert_eq!(loader.deadline(), None);
    assert_eq!(core.art.pending.as_ref().unwrap().path, latest);
    let published = core.publication(now).unwrap().update;
    assert_eq!(published.snapshot.properties.title, "Latest");
    assert_eq!(published.thumbnail, None);
    assert_eq!(published.previous_thumbnail_id, Some(previous.id));

    releases.pop_front().unwrap().send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    assert!(core.publication(now).is_none());
    loader.start_pending(&mut core.art, now);
    let (started_path, release_latest) = starts.recv_timeout(COVER_TEST_WAIT).unwrap();
    assert_eq!(started_path, latest);
    release_latest.send(()).unwrap();
    let reply = wait_for_cover_reply(&loader);
    loader.complete(reply, &mut core.art);
    let published = core.publication(now).unwrap().update;
    assert_eq!(published.snapshot.properties.title, "Latest");
    let thumbnail = published.thumbnail.unwrap();
    assert_eq!(published.previous_thumbnail_id, Some(previous.id));
    let stored = art::read_thumbnail(directory.path(), thumbnail.id).unwrap();
    assert_eq!(&stored.rgba[..4], &[0, 0, 255, 255]);
}

#[test]
fn paused_half_second_seek_emits_one_timeline() {
    assert_half_second_seek_emits_one_timeline(Playback::Paused, 10_500, &[0, 100, 5_000]);
}

#[test]
fn playing_half_second_seek_emits_one_timeline_before_the_next_periodic_tick() {
    assert_half_second_seek_emits_one_timeline(Playback::Playing, 10_750, &[0, 100, 500]);
}

fn assert_half_second_seek_emits_one_timeline(
    playback: Playback,
    seek_position_ms: u64,
    idle_ticks_ms: &[u64],
) {
    let now = Instant::now();
    let mut core = Core::default();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: PlayerValues {
                status: Some(playback),
                position: Some(Duration::from_secs(10)),
                ..values("Song")
            },
        },
        now,
    );
    let mut delivery = media::Delivery::default();
    delivery.receive(core.publication(now).unwrap());
    let initial = delivery.pending(now);
    assert_eq!(
        initial.events().last(),
        Some(&media::Event::Timeline {
            position: 10.0,
            duration: 90.0,
        })
    );
    initial.commit();

    let seek_at = now + Duration::from_millis(250);
    let position = Duration::from_millis(seek_position_ms);
    core.event(
        Event::Seeked {
            owner: OLD,
            position,
        },
        seek_at,
    );
    let update = core.publication(seek_at).unwrap().update_at(seek_at);
    let json = serde_json::to_string(&update).unwrap();
    delivery.receive(Received::new(Update::parse(&json).unwrap(), seek_at));
    let seek = delivery.pending(seek_at);
    assert_eq!(
        seek.events(),
        &[media::Event::Timeline {
            position: position.as_secs_f64(),
            duration: 90.0,
        }]
    );
    seek.commit();

    for &delay in idle_ticks_ms {
        let tick_at = seek_at + Duration::from_millis(delay);
        assert!(core.publication(tick_at).is_none());
        let idle = delivery.pending(tick_at);
        assert!(idle.events().is_empty());
        idle.commit();
    }
}

#[test]
fn position_poll_corrects_only_discontinuities_and_rejects_a_stale_anchor() {
    let now = Instant::now();
    let mut core = Core::default();
    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: values("Playing"),
        },
        now,
    );
    let initial = core.publication(now).unwrap().update.revision;
    assert!(core.poll_position(now + Duration::from_secs(4)).is_none());

    let sample = now + Duration::from_secs(5);
    let ticket = core.poll_position(sample).unwrap();
    assert_eq!(ticket.owner, OLD);
    core.event(
        Event::PositionReply {
            ticket,
            position: Duration::from_secs(4),
        },
        sample,
    );
    assert!(core.publication(sample).is_none(), "1 second of drift");

    let sample = now + Duration::from_secs(10);
    let ticket = core.poll_position(sample).unwrap();
    core.event(
        Event::PositionReply {
            ticket,
            position: Duration::from_secs(7),
        },
        sample,
    );
    let corrected = core.publication(sample).unwrap().update;
    assert!(corrected.revision > initial);
    assert_eq!(corrected.snapshot.timeline.unwrap().position, 7.0);

    let sample = now + Duration::from_secs(15);
    let ticket = core.poll_position(sample).unwrap();
    core.event(
        Event::Seeked {
            owner: OLD,
            position: Duration::from_secs(20),
        },
        sample,
    );
    assert_eq!(
        core.publication(sample)
            .unwrap()
            .update
            .snapshot
            .timeline
            .unwrap()
            .position,
        20.0
    );
    core.event(
        Event::PositionReply {
            ticket,
            position: Duration::from_secs(12),
        },
        sample,
    );
    assert!(core.publication(sample).is_none(), "reply predates seek");
}

#[test]
fn decodes_string_metadata_unsigned_length_and_ignores_wrong_types_per_key() {
    let decoded = decode(&Properties::from([
        ("PlaybackStatus", Value::from("Buffering")),
        (
            "Metadata",
            metadata([
                ("mpris:trackid", Value::from("track-one")),
                ("xesam:title", Value::U64(17)),
                ("xesam:artist", Value::from("Artist")),
                ("xesam:album", Value::from("Album")),
                ("xesam:albumArtist", Value::from("Album artist")),
                ("xesam:genre", Value::from("Genre")),
                ("mpris:length", Value::U64(39_000_000)),
                ("NoSuchKey", Value::from("ignored")),
            ]),
        ),
        ("Position", Value::U64(2)),
        ("Rate", Value::I64(1)),
    ]));
    assert_eq!(decoded.status, None);
    assert_eq!(decoded.position, None);
    assert_eq!(decoded.rate, None);
    let track = decoded.metadata.unwrap();
    assert_eq!(track.track_id.as_deref(), Some("track-one"));
    assert_eq!(track.length, Some(Duration::from_secs(39)));
    assert_eq!(track.artists, ["Artist"]);
    assert_eq!(track.album, "Album");
    assert_eq!(track.album_artists, ["Album artist"]);
    assert_eq!(track.genres, ["Genre"]);
    assert!(track.title.is_empty());
}

#[test]
fn rejects_negative_or_absurd_bus_timestamps_and_wrongly_typed_metadata() {
    for (position, length) in [
        (-1, Value::I64(-1)),
        (i64::MAX, Value::U64(u64::MAX)),
        (i64::MAX, Value::from("1000")),
    ] {
        let decoded = decode(&Properties::from([
            ("Metadata", metadata([("mpris:length", length)])),
            ("Position", Value::I64(position)),
        ]));
        assert_eq!(decoded.position, None);
        assert_eq!(decoded.metadata.unwrap().length, None);
    }
    let decoded = decode(&Properties::from([
        ("PlaybackStatus", Value::U64(1)),
        ("Metadata", Value::from("bad")),
    ]));
    assert!(decoded.status.is_none());
    assert!(decoded.metadata.is_none());
}

#[test]
fn first_getall_timeout_retries_without_signal() {
    let start = Instant::now();
    let mut core = Core::default();
    let first = appear(&mut core, start);
    let timeout = start + CALL_LIMIT;
    let due = timeout + CALL_LIMIT;

    core.read_timed_out(first, 0, timeout);
    assert_eq!(core.read_retry_due(), Some(due));
    assert_eq!(loop_wake(&core), Some(due));
    let before_retry = core.publication(timeout).unwrap().update.snapshot;
    assert_eq!(before_retry.playback, Playback::Stopped);
    assert!(
        core.poll_read_retries(due - Duration::from_millis(1))
            .is_empty()
    );
    let mut retries = core.poll_read_retries(due);
    assert_eq!(
        retries.len(),
        1,
        "the first timed-out GetAll must be retried"
    );
    assert_eq!(loop_wake(&core), None);
    let mut retry = retries.pop().unwrap().ticket;
    assert_eq!(retry.owner, OLD);
    core.players.mark_read_sent(&mut retry);
    core.event(
        Event::Reply {
            ticket: retry,
            values: values("Recovered"),
        },
        due,
    );
    let snapshot = core.publication(due).unwrap().update.snapshot;
    assert_eq!(snapshot.playback, Playback::Playing);
}

#[test]
fn getall_noreply_error_schedules_retry() {
    let get_all = || {
        Message::method_call(PATH, "GetAll")
            .unwrap()
            .destination(OLD)
            .unwrap()
            .interface(PROPERTIES)
            .unwrap()
            .build(&(PLAYER,))
            .unwrap()
    };

    let start = Instant::now();
    let now = start + CALL_LIMIT / 2;
    let due = now + READ_RETRY_DELAYS[0];
    for (error_name, sender, should_retry) in [
        ("org.freedesktop.DBus.Error.NoReply", BUS, true),
        ("org.freedesktop.DBus.Error.Timeout", OLD, true),
        ("org.freedesktop.DBus.Error.TimedOut", BUS, true),
        ("org.freedesktop.DBus.Error.ServiceUnknown", BUS, false),
    ] {
        let mut core = Core::default();
        let mut first = appear(&mut core, start);
        core.players.mark_read_sent(&mut first);
        let error = Message::error(&get_all().header(), error_name)
            .unwrap()
            .sender(sender)
            .unwrap()
            .build(&"GetAll failed")
            .unwrap();
        handle_read_reply(&mut core, first, 0, &error, now);

        let snapshot = core.publication(now).unwrap().update.snapshot;
        assert_eq!(snapshot.playback, Playback::Stopped);
        let expected_due = should_retry.then_some(due);
        assert_eq!(core.read_retry_due(), expected_due, "{error_name}");
        assert_eq!(loop_wake(&core), expected_due, "{error_name}");
        assert!(
            core.poll_read_retries(due - Duration::from_millis(1))
                .is_empty()
        );
        let mut retries = core.poll_read_retries(due);
        if !should_retry {
            assert!(retries.is_empty());
            continue;
        }

        assert_eq!(retries.len(), 1, "{error_name}");
        let mut retry = retries.pop().unwrap();
        assert_eq!(retry.ticket.owner, OLD);
        assert_eq!(retry.retries, 1);
        core.players.mark_read_sent(&mut retry.ticket);
        let reply = Message::method_return(&get_all().header())
            .unwrap()
            .sender(OLD)
            .unwrap()
            .build(&Properties::from([(
                "PlaybackStatus",
                Value::from("Playing"),
            )]))
            .unwrap();
        handle_read_reply(&mut core, retry.ticket, retry.retries, &reply, due);
        let snapshot = core.publication(due).unwrap().update.snapshot;
        assert_eq!(snapshot.playback, Playback::Playing);
    }
}

#[test]
fn observer_wakes_at_the_earliest_of_retry_and_publication() {
    let start = Instant::now();
    let timeout = start + CALL_LIMIT;
    let retry_due = timeout + READ_RETRY_DELAYS[0];
    let half_window = PUBLICATION_INTERVAL / 2;
    let wake = Waker::noop();

    for first_publication in [
        retry_due - half_window,
        retry_due - PUBLICATION_INTERVAL - half_window,
    ] {
        let mut core = Core::default();
        let (_, slot) = Source::fake();
        let ticket = appear(&mut core, start);
        core.read_timed_out(ticket, 0, timeout);
        core.publish(first_publication, &slot, wake);

        let changed_at = first_publication + half_window / 2;
        core.event(
            Event::Changed {
                owner: OLD,
                values: values("Coalesced"),
                invalidated: &[],
            },
            changed_at,
        );
        core.publish(changed_at, &slot, wake);

        let publication_due = first_publication + PUBLICATION_INTERVAL;
        assert_eq!(core.publication_due, Some(publication_due));
        assert_eq!(core.read_retry_due(), Some(retry_due));
        assert_eq!(loop_wake(&core), Some(retry_due.min(publication_due)));
        // Settle and cover deadlines still win when earlier.
        let earlier = retry_due.min(publication_due) - Duration::from_millis(1);
        assert_eq!(
            core.observer_wake_by(Some(earlier), true, [None, None]),
            Some(earlier)
        );
        assert_eq!(
            core.observer_wake_by(None, true, [None, Some(earlier)]),
            Some(earlier)
        );

        if retry_due < publication_due {
            assert_eq!(core.poll_read_retries(retry_due).len(), 1);
            assert_eq!(loop_wake(&core), Some(publication_due));
        } else {
            core.publish(publication_due, &slot, wake);
            assert_eq!(loop_wake(&core), Some(retry_due));
        }
    }
}

#[test]
fn owner_change_cancels_a_scheduled_getall_retry() {
    let start = Instant::now();
    let timeout = start + CALL_LIMIT;
    let due = timeout + CALL_LIMIT;

    for (name, new) in [
        (NAME, None),
        (NAME, Some(NEW)),
        ("org.mpris.MediaPlayer2.alias", Some(OLD)),
    ] {
        let mut core = Core::default();
        let first = appear(&mut core, start);
        core.read_timed_out(first, 0, timeout);
        assert_eq!(core.read_retry_due(), Some(due));

        let current = core.event(
            Event::OwnerChanged { name, new },
            due - Duration::from_millis(1),
        );
        assert_eq!(current.as_ref().map(|ticket| ticket.owner.as_str()), new);
        assert!(core.read_retry_due().is_none());
        assert!(core.poll_read_retries(due).is_empty());
    }
}

#[test]
fn a_name_owner_change_discards_the_late_read() {
    let now = Instant::now();
    let mut core = Core::default();
    let old = appear(&mut core, now);
    let current = core
        .event(
            Event::OwnerChanged {
                name: NAME,
                new: Some(NEW),
            },
            now,
        )
        .unwrap();
    core.event(
        Event::Reply {
            ticket: current,
            values: values("Current"),
        },
        now,
    );
    let publication = core.publication(now).unwrap();
    assert_eq!(publication.update.snapshot.properties.title, "Current");

    core.event(
        Event::Reply {
            ticket: old,
            values: values("Old"),
        },
        now,
    );
    assert!(core.publication(now).is_none());
    assert_eq!(core.players.snapshot(now).properties.title, "Current");
}

#[test]
fn stale_getall_preserves_new_title_and_seek() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut core = Core::default();
    let ticket = appear(&mut core, start);

    core.event(
        Event::Changed {
            owner: OLD,
            values: decode(&Properties::from([(
                "Metadata",
                metadata([
                    ("xesam:title", Value::from("New")),
                    ("xesam:album", Value::from("New album")),
                    ("mpris:length", Value::I64(90_000_000)),
                ]),
            )])),
            invalidated: &[],
        },
        at(1),
    );
    core.event(
        Event::Seeked {
            owner: OLD,
            position: Duration::from_secs(40),
        },
        at(2),
    );

    let mut stale = values("Old");
    stale.metadata.as_mut().unwrap().album = "Old album".into();
    stale.position = Some(Duration::from_secs(5));
    core.event(
        Event::Reply {
            ticket,
            values: stale,
        },
        at(4),
    );

    let snapshot = core.players.snapshot(at(5));
    assert_eq!(snapshot.properties.title, "New");
    assert_eq!(snapshot.properties.album_title, "New album");
    assert_eq!(snapshot.playback, Playback::Playing);
    let timeline = snapshot.timeline.unwrap();
    assert_eq!(timeline.position, 43.0);
    assert_eq!(timeline.duration, 90.0);
}

#[test]
fn late_getall_after_track_signal_keeps_new_track_metadata() {
    let start = Instant::now();
    let mut core = Core::default();
    let mut ticket = appear(&mut core, start);
    core.players.mark_read_sent(&mut ticket);

    core.event(
        Event::Changed {
            owner: OLD,
            values: decode(&Properties::from([(
                "Metadata",
                metadata([
                    (
                        "mpris:trackid",
                        Value::ObjectPath(ObjectPath::try_from("/track/b").unwrap()),
                    ),
                    ("xesam:title", Value::from("B")),
                ]),
            )])),
            invalidated: &[],
        },
        start + Duration::from_millis(100),
    );
    let reply_at = start + Duration::from_millis(200);
    core.event(
        Event::Reply {
            ticket,
            values: decode(&Properties::from([
                ("PlaybackStatus", Value::from("Playing")),
                (
                    "Metadata",
                    metadata([
                        (
                            "mpris:trackid",
                            Value::ObjectPath(ObjectPath::try_from("/track/a").unwrap()),
                        ),
                        ("xesam:title", Value::from("A")),
                        ("mpris:artUrl", Value::from("file:///track-a.png")),
                        ("mpris:length", Value::I64(90_000_000)),
                    ]),
                ),
            ])),
        },
        reply_at,
    );

    let update = core.publication(reply_at).unwrap().update;
    assert_eq!(update.snapshot.playback, Playback::Playing);
    assert_eq!(update.snapshot.properties.title, "B");
    assert!(update.thumbnail.is_none());
    assert!(update.snapshot.timeline.is_none());
    assert_eq!(
        core.players.selected_art(),
        Some((OLD, None, ArtTrack::Id(Cow::Borrowed("/track/b"))))
    );
}

#[test]
fn status_only_signal_keeps_position_from_first_getall() {
    let start = Instant::now();
    let mut core = Core::default();
    let mut ticket = appear(&mut core, start);
    core.players.mark_read_sent(&mut ticket);
    core.event(
        Event::Changed {
            owner: OLD,
            values: decode(&Properties::from([(
                "PlaybackStatus",
                Value::from("Paused"),
            )])),
            invalidated: &[],
        },
        start + Duration::from_millis(100),
    );
    let reply_at = start + Duration::from_millis(200);
    core.event(
        Event::Reply {
            ticket,
            values: decode(&Properties::from([
                ("PlaybackStatus", Value::from("Playing")),
                ("Position", Value::I64(42_000_000)),
                (
                    "Metadata",
                    metadata([("mpris:length", Value::I64(90_000_000))]),
                ),
            ])),
        },
        reply_at,
    );

    for at in [reply_at, reply_at + Duration::from_secs(5)] {
        let snapshot = core.players.snapshot(at);
        assert_eq!(snapshot.playback, Playback::Paused);
        assert_eq!(snapshot.timeline.unwrap().position, 42.0);
    }
}

#[test]
fn position_poll_within_tolerance_supersedes_older_getall_position() {
    let start = Instant::now();
    let mut core = Core::default();
    let initial = appear(&mut core, start);
    core.event(
        Event::Reply {
            ticket: initial,
            values: values("Playing"),
        },
        start,
    );
    let poll_at = start + POSITION_INTERVAL;
    let mut reread = core
        .event(
            Event::Changed {
                owner: OLD,
                values: PlayerValues::default(),
                invalidated: &["Position"],
            },
            poll_at - Duration::from_millis(250),
        )
        .unwrap();
    core.players.mark_read_sent(&mut reread);
    let poll = core.poll_position(poll_at).unwrap();
    core.event(
        Event::PositionReply {
            ticket: poll,
            position: Duration::from_secs(4),
        },
        poll_at,
    );
    let reply_at = poll_at + Duration::from_millis(250);
    core.event(
        Event::Reply {
            ticket: reread,
            values: PlayerValues {
                position: Some(Duration::from_secs(42)),
                ..values("Playing")
            },
        },
        reply_at,
    );

    assert_eq!(
        core.players.snapshot(reply_at).timeline.unwrap().position,
        5.25
    );
}

#[test]
fn invalidated_metadata_requests_one_read_of_the_signaling_owner() {
    let now = Instant::now();
    let mut core = Core::default();
    let initial = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket: initial,
            values: values("Before"),
        },
        now,
    );
    let previous = core.publication(now).unwrap();
    for (owner, invalidated) in [(NEW, &["Metadata"][..]), (OLD, &["Volume"][..])] {
        assert!(
            core.event(
                Event::Changed {
                    owner,
                    values: PlayerValues::default(),
                    invalidated
                },
                now
            )
            .is_none()
        );
    }
    let reread = core
        .event(
            Event::Changed {
                owner: OLD,
                values: PlayerValues::default(),
                invalidated: &["Metadata", "Position", "Metadata"],
            },
            now,
        )
        .unwrap();
    assert_eq!(reread.owner, OLD);
    assert!(core.publication(now).is_none());
    core.event(
        Event::Reply {
            ticket: reread,
            values: values("After"),
        },
        now,
    );
    let next = core.publication(now).unwrap();
    assert!(next.update.revision > previous.update.revision);
    assert_eq!(next.update.snapshot.properties.title, "After");
}

#[test]
fn invalidated_track_promotes_playing_owner() {
    let now = Instant::now();
    let track = |id: &'static str, title: &'static str| {
        decode(&Properties::from([
            ("PlaybackStatus", Value::from("Playing")),
            (
                "Metadata",
                metadata([
                    (
                        "mpris:trackid",
                        Value::ObjectPath(ObjectPath::try_from(id).unwrap()),
                    ),
                    ("xesam:title", Value::from(title)),
                ]),
            ),
        ]))
    };

    for (id, title, newer_activity, winner) in [
        ("/track/two", "Beta", false, NEW),
        ("/track/one", "Beta retitled", false, OLD),
        ("/track/two", "Beta", true, OLD),
    ] {
        let mut core = Core::default();
        for (name, owner, title) in [
            (NAME, OLD, "Alpha"),
            ("org.mpris.MediaPlayer2.beta", NEW, "Beta"),
        ] {
            let ticket = core.event(Event::Enumerated { name, owner }, now).unwrap();
            core.event(
                Event::Reply {
                    ticket,
                    values: track("/track/one", title),
                },
                now,
            );
        }
        assert_eq!(core.players.playing_owner(), Some(OLD));

        let mut reread = core
            .event(
                Event::Changed {
                    owner: NEW,
                    values: PlayerValues::default(),
                    invalidated: &["Metadata"],
                },
                now,
            )
            .unwrap();
        assert_eq!(reread.owner, NEW);
        assert_eq!(core.players.playing_owner(), Some(OLD));

        if newer_activity {
            core.event(
                Event::Changed {
                    owner: OLD,
                    values: track("/track/alpha_next", "Alpha next"),
                    invalidated: &[],
                },
                now,
            );
            core.event(
                Event::Seeked {
                    owner: OLD,
                    position: Duration::from_secs(1),
                },
                now,
            );
            core.players.mark_read_sent(&mut reread);
        }
        core.event(
            Event::Reply {
                ticket: reread,
                values: track(id, title),
            },
            now,
        );
        assert_eq!(
            core.players.playing_owner(),
            Some(winner),
            "{id}, {title}, newer activity: {newer_activity}"
        );
    }
}

#[test]
fn invalidated_title_change_promotes_playing_owner_without_track_id() {
    let now = Instant::now();
    for (before, after, winner) in [("Beta", "Beta next", NEW), ("", "Beta", OLD)] {
        let mut core = Core::default();
        for (name, owner, title) in [
            (NAME, OLD, "Alpha"),
            ("org.mpris.MediaPlayer2.beta", NEW, before),
        ] {
            let ticket = core.event(Event::Enumerated { name, owner }, now).unwrap();
            core.event(
                Event::Reply {
                    ticket,
                    values: values(title),
                },
                now,
            );
        }
        assert_eq!(core.players.playing_owner(), Some(OLD));

        let mut reread = core
            .event(
                Event::Changed {
                    owner: NEW,
                    values: PlayerValues::default(),
                    invalidated: &["Metadata"],
                },
                now,
            )
            .unwrap();
        core.players.mark_read_sent(&mut reread);
        assert_eq!(core.players.playing_owner(), Some(OLD));
        core.event(
            Event::Reply {
                ticket: reread,
                values: values(after),
            },
            now,
        );
        assert_eq!(
            core.players.playing_owner(),
            Some(winner),
            "{before:?} to {after:?}"
        );
    }
}

#[test]
fn bus_loss_publishes_empty_once_and_reconnect_increases_revision() {
    let now = Instant::now();
    let mut core = Core::default();
    core.event(Event::BusLost, now);
    let unavailable = core.publication(now).unwrap();
    assert_eq!(unavailable.update.revision, 1);
    assert_eq!(unavailable.update.snapshot, Snapshot::default());

    let ticket = appear(&mut core, now);
    core.event(
        Event::Reply {
            ticket,
            values: values("Playing"),
        },
        now,
    );
    let playing = core.publication(now).unwrap();
    let later = now + Duration::from_secs(2);
    assert!(core.publication(later).is_none(), "elapsed time alone");
    core.event(
        Event::Seeked {
            owner: OLD,
            position: Duration::from_secs(50),
        },
        later,
    );
    let seeked = core.publication(later).unwrap();
    assert!(seeked.update.revision > playing.update.revision);
    assert_eq!(seeked.update.snapshot.timeline.unwrap().position, 50.0);

    core.event(Event::BusLost, later);
    let lost = core.publication(later).unwrap();
    assert!(lost.update.revision > seeked.update.revision);
    assert_eq!(lost.update.snapshot, Snapshot::default());
    core.event(Event::BusLost, later);
    assert!(core.publication(later).is_none());

    let ticket = appear(&mut core, later);
    core.event(
        Event::Reply {
            ticket,
            values: values("Reconnected"),
        },
        later,
    );
    let reconnected = core.publication(later).unwrap();
    assert!(reconnected.update.revision > lost.update.revision);
}

#[test]
fn caps_player_and_alias_counts_independently() {
    let now = Instant::now();
    let mut core = Core::default();
    for index in 0..MAX_NAMES_PER_OWNER {
        let name = format!("{MPRIS}.alpha.{index}");
        assert!(
            core.appeared(&name, OLD, Appearance::Initial, now)
                .is_some()
        );
    }
    assert!(core.appeared(NAME, OLD, Appearance::Initial, now).is_none());

    for index in 1..MAX_PLAYERS {
        let name = format!("{MPRIS}.other.{index}");
        let owner = format!(":2.{index}");
        assert!(
            core.appeared(&name, &owner, Appearance::Initial, now)
                .is_some()
        );
    }
    assert!(core.appeared(NAME, NEW, Appearance::Initial, now).is_none());
    assert_eq!(core.players.owner_count(), MAX_PLAYERS);
    assert_eq!(core.players.name_count(OLD), MAX_NAMES_PER_OWNER);
}
