use super::*;

fn exchange(server: &mut AssetServer, target: &str) -> Vec<u8> {
    let mut client = TcpStream::connect_timeout(
        &server.listener.local_addr().unwrap(),
        Duration::from_secs(1),
    )
    .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    client
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .unwrap();
    client.set_nonblocking(true).unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    let mut response = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        assert!(Instant::now() < until, "bounded owned loopback exchange");
        server
            .tick()
            .expect("missing resource is an HTTP response, not a server fault");
        match client.read(&mut chunk) {
            Ok(0) => return response,
            Ok(count) => {
                assert!(
                    response.len() + count <= 64 * 1024,
                    "tiny control response cap"
                );
                response.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1))
            }
            Err(error) => panic!("owned loopback read: {error}"),
        }
    }
}

#[test]
fn missing_asset_and_intermediate_are_404_but_entry_is_required_and_sibling_survives() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/timed");
    assert!(WebAssets::open(&root, "missing-entry.html").is_err());
    let assets = WebAssets::open(&root, "index.html").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut server = AssetServer {
        url: format!(
            "http://127.0.0.1:{}/index.html",
            listener.local_addr().unwrap().port()
        ),
        listener,
        assets,
        connections: Vec::with_capacity(MAX_CONNECTIONS),
        documents: Vec::new(),
        refusals: Refusals::default(),
    };
    for target in ["/missing-page.html", "/missing-directory/page.html"] {
        let response = exchange(&mut server, target);
        assert!(response.starts_with(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(
            response
                .windows(b"Content-Length: 0\r\n".len())
                .any(|part| part == b"Content-Length: 0\r\n")
        );
        let sibling = exchange(&mut server, "/style.css");
        assert!(sibling.starts_with(b"HTTP/1.1 200 OK\r\n"));
        let offset = sibling
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap()
            + 4;
        assert_eq!(
            &sibling[offset..],
            std::fs::read(root.join("style.css")).unwrap()
        );
    }
}

#[test]
fn missing_only_does_not_hide_symlink_directory_or_size_faults() {
    use std::os::unix::fs::symlink;
    struct OwnedScratch(std::path::PathBuf);
    impl Drop for OwnedScratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let path = std::env::temp_dir().join(format!(
        "wlr-web-missing-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).expect("exclusive owned scratch");
    let scratch = OwnedScratch(path);
    let root = scratch.0.join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("index.html"), b"first-party").unwrap();
    std::fs::write(scratch.0.join("outside.js"), b"outside-root canary").unwrap();
    symlink(scratch.0.join("outside.js"), root.join("link.js")).unwrap();
    symlink(scratch.0.join("absent.js"), root.join("dangling.js")).unwrap();
    std::fs::create_dir(root.join("directory.js")).unwrap();
    std::fs::File::create(root.join("oversized.css"))
        .unwrap()
        .set_len(4 * 1024 * 1024 + 1)
        .unwrap();
    let assets = WebAssets::open(&root, "index.html").unwrap();
    let get = |target: &str| {
        let url = format!("https://wallpaper.invalid/{target}");
        crate::assets::tests::whole_get(&assets, &url)
    };
    for target in ["link.js", "dangling.js", "directory.js"] {
        assert!(
            get(target).unwrap().is_none(),
            "not there for a page: {target}"
        );
    }
    assert_eq!(
        get("oversized.css").unwrap().unwrap().0.len(),
        4 * 1024 * 1024 + 1
    );
}
