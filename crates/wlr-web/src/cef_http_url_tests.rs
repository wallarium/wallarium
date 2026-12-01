use super::*;

fn get(server: &mut AssetServer, path: &str) -> Vec<u8> {
    exchange(server, path, "GET", "")
}
fn exchange(server: &mut AssetServer, path: &str, method: &str, extra: &str) -> Vec<u8> {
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
            format!("{method} /{path} HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n").as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    let mut response = Vec::new();
    loop {
        assert!(Instant::now() < until, "bounded own resource endpoint");
        server.tick().expect("bounded asset server");
        let mut chunk = [0; 8192];
        match client.read(&mut chunk) {
            Ok(0) => return response,
            Ok(count) => {
                assert!(response.len() + count <= 64 * 1024);
                response.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("owned socket: {error}"),
        }
    }
}

#[test]
fn encoded_entry_and_fifteen_script_targets_resolve_over_bounded_http() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/url-paths");
    let mut server = AssetServer::at_root(&root, "入口 % start.html", false).unwrap();
    assert!(
        server
            .url()
            .ends_with("/%E5%85%A5%E5%8F%A3%20%25%20start.html")
    );
    for (encoded, file) in [
        ("%E5%85%A5%E5%8F%A3%20%25%20start.html", "入口 % start.html"),
        (
            "Library%20With%20Spaces/Audio/script%2001.js",
            "Library With Spaces/Audio/script 01.js",
        ),
        (
            "Library%20With%20Spaces/Audio/script%2002.js",
            "Library With Spaces/Audio/script 02.js",
        ),
        (
            "Library%20With%20Spaces/Audio/script%2003.js",
            "Library With Spaces/Audio/script 03.js",
        ),
        (
            "Library%20With%20Spaces/Geometry/script%2004.js",
            "Library With Spaces/Geometry/script 04.js",
        ),
        (
            "Library%20With%20Spaces/Geometry/script%2005.js",
            "Library With Spaces/Geometry/script 05.js",
        ),
        (
            "Library%20With%20Spaces/Geometry/script%2006.js",
            "Library With Spaces/Geometry/script 06.js",
        ),
        ("Unicode/%D1%86%D0%B2%D0%B5%D1%82.js", "Unicode/цвет.js"),
        ("Unicode/%E9%9F%B3.js", "Unicode/音.js"),
        ("a%25b.js", "a%b.js"),
        ("%252e.js", "%2e.js"),
        ("a%252eb.js", "a%2eb.js"),
        ("plain.js", "plain.js"),
        ("nested/script%2013.js", "nested/script 13.js"),
        ("nested/script%2014.js", "nested/script 14.js"),
        ("finish.js", "finish.js"),
    ] {
        let response = get(&mut server, encoded);
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"), "{encoded}");
        let body = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap()
            + 4;
        assert_eq!(
            &response[body..],
            std::fs::read(root.join(file)).unwrap(),
            "{file}"
        );
    }
    for invalid in [
        "a%GG.js",
        "%2e%2e/outside.js",
        "a%2fb.js",
        "%00.js",
        "%FF.js",
    ] {
        assert!(get(&mut server, invalid).starts_with(b"HTTP/1.1 404 Not Found\r\n"));
    }
    assert!(
        get(&mut server, "plain.js").starts_with(b"HTTP/1.1 200 OK\r\n"),
        "bad URL did not poison the server"
    );
}

