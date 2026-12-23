//! Sound and video files of a project over the browser's HTTP origin.
use super::*;
use std::path::PathBuf;

const MIB: u64 = 1024 * 1024;

struct Fixture(PathBuf);
impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("wlr-media-http-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(root.join("small.css"), "html{color:red}").unwrap();
        Self(root)
    }
    /// A file whose bytes tell their place in it.
    fn numbered(&self, name: &str, length: u64) -> Vec<u8> {
        let bytes: Vec<u8> = (0..length.div_ceil(4) as u32)
            .flat_map(u32::to_le_bytes)
            .take(length as usize)
            .collect();
        std::fs::write(self.0.join(name), &bytes).unwrap();
        bytes
    }
    fn sparse(&self, name: &str, length: u64) {
        let file = std::fs::File::create(self.0.join(name)).unwrap();
        file.set_len(length).unwrap();
    }
    fn server(&self) -> AssetServer {
        AssetServer::at_root(&self.0, "index.html").unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn send(server: &AssetServer, method: &str, name: &str, headers: &str) -> TcpStream {
    let authority = server.listener.local_addr().unwrap();
    let mut client = TcpStream::connect(authority).unwrap();
    client
        .write_all(
            format!("{method} /{name} HTTP/1.1\r\nHost: {authority}\r\n{headers}\r\n").as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    client
}
/// Reads what the client has now; true at the end of the response.
fn read(client: &mut TcpStream, response: &mut Vec<u8>) -> bool {
    let mut chunk = [0; 65536];
    loop {
        match client.read(&mut chunk) {
            Ok(0) => return true,
            Ok(count) => response.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == ErrorKind::WouldBlock => return false,
            Err(error) => panic!("media client: {error}"),
        }
    }
}
struct Response {
    head: String,
    body: Vec<u8>,
}
impl Response {
    fn new(bytes: &[u8]) -> Self {
        let end = bytes.windows(4).position(|part| part == b"\r\n\r\n");
        let (head, body) = bytes.split_at(end.expect("a complete header") + 4);
        Self {
            head: String::from_utf8(head.to_vec()).unwrap(),
            body: body.to_vec(),
        }
    }
    fn status(&self) -> &str {
        self.head.split(' ').nth(1).unwrap()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }
}
fn exchange(server: &mut AssetServer, method: &str, name: &str, headers: &str) -> Response {
    let mut client = send(server, method, name, headers);
    let until = Instant::now() + Duration::from_secs(10);
    let mut response = Vec::new();
    loop {
        assert!(Instant::now() < until, "{method} {name} {headers}");
        server.tick().unwrap();
        if read(&mut client, &mut response) {
            return Response::new(&response);
        }
    }
}

#[test]
fn every_media_extension_is_served_with_its_type() {
    let fixture = Fixture::new("types");
    let mut server = fixture.server();
    for (extension, mime) in [
        ("webm", "video/webm"),
        ("mp4", "video/mp4"),
        ("m4v", "video/mp4"),
        ("m4a", "audio/mp4"),
        ("aac", "audio/aac"),
        ("ogg", "audio/ogg"),
        ("oga", "audio/ogg"),
        ("opus", "audio/ogg"),
        ("mp3", "audio/mpeg"),
        ("flac", "audio/flac"),
        ("wav", "audio/wav"),
        ("WebM", "video/webm"),
    ] {
        let name = format!("file.{extension}");
        std::fs::write(fixture.0.join(&name), b"0123456789").unwrap();
        let answer = exchange(&mut server, "GET", &name, "Range: bytes=2-4\r\n");
        assert_eq!(answer.status(), "206", "{name}");
        assert_eq!(answer.header("Content-Type"), Some(mime), "{name}");
        assert_eq!(answer.header("Content-Range"), Some("bytes 2-4/10"));
        assert_eq!(answer.body, b"234");
    }
}

#[test]
fn a_file_of_any_length_is_read_by_ranges_of_at_most_4_mib() {
    let fixture = Fixture::new("ranges");
    let length = 9 * MIB + 5;
    let file = fixture.numbered("long.webm", length);
    let mut server = fixture.server();
    let mut at = 0;
    let mut answers = 0;
    while at < length {
        let answer = exchange(
            &mut server,
            "GET",
            "long.webm",
            &format!("Range: bytes={at}-\r\n"),
        );
        assert_eq!(answer.status(), "206");
        assert!(answer.body.len() as u64 <= 4 * MIB);
        let end = at + answer.body.len() as u64;
        assert_eq!(
            answer.header("Content-Range"),
            Some(format!("bytes {at}-{}/{length}", end - 1).as_str())
        );
        assert!(answer.body == file[at as usize..end as usize], "from {at}");
        (at, answers) = (end, answers + 1);
    }
    assert_eq!(answers, 3);
    let tail = exchange(&mut server, "GET", "long.webm", "Range: bytes=-7\r\n");
    assert_eq!(tail.body, file[file.len() - 7..]);
    let after = exchange(
        &mut server,
        "GET",
        "long.webm",
        &format!("Range: bytes={length}-\r\n"),
    );
    assert_eq!((after.status(), after.body.len()), ("416", 0));
    assert_eq!(
        after.header("Content-Range"),
        Some(format!("bytes */{length}").as_str())
    );

    // Past what any other file may hold, and past 32 bits.
    fixture.sparse("huge.mp4", 5_000_000_000);
    let far = exchange(
        &mut server,
        "GET",
        "huge.mp4",
        "Range: bytes=4999999990-\r\n",
    );
    assert_eq!(far.body, [0; 10]);
    let head = exchange(&mut server, "HEAD", "huge.mp4", "");
    assert_eq!(head.header("Content-Length"), Some("5000000000"));
}

#[test]
fn a_whole_file_comes_without_a_range() {
    let fixture = Fixture::new("whole");
    let file = fixture.numbered("whole.webm", 5 * MIB);
    let mut server = fixture.server();
    let answer = exchange(&mut server, "GET", "whole.webm", "");
    assert_eq!(answer.status(), "200");
    assert!(answer.body == file);
}

/// An animation of single pictures, and one picture larger than any limit there was.
#[test]
fn many_files_and_large_files_are_all_served() {
    let fixture = Fixture::new("many");
    let picture = fixture.numbered("frame.png", 100_000);
    let mut server = fixture.server();
    for number in 0..700 {
        let answer = exchange(&mut server, "GET", &format!("frame.png?{number}"), "");
        assert_eq!(answer.status(), "200", "{number}");
        assert!(answer.body == picture);
    }
    let large = fixture.numbered("large.png", 12 * MIB);
    let answer = exchange(&mut server, "GET", "large.png", "");
    assert!(answer.body == large);
}

#[test]
fn unread_bodies_take_nothing_from_a_file_that_is_read() {
    let fixture = Fixture::new("held");
    fixture.sparse("held.webm", 64 * MIB);
    let script = fixture.numbered("engine.js", 20 * MIB);
    let mut server = fixture.server();
    let held: Vec<_> = (0..MAX_CONNECTIONS - 1)
        .map(|_| send(&server, "GET", "held.webm", ""))
        .collect();
    let answer = exchange(&mut server, "GET", "engine.js", "");
    assert!(answer.body == script);
    assert_eq!(server.connections.len(), held.len());
}

#[test]
fn a_request_beyond_the_places_waits_for_one() {
    let fixture = Fixture::new("queue");
    fixture.sparse("held.data", 64 * MIB);
    let mut server = fixture.server();
    let mut held: Vec<_> = (0..MAX_CONNECTIONS)
        .map(|_| send(&server, "GET", "held.data", ""))
        .collect();
    let until = Instant::now() + Duration::from_secs(2);
    while server.connections.len() < MAX_CONNECTIONS {
        assert!(Instant::now() < until);
        server.tick().unwrap();
    }
    let mut waiting = send(&server, "GET", "small.css", "");
    let mut response = Vec::new();
    for _ in 0..50 {
        server.tick().unwrap();
        assert!(!read(&mut waiting, &mut response));
    }
    assert!(response.is_empty());
    drop(held.pop());
    while !read(&mut waiting, &mut response) {
        assert!(Instant::now() < until, "a freed place is taken");
        server.tick().unwrap();
    }
    assert_eq!(Response::new(&response).body, b"html{color:red}");
}

/// The loop that shows the pages sends the files too.
#[test]
fn one_turn_is_short_however_much_is_asked_for() {
    let fixture = Fixture::new("turn");
    fixture.sparse("huge.data", 1024 * MIB);
    let mut server = fixture.server();
    let mut readers: Vec<_> = (0..MAX_CONNECTIONS)
        .map(|_| send(&server, "GET", "huge.data", ""))
        .collect();
    let mut longest = Vec::new();
    for _ in 0..200 {
        let started = Instant::now();
        server.tick().unwrap();
        longest.push(started.elapsed());
        for reader in &mut readers {
            read(reader, &mut Vec::new());
        }
    }
    longest.sort_unstable();
    let usual = longest[longest.len() / 2];
    assert!(usual < TURN * 5, "a turn takes {usual:?}");
    let mut sent = server
        .connections
        .iter()
        .filter_map(|connection| Some(connection.stream.as_ref()?.sent()))
        .collect::<Vec<_>>();
    sent.sort_unstable();
    assert_eq!(sent.len(), MAX_CONNECTIONS);
    assert!(
        sent[0] > 0 && sent[MAX_CONNECTIONS - 1] < sent[0] * 4,
        "{sent:?}"
    );
}

#[test]
fn a_request_that_is_no_request_ends_only_its_connection() {
    let fixture = Fixture::new("header");
    let mut server = fixture.server();
    {
        let headers = format!("X: {}\r\n", "a".repeat(9000));
        let mut client = send(&server, "GET", "small.css", &headers);
        let until = Instant::now() + Duration::from_secs(2);
        // The rest of the request is never read, which the client sees as a reset.
        let mut chunk = [0; 64];
        loop {
            assert!(Instant::now() < until);
            server.tick().expect("the browser stays");
            match client.read(&mut chunk) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                _ => break,
            }
        }
    }
    let answer = exchange(&mut server, "GET", "small.css", "");
    assert_eq!(answer.body, b"html{color:red}");
}

/// One damaged file of a project is a missing file, and the rest goes on.
#[test]
fn a_file_that_cannot_be_served_is_not_there_and_the_page_goes_on() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::new("damaged");
    let outside = Fixture::new("outside");
    let mut server = fixture.server();
    for extension in ["webm", "mp4", "ogg", "js", "png", "wasm"] {
        std::fs::write(outside.0.join("secret"), "secret").unwrap();
        symlink(
            outside.0.join("secret"),
            fixture.0.join(format!("link.{extension}")),
        )
        .unwrap();
        std::fs::create_dir(fixture.0.join(format!("folder.{extension}"))).unwrap();
        let closed = fixture.0.join(format!("closed.{extension}"));
        std::fs::write(&closed, "closed").unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
        for name in ["link", "folder", "closed"] {
            for method in ["GET", "HEAD"] {
                let answer = exchange(&mut server, method, &format!("{name}.{extension}"), "");
                assert_eq!(answer.status(), "404", "{method} {name}.{extension}");
                assert!(answer.body.is_empty());
            }
        }
    }
    server.take_refusals();
    let below = exchange(&mut server, "GET", "small.css/below.js?v=1", "");
    assert_eq!(
        server.take_refusals(),
        [(
            CefPageProblemKind::MissingFile,
            "/small.css/below.js".into()
        )]
    );
    assert_eq!(below.status(), "404");
    let answer = exchange(&mut server, "GET", "small.css", "");
    assert_eq!(answer.body, b"html{color:red}");
}

