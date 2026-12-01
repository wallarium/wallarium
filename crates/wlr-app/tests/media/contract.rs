use super::*;
use serde_json::{Value, json};

const A: &str = "org.mpris.MediaPlayer2.alpha";
const B: &str = "org.mpris.MediaPlayer2.beta";
const ALIAS: &str = "org.mpris.MediaPlayer2.alpha.instance123";
const OWNER_A: &str = ":1.42";
const OWNER_B: &str = ":1.43";

fn track(id: &str, title: &str) -> Metadata {
    Metadata {
        track_id: Some(id.into()),
        title: title.into(),
        artists: vec!["First".into(), "Second".into()],
        length: Some(Duration::from_secs(100)),
        ..Metadata::default()
    }
}

fn values(status: Playback, title: &str) -> PlayerValues {
    PlayerValues {
        status: Some(status),
        metadata: Some(track("/track", title)),
        ..PlayerValues::default()
    }
}

fn add(
    players: &mut Players,
    name: &str,
    owner: &str,
    status: Playback,
    title: &str,
    now: Instant,
) {
    let ticket = players.appeared(name, owner, Appearance::Initial, now);
    players.read(ticket, values(status, title), now);
}

fn receive(delivery: &mut Delivery, revision: u64, snapshot: Snapshot, at: Instant) {
    delivery.receive(Received::new(
        Update {
            revision,
            snapshot,
            thumbnail: None,
            previous_thumbnail_id: None,
        },
        at,
    ));
}

fn deliver(delivery: &mut Delivery, now: Instant, expected: &[Event]) {
    let pending = delivery.pending(now);
    assert_eq!(pending.events(), expected);
    pending.commit();
}

fn timeline(position: f64) -> Event {
    Event::Timeline {
        position,
        duration: 100.0,
    }
}

fn no_cover() -> Event {
    Event::Thumbnail {
        has: false,
        colors: [[0.0; 3]; 5],
    }
}

fn snapshot(playback: Playback, title: &str, position: f64) -> Snapshot {
    Snapshot {
        playback,
        properties: Properties {
            title: title.into(),
            ..Properties::default()
        },
        timeline: Some(Timeline {
            position,
            duration: 100.0,
            rate: 1.0,
            position_revision: 0,
        }),
    }
}

#[test]
fn absent_integration_is_silent_and_enabled_integration_without_a_player_is_stopped() {
    let now = Instant::now();
    let players = Players::default();
    let snapshot = players.snapshot(now);
    assert_eq!(snapshot, Snapshot::default());

    let mut delivery = Delivery::default();
    deliver(&mut delivery, now, &[]);
    receive(&mut delivery, players.revision(), snapshot, now);
    deliver(
        &mut delivery,
        now,
        &[
            Event::Status { enabled: true },
            Event::Properties(Properties::default()),
            no_cover(),
            Event::Playback(Playback::Stopped),
        ],
    );
}

#[test]
fn a_player_already_playing_is_delivered_in_callback_order() {
    let now = Instant::now();
    let mut players = Players::default();
    add(&mut players, A, OWNER_A, Playback::Playing, "Song", now);
    let send_at = now + Duration::from_secs(3);
    let snapshot = players.snapshot(send_at);
    assert_eq!(snapshot.playback, Playback::Playing);
    let properties = Properties {
        title: "Song".into(),
        artist: "First, Second".into(),
        ..Properties::default()
    };
    assert_eq!(snapshot.properties, properties);

    let mut delivery = Delivery::default();
    receive(&mut delivery, players.revision(), snapshot, send_at);
    deliver(
        &mut delivery,
        send_at,
        &[
            Event::Status { enabled: true },
            Event::Properties(properties),
            no_cover(),
            Event::Playback(Playback::Playing),
            timeline(3.0),
        ],
    );
}

