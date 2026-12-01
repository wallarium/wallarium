//! Framing over a real socket pair: limits, incomplete frames, read-ahead.

use std::{io::Write, net::Shutdown, os::unix::net::UnixStream};

use serde_json::{Value, json};
use wlr_control::framing::{
    FrameError, FrameReader, MAX_ACCEPT_FRAME_BYTES, MAX_FRAME_BYTES, encode_frame, write_frame,
};

#[test]
fn frames_cross_a_socket_pair_including_read_ahead_and_splits() {
    let (mut left, right) = UnixStream::pair().unwrap();
    // Two frames in one write, then a frame split across writes.
    left.write_all(b"{\"a\":1}\n{\"b\":2}\n{\"c\"").unwrap();
    left.write_all(b":3}\n").unwrap();
    write_frame(&mut left, &json!({"d": "x\ny"})).unwrap();
    left.shutdown(Shutdown::Write).unwrap();
    let mut reader = FrameReader::new(right);
    let frames: Vec<Value> = std::iter::from_fn(|| reader.read().unwrap()).collect();
    assert_eq!(
        frames,
        vec![
            json!({"a":1}),
            json!({"b":2}),
            json!({"c":3}),
            json!({"d":"x\ny"})
        ]
    );
}

#[test]
fn incomplete_frame_is_never_decoded() {
    let (mut left, right) = UnixStream::pair().unwrap();
    left.write_all(b"{\"type\":\"stop\"}").unwrap(); // no newline
    drop(left);
    let mut reader = FrameReader::new(right);
    match reader.read::<Value>() {
        Err(FrameError::Incomplete { buffered }) => assert_eq!(buffered, 15),
        other => panic!("expected incomplete, got {other:?}"),
    }
}

#[test]
fn clean_end_of_stream_is_none() {
    let (left, right) = UnixStream::pair().unwrap();
    drop(left);
    assert!(FrameReader::new(right).read::<Value>().unwrap().is_none());
}

#[test]
fn oversized_frames_are_refused_on_both_sides() {
    let big = "x".repeat(MAX_FRAME_BYTES);
    assert!(matches!(
        encode_frame(&json!(big)),
        Err(FrameError::TooLarge { limit }) if limit == MAX_FRAME_BYTES
    ));
    // Just under the bound passes: JSON is the string plus two quotes.
    let fits = "x".repeat(MAX_FRAME_BYTES - 3);
    assert_eq!(encode_frame(&json!(fits)).unwrap().len(), MAX_FRAME_BYTES);

    // Reader: no newline within the bound.
    let line = vec![b'1'; MAX_ACCEPT_FRAME_BYTES + 10];
    let mut reader = FrameReader::with_limit(line.as_slice(), MAX_ACCEPT_FRAME_BYTES);
    assert!(matches!(
        reader.read_raw(),
        Err(FrameError::TooLarge { limit }) if limit == MAX_ACCEPT_FRAME_BYTES
    ));
    // Reader: a newline exactly at the bound is still too large.
    let mut line = vec![b'1'; 16];
    line.push(b'\n');
    let mut reader = FrameReader::with_limit(line.as_slice(), 16);
    assert!(matches!(
        reader.read_raw(),
        Err(FrameError::TooLarge { .. })
    ));
    let mut reader = FrameReader::with_limit(line.as_slice(), 17);
    assert_eq!(reader.read_raw().unwrap().unwrap().len(), 16);
}

#[test]
fn timeout_keeps_the_partial_frame_for_resumption() {
    let (mut left, right) = UnixStream::pair().unwrap();
    right
        .set_read_timeout(Some(std::time::Duration::from_millis(20)))
        .unwrap();
    let mut reader = FrameReader::new(right);
    left.write_all(b"{\"a\":").unwrap();
    assert!(matches!(reader.read_raw(), Err(FrameError::Io(_))));
    assert!(reader.has_buffered());
    left.write_all(b"1}\n").unwrap();
    assert_eq!(reader.read::<Value>().unwrap(), Some(json!({"a":1})));
}

#[test]
fn invalid_json_is_a_decode_error() {
    let mut reader = FrameReader::new(&b"{nope}\n"[..]);
    assert!(matches!(reader.read::<Value>(), Err(FrameError::Decode(_))));
}