#[test]
fn a_file_of_an_unknown_type_and_a_request_too_long_are_told_apart_from_a_missing_file() {
    let fixture = Fixture::new("told-apart");
    let mut server = fixture.server();
    std::fs::write(fixture.0.join("notes.xyz"), "notes").unwrap();
    for name in ["notes.xyz", "lost.xyz"] {
        assert_eq!(exchange(&mut server, "GET", name, "").status(), "404");
    }
    assert_eq!(
        server.take_refusals(),
        [
            (CefPageProblemKind::UnknownFile, "/notes.xyz".into()),
            (CefPageProblemKind::MissingFile, "/lost.xyz".into()),
        ]
    );
    let long = format!("small.css?{}", "x".repeat(MAX_HEADER));
    let _client = send(&server, "GET", &long, "");
    let until = Instant::now() + Duration::from_secs(2);
    while server.refusals.0.is_empty() {
        assert!(Instant::now() < until);
        server.tick().unwrap();
    }
    assert_eq!(
        server.take_refusals(),
        [(CefPageProblemKind::CutFile, "/small.css".into())]
    );
    assert!(server.connections.is_empty());
    let answer = exchange(&mut server, "GET", "small.css", "");
    assert_eq!(answer.body, b"html{color:red}");
}

#[test]
fn a_file_cut_short_while_it_is_sent_ends_only_its_connection() {
    let fixture = Fixture::new("cut");
    let mut server = fixture.server();
    for (name, range) in [
        ("cut.webm", ""),
        ("cut.webm", "Range: bytes=1048576-\r\n"),
        ("cut.js", ""),
    ] {
        fixture.sparse(name, 24 * MIB);
        let mut client = send(&server, "GET", name, range);
        rustix::net::sockopt::set_socket_recv_buffer_size(&client, 4096).unwrap();
        while server
            .connections
            .iter()
            .all(|connection| connection.stream.is_none())
        {
            server.tick().unwrap();
        }
        fixture.sparse(name, 0);
        rustix::net::sockopt::set_socket_recv_buffer_size(&client, 4 << 20).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        let mut response = Vec::new();
        while !read(&mut client, &mut response) {
            assert!(Instant::now() < until, "{name} {range}");
            server.tick().expect("the browser stays");
        }
        assert_eq!(
            server.take_refusals(),
            [(CefPageProblemKind::CutFile, format!("/{name}"))]
        );
        let response = Response::new(&response);
        let promised: usize = response.header("Content-Length").unwrap().parse().unwrap();
        assert!(response.body.len() < promised, "the browser sees the cut");
        assert!(server.connections.is_empty());
        let answer = exchange(&mut server, "GET", "small.css", "");
        assert_eq!(answer.body, b"html{color:red}");
    }
}

