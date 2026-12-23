use super::*;
use crate::{
    media::{Playback, Received, Snapshot, Thumbnail, Timeline, Update},
    media_source::Source,
};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use std::sync::Arc;
use wlr_content::ProjectKind;

fn update(revision: u64) -> Update {
    Update {
        revision,
        thumbnail: None,
        previous_thumbnail_id: None,
        snapshot: Snapshot {
            playback: Playback::Playing,
            timeline: Some(Timeline {
                position: 3.0,
                duration: 90.0,
                rate: 2.0,
                position_revision: 0,
            }),
            ..Snapshot::default()
        },
    }
}

#[cfg(target_os = "linux")]
fn sampled(revision: u64) -> Received {
    Received::new(update(revision), Instant::now() - Duration::from_secs(2))
}

fn with_cover(revision: u64, id: u64, previous_thumbnail_id: Option<u64>) -> Update {
    let mut update = update(revision);
    update.thumbnail = Some(Thumbnail {
        id,
        colors: [[5, 10, 15]; 5],
    });
    update.previous_thumbnail_id = previous_thumbnail_id;
    update
}

fn write_cover(directory: &Path, id: u64, rgba: [u8; 4]) -> PathBuf {
    let media = directory.join("media");
    fs::create_dir_all(&media).unwrap();
    let path = media.join(format!("art-{id}.png"));
    PngEncoder::new(File::create(&path).unwrap())
        .write_image(&rgba, 1, 1, ExtendedColorType::Rgba8)
        .unwrap();
    path
}

#[cfg(target_os = "linux")]
fn receive_media(peer: &mut UnixStream, revision: u64) {
    let frame = receive(peer, WORKER_COMMAND_BYTES).unwrap();
    assert_eq!(frame["command"], "media");
    assert_eq!(frame["sequence"], 1);
    assert_eq!(frame["confirmation"], 1);
    assert_eq!(frame["media"]["revision"], revision);
    assert!(
        frame["media"]["snapshot"]["timeline"]["position"]
            .as_f64()
            .unwrap()
            >= 7.0
    );
}