#[test]
fn truetype_and_opentype_fonts_use_bounded_same_origin_http() {
    struct TemporaryRoot(std::path::PathBuf);
    impl Drop for TemporaryRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let directory = std::env::temp_dir().join(format!(
        "wlr-local-font-http-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&directory).unwrap();
    let root = TemporaryRoot(directory);
    std::fs::write(
        root.0.join("index.html"),
        b"<!doctype html><title>font transport</title>",
    )
    .unwrap();
    // Synthetic bytes test HTTP transport only, not a valid font or text rendering.
    let fonts: [(&str, &str, &str, &[u8]); 4] = [
        (
            "font %2e.ttf",
            "font%20%252e.ttf",
            "font/ttf",
            b"\0\x01\0\0synthetic TTF transport",
        ),
        (
            "local.otf",
            "local.otf",
            "font/otf",
            b"OTTOsynthetic OTF transport",
        ),
        (
            "local.woff",
            "local.woff",
            "font/woff",
            b"wOFFsynthetic WOFF transport",
        ),
        (
            "local.woff2",
            "local.woff2",
            "font/woff2",
            b"wOF2synthetic WOFF2 transport",
        ),
    ];
    for (file, _, _, bytes) in fonts {
        std::fs::write(root.0.join(file), bytes).unwrap();
    }
    std::fs::write(
        root.0.join("unsupported.ttc"),
        b"ttcf unsupported collection",
    )
    .unwrap();
    let mut server = AssetServer::at_root(&root.0, "index.html", false).unwrap();
    for (_, encoded, mime, expected) in fonts {
        let response = get(&mut server, encoded);
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"), "{encoded}");
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Type: {mime}")),
            "{encoded}: {headers}"
        );
        assert_eq!(
            &response[split + 4..],
            expected,
            "exact selected bytes for {encoded}"
        );
    }
    for path in ["missing.ttf", "unsupported.ttc"] {
        assert!(
            get(&mut server, path).starts_with(b"HTTP/1.1 404 Not Found\r\n"),
            "{path}"
        );
    }
}

#[test]
fn local_gif_asset_http_preserves_encoded_animation() {
    let fixture = crate::cef_preset_fixture::Fixture::new();
    let bytes = crate::cef_preset_fixture::Fixture::gif();
    assert_eq!(bytes.last(), Some(&0x3b), "complete animation trailer");
    std::fs::write(fixture.base.join("animation %2e.gif"), &bytes).unwrap();
    std::fs::write(fixture.base.join("unsupported.bin"), &bytes).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    let response = get(&mut server, "animation%20%252e.gif");
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    let headers = std::str::from_utf8(&response[..split]).unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line == "Content-Type: image/gif")
    );
    assert_eq!(
        &response[split + 4..],
        bytes,
        "all encoded frames and trailer preserved"
    );
    for path in ["missing.gif", "unsupported.bin"] {
        assert!(
            get(&mut server, path).starts_with(b"HTTP/1.1 404 Not Found\r\n"),
            "{path}"
        );
    }
}

#[test]
fn known_asset_extensions_ignore_case_without_folding_paths() {
    let fixture = crate::cef_preset_fixture::Fixture::new();
    let cases: [(&str, &str, &[u8]); 4] = [
        ("Background.PnG", "image/png", b"exact mixed image path"),
        (
            "Script.Js",
            "text/javascript; charset=utf-8",
            b"/* exact mixed script path */",
        ),
        ("Font.TtF", "font/ttf", b"synthetic font transport only"),
        (
            "Animation.GiF",
            "image/gif",
            b"GIF transport classification only",
        ),
    ];
    for (name, _, bytes) in cases {
        std::fs::write(fixture.base.join(name), bytes).unwrap();
        std::fs::write(
            fixture.base.join(name.to_ascii_lowercase()),
            b"case-distinct collision",
        )
        .unwrap();
    }
    std::fs::write(fixture.base.join("unknown.XyZ"), b"not admitted").unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    for (name, mime, bytes) in cases {
        let response = get(&mut server, name);
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Type: {mime}"))
        );
        assert_eq!(&response[split + 4..], bytes, "exact-case path {name}");
        let lower = get(&mut server, &name.to_ascii_lowercase());
        let split = lower
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        assert_eq!(&lower[split + 4..], b"case-distinct collision");
    }
    for name in ["missing.PnG", "BACKGROUND.PNG", "unknown.XyZ"] {
        assert!(
            get(&mut server, name).starts_with(b"HTTP/1.1 404 Not Found\r\n"),
            "{name}"
        );
    }
}

#[test]
fn same_origin_json_policy_keeps_foreign_connect_closed() {
    let fixture = crate::cef_preset_fixture::Fixture::new();
    let bytes = serde_json::to_vec(
        &serde_json::json!({"token":"local-fetch-control","color":[17,101,231,255]}),
    )
    .unwrap();
    std::fs::write(fixture.base.join("local.json"), &bytes).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    let response = get(&mut server, "local.json");
    assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    let split = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    assert_eq!(&response[split + 4..], bytes);
    let headers = std::str::from_utf8(&response[..split]).unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line == "Content-Type: application/json")
    );
    let policy = headers
        .lines()
        .find_map(|line| line.strip_prefix("Content-Security-Policy: "))
        .unwrap();
    let connects: Vec<_> = policy
        .split(';')
        .map(str::trim)
        .filter(|directive| directive.split_whitespace().next() == Some("connect-src"))
        .collect();
    assert_eq!(connects, ["connect-src 'self'"]);
}