/// Chromium stops reading when it has enough of a video. The connection ends and leaves
/// its place to others; the browser asks for the rest from where it stopped.
#[test]
fn a_reader_that_stops_is_dropped_and_goes_on_from_the_same_place() {
    let fixture = Fixture::new("slow");
    let file = fixture.numbered("slow.webm", 24 * MIB);
    let mut server = fixture.server();
    let mut client = send(&server, "GET", "slow.webm", "Range: bytes=0-\r\n");
    rustix::net::sockopt::set_socket_recv_buffer_size(&client, 4096).unwrap();
    let start = Instant::now();
    server.tick_at(start).unwrap();
    for connection in &server.connections {
        rustix::net::sockopt::set_socket_send_buffer_size(&connection.socket, 4096).unwrap();
    }
    for _ in 0..50 {
        server.tick_at(start).unwrap();
    }
    assert_eq!(server.connections.len(), 1);
    let deadline = server.connections[0]
        .deadline
        .expect("media may stay unread");
    server
        .tick_at(deadline)
        .expect("a held video is no fault of the browser");
    assert!(server.connections.is_empty());
    assert!(server.take_refusals().is_empty(), "nothing is wrong");

    rustix::net::sockopt::set_socket_recv_buffer_size(&client, 4 << 20).unwrap();
    let mut response = Vec::new();
    while !read(&mut client, &mut response) {}
    let first = Response::new(&response).body;
    let sent = first.len();
    assert!((1..4 * MIB as usize).contains(&sent), "{sent}");
    let rest = exchange(
        &mut server,
        "GET",
        "slow.webm",
        &format!("Range: bytes={}-\r\n", first.len()),
    );
    let both = [first, rest.body].concat();
    assert!(both == file[..both.len()], "no gap and no repeat");
}
