use super::*;
use crate::{
    CefMediaPlayback, CefMediaProperties, CefMediaThumbnail,
    cef_media::{Kind, Snapshot},
    cef_property_wire as property,
};

fn snapshot(enabled: bool) -> CefMediaSnapshot {
    // Only the wire framing matters here. The model test covers valid PNGs.
    let mut cover = vec![0; DATA * 3];
    cover[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    CefMediaSnapshot {
        enabled,
        properties: CefMediaProperties {
            title: "Track".into(),
            ..Default::default()
        },
        thumbnail: CefMediaThumbnail::from_png(&cover, [[1, 2, 3]; 5]),
        ..Default::default()
    }
}

fn packet(sender: &mut Sender) -> Vec<u8> {
    packet_at(sender, Instant::now())
}

fn packet_at(sender: &mut Sender, now: Instant) -> Vec<u8> {
    let mut packet = Vec::new();
    sender
        .try_write(CefViewId::FIRST, now, true, &mut packet)
        .unwrap();
    packet
}

fn push_packet(media: &mut Assembly, packet: &[u8], now: Instant) -> Option<Encoded> {
    let (consumed, update) = media.push(packet, now).unwrap().unwrap();
    assert_eq!(consumed, packet.len(), "expected exactly one media packet");
    update
}

#[test]
fn interleaved_property_and_media_packets_apply_only_when_complete() {
    let now = Instant::now();
    let mut sender = Sender::default();
    sender.offer(snapshot(true)).unwrap();
    let mut media = Assembly::default();
    let mut properties = property::Assembly::default();

    let property_packet = |offset: u32, payload: &[u8]| {
        let mut bytes = vec![0; property::HEADER];
        bytes[..4].copy_from_slice(b"WLPR");
        crate::cef_ipc::put_view(&mut bytes, CefViewId::FIRST);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        bytes[12..20].copy_from_slice(&27u64.to_le_bytes());
        bytes[20..24].copy_from_slice(&6u32.to_le_bytes());
        bytes[24..28].copy_from_slice(&offset.to_le_bytes());
        bytes[28..32].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    };

    let first = packet(&mut sender);
    assert!(media.push(&first[..HEADER + 1], now).unwrap().is_none());
    let mut stream = first;
    stream.extend(property_packet(0, b"abc"));
    stream.extend(packet(&mut sender));
    stream.extend(property_packet(3, b"def"));
    while sender.pending() {
        stream.extend(packet(&mut sender));
    }

    let mut media_update = None;
    let mut property_update = None;
    let mut offset = 0;
    while offset < stream.len() {
        let remaining = &stream[offset..];
        if remaining.starts_with(MAGIC) {
            let (consumed, update) = media.push(remaining, now).unwrap().unwrap();
            offset += consumed;
            if let Some(update) = update {
                assert_eq!(offset, stream.len(), "media applies at its final chunk");
                assert!(media_update.replace(update).is_none());
            }
        } else {
            let chunk = properties.push(remaining, Duration::ZERO).unwrap().unwrap();
            offset += chunk.consumed;
            if let Some(update) = chunk.complete {
                assert!(property_update.replace(update).is_none());
            }
        }
    }
    assert_eq!(property_update.unwrap(), (27, b"abcdef".to_vec()));
    let media_update = media_update.unwrap();
    assert_eq!(media_update.revision, 1);
    let decoded = Snapshot::decode(&media_update.bytes, 1).unwrap();
    assert_eq!(decoded.part(Kind::Status)["enabled"], true);
}

#[test]
fn queued_final_media_packet_survives_late_helper_poll() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
    use std::io::{Read, pipe};

    use crate::cef_media_state::{Browser, Due, Listeners};

    let paused_snapshot = |mut seed: u32| {
        let pixels: Vec<_> = (0..32 * 32 * 3)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                seed as u8
            })
            .collect();
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&pixels, 32, 32, ExtendedColorType::Rgb8)
            .unwrap();
        let snapshot = CefMediaSnapshot {
            enabled: true,
            playback: CefMediaPlayback::Paused,
            thumbnail: CefMediaThumbnail::from_png(&png, [[1, 2, 3]; 5]),
            ..Default::default()
        };
        (snapshot, png)
    };

    let now = Instant::now();
    let mut sender = Sender::default();
    let mut media = Assembly::default();
    let mut browser = Browser::default();
    let document = (1, 1, 1);
    let mut page = Listeners::default();
    let words = crate::cef_personal::WordsStopped::told(true);
    assert!(page.register(Kind::Thumbnail, ()).is_none());

    sender.offer(paused_snapshot(1).0).unwrap();
    while sender.pending() {
        if let Some(update) = push_packet(&mut media, &packet_at(&mut sender, now), now) {
            browser.accept(update);
        }
    }
    let (ticket, first) = browser.next(document).unwrap();
    browser.acknowledge(ticket);
    let first = Snapshot::decode(&first.bytes, 1).unwrap();
    assert_eq!(page.accept(first, words), Some([true; 5]));
    let Some((_, Due::Part(first, _))) = page.next(Kind::Thumbnail, 1) else {
        panic!("the first cover is due");
    };

    let (snapshot, png) = paused_snapshot(2);
    sender.offer(snapshot).unwrap();
    let final_packet = loop {
        let packet = packet_at(&mut sender, now);
        if !sender.pending() {
            break packet;
        }
        assert!(push_packet(&mut media, &packet, now).is_none());
    };
    assert!(
        media.partial.is_some(),
        "the prefix must span at least one packet"
    );
    let (mut input, mut output) = pipe().unwrap();
    output.write_all(&final_packet).unwrap();

    let late = now + PARTIAL_TIMEOUT + Duration::from_millis(1);
    let mut poll = media.poll(late);
    let mut queued = [0; PACKET];
    let count = input.read(&mut queued).unwrap();
    assert_eq!(count, final_packet.len());
    let (consumed, complete) = poll.push(&queued[..count]).unwrap().unwrap();
    assert_eq!(consumed, count);
    poll.finish();
    if let Some(update) = complete {
        browser.accept(update);
    }

    let (_, latest) = browser
        .next(document)
        .expect("the queued final packet must deliver revision 2 without a new offer");
    assert_eq!(latest.revision, 2);
    let latest = Snapshot::decode(&latest.bytes, 2).unwrap();
    assert_eq!(
        page.accept(latest, words),
        Some([false, false, true, false, false])
    );
    let Some((_, Due::Part(latest, _))) = page.next(Kind::Thumbnail, 2) else {
        panic!("the second cover is due");
    };
    let cover = &latest.part(Kind::Thumbnail)["thumbnail"];
    assert_ne!(cover, &first.part(Kind::Thumbnail)["thumbnail"]);
    let payload = cover
        .as_str()
        .unwrap()
        .strip_prefix("data:image/png;base64,")
        .unwrap();
    assert_eq!(STANDARD.decode(payload).unwrap(), png);
}

