use super::*;
use crate::{
    managed_audio::{
        CutReceipt,
        ipc::{Boundary, End, Observation, Writer},
    },
    manager::Ticket,
};
use std::time::{Duration, Instant};

fn control(request: u64) -> (WorkerControl, std::sync::mpsc::Receiver<serde_json::Value>) {
    let (control, events) = WorkerControl::channel(
        Ticket {
            request,
            connection: 0,
        },
        wlr_platform::StopToken::default(),
    )
    .unwrap();
    control.set_controller_audio(true);
    (control, events)
}
fn cut(request: u64, frame: u64) -> CutReceipt {
    CutReceipt::parse(&serde_json::json!({"request":request,"generation":7,"output_frame":frame,"epoch":request,"origin":0,"ordinal":1}), request).unwrap()
}

#[test]
fn audio_none_before_reader_start_attaches_nothing_and_keeps_worker_running() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (_sender, socket) = UnixDatagram::pair().unwrap();
    let (control, _events) = control(1);
    control
        .command(&serde_json::json!({"command":"audio-none","empty":true}))
        .unwrap();

    assert!(attach(socket, identity, &control).unwrap().is_none());
    assert!(control.sound_link().is_none());
    assert!(!control.0.stop.is_stopped());
}

#[test]
fn attach_rejects_mismatched_request_identity() {
    let identity = Identity::new(2, "0123456789abcdef0123456789abcdef").unwrap();
    for hosted in [true, false] {
        let (_sender, socket) = UnixDatagram::pair().unwrap();
        let (control, _events) = control(1);
        control.set_controller_audio(hosted);

        let error = attach(socket, identity, &control)
            .err()
            .expect("mismatched request must fail regardless of hosted audio");
        assert_eq!(error.to_string(), "mismatched clock reader request");
        assert!(control.sound_link().is_none());
    }
}

#[test]
fn attach_hosted_installs_sound_link_and_starts_reader() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (_sender, socket) = UnixDatagram::pair().unwrap();
    let (control, _events) = control(1);

    let reader = attach(socket, identity, &control)
        .unwrap()
        .expect("hosted audio must start a clock reader");
    assert!(control.sound_link().is_some());
    control.0.stop.stop();
    reader.finish().unwrap();
}

#[test]
fn reader_finish_wakes_idle_reader() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    for finish in [true, false] {
        let (_sender, socket) = UnixDatagram::pair().unwrap();
        let (control, _events) = control(1);
        let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
        thread::sleep(Duration::from_millis(20));

        let (done, completion) = std::sync::mpsc::channel();
        let cleanup = thread::spawn(move || {
            let result = if finish {
                reader.finish()
            } else {
                drop(reader);
                Ok(())
            };
            done.send(result).unwrap();
        });
        completion
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_else(|_| {
                panic!(
                    "idle reader hung during {}",
                    if finish { "finish" } else { "drop" }
                )
            })
            .unwrap();
        cleanup.join().unwrap();
        assert!(!control.0.stop.is_stopped());
    }
}

fn send_paused_snapshot(writer: &mut Writer, request: u64) {
    writer.cut(cut(request, 4800)).unwrap();
    assert!(
        writer
            .send(Some(Observation {
                generation: 7,
                frame: 5280,
                accepted: 5760,
                at: crate::managed_audio::clock::monotonic_ns().unwrap(),
                running: false,
                detached: false,
                mapping: None,
            }))
            .unwrap()
    );
}

fn wait_for_paused_snapshot(control: &WorkerControl) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while control.controller_media_time().unwrap() != Duration::from_millis(10) {
        assert!(Instant::now() < deadline, "paused snapshot was not applied");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reader_applies_snapshot_after_idle() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (mut writer, socket) = Writer::pair(identity).unwrap();
    let (control, _events) = control(1);
    let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
    control.prepared(1, 1, 4).unwrap();
    thread::sleep(Duration::from_millis(30));

    send_paused_snapshot(&mut writer, 1);
    wait_for_paused_snapshot(&control);
    reader.finish().unwrap();
}

