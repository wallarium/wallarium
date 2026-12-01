use super::*;

fn identity(request: u64) -> Identity {
    Identity::new(request, "0123456789abcdef0123456789abcdef").unwrap()
}
fn cut(request: u64) -> CutReceipt {
    CutReceipt::parse(&json!({"request":request,"generation":7,"output_frame":4800,"epoch":request,"origin":0,"ordinal":11}), request).unwrap()
}
fn receive(socket: &UnixDatagram, identity: Identity) -> Snapshot {
    let mut bytes = [0; MAX_PACKET + 1];
    let count = socket.recv(&mut bytes).unwrap();
    Snapshot::parse(&bytes[..count], identity).unwrap()
}

#[test]
fn a_closed_renderer_drops_clock_datagrams_without_faulting_playback() {
    let (mut writer, receiver) = Writer::pair(identity(2)).unwrap();
    drop(receiver);

    assert!(!writer.send(None).unwrap());
    assert!(!writer.send(None).unwrap());
}

#[test]
fn full_queue_keeps_bounded_complete_state_and_original_time_through_terminal_replay() {
    let id = identity(2);
    let (mut writer, socket) = Writer::pair(id).unwrap();
    socket.set_nonblocking(true).unwrap();
    rustix::net::sockopt::set_socket_send_buffer_size(&*writer.socket, 4096).unwrap();
    writer.cut(cut(2)).unwrap();
    let clock = Observation {
        generation: 7,
        frame: 5000,
        accepted: 5480,
        at: 8_000_000_000,
        running: true,
        detached: false,
        mapping: None,
    };
    let mut sent = 0;
    while writer.send(Some(clock)).unwrap() {
        sent += 1;
        assert!(
            sent < 10_000,
            "bounded kernel backpressure must be observed"
        );
    }
    let end = End {
        boundary: Boundary {
            generation: 7,
            frame: 5480,
        },
        at: clock.at + 10_000_000,
    };
    writer.end(end).unwrap();
    assert!(
        !writer.send(None).unwrap(),
        "terminal state survives WouldBlock"
    );
    for _ in 0..sent {
        let received = receive(&socket, id);
        assert_eq!(
            received.clock,
            Some(clock),
            "retry must never refresh original evidence time"
        );
        assert!(received.ended.is_none());
    }
    assert!(writer.send(None).unwrap());
    let terminal = receive(&socket, id);
    assert_eq!(terminal.cut, Some(cut(2)));
    assert_eq!(terminal.draining, Some(end.boundary));
    assert_eq!(terminal.ended, Some(end));
    assert!(terminal.clock.is_none());
    assert!(writer.send(None).unwrap());
    let repeated = receive(&socket, id);
    assert_eq!(repeated.ended, terminal.ended);
    assert!(repeated.ordinal > terminal.ordinal);
    assert!(
        writer.bytes.capacity() <= MAX_PACKET,
        "no growing userspace queue"
    );
}

#[test]
fn endpoint_identity_and_packet_bound_are_checked_before_application() {
    let id = identity(1);
    let (mut writer, socket) = Writer::pair(id).unwrap();
    writer.send(None).unwrap();
    let uncut = receive(&socket, id);
    assert!(uncut.cut.is_none() && uncut.clock.is_none());
    assert!(Snapshot::parse(&[], id).is_err());
    assert!(Snapshot::parse(&vec![b' '; MAX_PACKET + 1], id).is_err());
    writer.cut(cut(1)).unwrap();
    writer.send(None).unwrap();
    let mut bytes = [0; MAX_PACKET + 1];
    let count = socket.recv(&mut bytes).unwrap();
    assert!(Snapshot::parse(&bytes[..count], identity(2)).is_err());
    assert!(
        Snapshot::parse(
            &bytes[..count],
            Identity::new(1, "fedcba9876543210fedcba9876543210").unwrap()
        )
        .is_err()
    );
    let mut value: Value = serde_json::from_slice(&bytes[..count]).unwrap();
    value["clock"] = json!({"generation":8,"frame":4800,"accepted":5280,"at":1,"running":true});
    assert!(Snapshot::parse(&serde_json::to_vec(&value).unwrap(), id).is_err());
    value["clock"] = Value::Null;
    value["cut"] = Value::Null;
    value["draining"] = json!({"generation":7,"output_frame":5280});
    assert!(Snapshot::parse(&serde_json::to_vec(&value).unwrap(), id).is_err());
    assert!(
        writer.cut(cut(2)).is_err(),
        "B cut must never be published on A capability"
    );
}

/// The playback-rate map travels with the observation; without it the
/// observation keeps exactly the fields it had before the playback rate.
#[test]
fn a_clock_map_round_trips_and_is_absent_at_identity() {
    use super::super::rate::{Change, Mapping};
    let plain = Observation {
        generation: 7,
        frame: 5000,
        accepted: 5480,
        at: 8_000_000_000,
        running: true,
        detached: false,
        mapping: None,
    };
    let mut keys: Vec<_> = plain.value().as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["accepted", "at", "frame", "generation", "running"]);
    let mapped = Observation {
        mapping: Some(Mapping {
            media: 9_000,
            rate: 200,
            next: Some(Change {
                frame: 5_400,
                media: 9_800,
                rate: 25,
            }),
        }),
        ..plain
    };
    let id = identity(2);
    let (mut writer, socket) = Writer::pair(id).unwrap();
    writer.cut(cut(2)).unwrap();
    assert!(writer.send(Some(mapped)).unwrap());
    assert_eq!(receive(&socket, id).clock, Some(mapped));
    assert!(writer.send(Some(plain)).unwrap());
    assert_eq!(receive(&socket, id).clock, Some(plain));
}