#[test]
fn head_returns_get_metadata_without_body_or_stream_reservation() {
    use crate::cef_properties::UserProperties;
    fn metadata(response: &[u8], mime: &str, length: usize) {
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        assert_eq!(response.len(), split + 4, "HEAD must not send body");
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Type: {mime}"))
        );
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Length: {length}"))
        );
    }
    let fixture = crate::cef_preset_fixture::Fixture::new();
    std::fs::write(fixture.base.join("local.json"), b"{\"local\":true}").unwrap();
    let gif = crate::cef_preset_fixture::Fixture::gif();
    std::fs::write(fixture.outer.join("files/selected.gif"), &gif).unwrap();
    let resolved = fixture.resolve(
        serde_json::json!({}),
        serde_json::json!({"picture":"files/selected.gif"}),
    );
    let properties = UserProperties::from_resolved(&resolved).unwrap();
    let event: serde_json::Value = serde_json::from_slice(properties.bytes()).unwrap();
    let route = event["picture"]["value"]
        .as_str()
        .unwrap()
        .trim_start_matches('/');
    let large = std::fs::File::create(fixture.base.join("large.Js")).unwrap();
    large.set_len(5 * 1024 * 1024).unwrap();
    let ordinary = std::fs::File::create(fixture.base.join("bounded.json")).unwrap();
    ordinary.set_len(4 * 1024 * 1024).unwrap();
    std::fs::write(fixture.base.join("unknown.bin"), b"unknown").unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    server
        .install_imports(properties.imports().unwrap().mounted().unwrap())
        .unwrap();
    metadata(
        &exchange(&mut server, "local.json", "HEAD", ""),
        "application/json",
        14,
    );
    metadata(
        &exchange(&mut server, route, "HEAD", ""),
        "image/gif",
        gif.len(),
    );
    for _ in 0..40 {
        metadata(
            &exchange(&mut server, "large.Js", "HEAD", "Range: bytes=0-1\r\n"),
            "text/javascript; charset=utf-8",
            5 * 1024 * 1024,
        );
        assert!(
            server
                .connections
                .iter()
                .all(|connection| connection.stream.is_none())
        );
    }
    assert!(
        matches!(
            server
                .assets
                .request_http(
                    "https://wallpaper.invalid/large.Js",
                    "HEAD",
                    false,
                    true,
                    Instant::now()
                )
                .unwrap(),
            Some((AssetBody::Metadata(5_242_880), _, None))
        ),
        "HEAD does not require the body permit"
    );
    assert!(
        matches!(
            server
                .assets
                .request_http(
                    "https://wallpaper.invalid/large.Js",
                    "GET",
                    true,
                    true,
                    Instant::now()
                )
                .unwrap(),
            Some((AssetBody::RangeUnsupported, _, None))
        ),
        "GET Range policy unchanged"
    );
    for (name, length) in [
        ("over.json", 4 * 1024 * 1024 + 1),
        ("over.js", 64 * 1024 * 1024 + 1),
    ] {
        let file = std::fs::File::create(fixture.base.join(name)).unwrap();
        file.set_len(length).unwrap();
        assert!(
            server
                .assets
                .request_http(
                    &format!("https://wallpaper.invalid/{name}"),
                    "HEAD",
                    true,
                    false,
                    Instant::now()
                )
                .is_err()
        );
    }
    for _ in 0..9 {
        metadata(
            &exchange(&mut server, "bounded.json", "HEAD", ""),
            "application/json",
            4 * 1024 * 1024,
        );
    }
    for path in ["missing.json", "unknown.bin"] {
        let response = exchange(&mut server, path, "HEAD", "");
        assert!(response.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(response.ends_with(b"\r\n\r\n"));
    }
    let response = get(&mut server, "local.json");
    assert!(
        response.ends_with(b"{\"local\":true}"),
        "GET body still delivered without HEAD byte charges"
    );
    assert!(get(&mut server, route).ends_with(&gif));
    // Metadata requests still consume the unchanged 512-request admission budget.
    let mut limited = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    metadata(
        &exchange(&mut limited, "local.json", "HEAD", ""),
        "application/json",
        14,
    );
    for _ in 1..512 {
        assert!(matches!(
            limited
                .assets
                .request_http(
                    "https://wallpaper.invalid/local.json",
                    "HEAD",
                    true,
                    false,
                    Instant::now()
                )
                .unwrap(),
            Some((AssetBody::Metadata(14), "application/json", None))
        ));
    }
    assert!(
        limited
            .assets
            .request_http(
                "https://wallpaper.invalid/local.json",
                "HEAD",
                true,
                false,
                Instant::now()
            )
            .is_err()
    );
}