#[test]
fn playback_class_beats_name_and_cold_ties_ignore_read_order() {
    let now = Instant::now();
    for (status_a, status_b, winner) in [
        (Playback::Playing, Playback::Paused, A),
        (Playback::Paused, Playback::Playing, B),
        (Playback::Paused, Playback::Stopped, A),
        (Playback::Stopped, Playback::Paused, B),
        (Playback::Paused, Playback::Paused, A),
        (Playback::Playing, Playback::Playing, A),
    ] {
        for reverse in [false, true] {
            let mut players = Players::default();
            let a = players.appeared(A, OWNER_A, Appearance::Initial, now);
            let b = players.appeared(B, OWNER_B, Appearance::Initial, now);
            let mut reads = [(a, values(status_a, A)), (b, values(status_b, B))];
            if reverse {
                reads.reverse();
            }
            for (ticket, values) in reads {
                players.read(ticket, values, now);
            }
            assert_eq!(players.snapshot(now).properties.title, winner);
        }
    }
}

#[test]
fn a_new_playing_owner_overtakes_the_active_player_on_its_first_read() {
    let now = Instant::now();
    let mut players = Players::default();
    add(&mut players, A, OWNER_A, Playback::Paused, "Spotify", now);
    players.changed(OWNER_A, values(Playback::Playing, "Spotify"), &[], now);

    let new = players.appeared(B, OWNER_B, Appearance::Live, now);
    assert_eq!(players.snapshot(now).properties.title, "Spotify");
    players.read(new, values(Playback::Playing, "mpv"), now);
    assert_eq!(players.snapshot(now).properties.title, "mpv");

    players.changed(OWNER_A, values(Playback::Playing, "Spotify next"), &[], now);
    let alias = players.appeared(ALIAS, OWNER_B, Appearance::Live, now);
    players.read(alias, values(Playback::Playing, "mpv"), now);
    assert_eq!(players.snapshot(now).properties.title, "Spotify next");
}

#[test]
fn activity_comes_from_starting_playback_or_changing_the_track_while_playing() {
    let now = Instant::now();
    let mut players = Players::default();
    add(&mut players, A, OWNER_A, Playback::Paused, "Alpha", now);
    add(&mut players, B, OWNER_B, Playback::Paused, "Beta", now);
    for owner in [OWNER_A, OWNER_B] {
        players.changed(
            owner,
            PlayerValues {
                status: Some(Playback::Playing),
                ..PlayerValues::default()
            },
            &[],
            now,
        );
    }
    assert_eq!(players.snapshot(now).properties.title, "Beta");
    let revision = players.revision();

    players.seeked(OWNER_A, Duration::from_secs(10), now);
    players.changed(
        OWNER_A,
        PlayerValues {
            position: Some(Duration::from_secs(5)),
            rate: Some(2.0),
            ..PlayerValues::default()
        },
        &[],
        now,
    );
    let reread = players.read_ticket(OWNER_A).unwrap();
    players.read(reread, values(Playback::Playing, "Alpha reread"), now);
    assert_eq!(players.snapshot(now).properties.title, "Beta");
    assert_eq!(players.revision(), revision);

    players.changed(
        OWNER_A,
        PlayerValues {
            metadata: Some(track("/track", "Alpha next")),
            ..PlayerValues::default()
        },
        &[],
        now,
    );
    assert_eq!(players.snapshot(now).properties.title, "Alpha next");
    players.vanished(A, now);
    assert_eq!(players.snapshot(now).properties.title, "Beta");
}

#[test]
fn old_reads_cannot_resurrect_a_player_or_overwrite_a_new_generation() {
    let now = Instant::now();
    for replacement_owner in [OWNER_A, OWNER_B] {
        let mut players = Players::default();
        let old = players.appeared(A, OWNER_A, Appearance::Initial, now);
        players.vanished(A, now);
        let new = players.appeared(A, replacement_owner, Appearance::Initial, now);
        players.read(new, values(Playback::Paused, "New"), now);
        let revision = players.revision();
        players.read(old, values(Playback::Playing, "Stale"), now);
        assert_eq!(players.snapshot(now).properties.title, "New");
        assert_eq!(players.revision(), revision);
    }
}