#[test]
fn media_poll_finish_expires_by_the_sampled_instant() {
    // Backdate the sample so a fresh clock read in finish would expire the prefix.
    let late = Instant::now();
    let deadline = late - Duration::from_secs(1);
    let start = deadline - PARTIAL_TIMEOUT;
    let mut sender = Sender::default();
    sender.offer(snapshot(true)).unwrap();
    let prefix = packet_at(&mut sender, start);

    let mut media = Assembly::default();
    assert!(push_packet(&mut media, &prefix, start).is_none());
    let poll = media.poll(deadline);
    poll.finish();
    assert!(
        media.partial.is_some(),
        "the prefix is still valid at the deadline"
    );

    let mut expired = Assembly::default();
    assert!(push_packet(&mut expired, &prefix, start).is_none());
    expired.poll(deadline + Duration::from_millis(1)).finish();
    assert!(expired.partial.is_none());

    let mut poll = media.poll(deadline);
    let mut complete = None;
    while sender.pending() {
        let packet = packet_at(&mut sender, start);
        let (consumed, update) = poll.push(&packet).unwrap().unwrap();
        assert_eq!(consumed, packet.len());
        complete = update;
        assert!(push_packet(&mut expired, &packet, late).is_none());
    }
    poll.finish();
    let update = complete.expect("the queued continuation must complete the snapshot");
    assert_eq!(update.revision, 1);
}

