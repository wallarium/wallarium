use super::*;
use std::io::Write;
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-script-body-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn body(&self, bytes: &[u8]) -> StreamBody {
        std::fs::write(self.0.join("body.js"), bytes).unwrap();
        StreamBody::new(
            File::open(self.0.join("body.js")).unwrap(),
            0,
            bytes.len() as u64,
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Sink {
    blocked: bool,
    max_write: usize,
    bytes: Vec<u8>,
    calls: usize,
}
impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.calls += 1;
        assert!(bytes.len() <= STREAM_CHUNK);
        if self.blocked {
            return Err(ErrorKind::WouldBlock.into());
        }
        let count = bytes.len().min(self.max_write);
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        panic!("body service must not flush");
    }
}
#[test]
fn blocked_sink_retains_one_chunk_and_short_writes_send_every_byte_once() {
    let fixture = Fixture::new();
    let expected: Vec<u8> = (0..STREAM_CHUNK * 2 + 17)
        .map(|i| (i % 251) as u8)
        .collect();
    let mut body = fixture.body(&expected);
    let mut sink = Sink {
        blocked: true,
        max_write: 997,
        bytes: Vec::new(),
        calls: 0,
    };
    let address = body.buffer.as_ptr();
    for _ in 0..32 {
        assert!(!body.write_next(&mut sink).unwrap());
        assert_eq!(body.read, STREAM_CHUNK as u64);
        assert_eq!(body.sent, 0);
        assert_eq!(body.buffer.len(), STREAM_CHUNK);
        assert_eq!(body.buffer.as_ptr(), address);
    }
    sink.blocked = false;
    for _ in 0..expected.len().div_ceil(997) + 8 {
        if body.write_next(&mut sink).unwrap() {
            break;
        }
    }
    assert_eq!(sink.bytes, expected);
    assert_eq!(body.sent, body.length());
    assert_eq!(body.buffer.as_ptr(), address);
    let calls = sink.calls;
    assert!(body.write_next(&mut sink).unwrap());
    assert_eq!(sink.calls, calls, "completed body performs no more writes");
}
#[test]
fn truncation_and_read_failure_are_errors_growth_does_not_expand_admitted_body() {
    let fixture = Fixture::new();
    let mut truncated = fixture.body(&vec![17; STREAM_CHUNK * 2]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(fixture.0.join("body.js"))
        .unwrap()
        .set_len(STREAM_CHUNK as u64)
        .unwrap();
    let mut bytes = Vec::new();
    assert!(!truncated.write_next(&mut bytes).unwrap());
    assert!(
        matches!(truncated.write_next(&mut bytes), Err(WebError::Asset(reason)) if reason.contains("truncated"))
    );
    assert_eq!(bytes.len(), STREAM_CHUNK);
    let mut grown = fixture.body(b"initial");
    std::fs::OpenOptions::new()
        .append(true)
        .open(fixture.0.join("body.js"))
        .unwrap()
        .write_all(b"not admitted")
        .unwrap();
    let mut bytes = Vec::new();
    assert!(grown.write_next(&mut bytes).unwrap());
    assert_eq!(bytes, b"initial");
    let write_only = File::create(fixture.0.join("write-only.js")).unwrap();
    write_only.set_len(1).unwrap();
    let mut failed = StreamBody::new(write_only, 0, 1);
    assert!(
        matches!(failed.write_next(&mut Vec::new()), Err(WebError::Asset(reason)) if reason.contains("read failed"))
    );
}