#[test]
fn aliases_share_state_until_the_last_name_vanishes() {
    let now = Instant::now();
    let mut players = Players::default();
    add(&mut players, A, OWNER_A, Playback::Playing, "Song", now);
    let revision = players.revision();

    let old = players.read_ticket(OWNER_A).unwrap();
    let alias = players.appeared(ALIAS, OWNER_A, Appearance::Initial, now);
    assert_eq!(alias.owner, OWNER_A);
    players.vanished(A, now);
    players.read(old, values(Playback::Playing, "Stale"), now);
    assert_eq!(players.snapshot(now).properties.title, "Song");
    assert_eq!(players.revision(), revision);
    players.read(alias, values(Playback::Paused, "New"), now);
    assert_eq!(players.snapshot(now).properties.title, "New");

    players.vanished(ALIAS, now);
    assert_eq!(players.snapshot(now), Snapshot::default());
    assert!(players.read_ticket(OWNER_A).is_none());
}

#[test]
fn relevant_invalidations_request_a_reread_only_for_known_owners() {
    let now = Instant::now();
    let mut players = Players::default();
    let ticket = players.appeared(A, OWNER_A, Appearance::Initial, now);
    for (owner, property, reread) in [
        (OWNER_A, "Metadata", true),
        (OWNER_A, "PlaybackStatus", true),
        (OWNER_A, "Position", true),
        (OWNER_A, "Rate", true),
        (OWNER_A, "Volume", false),
        (OWNER_B, "Metadata", false),
    ] {
        assert_eq!(
            players.changed(owner, PlayerValues::default(), &[property], now),
            reread,
            "{owner} {property}"
        );
    }
    players.clear(now);
    players.read(ticket, values(Playback::Playing, "Stale"), now);
    assert_eq!(players.snapshot(now), Snapshot::default());
}

#[test]
fn the_position_reanchors_and_clamps_across_playback_rate_and_track_changes() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let position =
        |players: &Players, seconds| players.snapshot(at(seconds)).timeline.unwrap().position;
    let mut players = Players::default();
    let ticket = players.appeared(A, OWNER_A, Appearance::Initial, start);
    players.read(
        ticket,
        PlayerValues {
            position: Some(Duration::from_secs(4)),
            ..values(Playback::Playing, "Song")
        },
        start,
    );
    players.changed(
        OWNER_A,
        PlayerValues {
            status: Some(Playback::Paused),
            ..PlayerValues::default()
        },
        &[],
        at(2),
    );
    assert_eq!(position(&players, 4), 6.0);
    players.changed(
        OWNER_A,
        PlayerValues {
            status: Some(Playback::Playing),
            rate: Some(-2.0),
            ..PlayerValues::default()
        },
        &[],
        at(4),
    );
    assert_eq!(position(&players, 5), 4.0);
    assert_eq!(position(&players, 8), 0.0);

    players.seeked(OWNER_A, Duration::from_secs(30), at(8));
    assert_eq!(position(&players, 9), 28.0);
    players.changed(
        OWNER_A,
        PlayerValues {
            metadata: Some(track("/next", "Song")),
            ..PlayerValues::default()
        },
        &[],
        at(9),
    );
    assert_eq!(position(&players, 9), 0.0);

    let ticket = players.read_ticket(OWNER_A).unwrap();
    players.read(
        ticket,
        PlayerValues {
            position: Some(Duration::from_secs(98)),
            rate: Some(2.0),
            ..PlayerValues::default()
        },
        at(10),
    );
    assert_eq!(position(&players, 10), 98.0);
    assert_eq!(position(&players, 12), 100.0);

    players.changed(
        OWNER_A,
        PlayerValues {
            metadata: Some(track("/last", "Song")),
            position: Some(Duration::from_secs(7)),
            ..PlayerValues::default()
        },
        &[],
        at(12),
    );
    assert_eq!(position(&players, 12), 7.0);
}

#[test]
fn unknown_and_zero_lengths_have_no_timeline() {
    let now = Instant::now();
    let mut players = Players::default();
    add(&mut players, A, OWNER_A, Playback::Playing, "Song", now);
    for length in [None, Some(Duration::ZERO)] {
        players.changed(
            OWNER_A,
            PlayerValues {
                metadata: Some(Metadata {
                    length,
                    ..track("/track", "Song")
                }),
                ..PlayerValues::default()
            },
            &[],
            now,
        );
        assert!(players.snapshot(now).timeline.is_none());
    }
}

