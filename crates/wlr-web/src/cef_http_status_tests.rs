use super::*;

const VIEW: CefViewId = CefViewId::FIRST;

pub(super) fn server() -> AssetServer {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    AssetServer::at_root(&root, "index.html", false).unwrap()
}
pub(super) fn request(server: &AssetServer, target: &str, metadata: &str) -> TcpStream {
    request_method(server, target, metadata, "GET")
}
fn request_method(server: &AssetServer, target: &str, metadata: &str, method: &str) -> TcpStream {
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
                "{method} {target} HTTP/1.1\r\nHost: {}\r\n{metadata}\r\n",
                server.listener.local_addr().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    client
}
pub(super) fn drain(server: &mut AssetServer, mut client: TcpStream) -> Vec<u8> {
    let until = Instant::now() + Duration::from_secs(2);
    let mut result = Vec::new();
    loop {
        assert!(Instant::now() < until);
        server.tick().unwrap();
        let mut bytes = [0; 8192];
        match client.read(&mut bytes) {
            Ok(0) => return result,
            Ok(count) => {
                assert!(result.len() + count <= 64 * 1024);
                result.extend_from_slice(&bytes[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("owned HTTP control {error}"),
        }
    }
}
fn classified(request: &str) -> bool {
    document_request(request, "localhost")
}
pub(super) const DOCUMENT: &str = "Sec-Fetch-Dest: document\r\nSec-Fetch-Mode: navigate\r\n";
#[test]
fn actual_current_main_header_status_is_known_but_same_url_subresources_are_not() {
    let mut server = server();
    let url = server.url.replace("index.html", "missing.html");
    for metadata in [
        "",
        "Sec-Fetch-Dest: script\r\nSec-Fetch-Mode: no-cors\r\n",
        "Sec-Fetch-Dest: empty\r\nSec-Fetch-Mode: cors\r\n",
        "Sec-Fetch-Dest: iframe\r\nSec-Fetch-Mode: navigate\r\n",
        "Sec-Fetch-Dest: document\r\nSec-Fetch-Mode: navigate\r\nsEc-FeTcH-dEsT: document\r\n",
    ] {
        server.watch_document(VIEW, 7, Some(&url)).unwrap();
        let client = request(&server, "/missing.html", metadata);
        assert!(drain(&mut server, client).starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(
            server.document_response(VIEW).is_none(),
            "unidentified request cannot donate HTTP status"
        );
    }
    let client = request(
        &server,
        "/missing.html",
        "sEc-FeTcH-dEsT: document\r\nSEC-FETCH-MODE: navigate\r\n",
    );
    drain(&mut server, client);
    let response = server
        .document_response(VIEW)
        .expect("actual completed current main response header");
    assert_eq!(response.failure_status(7, &url), Some(404));
    assert_eq!(response.failure_status(6, &url), None);
    assert_eq!(response.failure_status(7, server.url()), None);
    server.watch_document(VIEW, 8, Some(&url)).unwrap();
    assert!(server.document_response(VIEW).is_none());
}
#[test]
fn old_accepted_connection_cannot_supply_same_url_new_navigation_status() {
    let mut server = server();
    let url = server.url.replace("index.html", "missing.html");
    server.watch_document(VIEW, 1, Some(&url)).unwrap();
    let mut client = TcpStream::connect(server.listener.local_addr().unwrap()).unwrap();
    server.tick().unwrap();
    assert_eq!(server.connections.len(), 1);
    assert_eq!(server.connections[0].documents[0].1.revision, 1);
    server.watch_document(VIEW, 2, Some(&url)).unwrap();
    client
        .write_all(
            format!(
                "GET /missing.html HTTP/1.1\r\nHost: {}\r\n{DOCUMENT}\r\n",
                server.listener.local_addr().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    client.set_nonblocking(true).unwrap();
    assert!(drain(&mut server, client).starts_with(b"HTTP/1.1 404"));
    assert!(server.document_response(VIEW).is_none());
    let client = request(&server, "/missing.html", DOCUMENT);
    drain(&mut server, client);
    assert_eq!(
        server
            .document_response(VIEW)
            .unwrap()
            .failure_status(2, &url),
        Some(404)
    );
}
#[test]
fn incomplete_request_and_partial_response_header_cannot_record_status() {
    let mut server = server();
    let url = server.url.replace("index.html", "missing.html");
    server.watch_document(VIEW, 3, Some(&url)).unwrap();
    let mut client = TcpStream::connect(server.listener.local_addr().unwrap()).unwrap();
    client.write_all(b"GET /missing.html HTTP/1.1\r\n").unwrap();
    server.tick().unwrap();
    assert!(server.document_response(VIEW).is_none());
    let connection = &mut server.connections[0];
    connection.response = Some((b"HTTP/1.1 404 Not Found\r\n\r\n".to_vec(), Vec::new(), 0));
    connection.response_status = Some(404);
    let header_len = connection.response.as_ref().unwrap().0.len();
    for offset in [0, header_len - 1] {
        connection.response.as_mut().unwrap().2 = offset;
        connection.record_completed_header(&mut server.documents);
        assert!(server.documents[0].response.is_none());
    }
    connection.response.as_mut().unwrap().2 = header_len;
    connection.record_completed_header(&mut server.documents);
    assert_eq!(
        server.documents[0]
            .response
            .as_ref()
            .unwrap()
            .failure_status(3, &url),
        Some(404)
    );
}
#[test]
fn duplicate_mode_or_missing_metadata_fails_closed_and_known_success_is_not_http_failure() {
    for metadata in [
        "Sec-Fetch-Dest: document\r\n",
        "Sec-Fetch-Mode: navigate\r\n",
        "Sec-Fetch-Dest: document\r\nSec-Fetch-Mode: navigate\r\nsEc-FeTcH-mOdE: navigate\r\n",
    ] {
        assert!(!classified(&format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\n{metadata}\r\n"
        )));
    }
    let mut server = server();
    let url = server.url.clone();
    server.watch_document(VIEW, 4, Some(&url)).unwrap();
    let client = request(&server, "/index.html", DOCUMENT);
    drain(&mut server, client);
    let response = server.document_response(VIEW).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.failure_status(4, &url), None);
    server.watch_document(VIEW, 4, Some(&url)).unwrap();
    assert_eq!(server.take_document_response(VIEW).unwrap().status, 200);
    assert!(
        server.take_document_response(VIEW).is_none(),
        "new evidence moves once rather than cloning every UI tick"
    );
}

#[test]
fn metadata_after_first_header_or_folded_header_never_authenticates_document() {
    assert!(!classified(&format!(
        "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n{DOCUMENT}\r\n"
    )));
    assert!(!classified(
        "GET / HTTP/1.1\r\nHost: localhost\r\n Sec-Fetch-Dest: document\r\nSec-Fetch-Mode: navigate\r\n\r\n"
    ));
    assert!(!classified(&format!(
        "GET / HTTP/1.1\r\nHost: localhost\r\n{DOCUMENT} continuation\r\n\r\n"
    )));
}

#[test]
fn query_is_exact_http_target_fragment_is_only_navigation_context() {
    let mut server = server();
    let url = server.url.replace("index.html", "missing.html?v=1#section");
    server.watch_document(VIEW, 8, Some(&url)).unwrap();
    assert_eq!(server.documents[0].watch.target, "/missing.html?v=1");
    let client = request(&server, "/missing.html?v=2", DOCUMENT);
    drain(&mut server, client);
    assert!(server.document_response(VIEW).is_none());
    let client = request(&server, "/missing.html?v=1", DOCUMENT);
    drain(&mut server, client);
    let response = server.document_response(VIEW).unwrap();
    assert_eq!(response.failure_status(8, &url), Some(404));
    assert_eq!(
        response.failure_status(8, &url.replace("#section", "")),
        None
    );
    assert_eq!(response.failure_status(8, &url.replace("v=1", "v=2")), None);
}

#[test]
fn fetch_metadata_uses_http_ascii_ows_not_unicode_or_control_whitespace() {
    for (destination, mode) in [
        ("\u{a0}document", "navigate"),
        ("document\u{a0}", "navigate"),
        ("document", "\u{a0}navigate"),
        ("document", "navigate\u{b}"),
        ("doc\u{0}ument", "navigate"),
    ] {
        assert!(!classified(&format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nSec-Fetch-Dest: {destination}\r\nSec-Fetch-Mode: {mode}\r\n\r\n"
        )));
    }
    assert!(classified(
        "GET / HTTP/1.1\r\nHost: localhost\r\nSec-Fetch-Dest: \tdocument \t\r\nSec-Fetch-Mode: \tnavigate \t\r\n\r\n"
    ));
}

#[test]
fn wrong_missing_or_duplicate_host_cannot_donate_same_path_document_response() {
    let mut server = server();
    let url = server.url.replace("index.html", "missing.html");
    let authority = server.listener.local_addr().unwrap();
    server.watch_document(VIEW, 9, Some(&url)).unwrap();
    for host in [
        String::new(),
        "Host: localhost\r\n".into(),
        "Host: 127.0.0.1:1\r\n".into(),
        format!("Host: {authority}\r\nhOsT: {authority}\r\n"),
    ] {
        let mut client = TcpStream::connect(authority).unwrap();
        client
            .write_all(format!("GET /missing.html HTTP/1.1\r\n{host}{DOCUMENT}\r\n").as_bytes())
            .unwrap();
        client.set_nonblocking(true).unwrap();
        assert!(drain(&mut server, client).starts_with(b"HTTP/1.1 404"));
        assert!(server.document_response(VIEW).is_none());
    }
    let client = request(&server, "/missing.html", DOCUMENT);
    drain(&mut server, client);
    assert_eq!(
        server
            .document_response(VIEW)
            .unwrap()
            .failure_status(9, &url),
        Some(404)
    );
}

#[test]
fn http_script_policy_allows_blob_and_code_from_strings_in_both_audio_modes() {
    // Independent full expected policy makes changes to any other directive visible.
    const EXPECTED: &str = "default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob:; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; connect-src 'self'; media-src 'none'; object-src 'none'; frame-src 'none'; worker-src 'none'; base-uri 'none'; form-action 'none'; sandbox allow-scripts allow-same-origin";
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/blob-script-policy");
    for audio in [false, true] {
        let mut server = AssetServer::at_root(&root, "index.html", audio).unwrap();
        for target in ["/index.html", "/loader.js"] {
            let client = request(&server, target, "");
            let response = drain(&mut server, client);
            assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
            let response = std::str::from_utf8(&response).unwrap();
            let header = response.split_once("\r\n\r\n").unwrap().0;
            let policies: Vec<_> = header
                .lines()
                .filter_map(|line| line.strip_prefix("Content-Security-Policy: "))
                .collect();
            let expected = if audio {
                EXPECTED.replace("media-src 'none'", "media-src 'self'")
            } else {
                EXPECTED.to_owned()
            };
            assert_eq!(
                policies,
                [expected.as_str()],
                "audio={audio} target={target}"
            );
        }
    }
}

#[test]
fn head_does_not_publish_document_response() {
    let mut server = server();
    for (revision, path, expected) in [(41, "/index.html", 200), (42, "/missing.html", 404)] {
        let url = server.url.replace("index.html", &path[1..]);
        server.watch_document(VIEW, revision, Some(&url)).unwrap();
        let client = request_method(&server, path, DOCUMENT, "HEAD");
        let response = drain(&mut server, client);
        assert!(response.starts_with(format!("HTTP/1.1 {expected}").as_bytes()));
        assert!(response.ends_with(b"\r\n\r\n"));
        assert!(
            server.document_response(VIEW).is_none(),
            "HEAD cannot donate navigation status"
        );
        let client = request(&server, path, DOCUMENT);
        drain(&mut server, client);
        let observed = server
            .document_response(VIEW)
            .expect("actual GET navigation status");
        assert_eq!(observed.revision, revision);
        assert_eq!(observed.status, expected);
    }
}
