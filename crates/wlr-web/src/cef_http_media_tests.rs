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
        let mut server = AssetServer::at_root(&self.0, "index.html").unwrap();
        server.continuous();
        server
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
        ("ogv", "video/ogg"),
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
fn a_whole_file_comes_without_a_range_and_over_the_budget_the_page_is_refused() {
    let fixture = Fixture::new("whole");
    let file = fixture.numbered("whole.webm", 5 * MIB);
    fixture.numbered("small.ogg", 3);
    fixture.sparse("max.mp4", 512 * MIB);
    let mut server = fixture.server();
    let answer = exchange(&mut server, "GET", "whole.webm", "");
    assert_eq!(answer.status(), "200");
    assert!(answer.body == file);
    for name in ["max.mp4", "small.ogg"] {
        // 512 MiB a minute: the first is over the rest of it, the second is not.
        let answer = exchange(&mut server, "GET", name, "");
        let expected = if name == "max.mp4" { "503" } else { "200" };
        assert_eq!(answer.status(), expected, "{name}");
    }
}

#[test]
fn media_takes_nothing_from_the_budget_of_ordinary_files() {
    let fixture = Fixture::new("budget");
    fixture.sparse("video.webm", 600 * 5_000_000);
    let mut assets = WebAssets::open(&fixture.0, "index.html").unwrap();
    assets.continuous();
    let start = Instant::now();
    let mut at = 0;
    // Ten minutes of 5 MB/s.
    while at < 600 * 5_000_000 {
        let answer = assets
            .request_http(
                "https://wallpaper.invalid/video.webm",
                "GET",
                true,
                ByteRange::From {
                    first: at,
                    last: None,
                },
                start + Duration::from_millis(at / 5_000),
            )
            .unwrap();
        let Some((AssetBody::Part { bytes, .. }, _, _)) = answer else {
            panic!("at {at}: {answer:?}");
        };
        at += bytes.len() as u64;
    }
}

#[test]
fn too_many_media_requests_are_refused_and_do_not_end_the_browser() {
    let fixture = Fixture::new("requests");
    fixture.numbered("loop.webm", 100);
    let mut assets = WebAssets::open(&fixture.0, "index.html").unwrap();
    assets.continuous();
    let now = Instant::now();
    let mut get = |name: &str, now| {
        assets.request_http(
            &format!("https://wallpaper.invalid/{name}"),
            "GET",
            true,
            ByteRange::Suffix(1),
            now,
        )
    };
    for _ in 0..512 {
        assert!(matches!(
            get("loop.webm", now),
            Ok(Some((AssetBody::Part { .. }, _, _)))
        ));
    }
    assert!(matches!(
        get("loop.webm", now),
        Ok(Some((AssetBody::Busy, _, _)))
    ));
    assert!(get("small.css", now).is_err(), "as before");
    assert!(matches!(
        get("loop.webm", now + Duration::from_secs(60)),
        Ok(Some((AssetBody::Part { .. }, _, _)))
    ));
}

/// Chromium stops reading when it has enough of a video. The connection ends and leaves
/// its place to others; the browser asks for the rest from where it stopped.
#[test]
fn a_reader_that_stops_is_dropped_and_goes_on_from_the_same_place() {
    let fixture = Fixture::new("slow");
    let file = fixture.numbered("slow.webm", 24 * MIB);
    let mut server = fixture.server();
    for range in ["Range: bytes=0-\r\n", ""] {
        let mut client = send(&server, "GET", "slow.webm", range);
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
        let deadline = server.connections[0].deadline;
        server
            .tick_at(deadline)
            .expect("a held video is no fault of the browser");
        assert!(server.connections.is_empty());

        let mut response = Vec::new();
        while !read(&mut client, &mut response) {}
        let first = Response::new(&response).body;
        let sent = first.len();
        assert!((1..4 * MIB as usize).contains(&sent), "{range:?}: {sent}");
        let rest = exchange(
            &mut server,
            "GET",
            "slow.webm",
            &format!("Range: bytes={}-\r\n", first.len()),
        );
        let both = [first, rest.body].concat();
        assert!(both == file[..both.len()], "no gap and no repeat");
    }
}