#[test]
fn revision_tracks_observable_changes_and_ignores_elapsed_time() {
    let now = Instant::now();
    let later = now + Duration::from_secs(2);
    let mut players = Players::default();
    let empty = players.revision();
    add(&mut players, A, OWNER_A, Playback::Playing, "Song", now);
    let playing = players.revision();
    assert!(playing > empty);
    assert_ne!(
        players.snapshot(now).timeline,
        players.snapshot(later).timeline
    );
    assert_eq!(players.revision(), playing);
    players.seeked(OWNER_A, Duration::from_secs(2), later);
    assert_eq!(players.revision(), playing);
    players.seeked(OWNER_A, Duration::ZERO, later);
    let seeked = players.revision();
    assert!(seeked > playing);

    let snapshot = players.snapshot(later);
    players.changed(
        OWNER_A,
        PlayerValues {
            metadata: Some(track("/next", "Song")),
            ..PlayerValues::default()
        },
        &[],
        later,
    );
    assert_eq!(players.snapshot(later), snapshot);
    let next_track = players.revision();
    assert!(next_track > seeked);
    players.clear(later);
    assert!(players.revision() > next_track);
    assert_eq!(players.snapshot(later), Snapshot::default());
}

#[test]
fn initial_delivery_is_followed_only_by_the_changed_properties_and_playback() {
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let mut paused = Snapshot {
        playback: Playback::Paused,
        ..Snapshot::default()
    };
    receive(&mut delivery, 1, paused.clone(), now);
    delivery.pending(now).commit();
    receive(&mut delivery, 2, paused.clone(), now);
    deliver(&mut delivery, now, &[]);

    paused.properties.title = "New title".into();
    receive(&mut delivery, 3, paused.clone(), now);
    deliver(
        &mut delivery,
        now,
        &[Event::Properties(paused.properties.clone())],
    );

    paused.playback = Playback::Playing;
    receive(&mut delivery, 4, paused, now);
    deliver(&mut delivery, now, &[Event::Playback(Playback::Playing)]);
}

#[test]
fn thumbnail_changes_follow_identity_and_absence() {
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let colors = [[255, 0, 0], [0, 128, 0], [0, 0, 255], [255; 3], [0; 3]];
    let mut update = Update {
        revision: 1,
        snapshot: snapshot(Playback::Paused, "Song", 10.0),
        thumbnail: Some(Thumbnail { id: 1, colors }),
        previous_thumbnail_id: None,
    };
    let cover = || Event::Thumbnail {
        has: true,
        colors: [
            [1.0, 0.0, 0.0],
            [0.0, 128.0 / 255.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0; 3],
            [0.0; 3],
        ],
    };
    delivery.receive(Received::new(update.clone(), now));
    deliver(
        &mut delivery,
        now,
        &[
            Event::Status { enabled: true },
            Event::Properties(update.snapshot.properties.clone()),
            cover(),
            Event::Playback(Playback::Paused),
            timeline(10.0),
        ],
    );

    update.revision += 1;
    update.thumbnail = Some(Thumbnail {
        id: 1,
        colors: [[0; 3]; 5],
    });
    delivery.receive(Received::new(update.clone(), now));
    deliver(&mut delivery, now, &[]);

    update.revision += 1;
    update.thumbnail = Some(Thumbnail { id: 2, colors });
    delivery.receive(Received::new(update.clone(), now));
    deliver(&mut delivery, now, &[cover()]);

    update.revision += 1;
    update.thumbnail = None;
    delivery.receive(Received::new(update, now));
    deliver(&mut delivery, now, &[no_cover()]);
}

#[test]
fn previous_thumbnail_changes_are_delivered_without_a_thumbnail_event() {
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let mut update = Update {
        revision: 1,
        snapshot: Snapshot::default(),
        thumbnail: Some(Thumbnail {
            id: 2,
            colors: [[0; 3]; 5],
        }),
        previous_thumbnail_id: Some(1),
    };
    delivery.receive(Received::new(update.clone(), now));
    delivery.pending(now).commit();

    update.revision += 1;
    update.previous_thumbnail_id = None;
    delivery.receive(Received::new(update.clone(), now));
    deliver(&mut delivery, now, &[]);
    assert_eq!(delivery.delivered.unwrap().update, update);
}