#[test]
fn timeline_ticks_do_not_starve_cover() {
    const TICKS: u32 = 12;
    let second = Duration::from_secs(1);
    let mut now = Instant::now();
    let mut sender = Sender::default();
    let mut media = Assembly::default();
    let expected = Snapshot::decode(&snapshot(true).encode(1).unwrap(), 1).unwrap();
    let cover = &expected.part(Kind::Thumbnail)["thumbnail"];
    assert!(cover.as_str().unwrap().len() > DATA);

    let mut last_update = None;
    for tick in 1..=TICKS {
        now += second;
        sender
            .offer(CefMediaSnapshot {
                playback: CefMediaPlayback::Playing,
                position: f64::from(tick),
                duration: 60.0,
                ..snapshot(true)
            })
            .unwrap();
        media.expire(now);
        if let Some(update) = push_packet(&mut media, &packet_at(&mut sender, now), now) {
            let decoded = Snapshot::decode(&update.bytes, update.revision).unwrap();
            assert_eq!(&decoded.part(Kind::Thumbnail)["thumbnail"], cover);
            last_update = Some(update);
        }
    }
    assert!(
        last_update.is_some(),
        "cover must complete during timeline ticks"
    );

    while sender.pending() {
        now += second;
        media.expire(now);
        if let Some(update) = push_packet(&mut media, &packet_at(&mut sender, now), now) {
            last_update = Some(update);
        }
    }
    let last_update = last_update.unwrap();
    assert_eq!(last_update.revision, u64::from(TICKS));
    let decoded = Snapshot::decode(&last_update.bytes, last_update.revision).unwrap();
    assert_eq!(
        decoded.part(Kind::Timeline)["position"].as_f64(),
        Some(f64::from(TICKS))
    );
}

#[test]
fn replacement_keeps_started_transfer_and_only_newest_unsent_revision() {
    let now = Instant::now();
    let mut sender = Sender::default();
    let mut media = Assembly::default();
    sender.offer(snapshot(false)).unwrap();
    sender.offer(snapshot(true)).unwrap();
    let first = packet_at(&mut sender, now);
    assert_eq!(first[8..16], 2_u64.to_le_bytes());
    assert!(push_packet(&mut media, &first, now).is_none());

    sender.offer(snapshot(true)).unwrap();
    sender.offer(snapshot(false)).unwrap();
    let mut stale_packets = vec![first];
    for revision in [2_u64, 4] {
        loop {
            assert!(sender.pending(), "revision {revision} is still pending");
            let packet = packet_at(&mut sender, now);
            assert_eq!(packet[8..16], revision.to_le_bytes());
            let update = push_packet(&mut media, &packet, now);
            if revision == 2 {
                stale_packets.push(packet);
            }
            if let Some(update) = update {
                assert_eq!(update.revision, revision);
                break;
            }
        }
    }
    assert!(!sender.pending());
    for packet in stale_packets {
        assert!(push_packet(&mut media, &packet, now).is_none());
    }

    sender.offer(snapshot(true)).unwrap();
    assert!(push_packet(&mut media, &packet_at(&mut sender, now), now).is_none());
    // The remaining packets were sent on time but reach the receiver after expiry.
    let resumed = now + PARTIAL_TIMEOUT + Duration::from_millis(1);
    media.expire(resumed);
    while sender.pending() {
        assert!(push_packet(&mut media, &packet_at(&mut sender, now), resumed).is_none());
    }
}

#[derive(Default)]
struct Writer {
    error: Option<ErrorKind>,
    calls: usize,
    bytes: Vec<u8>,
}
impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        if let Some(error) = self.error {
            return Err(error.into());
        }
        self.bytes.write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        panic!("media must never flush or wait")
    }
}