#[test]
fn audio_single_byte_ranges_preserve_bounds_and_http_semantics() {
    fn verify(response: &[u8], status: &str, mime: &str, expected: &[u8], range: Option<&str>) {
        assert!(response.starts_with(format!("HTTP/1.1 {status}\r\n").as_bytes()));
        let split = response
            .windows(4)
            .position(|part| part == b"\r\n\r\n")
            .unwrap();
        assert_eq!(&response[split + 4..], expected);
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Type: {mime}"))
        );
        assert!(
            headers
                .lines()
                .any(|line| line == format!("Content-Length: {}", expected.len()))
        );
        let ranges: Vec<_> = headers
            .lines()
            .filter_map(|line| line.strip_prefix("Content-Range: "))
            .collect();
        assert_eq!(ranges, range.into_iter().collect::<Vec<_>>());
    }
    let fixture = crate::cef_preset_fixture::Fixture::new();
    for name in [
        "sound.wav",
        "sound.mp3",
        "sound.ogg",
        "sound.flac",
        "plain.json",
    ] {
        std::fs::write(fixture.base.join(name), b"0123456789").unwrap();
    }
    std::fs::write(fixture.base.join("empty.wav"), b"").unwrap();
    let large = std::fs::File::create(fixture.base.join("large.js")).unwrap();
    large.set_len(5 * 1024 * 1024).unwrap();
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    for (name, mime) in [
        ("sound.wav", "audio/wav"),
        ("sound.mp3", "audio/mpeg"),
        ("sound.ogg", "audio/ogg"),
        ("sound.flac", "audio/flac"),
    ] {
        verify(
            &exchange(&mut server, name, "GET", "Range: bytes=2-4\r\n"),
            "206 Partial Content",
            mime,
            b"234",
            Some("bytes 2-4/10"),
        );
    }
    for (field, bytes, range) in [
        ("bytes=7-", &b"789"[..], "bytes 7-9/10"),
        ("bytes=-3", &b"789"[..], "bytes 7-9/10"),
        ("bytes=8-999", &b"89"[..], "bytes 8-9/10"),
        ("bytes=-999", &b"0123456789"[..], "bytes 0-9/10"),
    ] {
        verify(
            &exchange(
                &mut server,
                "sound.wav",
                "GET",
                &format!("Range: {field}\r\n"),
            ),
            "206 Partial Content",
            "audio/wav",
            bytes,
            Some(range),
        );
    }
    for (name, field, range) in [
        ("sound.wav", "bytes=10-", "bytes */10"),
        ("sound.wav", "bytes=-0", "bytes */10"),
        ("empty.wav", "bytes=0-0", "bytes */0"),
    ] {
        verify(
            &exchange(&mut server, name, "GET", &format!("Range: {field}\r\n")),
            "416 Range Not Satisfiable",
            "audio/wav",
            b"",
            Some(range),
        );
    }
    for headers in [
        "Range: bytes=4-2\r\n",
        "Range: bytes=0-1,3-4\r\n",
        "Range: items=0-1\r\n",
        "Range: bytes=18446744073709551616-\r\n",
        "Range: bytes=+1-2\r\n",
        "Range: bytes=-\r\n",
        "Range: bytes=0-1\r\nrAnGe: bytes=3-4\r\n",
        "Range: bytes=0-\r\n folded\r\n",
        "Range: bytes=0-1\r\nIf-Range: \"unvalidated\"\r\n",
    ] {
        verify(
            &exchange(&mut server, "sound.wav", "GET", headers),
            "200 OK",
            "audio/wav",
            b"0123456789",
            None,
        );
    }
    verify(
        &get(&mut server, "sound.wav"),
        "200 OK",
        "audio/wav",
        b"0123456789",
        None,
    );
    verify(
        &exchange(&mut server, "plain.json", "GET", "Range: bytes=1-2\r\n"),
        "200 OK",
        "application/json",
        b"0123456789",
        None,
    );
    let head = exchange(&mut server, "sound.wav", "HEAD", "Range: bytes=1-2\r\n");
    assert!(head.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(head.ends_with(b"\r\n\r\n"));
    assert!(
        std::str::from_utf8(&head)
            .unwrap()
            .contains("\r\nContent-Length: 10\r\n")
    );
    assert!(
        !std::str::from_utf8(&head)
            .unwrap()
            .contains("Content-Range:")
    );
    verify(
        &exchange(&mut server, "large.js", "GET", "Range: bytes=0-1\r\n"),
        "416 Range Not Satisfiable",
        "text/plain",
        b"",
        None,
    );
    assert!(
        server
            .connections
            .iter()
            .all(|connection| connection.stream.is_none())
    );
    verify(
        &exchange(&mut server, "missing.wav", "GET", "Range: bytes=0-1\r\n"),
        "404 Not Found",
        "text/plain",
        b"",
        None,
    );
    assert_eq!(
        audio_range("GET / HTTP/1.1\r\nRange: bytes=0-18446744073709551615", 10),
        AudioRange::Part(0..10)
    );
    // Partial and unsatisfiable requests still charge the complete buffered read.
    let full = std::fs::File::create(fixture.base.join("full.wav")).unwrap();
    full.set_len(4 * 1024 * 1024).unwrap();
    let mut limited = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    for index in 0..7 {
        let (field, status, body, range) = if index % 2 == 0 {
            (
                "bytes=-0",
                "416 Range Not Satisfiable",
                &b""[..],
                "bytes */4194304",
            )
        } else {
            (
                "bytes=0-0",
                "206 Partial Content",
                &b"\0"[..],
                "bytes 0-0/4194304",
            )
        };
        verify(
            &exchange(
                &mut limited,
                "full.wav",
                "GET",
                &format!("Range: {field}\r\n"),
            ),
            status,
            "audio/wav",
            body,
            Some(range),
        );
    }
    assert!(
        limited
            .assets
            .request_http(
                "https://wallpaper.invalid/full.wav",
                "GET",
                true,
                true,
                Instant::now()
            )
            .is_err(),
        "range must not evade full-read byte budget"
    );
}