#[test]
fn periodic_timeline_is_throttled_and_discontinuities_are_immediate() {
    let now = Instant::now();
    let at = |millis| now + Duration::from_millis(millis);
    let mut delivery = Delivery::default();
    let playing = snapshot(Playback::Playing, "Song", 10.0);
    receive(&mut delivery, 1, playing.clone(), now);
    delivery.pending(now).commit();

    receive(&mut delivery, 2, playing, at(400));
    deliver(&mut delivery, at(400), &[]);
    deliver(&mut delivery, at(1_000), &[timeline(11.0)]);

    let retitled = snapshot(Playback::Playing, "Corrected title", 11.25);
    receive(&mut delivery, 3, retitled.clone(), at(1_250));
    deliver(
        &mut delivery,
        at(1_250),
        &[Event::Properties(retitled.properties)],
    );

    receive(
        &mut delivery,
        4,
        snapshot(Playback::Playing, "Corrected title", 12.5),
        at(1_500),
    );
    deliver(&mut delivery, at(1_500), &[]);
    let mut seeked = snapshot(Playback::Playing, "Corrected title", 30.0);
    seeked.timeline.as_mut().unwrap().position_revision = 1;
    receive(&mut delivery, 5, seeked, at(1_600));
    deliver(&mut delivery, at(1_600), &[timeline(30.0)]);

    receive(
        &mut delivery,
        6,
        snapshot(Playback::Paused, "Corrected title", 30.25),
        at(1_850),
    );
    deliver(
        &mut delivery,
        at(1_850),
        &[Event::Playback(Playback::Paused), timeline(30.25)],
    );
    deliver(&mut delivery, at(4_000), &[]);
    receive(
        &mut delivery,
        7,
        snapshot(Playback::Paused, "Corrected title", 45.0),
        at(4_000),
    );
    deliver(&mut delivery, at(4_000), &[timeline(45.0)]);
}

#[test]
fn short_tracks_and_changes_to_timeline_shape_report_immediately() {
    let now = Instant::now();
    let mut delivery = Delivery::default();
    let first = snapshot(Playback::Paused, "First", 0.5);
    receive(&mut delivery, 1, first, now);
    delivery.pending(now).commit();

    let mut next = snapshot(Playback::Paused, "Next", 0.0);
    receive(&mut delivery, 2, next.clone(), now);
    deliver(
        &mut delivery,
        now,
        &[Event::Properties(next.properties.clone()), timeline(0.0)],
    );

    let mut changed = next.timeline.unwrap();
    changed.rate = 2.0;
    next.timeline = Some(changed);
    receive(&mut delivery, 3, next.clone(), now);
    deliver(&mut delivery, now, &[timeline(0.0)]);

    changed.duration = 20.0;
    next.timeline = Some(changed);
    receive(&mut delivery, 4, next.clone(), now);
    let event = Event::Timeline {
        position: 0.0,
        duration: 20.0,
    };
    deliver(&mut delivery, now, std::slice::from_ref(&event));

    next.timeline = None;
    receive(&mut delivery, 5, next.clone(), now);
    deliver(&mut delivery, now, &[]);
    next.timeline = Some(changed);
    receive(&mut delivery, 6, next, now);
    deliver(&mut delivery, now, &[event]);
}

#[test]
fn rejected_ticks_retry_from_the_latest_received_update() {
    let now = Instant::now();
    let later = now + Duration::from_millis(500);
    let mut delivery = Delivery::default();
    receive(
        &mut delivery,
        1,
        snapshot(Playback::Paused, "Old", 4.0),
        now,
    );
    {
        let busy = delivery.pending(now);
        assert!(busy.events().contains(&Event::Playback(Playback::Paused)));
    }
    let new = snapshot(Playback::Playing, "New", 7.0);
    receive(&mut delivery, 2, new.clone(), now);
    deliver(
        &mut delivery,
        later,
        &[
            Event::Status { enabled: true },
            Event::Properties(new.properties),
            no_cover(),
            Event::Playback(Playback::Playing),
            timeline(7.5),
        ],
    );
    deliver(&mut delivery, later, &[]);
}