#[test]
fn busy_pipe_preserves_started_transfer_behind_control() {
    let now = Instant::now();
    let mut sender = Sender::default();
    sender.offer(snapshot(true)).unwrap();
    let first = packet_at(&mut sender, now);
    let mut writer = Writer {
        error: Some(ErrorKind::WouldBlock),
        ..Default::default()
    };
    sender
        .try_write(CefViewId::FIRST, now, false, &mut writer)
        .unwrap();
    assert_eq!(writer.calls, 0, "nonempty pipe gets no media writes");
    sender
        .try_write(CefViewId::FIRST, now, true, &mut writer)
        .unwrap();
    assert_eq!(writer.calls, 1, "WouldBlock returns after a single write");
    writer.error = Some(ErrorKind::Interrupted);
    sender
        .try_write(CefViewId::FIRST, now, true, &mut writer)
        .unwrap();
    assert_eq!(writer.calls, 2, "Interrupted returns after a single write");
    assert!(writer.bytes.is_empty());

    sender.offer(snapshot(true)).unwrap();
    sender.offer(snapshot(false)).unwrap();
    writer.error = None;
    let pause = b"WLBA";
    writer.write_all(pause).unwrap();
    while sender.pending() {
        sender
            .try_write(CefViewId::FIRST, now, true, &mut writer)
            .unwrap();
    }
    assert_eq!(&writer.bytes[..pause.len()], pause);
    let continuation = &writer.bytes[pause.len()..];
    assert_eq!(continuation[8..16], 1_u64.to_le_bytes());
    assert_eq!(continuation[20..24], (DATA as u32).to_le_bytes());
    let mut media = Assembly::default();
    assert!(push_packet(&mut media, &first, now).is_none());
    let mut completed = Vec::new();
    let mut remaining = continuation;
    while !remaining.is_empty() {
        let (consumed, update) = media.push(remaining, now).unwrap().unwrap();
        remaining = &remaining[consumed..];
        if let Some(update) = update {
            completed.push(update.revision);
        }
    }
    assert_eq!(completed, [1, 3]);
}

#[test]
fn partial_timeout_starts_the_newest_waiting_snapshot_from_its_first_packet() {
    let now = Instant::now();
    let mut sender = Sender::default();
    let mut media = Assembly::default();
    sender.offer(snapshot(true)).unwrap();
    assert!(push_packet(&mut media, &packet_at(&mut sender, now), now).is_none());
    sender.offer(snapshot(false)).unwrap();

    let mut blocked = Writer {
        error: Some(ErrorKind::WouldBlock),
        ..Default::default()
    };
    sender
        .try_write(
            CefViewId::FIRST,
            now + Duration::from_millis(500),
            true,
            &mut blocked,
        )
        .unwrap();
    blocked.error = Some(ErrorKind::Interrupted);
    sender
        .try_write(
            CefViewId::FIRST,
            now + Duration::from_secs(1),
            true,
            &mut blocked,
        )
        .unwrap();

    let deadline = now + PARTIAL_TIMEOUT;
    let first = packet_at(&mut sender, deadline);
    // The receiver expires only after the deadline, before reading the packet.
    let resumed = deadline + Duration::from_millis(1);
    media.expire(resumed);
    assert_eq!(first[8..16], 2_u64.to_le_bytes());
    assert_eq!(first[20..24], 0_u32.to_le_bytes());
    assert!(push_packet(&mut media, &first, resumed).is_none());
    let mut completed = Vec::new();
    while sender.pending() {
        if let Some(update) = push_packet(&mut media, &packet_at(&mut sender, resumed), resumed) {
            completed.push(update.revision);
        }
    }
    assert_eq!(completed, [2]);
}

#[test]
fn a_long_pause_restarts_the_latest_partial_snapshot_from_its_first_packet() {
    let now = Instant::now();
    let mut sender = Sender::default();
    let mut media = Assembly::default();
    sender.offer(snapshot(true)).unwrap();
    let first = packet_at(&mut sender, now);
    assert!(media.push(&first, now).unwrap().unwrap().1.is_none());

    let resumed = now + PARTIAL_TIMEOUT + Duration::from_millis(1);
    media.expire(resumed);
    let retry = packet_at(&mut sender, resumed);
    assert_eq!(retry, first);
    assert!(media.push(&retry, resumed).unwrap().unwrap().1.is_none());
    let mut complete = None;
    while sender.pending() {
        let packet = packet_at(&mut sender, resumed);
        complete = media.push(&packet, resumed).unwrap().unwrap().1;
    }
    assert_eq!(complete.unwrap().revision, 1);
}