fn no_frame(peer: &UnixStream) {
    let mut buffer = [0; 1];
    assert_eq!(
        rustix::net::recv(
            peer,
            &mut buffer[..],
            rustix::net::RecvFlags::DONTWAIT | rustix::net::RecvFlags::PEEK
        ),
        Err(rustix::io::Errno::AGAIN),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn manager_sends_one_update_per_observed_revision_to_scene_and_web_workers() {
    let mut fixture = tests::Fixture::new();
    let (source, slot) = Source::fake();
    fixture.server.media = Some(source);
    let (mut scene, mut scene_peer) = fixture.cpu_worker("scene");
    let (mut candidate, mut candidate_peer) = fixture.cpu_worker("candidate");
    let (mut video, mut video_peer) = fixture.cpu_worker("video");
    let (mut web, mut web_peer) = fixture.cpu_worker("web");
    for (worker, peer, kind) in [
        (&mut scene, &mut scene_peer, ProjectKind::Scene),
        (&mut candidate, &mut candidate_peer, ProjectKind::Scene),
        (&mut video, &mut video_peer, ProjectKind::Video),
        (&mut web, &mut web_peer, ProjectKind::Web),
    ] {
        fixture
            .server
            .send_worker_bootstrap(worker, Some(kind), json!({}), None)
            .unwrap();
        let bootstrap = receive(peer, WORKER_BOOTSTRAP_BYTES).unwrap();
        assert!(bootstrap.get("media").is_none());
        if kind == ProjectKind::Video {
            assert!(bootstrap.get("media_pending_ms").is_none());
        } else {
            assert_eq!(bootstrap["media_pending_ms"], 0);
        }
    }
    fixture.server.active.insert("scene".into(), scene);
    fixture
        .server
        .candidates
        .insert("candidate".into(), candidate);
    fixture.server.active.insert("video".into(), video);
    fixture.server.candidates.insert("web".into(), web);

    for revision in [1, 3] {
        *slot.lock().unwrap() = Some(sampled(revision));
        fixture.server.poll_media();
        fixture.server.poll_media();
        receive_media(&mut scene_peer, revision);
        receive_media(&mut candidate_peer, revision);
        receive_media(&mut web_peer, revision);
        for peer in [&scene_peer, &candidate_peer, &video_peer, &web_peer] {
            no_frame(peer);
        }
        if revision == 1 {
            *slot.lock().unwrap() = Some(sampled(2));
        }
    }
}

#[test]
fn scene_shared_and_web_launch_bootstraps_deliver_media_before_worker_run() {
    let mut fixture = tests::Fixture::new();
    let (source, slot) = Source::fake();
    fixture.server.media = Some(source);
    let directory = fixture.server.directory.clone();
    let pixel = [5, 10, 15, 255];
    write_cover(&directory, 7, pixel);
    *slot.lock().unwrap() = Some(Received::new(
        with_cover(8, 7, None),
        Instant::now() - Duration::from_secs(2),
    ));
    for (name, kind, message) in [
        ("scene", Some(ProjectKind::Scene), json!({})),
        ("shared", None, json!({"shared_group":"test"})),
        ("web", Some(ProjectKind::Web), json!({})),
    ] {
        let (mut worker, mut peer) = fixture.cpu_worker(name);
        fixture
            .server
            .send_worker_bootstrap(&mut worker, kind, message, None)
            .unwrap();
        let input = receive(&mut peer, WORKER_BOOTSTRAP_BYTES).unwrap();
        assert_eq!(input["media"]["revision"], 8);
        assert_eq!(input["media"]["thumbnail"]["id"], 7);
        assert_eq!(worker.media_sent, Some(8));
        fixture.server.active.insert(name.into(), worker);

        let (wire, _peer) = UnixStream::pair().unwrap();
        run_worker_with_media(
            wire,
            Ticket {
                request: 1,
                connection: 0,
            },
            wlr_platform::StopToken::default(),
            false,
            false,
            Some(MediaBootstrap {
                directory: directory.clone(),
                update: Some(input["media"].clone()),
                pending_until: None,
            }),
            |_| {
                Ok(|control: &WorkerControl| {
                    let media = control.media_since(0).unwrap();
                    assert_eq!(media.update.revision, 8);
                    assert!(media.update.snapshot.timeline.unwrap().position >= 7.0);
                    let thumbnail = media.thumbnail.unwrap();
                    assert_eq!((thumbnail.id, thumbnail.width, thumbnail.height), (7, 1, 1));
                    assert_eq!(thumbnail.rgba.as_slice(), pixel.as_slice());
                    Ok(())
                })
            },
        )
        .unwrap();

        fixture.server.poll_media();
        no_frame(&peer);
    }
    let (mut video, mut peer) = fixture.cpu_worker("video");
    fixture
        .server
        .send_worker_bootstrap(&mut video, Some(ProjectKind::Video), json!({}), None)
        .unwrap();
    assert!(
        receive(&mut peer, WORKER_BOOTSTRAP_BYTES)
            .unwrap()
            .get("media")
            .is_none()
    );
    assert_eq!(video.media_sent, None);
}

#[cfg(target_os = "linux")]
#[test]
fn cold_start_first_update_sees_discovery_result() {
    const TEST_LIMIT: Duration = Duration::from_secs(5);
    let assert_playing = |snapshot: &Received| {
        assert_eq!(snapshot.update.snapshot.playback, Playback::Playing);
        assert_eq!(snapshot.update.snapshot.properties.title, "B");
    };
    let status_round_trip = |fixture: &mut tests::Fixture| {
        let stream = &mut fixture.server.active.get_mut("scene").unwrap().stream;
        send(stream, &json!({"command":"status"})).unwrap();
        assert_eq!(
            receive(stream, WORKER_COMMAND_BYTES).unwrap()["event"],
            "status"
        );
    };

    for (timeout, publish_before_deadline) in [
        (Duration::from_secs(30), true),
        (Duration::from_millis(200), false),
    ] {
        let mut fixture = tests::Fixture::new();
        let (mut worker, mut peer) = fixture.cpu_worker("scene");
        let (source, slot) = Source::fake_pending(timeout);
        fixture.server.media = Some(source);
        fixture
            .server
            .send_worker_bootstrap(&mut worker, Some(ProjectKind::Scene), json!({}), None)
            .unwrap();
        let mut input = receive(&mut peer, WORKER_BOOTSTRAP_BYTES).unwrap();
        assert!(input.get("media").is_none());
        let bootstrap = worker_media_bootstrap(&fixture.server.directory, &mut input).unwrap();
        let deadline = bootstrap
            .pending_until
            .expect("discovery wait in bootstrap");
        let ticket = worker.ticket;
        fixture.server.active.insert("scene".into(), worker);

        let (first_tick, ticks) = mpsc::channel();
        let (finish, finished) = mpsc::channel::<()>();
        let runner = thread::spawn(move || {
            run_worker_with_media(
                peer,
                ticket,
                wlr_platform::StopToken::default(),
                false,
                false,
                Some(bootstrap),
                |_| {
                    Ok(|control: &WorkerControl| {
                        first_tick.send((
                            Instant::now(),
                            control.media_since(0),
                            control.clone(),
                        ))?;
                        finished.recv_timeout(TEST_LIMIT)?;
                        Ok(())
                    })
                },
            )
        });

        let publish = |fixture: &mut tests::Fixture| {
            let mut snapshot = sampled(1);
            snapshot.update.snapshot.properties.title = "B".into();
            *slot.lock().unwrap() = Some(snapshot);
            fixture.server.poll_media();
        };
        if publish_before_deadline {
            status_round_trip(&mut fixture);
            assert!(matches!(
                ticks.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            publish(&mut fixture);
        }

        let (started, first, control) = ticks.recv_timeout(TEST_LIMIT).unwrap();
        let first = first.expect("media visible on the first tick");
        if publish_before_deadline {
            assert_eq!(first.update.revision, 1);
            assert_playing(&first);
        } else {
            assert!(started >= deadline);
            let seen = first.update.revision;
            assert_eq!(seen, 1);
            assert_eq!(first.update.snapshot, Snapshot::default());
            assert!(first.thumbnail.is_none() && first.previous_thumbnail.is_none());
            let mut delivery = media::Delivery::default();
            delivery.receive(first);
            assert!(control.media_since(seen).is_none());

            publish(&mut fixture);
            assert_eq!(fixture.server.active["scene"].media_sent, Some(1));
            status_round_trip(&mut fixture);
            let playing = control.media_since(seen).unwrap();
            assert_eq!(playing.update.revision, 2);
            assert_playing(&playing);
            assert_eq!(control.media_since(0).unwrap().update.revision, seen);
            assert!(control.media_since(2).is_none());
            delivery.receive(playing);

            let pending = delivery.pending(Instant::now());
            assert!(
                pending
                    .events()
                    .contains(&media::Event::Status { enabled: true })
            );
            assert!(
                pending
                    .events()
                    .contains(&media::Event::Playback(Playback::Stopped))
            );
            pending.commit();
            let pending = delivery.pending(Instant::now());
            assert!(
                pending
                    .events()
                    .contains(&media::Event::Playback(Playback::Playing))
            );
        }
        finish.send(()).unwrap();
        runner.join().unwrap().unwrap();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn expired_empty_discovery_seeds_stopped() {
    let mut fixture = tests::Fixture::new();
    let (source, slot) = Source::fake_pending(Duration::ZERO);
    fixture.server.media = Some(source);
    let (mut worker, mut peer) = fixture.cpu_worker("scene");
    fixture
        .server
        .send_worker_bootstrap(&mut worker, Some(ProjectKind::Scene), json!({}), None)
        .unwrap();
    let mut input = receive(&mut peer, WORKER_BOOTSTRAP_BYTES).unwrap();
    let bootstrap = worker_media_bootstrap(&fixture.server.directory, &mut input).unwrap();
    let ticket = worker.ticket;
    fixture.server.active.insert("scene".into(), worker);

    run_worker_with_media(
        peer,
        ticket,
        wlr_platform::StopToken::default(),
        false,
        false,
        Some(bootstrap),
        |_| {
            Ok(|control: &WorkerControl| {
                let mut delivery = media::Delivery::default();
                let mut seen = 0;
                if let Some(first) = control.media_since(seen) {
                    seen = first.update.revision;
                    delivery.receive(first);
                }
                let tick = delivery.pending(Instant::now());
                assert!(
                    tick.events()
                        .contains(&media::Event::Playback(Playback::Stopped)),
                    "first tick after expired discovery: {:?}",
                    tick.events()
                );
                tick.commit();

                *slot.lock().unwrap() = Some(sampled(1));
                fixture.server.poll_media();
                let stream = &mut fixture.server.active.get_mut("scene").unwrap().stream;
                send(stream, &json!({"command":"status"}))?;
                assert_eq!(receive(stream, WORKER_COMMAND_BYTES)?["event"], "status");

                let playing = control
                    .media_since(seen)
                    .expect("the manager snapshot must have a newer local revision");
                assert!(playing.update.revision > seen);
                delivery.receive(playing);
                let tick = delivery.pending(Instant::now());
                assert!(
                    tick.events()
                        .contains(&media::Event::Playback(Playback::Playing)),
                    "first tick after publication: {:?}",
                    tick.events()
                );
                tick.commit();
                Ok(())
            })
        },
    )
    .unwrap();
}

#[test]
fn worker_media_discovery_ends_on_stop_or_wire_close() {
    for disconnect in [false, true] {
        let (wire, mut peer) = UnixStream::pair().unwrap();
        let (completed, completion) = mpsc::channel();
        let runner = thread::spawn(move || {
            let result = run_worker_with_media(
                wire,
                Ticket {
                    request: 1,
                    connection: 0,
                },
                wlr_platform::StopToken::default(),
                false,
                false,
                Some(MediaBootstrap {
                    directory: PathBuf::new(),
                    update: None,
                    pending_until: Some(Instant::now() + Duration::from_secs(30)),
                }),
                |_| Ok(|_: &WorkerControl| panic!("cancelled discovery started the worker")),
            );
            completed.send(result).unwrap();
        });

        send(&mut peer, &json!({"command":"status"})).unwrap();
        assert_eq!(
            receive(&mut peer, WORKER_COMMAND_BYTES).unwrap()["event"],
            "status"
        );
        if disconnect {
            drop(peer);
        } else {
            send(&mut peer, &json!({"command":"stop"})).unwrap();
            assert_eq!(
                receive(&mut peer, WORKER_COMMAND_BYTES).unwrap()["event"],
                "retired"
            );
        }
        let result = completion.recv_timeout(Duration::from_secs(5)).unwrap();
        if !disconnect {
            result.unwrap();
        }
        runner.join().unwrap();
    }
}

#[test]
fn media_wire_keeps_the_newest_revision_and_rejects_malformed_payload() {
    let (wire, mut peer) = UnixStream::pair().unwrap();
    let stop = wlr_platform::StopToken::default();
    let (control, thread) = WorkerControl::connect(
        wire,
        Ticket {
            request: 1,
            connection: 0,
        },
        stop.clone(),
    )
    .unwrap();
    let command = |revision| json!({"command":"media","sequence":99,"confirmation":1,"media":update(revision)});
    for revision in [3, 2, 4, 4] {
        send(&mut peer, &command(revision)).unwrap();
    }
    send(
        &mut peer,
        &json!({"command":"media","media":{"revision":5,"previous_thumbnail_id":null}}),
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !stop.is_stopped() {
        assert!(Instant::now() < deadline, "the malformed update is refused");
        std::thread::sleep(Duration::from_millis(1));
    }
    control.finish(&Ok(())).unwrap();

    let error = thread.join().unwrap().unwrap_err();
    assert!(format!("{error:#}").contains("worker media update"));
    assert!(stop.is_stopped(), "wire errors still stop the source");
    assert_eq!(control.media_since(3).unwrap().update, update(4));
    assert!(control.media_since(4).is_none());
}

fn connect_media_worker(
    directory: &Path,
    update: Option<Value>,
) -> (
    WorkerControl,
    UnixStream,
    std::thread::JoinHandle<Result<()>>,
) {
    let (wire, peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    peer.set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let WorkerConnection {
        control,
        wire,
        bootstrap,
    } = WorkerControl::connect_with_bootstrap(
        wire,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
        false,
        false,
        Some(MediaBootstrap {
            directory: directory.to_owned(),
            update,
            pending_until: None,
        }),
        |_| Ok(()),
    )
    .unwrap();
    bootstrap.unwrap();
    (control, peer, wire)
}

fn deliver_media(control: &WorkerControl, peer: &mut UnixStream, update: Update) -> Received {
    send(peer, &json!({"command":"media","media":update})).unwrap();
    send(peer, &json!({"command":"status"})).unwrap();
    assert_eq!(
        receive(peer, WORKER_COMMAND_BYTES).unwrap()["event"],
        "status"
    );
    let snapshot = control.media_since(update.revision - 1).unwrap();
    assert_eq!(snapshot.update.revision, update.revision);
    snapshot
}

#[test]
fn fresh_and_lagging_workers_use_manager_previous_cover() {
    let fixture = tests::Fixture::new();
    let directory = &fixture.server.directory;
    let a = [255, 0, 0, 255];
    let b = [0, 255, 0, 255];
    let c = [0, 0, 255, 255];
    for (id, pixel) in [(1, a), (2, b), (3, c)] {
        write_cover(directory, id, pixel);
    }
    let assert_pair = |snapshot: Received, current: [u8; 4], previous: [u8; 4]| {
        assert_eq!(snapshot.thumbnail.unwrap().rgba.as_slice(), &current);
        assert_eq!(
            snapshot.previous_thumbnail.unwrap().rgba.as_slice(),
            &previous
        );
    };

    let (lagging, mut lagging_peer, lagging_wire) = connect_media_worker(directory, None);
    let first = deliver_media(&lagging, &mut lagging_peer, with_cover(1, 1, None));
    assert_eq!(first.thumbnail.unwrap().rgba.as_slice(), &a);
    assert!(first.previous_thumbnail.is_none());

    let (fresh, peer, wire) =
        connect_media_worker(directory, Some(json!(with_cover(2, 2, Some(1)))));
    assert_pair(fresh.media_since(0).unwrap(), b, a);
    drop(peer);
    wire.join().unwrap().unwrap();

    let third = with_cover(3, 3, Some(2));
    let (fresh, peer, wire) = connect_media_worker(directory, Some(json!(third)));
    assert_pair(fresh.media_since(0).unwrap(), c, b);
    assert_pair(deliver_media(&lagging, &mut lagging_peer, third), c, b);
    drop(peer);
    wire.join().unwrap().unwrap();
    drop(lagging_peer);
    lagging_wire.join().unwrap().unwrap();
}

#[test]
fn worker_wire_reuses_decoded_covers_and_falls_back_on_unreadable_files() {
    let fixture = tests::Fixture::new();
    let directory = &fixture.server.directory;
    let first_path = write_cover(directory, 1, [5, 10, 15, 255]);
    write_cover(directory, 2, [25, 30, 35, 255]);
    fs::write(directory.join("media/art-4.png"), b"invalid PNG").unwrap();

    let (control, mut peer, wire) = connect_media_worker(directory, None);
    let mut deliver = |revision, id, previous_id| {
        deliver_media(&control, &mut peer, with_cover(revision, id, previous_id))
    };
    let first = deliver(1, 1, None).thumbnail.unwrap();
    assert_eq!(first.rgba.as_slice(), &[5, 10, 15, 255]);
    fs::remove_file(first_path).unwrap();
    let repeated = deliver(2, 1, None).thumbnail.unwrap();
    assert!(Arc::ptr_eq(&first, &repeated));

    let snapshot = deliver(3, 2, Some(1));
    let second = snapshot.thumbnail.unwrap();
    assert_eq!(second.rgba.as_slice(), &[25, 30, 35, 255]);
    assert!(Arc::ptr_eq(&first, &snapshot.previous_thumbnail.unwrap()));
    let snapshot = deliver(4, 1, Some(2));
    assert!(Arc::ptr_eq(&first, &snapshot.thumbnail.unwrap()));
    assert!(Arc::ptr_eq(&second, &snapshot.previous_thumbnail.unwrap()));

    let snapshot = deliver(5, 3, Some(1));
    assert!(snapshot.update.thumbnail.is_none());
    assert!(snapshot.thumbnail.is_none());
    assert_eq!(snapshot.update.previous_thumbnail_id, Some(1));
    assert!(Arc::ptr_eq(&first, &snapshot.previous_thumbnail.unwrap()));
    assert_eq!(snapshot.update.snapshot.playback, Playback::Playing);

    let snapshot = deliver(6, 2, Some(4));
    assert_eq!(snapshot.thumbnail.unwrap().id, 2);
    assert!(snapshot.update.previous_thumbnail_id.is_none());
    assert!(snapshot.previous_thumbnail.is_none());

    write_cover(directory, 3, [45, 50, 55, 255]);
    write_cover(directory, 4, [65, 70, 75, 255]);
    for (revision, id, previous_id) in [(7, 3, 4), (8, 4, 3)] {
        let snapshot = deliver(revision, id, Some(previous_id));
        assert!(snapshot.update.thumbnail.is_none());
        assert!(snapshot.thumbnail.is_none());
        assert!(snapshot.update.previous_thumbnail_id.is_none());
        assert!(snapshot.previous_thumbnail.is_none());
    }
    assert_eq!(deliver(9, 2, None).thumbnail.unwrap().id, 2);
    drop(peer);
    wire.join().unwrap().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn blocked_media_fanout_yields_to_control() {
    use std::{
        io::{self, Write},
        os::fd::AsRawFd,
    };
    use wlr_control::{
        framing::{FrameReader, write_frame},
        protocol::{ClientFrame, Reply, Request, ServerFrame},
    };

    const BLOCKED: usize = 32;
    const READY: &str = "Z";
    let mut fixture = tests::Fixture::new();
    let assignment = fixture.assignment(READY);
    fixture.install(vec![assignment]);
    let (source, slot) = Source::fake();
    fixture.server.media = Some(source);
    let _blocked_peers: Vec<_> = (0..BLOCKED)
        .map(|index| {
            let output = format!("A{index:02}");
            let (mut worker, peer) = fixture.cpu_worker(&output);
            worker.media_sent = Some(0);
            fixture.server.active.insert(output, worker);
            peer
        })
        .collect();
    let (mut ready, mut ready_peer) = fixture.cpu_worker(READY);
    ready.media_sent = Some(0);
    let ready_fd = ready.stream.as_raw_fd();
    fixture.server.active.insert(READY.into(), ready);

    let clock = latency::Clock::manual();
    fixture.server.latency.clock = clock.clone();
    let started = clock.now();
    let latest_revision = 7;
    *slot.lock().unwrap() = Some(Received::new(
        update(latest_revision),
        started - Duration::from_secs(2),
    ));

    let (sender, receiver) = mpsc::sync_channel(1);
    let receiver = ControlReceiver {
        receiver,
        max_wait: ControlQueue::MANAGER.max_wait,
        waker: fixture.server.waker.clone(),
        clock: clock.clone(),
    };
    let (stream, client) = UnixStream::pair().unwrap();
    let mut client = FrameReader::new(client);
    let token = fixture.server.revision + 1;
    write_frame(client.get_mut(), &ClientFrame::Accept { id: 1, token }).unwrap();
    assert!(
        sender
            .try_send(Queued {
                stream,
                since: started,
                incoming: control::Incoming::Request {
                    contract: wlr_control::protocol::Contract::PROTOCOL,
                    id: 1,
                    request: Request::Stop {
                        outputs: tests::outputs(Some(READY)),
                    },
                    real_since: Instant::now(),
                },
            })
            .is_ok()
    );

    let mut blocked_writes = 0;
    fixture.server.poll_media_with(
        || clock.now(),
        |stream, frame, deadline| {
            if stream.as_raw_fd() == ready_fd {
                let mut writer = stream;
                writer.write_all(frame)?;
                return Ok(());
            }
            blocked_writes += 1;
            // A permanently full socket uses the remaining wait without writing any bytes.
            clock.advance(deadline.saturating_duration_since(clock.now()));
            Err(io::Error::from(io::ErrorKind::WouldBlock).into())
        },
    );

    let dispatch = receiver.try_next_control().unwrap().unwrap().unwrap();
    assert_eq!(blocked_writes, BLOCKED);
    let queued_for = dispatch.dequeued.duration_since(dispatch.since);
    assert!(
        queued_for <= Duration::from_millis(20),
        "stop waited {queued_for:?}"
    );
    fixture
        .server
        .dispatch(dispatch, &wlr_platform::StopToken::default());
    assert!(matches!(
        client.read::<ServerFrame>().unwrap(),
        Some(ServerFrame::Offer { id: 1, .. })
    ));
    assert!(matches!(
        client.read::<ServerFrame>().unwrap(),
        Some(ServerFrame::Result {
            id: 1,
            reply: Reply::Accepted { .. }
        })
    ));
    assert_eq!(fixture.server.active[READY].stage, Stage::Retiring);
    receive_media(&mut ready_peer, latest_revision);
    assert_eq!(
        receive(&mut ready_peer, WORKER_COMMAND_BYTES).unwrap()["command"],
        "stop"
    );
    no_frame(&ready_peer);
}

#[cfg(target_os = "linux")]
#[test]
fn starved_media_turn_defers_instead_of_disabling() {
    use std::{
        io::{self, Write},
        os::fd::AsRawFd,
    };

    let mut fixture = tests::Fixture::new();
    let (source, slot) = Source::fake();
    fixture.server.media = Some(source);
    // The active BTreeMap visits A before B.
    let (mut stuck, stuck_peer) = fixture.cpu_worker("A");
    let (mut deferred, mut deferred_peer) = fixture.cpu_worker("B");
    stuck.media_sent = Some(0);
    deferred.media_sent = Some(0);
    let stuck_fd = stuck.stream.as_raw_fd();
    let deferred_fd = deferred.stream.as_raw_fd();
    let stuck_pid = stuck.owned.id();
    fixture.server.active.insert("A".into(), stuck);
    fixture.server.active.insert("B".into(), deferred);

    let revision = 7;
    *slot.lock().unwrap() = Some(sampled(revision));
    let clock = latency::Clock::manual();
    fixture.server.poll_media_with(
        || clock.now(),
        |stream, _, deadline| {
            if stream.as_raw_fd() == stuck_fd {
                assert_eq!(deadline, clock.now() + MEDIA_WRITE_LIMIT);
                clock.advance(MEDIA_WRITE_LIMIT);
            } else {
                assert_eq!(stream.as_raw_fd(), deferred_fd);
                assert_eq!(clock.now(), deadline);
            }
            Err(io::Error::from(io::ErrorKind::WouldBlock).into())
        },
    );

    assert_eq!(fixture.server.active["A"].media_sent, None);
    assert_eq!(fixture.server.active["B"].media_sent, Some(0));
    no_frame(&stuck_peer);
    no_frame(&deferred_peer);
    let journal = take_journal();
    let media_lines: Vec<_> = journal
        .iter()
        .filter(|line| line.contains("media disabled"))
        .collect();
    assert_eq!(media_lines.len(), 1);
    assert!(media_lines[0].contains(&format!("pid={stuck_pid}:")));
    assert!(fixture.server.media_retry);
    let retry_at = clock.now();
    assert_eq!(fixture.server.next_poll(retry_at), Some(retry_at));

    fixture.server.poll_media_with(
        || clock.now(),
        |stream, frame, deadline| {
            assert_eq!(stream.as_raw_fd(), deferred_fd);
            assert_eq!(deadline, retry_at + MEDIA_WRITE_LIMIT);
            let mut writer = stream;
            writer.write_all(frame)?;
            Ok(())
        },
    );
    assert_eq!(fixture.server.active["B"].media_sent, Some(revision));
    receive_media(&mut deferred_peer, revision);
    assert!(!fixture.server.media_retry);
    fixture.server.poll_media_with(
        || clock.now(),
        |_, _, _| panic!("the completed fanout should not write again"),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn full_worker_socket_disables_media_once_and_other_workers_keep_receiving() {
    let mut fixture = tests::Fixture::new();
    let (source, slot) = Source::fake();
    fixture.server.media = Some(source);
    let (mut stuck, _stuck_peer) = fixture.cpu_worker("A");
    let (mut ready, mut ready_peer) = fixture.cpu_worker("B");
    stuck.media_sent = Some(0);
    ready.media_sent = Some(0);
    let chunk = [0_u8; WORKER_COMMAND_BYTES];
    loop {
        match rustix::net::send(&stuck.stream, &chunk, rustix::net::SendFlags::DONTWAIT) {
            Ok(_) => {}
            Err(rustix::io::Errno::AGAIN) => break,
            Err(error) => panic!("filling the socket: {error}"),
        }
    }
    fixture.server.active.insert("A".into(), stuck);
    fixture.server.active.insert("B".into(), ready);

    *slot.lock().unwrap() = Some(sampled(1));
    let started = Instant::now();
    fixture.server.poll_media();
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(MEDIA_WRITE_LIMIT, Duration::from_millis(20));
    let worker = &fixture.server.active["A"];
    assert_eq!(worker.media_sent, None);
    assert_eq!(worker.stage, Stage::Active);
    assert!(!worker.failed_or_finished());
    assert!(fixture.server.last_error.is_none());
    receive_media(&mut ready_peer, 1);
    let journal = take_journal();
    let media_lines: Vec<_> = journal
        .iter()
        .filter(|line| line.contains("media disabled"))
        .collect();
    assert_eq!(media_lines.len(), 1);
    assert!(media_lines[0].contains("deadline elapsed"));

    *slot.lock().unwrap() = Some(sampled(2));
    fixture.server.poll_media();
    receive_media(&mut ready_peer, 2);
    assert!(
        take_journal()
            .iter()
            .all(|line| !line.contains("media disabled"))
    );
}