#[cfg(target_os = "linux")]
#[test]
fn recreated_web_presenter_starts_with_latest_playing() {
    use crate::{
        manager::{MediaBootstrap, Ticket, WorkerConnection, WorkerControl},
        web_presenter::WebMedia,
    };
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::net::UnixStream,
    };
    use wlr_web::CefMediaPlayback;

    let (stream, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let WorkerConnection {
        control,
        wire,
        bootstrap,
    } = WorkerControl::connect_with_bootstrap(
        stream,
        Ticket {
            request: 1,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
        false,
        false,
        Some(MediaBootstrap {
            directory: Default::default(),
            update: None,
            pending_until: Some(Instant::now()),
        }),
        |_| Ok(()),
    )
    .unwrap();
    bootstrap.unwrap();
    assert!(control.wait_for_media());

    let mut first = WebMedia::default();
    let stopped = first.sample(&control, Instant::now()).unwrap();
    assert!(stopped.enabled);
    assert_eq!(stopped.playback, CefMediaPlayback::Stopped);

    let update = Update {
        revision: 1,
        snapshot: snapshot(Playback::Playing, "Song", 10.0),
        thumbnail: None,
        previous_thumbnail_id: None,
    };
    writeln!(peer, "{}", json!({"command":"media","media":update})).unwrap();
    // A status reply confirms the worker has handled the preceding media frame.
    writeln!(peer, "{}", json!({"command":"status"})).unwrap();
    let mut reply = String::new();
    BufReader::new(&peer).read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["event"],
        "status"
    );

    let playing = first.sample(&control, Instant::now()).unwrap();
    assert_eq!(playing.playback, CefMediaPlayback::Playing);

    let restarted = WebMedia::default()
        .sample(&control, Instant::now())
        .unwrap();
    drop(peer);
    wire.join().unwrap().unwrap();
    assert_eq!(restarted.playback, CefMediaPlayback::Playing);
    assert!(restarted.enabled);
    assert_eq!(restarted.properties.title, "Song");
    assert_eq!(restarted.duration, 100.0);
    assert!(restarted.position >= 10.0);
}

#[test]
fn maximum_escaped_text_fits_with_the_worker_command_envelope() {
    for ch in ['"', '\\'] {
        let text = ch.to_string().repeat(MAX_TEXT_BYTES);
        let update = Update {
            revision: u64::MAX,
            thumbnail: Some(Thumbnail {
                id: u64::MAX,
                colors: [[255; 3]; 5],
            }),
            previous_thumbnail_id: Some(u64::MAX - 1),
            snapshot: Snapshot {
                playback: Playback::Playing,
                properties: Properties {
                    title: text.clone(),
                    artist: text.clone(),
                    sub_title: text.clone(),
                    album_title: text.clone(),
                    album_artist: text.clone(),
                    genres: text.clone(),
                    content_type: text,
                },
                timeline: Some(Timeline {
                    position: f64::MAX,
                    duration: f64::MAX,
                    rate: -f64::MIN_POSITIVE,
                    position_revision: u64::MAX,
                }),
            },
        };
        let payload = serde_json::to_string(&update).unwrap();
        // The manager's media command always sends confirmation 1.
        let command = format!(
            "{{\"command\":\"media\",\"sequence\":{},\"confirmation\":1,\"media\":{payload}}}\n",
            u64::MAX
        );
        assert!(
            command.len() <= crate::manager::WORKER_COMMAND_BYTES,
            "{} bytes",
            command.len()
        );
    }
}

