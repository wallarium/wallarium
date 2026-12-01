use super::*;
use crate::assets::stream_body::STREAM_CHUNK;
use std::fs::File;
use std::net::Shutdown;
use std::path::PathBuf;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-large-http-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(path.join("small.css"), "html{color:red}").unwrap();
        Self(path)
    }
    fn script(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(5 * 1024 * 1024 + 128);
        bytes.extend_from_slice(b"/*");
        bytes.resize(5 * 1024 * 1024, b'x');
        bytes.extend_from_slice(b"*/window.largeScriptEnd='exact final marker';");
        std::fs::write(self.0.join("big.js"), &bytes).unwrap();
        bytes
    }
    fn sparse(&self, name: &str, length: u64) {
        File::create(self.0.join(name))
            .unwrap()
            .set_len(length)
            .unwrap();
    }
    fn server(&self) -> AssetServer {
        AssetServer::at_root(&self.0, "index.html", false).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn request(server: &AssetServer, target: &str, extra: &str) -> TcpStream {
    let mut client = TcpStream::connect_timeout(
        &server.listener.local_addr().unwrap(),
        Duration::from_secs(1),
    )
    .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    client
        .write_all(
            format!(
                "GET {target} HTTP/1.1\r\nHost: {}\r\n{extra}\r\n",
                server.listener.local_addr().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    client
}
fn drain(server: &mut AssetServer, mut client: TcpStream, cap: usize) -> Vec<u8> {
    let until = Instant::now() + Duration::from_secs(5);
    let mut response = Vec::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        assert!(Instant::now() < until, "finite loopback completion");
        server.tick().unwrap();
        match client.read(&mut chunk) {
            Ok(0) => return response,
            Ok(count) => {
                assert!(response.len() + count <= cap);
                response.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("HTTP control: {error}"),
        }
    }
}
fn body(response: &[u8]) -> &[u8] {
    let start = response
        .windows(4)
        .position(|bytes| bytes == b"\r\n\r\n")
        .unwrap()
        + 4;
    &response[start..]
}
#[test]
fn full_large_script_http_bytes_include_exact_end_and_range_is_explicitly_refused() {
    let fixture = Fixture::new();
    let expected = fixture.script();
    let mut server = fixture.server();
    let client = request(&server, "/big.js", "");
    let response = drain(&mut server, client, expected.len() + 8192);
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let expected_length = format!("Content-Length: {}\r\n", expected.len());
    assert!(
        response
            .windows(expected_length.len())
            .any(|bytes| bytes == expected_length.as_bytes())
    );
    assert_eq!(body(&response), expected);
    assert!(body(&response).ends_with(b"window.largeScriptEnd='exact final marker';"));
    let client = request(&server, "/big.js", "rAnGe: bytes=0-16\r\n");
    let response = drain(&mut server, client, 8192);
    assert!(response.starts_with(b"HTTP/1.1 416 Range Not Satisfiable\r\n"));
    assert!(body(&response).is_empty());
    let client = request(&server, "/small.css", "Range: bytes=0-1\r\n");
    assert_eq!(
        body(&drain(&mut server, client, 8192)),
        b"html{color:red}",
        "an ordinary asset sends the whole representation"
    );
}
#[test]
fn four_streams_are_bounded_and_peer_cancel_releases_a_slot() {
    let fixture = Fixture::new();
    fixture.sparse("parallel.data", 16 * 1024 * 1024);
    let mut server = fixture.server();
    let mut clients = Vec::new();
    for _ in 0..4 {
        let client = request(&server, "/parallel.data", "");
        rustix::net::sockopt::set_socket_recv_buffer_size(&client, 4096).unwrap();
        clients.push(client);
    }
    let until = Instant::now() + Duration::from_secs(2);
    while active_streams(&server) < 4 {
        assert!(Instant::now() < until, "all four streams must be admitted");
        server.tick().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    for connection in &server.connections {
        rustix::net::sockopt::set_socket_send_buffer_size(&connection.socket, 4096).unwrap();
    }

    let until = Instant::now() + Duration::from_secs(2);
    let mut previous = [0; 4];
    let mut unchanged = 0;
    loop {
        assert!(
            Instant::now() < until,
            "must observe backpressure on the held-reader sockets"
        );
        server.tick().unwrap();
        assert_eq!(active_streams(&server), 4);
        let mut sent_bytes = [0; 4];
        let mut pending_chunks = 0;
        for (index, stream) in server
            .connections
            .iter()
            .filter_map(|connection| connection.stream.as_ref())
            .enumerate()
        {
            let (read, sent, retained) = stream.progress();
            assert!(read - sent <= STREAM_CHUNK as u64 && retained <= STREAM_CHUNK);
            sent_bytes[index] = sent;
            pending_chunks += usize::from(retained > 0);
        }
        if sent_bytes == previous && pending_chunks == 4 {
            unchanged += 1;
        } else {
            unchanged = 0;
        }
        if unchanged >= 8 {
            break;
        }
        previous = sent_bytes;
        std::thread::sleep(Duration::from_millis(1));
    }

    let other = request(&server, "/parallel.data", "");
    let response = drain(&mut server, other, 8192);
    assert!(response.starts_with(b"HTTP/1.1 503 Service Unavailable\r\n"));
    assert!(body(&response).is_empty());
    assert_eq!(active_streams(&server), 4);
    let small = request(&server, "/small.css", "");
    assert_eq!(body(&drain(&mut server, small, 8192)), b"html{color:red}");

    let client = clients.pop().unwrap();
    client.shutdown(Shutdown::Both).unwrap();
    drop(client);
    let until = Instant::now() + Duration::from_secs(2);
    while active_streams(&server) == 4 {
        assert!(
            Instant::now() < until,
            "peer cancellation must release a stream slot"
        );
        server.tick().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(active_streams(&server), 3);
    let replacement = request(&server, "/parallel.data", "");
    let until = Instant::now() + Duration::from_secs(2);
    while active_streams(&server) < 4 {
        assert!(
            Instant::now() < until,
            "a replacement must reuse the released stream slot"
        );
        server.tick().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(replacement);
}
fn active_streams(server: &AssetServer) -> usize {
    server
        .connections
        .iter()
        .filter(|connection| connection.stream.is_some())
        .count()
}
#[test]
fn actual_process_deadline_and_truncation_cannot_report_successful_partial_body() {
    let fixture = Fixture::new();
    fixture.script();
    fixture.sparse("max.data", 256 * 1024 * 1024);
    let mut server = fixture.server();
    let start = Instant::now();
    let client = request(&server, "/max.data", "");
    let admission_before = Instant::now();
    server.tick_at(start).unwrap();
    let admission_after = Instant::now();
    let deadline = server.connections[0].deadline;
    let max_binary_duration = Duration::from_secs(31);
    assert!(deadline >= admission_before + max_binary_duration);
    assert!(deadline <= admission_after + max_binary_duration);
    server.tick_at(deadline - Duration::from_millis(1)).unwrap();
    assert_eq!(
        server.connections[0].deadline, deadline,
        "progress cannot extend the admission deadline"
    );
    assert!(matches!(
        server.tick_at(deadline),
        Err(WebError::Limit("asset stream HTTP body deadline"))
    ));
    drop(client);
    drop(server);
    let mut server = fixture.server();
    let client = request(&server, "/big.js", "");
    server.tick().unwrap();
    File::create(fixture.0.join("big.js"))
        .unwrap()
        .set_len(0)
        .unwrap();
    assert!(matches!(server.tick(),Err(WebError::Asset(reason)) if reason.contains("truncated")));
    assert_eq!(
        server.connections[0].stream.as_ref().unwrap().progress().1,
        0
    );
    drop(client);
    drop(server);
    let mut ordinary = fixture.server();
    let mut partial = TcpStream::connect(ordinary.listener.local_addr().unwrap()).unwrap();
    partial.write_all(b"GET /small.css HTTP/1.1\r\n").unwrap();
    ordinary.tick_at(start).unwrap();
    ordinary.tick_at(start + Duration::from_secs(3)).unwrap();
    assert!(
        ordinary.connections.is_empty(),
        "ordinary request still expires after three seconds"
    );
    let _held = TcpStream::connect(ordinary.listener.local_addr().unwrap()).unwrap();
    ordinary.tick().unwrap();
    let real = Instant::now();
    ordinary.connections[0].deadline = real - Duration::from_secs(1);
    ordinary.tick_at(real - Duration::from_secs(10)).unwrap();
    assert!(
        ordinary.connections.is_empty(),
        "obsolete tick clock cannot service an already expired ordinary connection"
    );
}