#[test]
fn unity_http_serves_encoded_representations_and_head_metadata() {
    let fixture = crate::cef_preset_fixture::Fixture::new();
    std::fs::create_dir(fixture.base.join("Build")).unwrap();
    let cases = [
        (
            "Build/g.wasm.br",
            "application/wasm",
            Some("br"),
            &b"brotli transport fixture"[..],
        ),
        (
            "Build/g.data.gz",
            "application/octet-stream",
            Some("gzip"),
            &b"gzip transport fixture"[..],
        ),
        (
            "Build/g.unityweb",
            "application/octet-stream",
            None,
            &b"opaque decompression fallback fixture"[..],
        ),
    ];
    for (path, _, _, bytes) in cases {
        // Transport fixtures verify byte preservation without requiring a browser decoder.
        std::fs::write(fixture.base.join(path), bytes).unwrap();
    }
    let mut server = AssetServer::at_root(&fixture.base, "index.html", false).unwrap();
    for (path, mime, encoding, bytes) in cases {
        for method in ["GET", "HEAD"] {
            let range = if encoding.is_some() {
                "Range: bytes=0-1\r\n"
            } else {
                ""
            };
            let response = exchange(&mut server, path, method, range);
            let split = response
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .unwrap();
            let headers = std::str::from_utf8(&response[..split]).unwrap();
            assert!(
                headers.starts_with("HTTP/1.1 200 OK\r\n"),
                "{method} {path}: {headers}"
            );
            let header = |prefix| headers.lines().find_map(|line| line.strip_prefix(prefix));
            assert_eq!(header("Content-Type: "), Some(mime), "{method} {path}");
            assert_eq!(header("Content-Encoding: "), encoding, "{method} {path}");
            let length = bytes.len().to_string();
            assert_eq!(
                header("Content-Length: "),
                Some(length.as_str()),
                "{method} {path}"
            );
            assert_eq!(header("Content-Range: "), None, "{method} {path}");
            let expected = if method == "GET" { bytes } else { &[] };
            assert_eq!(&response[split + 4..], expected, "{method} {path}");
        }
    }
}