#[test]
fn parse_rejects_invalid_json_schema_numbers_and_text() {
    let update = Update {
        revision: 5,
        snapshot: snapshot(Playback::Playing, "Song", 10.0),
        thumbnail: Some(Thumbnail {
            id: 1,
            colors: [[255; 3]; 5],
        }),
        previous_thumbnail_id: None,
    };
    let valid = serde_json::to_string(&update).unwrap();
    assert_eq!(Update::parse(&valid).unwrap(), update);
    let value: Value = serde_json::from_str(&valid).unwrap();
    assert_eq!(value["snapshot"]["playback"], "playing");
    assert_eq!(
        [
            Playback::Stopped as u8,
            Playback::Playing as u8,
            Playback::Paused as u8
        ],
        [0, 1, 2]
    );

    for path in [
        vec![],
        vec!["snapshot"],
        vec!["snapshot", "timeline"],
        vec!["snapshot", "properties"],
        vec!["thumbnail"],
    ] {
        let mut invalid = value.clone();
        let mut object = &mut invalid;
        for field in path {
            object = &mut object[field];
        }
        object["unknown"] = json!(0);
        assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
    }
    for (field, invalid_value) in [
        ("position", json!(-1.0)),
        ("position", json!(null)),
        ("duration", json!(-1.0)),
        ("rate", json!(-16.1)),
        ("rate", json!(16.1)),
    ] {
        let mut invalid = value.clone();
        invalid["snapshot"]["timeline"][field] = invalid_value;
        assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
    }
    for invalid_number in ["NaN", "1e999"] {
        let invalid = valid.replace(
            "\"position\":10.0",
            &format!("\"position\":{invalid_number}"),
        );
        assert!(Update::parse(&invalid).is_err(), "{invalid}");
    }
    for (field, text) in [
        ("sub_title", "x".repeat(MAX_TEXT_BYTES + 1)),
        ("content_type", "mus\u{0085}ic".into()),
    ] {
        let mut invalid = value.clone();
        invalid["snapshot"]["properties"][field] = json!(text);
        assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
    }
    for rate in [-16.0, 16.0] {
        let mut valid = value.clone();
        valid["snapshot"]["timeline"]["rate"] = json!(rate);
        valid["snapshot"]["timeline"]["duration"] = json!(0.0);
        valid["snapshot"]["properties"]["content_type"] = json!("music");
        assert!(Update::parse(&valid.to_string()).is_ok(), "{valid}");
    }
    for bad_color in [json!(-1), json!(256), json!(1.5), json!(null)] {
        let mut invalid = value.clone();
        invalid["thumbnail"]["colors"][0][0] = bad_color;
        assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
    }
    let mut invalid = value.clone();
    invalid["thumbnail"]["colors"][0] = json!([0, 0]);
    assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
    invalid = value;
    invalid.as_object_mut().unwrap().remove("thumbnail");
    assert!(Update::parse(&invalid.to_string()).is_err(), "{invalid}");
}

#[test]
fn parse_requires_a_previous_thumbnail_field_with_a_distinct_positive_id_or_null() {
    let update = Update {
        revision: 1,
        snapshot: Snapshot::default(),
        thumbnail: Some(Thumbnail {
            id: 2,
            colors: [[0; 3]; 5],
        }),
        previous_thumbnail_id: Some(1),
    };
    let mut value = json!(update);
    assert_eq!(Update::parse(&value.to_string()).unwrap(), update);

    for id in [0, 2] {
        value["previous_thumbnail_id"] = json!(id);
        assert!(Update::parse(&value.to_string()).is_err(), "{value}");
    }
    value["previous_thumbnail_id"] = Value::Null;
    assert_eq!(
        Update::parse(&value.to_string())
            .unwrap()
            .previous_thumbnail_id,
        None
    );

    value
        .as_object_mut()
        .unwrap()
        .remove("previous_thumbnail_id");
    assert!(Update::parse(&value.to_string()).is_err(), "{value}");
}

#[test]
fn metadata_is_joined_trimmed_and_bounded_on_utf8_boundaries() {
    let now = Instant::now();
    let mut players = Players::default();
    let ticket = players.appeared(A, OWNER_A, Appearance::Initial, now);
    let prefix = "x".repeat(MAX_TEXT_BYTES - 1);
    players.read(
        ticket,
        PlayerValues {
            metadata: Some(Metadata {
                title: format!(" \t{prefix}éend\n"),
                artists: vec![
                    " First ".into(),
                    String::new(),
                    "\t ".into(),
                    "Sec\0ond".into(),
                ],
                album: " Album\nTitle ".into(),
                album_artists: vec![" Á ".into()],
                genres: vec![" Jazz ".into(), " Soul ".into()],
                ..Metadata::default()
            }),
            ..PlayerValues::default()
        },
        now,
    );
    assert_eq!(
        players.snapshot(now).properties,
        Properties {
            title: prefix,
            artist: "First, Second".into(),
            album_title: "AlbumTitle".into(),
            album_artist: "Á".into(),
            genres: "Jazz, Soul".into(),
            ..Properties::default()
        }
    );
}
