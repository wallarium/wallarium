use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

fn fixture() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/url-paths")
}
fn decoded(path: &str) -> Option<String> {
    request_name(&format!("{ORIGIN}{path}"), "GET").map(|name| name.0)
}

#[test]
fn one_decode_preserves_spaces_unicode_percent_and_encoded_looking_names() {
    for (encoded, expected) in [
        (
            "Library%20With%20Spaces/Audio/script%2001.js",
            "Library With Spaces/Audio/script 01.js",
        ),
        ("Unicode/%E9%9F%B3.js", "Unicode/音.js"),
        ("Unicode/%D1%86%D0%B2%D0%B5%D1%82.js", "Unicode/цвет.js"),
        ("a%25b.js", "a%b.js"),
        ("%252e.js", "%2e.js"),
        ("a%252eb.js", "a%2eb.js"),
        ("%252e%252e/secret.js", "%2e%2e/secret.js"),
        ("a+b.js", "a+b.js"),
        ("a%2Bb.js", "a+b.js"),
        ("a%3Fb%23c.js?cache=%00#ignored", "a?b#c.js"),
    ] {
        assert_eq!(decoded(encoded).as_deref(), Some(expected), "{encoded}");
        validate_name(expected).expect("filesystem validation never URL-decodes");
    }
    let assets = WebAssets::open(&fixture(), "入口 % start.html").unwrap();
    let url = format!("{ORIGIN}{}", encode_path("入口 % start.html"));
    assert_eq!(
        url,
        "https://wallpaper.invalid/%E5%85%A5%E5%8F%A3%20%25%20start.html"
    );
    let (bytes, mime) = tests::whole_get(&assets, &url).unwrap().unwrap();
    assert_eq!(
        bytes,
        std::fs::read(fixture().join("入口 % start.html")).unwrap()
    );
    assert_eq!(mime, "text/html; charset=utf-8");
    assert_eq!(encode_path("a?b#c+%.js"), "a%3Fb%23c%2B%25.js");
}

#[test]
fn malformed_or_separator_creating_escapes_never_become_filesystem_names() {
    for path in [
        "a%",
        "a%0",
        "a%GG.js",
        "a%b.js",
        "%FF.js",
        "%C0%AF.js",
        "%ED%A0%80.js",
        "%E2%82.js",
        "%00.js",
        "a%0Ab.js",
        "a%C2%85b.js",
        "a%2Fb.js",
        "a%2fb.js",
        "a%5Cb.js",
        "a%5cb.js",
        "a\\b.js",
        "../secret.js",
        "%2E%2e/secret.js",
        "a/%2e/b.js",
        "./a.js",
        "/a.js",
        "a//b.js",
        "a/",
        "",
        "a\0b.js",
        "a\nb.js",
    ] {
        assert!(decoded(path).is_none(), "must reject request path {path:?}");
    }
    assert!(decoded(&"a".repeat(1025)).is_none());
    assert!(decoded(&"%61".repeat(1025)).is_none());
    assert_eq!(decoded(&"%61".repeat(1024)).unwrap().len(), 1024);
    assert!(decoded(&["a"; 16].join("/")).is_some());
    assert!(decoded(&["a"; 17].join("/")).is_none());
    for url in [
        "https://wallpaper.invalid.evil/a.js",
        "https://wallpaper.invalid@evil/a.js",
        "http://wallpaper.invalid/a.js",
        "file:///a.js",
    ] {
        assert!(request_name(url, "GET").is_none());
    }
}

struct Scratch(std::path::PathBuf);
impl Scratch {
    fn new() -> Self {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-web-url-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SERIAL.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&path).expect("exclusive owned scratch directory");
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn rooted_reads_distinguish_literal_percent_namespace_and_refuse_symlink_escape() {
    use std::os::unix::fs::symlink;
    let scratch = Scratch::new();
    let root = scratch.0.join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::create_dir(root.join("%2e%2e")).unwrap();
    std::fs::write(root.join("index.html"), b"first-party scratch").unwrap();
    std::fs::write(root.join("a%2eb.js"), b"LITERAL_PERCENT").unwrap();
    std::fs::write(root.join("a.b.js"), b"WRONG_DOUBLE_DECODE").unwrap();
    std::fs::write(root.join("%2e%2e/secret.js"), b"LITERAL_DIRECTORY").unwrap();
    std::fs::write(scratch.0.join("secret.js"), b"OUTSIDE_ROOT_CANARY").unwrap();
    symlink(scratch.0.join("secret.js"), root.join("linked.js")).unwrap();
    symlink(&root, scratch.0.join("root-link")).unwrap();
    let assets = WebAssets::open(&root, "index.html").unwrap();
    let files = assets.project_files().unwrap();
    for (path, expected) in [
        ("a%252eb.js", b"LITERAL_PERCENT".as_slice()),
        ("%252e%252e/secret.js", b"LITERAL_DIRECTORY".as_slice()),
    ] {
        let name = files.name(&format!("/{path}?KEY"));
        assert_eq!(name, Some(path.replace("%25", "%")));
        let response = tests::whole_get(&assets, &format!("{ORIGIN}{path}"))
            .unwrap()
            .unwrap();
        assert_eq!(
            response.0, expected,
            "one decode, never the other namespace"
        );
    }
    for path in ["", "KEY.js", "%2e%2e", "%2e%2e/secret.js", "linked.js"] {
        assert_eq!(files.name(&format!("/{path}")), None, "{path}");
    }
    assert!(
        tests::whole_get(&assets, &format!("{ORIGIN}%2e%2e/secret.js"))
            .unwrap()
            .is_none()
    );
    assert!(
        tests::whole_get(&assets, &format!("{ORIGIN}linked.js"))
            .unwrap()
            .is_none()
    );
    assert!(WebAssets::open(&scratch.0.join("root-link"), "index.html").is_err());
}

#[test]
fn every_encoded_first_party_script_reads_the_exact_file_with_existing_mime() {
    let assets = WebAssets::open(&fixture(), "index.html").unwrap();
    for (encoded, file) in [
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
        let (bytes, mime) = tests::whole_get(&assets, &format!("{ORIGIN}{encoded}"))
            .unwrap()
            .unwrap();
        assert_eq!(
            bytes,
            std::fs::read(fixture().join(file)).unwrap(),
            "{file}"
        );
        assert_eq!(mime, "text/javascript; charset=utf-8");
    }
}
