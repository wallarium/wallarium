//! `write_bounded`: the deadline bounds waiting for writability, never the
//! attempt itself. Time is injected through the deadline argument.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::write_bounded;

/// A deadline that elapsed before the call, as after a long preemption.
fn elapsed_deadline() -> Instant {
    Instant::now()
        .checked_sub(Duration::from_secs(1))
        .expect("monotonic clock is past one second")
}

/// Fills `stream`'s send path until the kernel reports it full.
fn fill(stream: &UnixStream) {
    let chunk = [0_u8; 4096];
    loop {
        match rustix::net::send(stream, &chunk, rustix::net::SendFlags::DONTWAIT) {
            Ok(_) => {}
            Err(rustix::io::Errno::AGAIN) => return,
            Err(error) => panic!("filling the socket: {error}"),
        }
    }
}

/// Runs `write_bounded` on another thread so a regression that blocks in the
/// write fails the test instead of hanging it. Reports both the duration of the
/// call and the instant it returned.
fn write_within(
    stream: UnixStream,
    bytes: Vec<u8>,
    deadline: Instant,
    limit: Duration,
) -> (anyhow::Result<()>, Duration, Instant, UnixStream) {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let started = Instant::now();
        let outcome = write_bounded(&stream, &bytes, deadline);
        let returned = Instant::now();
        let elapsed = returned.duration_since(started);
        let _ = done.send((outcome, elapsed, returned, stream));
    });
    result
        .recv_timeout(limit)
        .expect("write_bounded returned within the limit")
}

#[test]
fn elapsed_deadline_still_writes_into_free_buffer() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    let frame = b"{\"command\":\"desktop-pause\"}\n";
    write_bounded(&stream, frame, elapsed_deadline()).expect("free buffer accepts the frame");
    drop(stream);
    let mut received = Vec::new();
    peer.read_to_end(&mut received).unwrap();
    assert_eq!(received, frame);
}

#[test]
fn elapsed_deadline_on_full_socket_fails_at_once() {
    let (stream, _peer) = UnixStream::pair().unwrap(); // The peer never reads.
    fill(&stream);
    let (outcome, elapsed, _returned, _stream) = write_within(
        stream,
        b"frame\n".to_vec(),
        elapsed_deadline(),
        Duration::from_secs(5),
    );
    let error = outcome.expect_err("a full socket past its deadline fails");
    assert!(
        format!("{error:#}").contains("deadline elapsed"),
        "{error:#}"
    );
    assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
}

#[test]
fn elapsed_deadline_keeps_partial_progress_but_does_not_wait() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    fill(&stream);
    // Free part of the buffer: the first attempt progresses, the next one
    // would have to wait, which an elapsed deadline forbids.
    let mut drained = vec![0; 16 * 1024];
    let freed = peer.read(&mut drained).unwrap();
    assert!(freed > 0);
    let frame = vec![b'x'; 4 * 1024 * 1024];
    let (outcome, elapsed, _returned, _stream) =
        write_within(stream, frame, elapsed_deadline(), Duration::from_secs(5));
    let error = outcome.expect_err("the rest needs a wait past the deadline");
    assert!(
        format!("{error:#}").contains("deadline elapsed"),
        "{error:#}"
    );
    assert!(elapsed < Duration::from_secs(1), "waited {elapsed:?}");
    // The first attempt delivered a prefix despite the elapsed deadline.
    peer.set_nonblocking(true).unwrap();
    let mut delivered = false;
    loop {
        match peer.read(&mut drained) {
            Ok(0) => break,
            Ok(count) => delivered |= drained[..count].contains(&b'x'),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("draining: {error}"),
        }
    }
    assert!(delivered, "no prefix written past the elapsed deadline");
}

#[test]
fn full_socket_waits_in_poll_until_the_deadline_not_in_the_write() {
    // Blocking mode with no SO_SNDTIMEO: a plain write here would never return.
    let (stream, _peer) = UnixStream::pair().unwrap();
    stream.set_nonblocking(false).unwrap();
    stream.set_write_timeout(None).unwrap();
    fill(&stream);
    let deadline = Instant::now() + Duration::from_millis(150);
    let (outcome, _elapsed, returned, stream) = write_within(
        stream,
        b"frame\n".to_vec(),
        deadline,
        Duration::from_secs(5),
    );
    let error = outcome.expect_err("an unread full socket times out");
    assert!(
        format!("{error:#}").contains("deadline elapsed"),
        "{error:#}"
    );
    assert!(
        returned >= deadline,
        "returned {:?} before the deadline",
        deadline.saturating_duration_since(returned)
    );
    // The caller's descriptor mode and timeout are untouched.
    assert_eq!(stream.write_timeout().unwrap(), None);
    let flags = rustix::fs::fcntl_getfl(&stream).unwrap();
    assert!(!flags.contains(rustix::fs::OFlags::NONBLOCK));
}

#[test]
fn full_socket_completes_once_the_peer_drains_before_the_deadline() {
    let (stream, mut peer) = UnixStream::pair().unwrap();
    fill(&stream);
    let reader = thread::spawn(move || {
        let mut sink = Vec::new();
        peer.read_to_end(&mut sink).unwrap();
        sink.len()
    });
    let frame = vec![b'y'; 256 * 1024];
    let (outcome, _elapsed, _returned, stream) = write_within(
        stream,
        frame,
        Instant::now() + Duration::from_secs(5),
        Duration::from_secs(10),
    );
    outcome.expect("progress keeps the write going until it completes");
    drop(stream);
    assert!(reader.join().unwrap() >= 256 * 1024);
}