#[test]
fn reader_applies_held_snapshot_when_source_becomes_prepared() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (mut writer, socket) = Writer::pair(identity).unwrap();
    let (control, _events) = control(1);
    let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
    send_paused_snapshot(&mut writer, 1);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(control.controller_media_time().unwrap(), Duration::ZERO);

    control.prepared(1, 1, 4).unwrap();
    wait_for_paused_snapshot(&control);
    reader.finish().unwrap();
}

#[test]
fn reader_keeps_b_zero_coalesces_backlog_preserves_preparation_gate_and_actually_joins() {
    let identity = Identity::new(2, "0123456789abcdef0123456789abcdef").unwrap();
    let (mut writer, socket) = Writer::pair(identity).unwrap();
    let (control, _events) = control(2);
    let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
    for _ in 0..500 {
        writer.send(None).unwrap();
    }
    assert_eq!(control.controller_media_time().unwrap(), Duration::ZERO);
    writer.cut(cut(2, 4800)).unwrap();
    let at = crate::managed_audio::clock::monotonic_ns().unwrap();
    let observation = Observation {
        generation: 7,
        frame: 5280,
        accepted: 5760,
        at,
        running: false,
        detached: false,
        mapping: None,
    };
    writer.send(Some(observation)).unwrap();
    thread::sleep(Duration::from_millis(20));
    assert_eq!(
        control.controller_media_time().unwrap(),
        Duration::ZERO,
        "reader must wait for prepared source"
    );
    control.prepared(1, 1, 4).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while control.controller_media_time().ok() != Some(Duration::from_millis(10)) {
        assert!(Instant::now() < deadline);
        writer
            .send(Some(Observation {
                at: crate::managed_audio::clock::monotonic_ns().unwrap(),
                ..observation
            }))
            .unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    let end = End {
        boundary: Boundary {
            generation: 7,
            frame: 5760,
        },
        at: crate::managed_audio::clock::monotonic_ns().unwrap(),
    };
    writer.end(end).unwrap();
    while !writer.send(None).unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    // Explicit stop is a lifecycle signal, not a datagram EOF inference.
    control.0.stop.stop();
    reader.finish().unwrap();
    assert!(
        !control.0.finished.load(Ordering::Acquire),
        "reader join grants no renderer retirement authority"
    );
}

#[test]
fn malformed_packet_stops_source_and_reader_error_is_observed_by_actual_join() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (sender, socket) = UnixDatagram::pair().unwrap();
    let (control, _events) = control(1);
    let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
    sender.send(&[b'x'; MAX_PACKET + 50]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while !control.0.stop.is_stopped() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(reader.finish().is_err());
}

#[test]
fn peer_close_is_neither_eof_nor_cleanup_ack_and_owned_stop_wakes_reader() {
    let identity = Identity::new(1, "0123456789abcdef0123456789abcdef").unwrap();
    let (sender, socket) = UnixDatagram::pair().unwrap();
    let (control, _events) = control(1);
    let reader = Reader::spawn(socket, identity, control.clone()).unwrap();
    drop(sender);
    thread::sleep(Duration::from_millis(15));
    assert!(!control.0.stop.is_stopped() && !reader.join.as_ref().unwrap().is_finished());
    reader.finish().unwrap();
    assert!(!control.0.finished.load(Ordering::Acquire));
}

#[test]
fn duplicated_reader_endpoint_is_cloexec_and_not_inherited_by_actual_exec_child() {
    use std::os::fd::AsRawFd;
    let (_sender, receiver) = UnixDatagram::pair().unwrap();
    let owned = duplicate_endpoint(&receiver).unwrap();
    assert!(
        rustix::io::fcntl_getfd(&owned)
            .unwrap()
            .contains(rustix::io::FdFlags::CLOEXEC)
    );
    let status = std::process::Command::new("/bin/sh")
        .args(["-c", "test -d /dev/fd && test ! -e \"/dev/fd/$1\"", "sh"])
        .arg(owned.as_raw_fd().to_string())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "actual exec child must not retain renderer clock capability"
    );
}
