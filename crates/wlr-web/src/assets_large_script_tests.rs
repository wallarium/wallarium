use super::*;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) struct Fixture(pub(super) PathBuf);
impl Fixture {
    pub(super) fn new() -> Self {
        // Two threads can read the same time from the clock.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "wlr-stream-assets-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("index.html"), "<!doctype html>").unwrap();
        std::fs::write(path.join("small.css"), "html{color:red}").unwrap();
        Self(path)
    }
    pub(super) fn sparse(&self, name: &str, length: u64) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::create(path).unwrap().set_len(length).unwrap();
    }
    fn assets(&self) -> WebAssets {
        WebAssets::open(&self.0, "index.html").unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
const MIB: u64 = 1024 * 1024;

#[test]
fn unity_representations_have_inner_mime_and_declared_encoding() {
    let fixture = Fixture::new();
    let cases = [
        ("Build/g.wasm", "application/wasm", None),
        (
            "Build/g.wasm.br",
            "application/wasm",
            Some(ContentEncoding::Brotli),
        ),
        (
            "Build/g.data.gz",
            "application/octet-stream",
            Some(ContentEncoding::Gzip),
        ),
        (
            "Build/g.framework.js.br",
            "text/javascript; charset=utf-8",
            Some(ContentEncoding::Brotli),
        ),
        (
            "Build/mixed.WaSm.Br",
            "application/wasm",
            Some(ContentEncoding::Brotli),
        ),
        ("Build/g.mem", "application/octet-stream", None),
        ("g.unityweb", "application/octet-stream", None),
    ];
    for (name, _, _) in cases {
        fixture.sparse(name, 11);
    }
    let assets = fixture.assets();
    for (name, mime, encoding) in cases {
        let url = format!("{ORIGIN}{name}");
        assert!(
            matches!(
                assets.request_http(&url, "HEAD", ByteRange::Absent).unwrap(),
                Ok((AssetBody::Metadata(11), actual_mime, actual_encoding))
                    if actual_mime == mime && actual_encoding == encoding
            ),
            "wrong representation metadata for {name}"
        );
    }
    for name in ["x.exe.br", "x.exe"] {
        fixture.sparse(name, 11);
        let answer = assets.request_http(&format!("{ORIGIN}{name}"), "GET", ByteRange::Absent);
        assert_eq!(answer.unwrap().err(), Some(NoFile::UnknownType), "{name}");
    }
    for (name, mime, encoding) in cases {
        assert!(
            matches!(
                assets
                    .request_http(&format!("{ORIGIN}{name}"), "GET", ByteRange::Absent)
                    .unwrap(),
                Ok((AssetBody::Stream { body, .. }, actual_mime, actual_encoding))
                    if body.length() == 11 && actual_mime == mime && actual_encoding == encoding
            ),
            "{name} is served with its declared encoding"
        );
    }
}

#[test]
fn compressed_unityweb_assets_have_metadata_and_stream_body() {
    const LENGTH: u64 = 5 * MIB;
    let fixture = Fixture::new();
    let cases = [
        ("Build/game.unityweb.br", ContentEncoding::Brotli),
        ("Build/game.unityweb.gz", ContentEncoding::Gzip),
    ];
    for (name, _) in cases {
        fixture.sparse(name, LENGTH);
    }
    let assets = fixture.assets();

    for (name, encoding) in cases {
        let url = format!("{ORIGIN}{name}");
        assert!(
            matches!(
                assets.request_http(&url, "HEAD", ByteRange::Absent).unwrap(),
                Ok((AssetBody::Metadata(LENGTH), "application/octet-stream", Some(actual_encoding)))
                    if actual_encoding == encoding
            ),
            "wrong HEAD metadata for {name}"
        );
        assert!(
            matches!(
                assets.request_http(&url, "GET", ByteRange::Absent).unwrap(),
                Ok((AssetBody::Stream { body, .. }, "application/octet-stream", Some(actual_encoding)))
                    if body.length() == LENGTH && actual_encoding == encoding
            ),
            "wrong GET stream for {name}"
        );
    }
}

#[test]
fn a_file_of_any_length_is_a_stream_and_asking_again_costs_nothing() {
    let fixture = Fixture::new();
    let assets = fixture.assets();
    for (name, length) in [
        ("Release/UnityLoader.js", 51_095_148),
        ("over.js", 64 * MIB + 1),
        ("over.data", 5 << 30),
        ("picture.png", 12 * MIB),
    ] {
        fixture.sparse(name, length);
        for _ in 0..1000 {
            let answer = assets
                .request_http(&format!("{ORIGIN}{name}"), "GET", ByteRange::Ignored)
                .unwrap();
            assert!(
                matches!(&answer, Ok((AssetBody::Stream { body, range: None }, _, None)) if body.length() == length),
                "{name}: {answer:?}"
            );
        }
    }
}

#[test]
fn only_rooted_once_decoded_paths_are_served() {
    let fixture = Fixture::new();
    fixture.sparse("big.js", 4 * MIB + 1);
    symlink("big.js", fixture.0.join("linked.js")).unwrap();
    std::fs::create_dir(fixture.0.join("directory.js")).unwrap();
    let assets = fixture.assets();
    for path in [
        "../big.js",
        "%2e%2e/big.js",
        "sub%2fbig.js",
        "bad%xx.js",
        "missing.js",
        "big.exe",
    ] {
        assert!(
            assets
                .request_http(&format!("{ORIGIN}{path}"), "GET", ByteRange::Absent)
                .unwrap()
                .is_err(),
            "{path}"
        );
    }
    for path in ["linked.js", "directory.js"] {
        assert!(
            assets
                .request_http(&format!("{ORIGIN}{path}"), "GET", ByteRange::Absent)
                .unwrap()
                .is_err(),
            "{path} is not served and ends nothing"
        );
    }
    assert!(
        assets
            .request_http("file:///big.js", "GET", ByteRange::Absent)
            .unwrap()
            .is_err()
    );
    assert!(
        assets
            .request_http(&format!("{ORIGIN}big.js"), "POST", ByteRange::Absent)
            .unwrap()
            .is_err()
    );
}
