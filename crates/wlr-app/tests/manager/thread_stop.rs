use std::sync::mpsc;

use super::*;

#[test]
fn join_until_detaches_a_stuck_thread_at_the_deadline() {
    let (release, blocked) = mpsc::channel::<()>();
    let (report, outcome) = mpsc::channel();
    let bound = Duration::from_millis(30);
    let worker = thread::spawn(move || {
        let _ = blocked.recv();
    });
    thread::spawn(move || {
        let start = Instant::now();
        let detached = join_until(worker, start + bound).is_none();
        let _ = report.send((detached, start.elapsed()));
    });

    let limit = bound + Duration::from_secs(1);
    let result = outcome.recv_timeout(limit);
    drop(release);
    let (detached, elapsed) = result.expect("the join is bounded");
    assert!(detached);
    assert!((bound..limit).contains(&elapsed), "{elapsed:?}");
}

#[test]
fn join_until_returns_the_finished_threads_value() {
    let worker = thread::spawn(|| 42);
    assert_eq!(
        join_until(worker, Instant::now() + Duration::from_secs(1))
            .expect("the worker finished")
            .expect("the worker returned normally"),
        42
    );
}

/// A full journal stream must not hold a stop phase: the line is dropped at
/// once instead of waiting for the reader (review R3-3).
#[cfg(unix)]
#[test]
fn a_full_stream_socket_drops_the_line_without_waiting() {
    use std::os::{fd::AsFd as _, unix::net::UnixStream};

    let (writer, _reader) = UnixStream::pair().expect("socket pair");
    writer
        .set_nonblocking(true)
        .expect("nonblocking writer for filling");
    let chunk = [b'x'; 4096];
    loop {
        match std::io::Write::write(&mut &writer, &chunk) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("filling the socket: {error}"),
        }
    }
    // Back to blocking: only the send flags may keep the next write from waiting.
    writer.set_nonblocking(false).expect("blocking writer");
    let started = Instant::now();
    let outcome = send_line_now(writer.as_fd(), b"manager-stop {}\n");
    assert_eq!(outcome, LineSend::Dropped);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn a_ready_stream_socket_gets_the_whole_line() {
    use std::{
        io::Read as _,
        os::{fd::AsFd as _, unix::net::UnixStream},
    };

    let (writer, mut reader) = UnixStream::pair().expect("socket pair");
    let line = b"manager-stop {\"event\":\"phase\"}\n";
    assert_eq!(send_line_now(writer.as_fd(), line), LineSend::Sent);
    drop(writer);
    let mut received = Vec::new();
    reader.read_to_end(&mut received).expect("read the line");
    assert_eq!(received, line);
}

#[cfg(unix)]
#[test]
fn a_descriptor_that_is_not_a_socket_is_reported_for_an_ordinary_write() {
    use std::os::fd::AsFd as _;

    let path = std::env::temp_dir().join(format!(
        "wallarium-thread-stop-{}-{:?}",
        std::process::id(),
        thread::current().id()
    ));
    let file = std::fs::File::create(&path).expect("temporary file");
    let outcome = send_line_now(file.as_fd(), b"line\n");
    drop(file);
    let _ = std::fs::remove_file(&path);
    assert_eq!(outcome, LineSend::NotSocket);
}
