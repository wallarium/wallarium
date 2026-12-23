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

fn stream(assets: &mut WebAssets, name: &str, now: Instant) -> Result<AssetBody, WebError> {
    Ok(assets
        .request_http(
            &format!("{ORIGIN}{name}"),
            "GET",
            Places::FREE,
            ByteRange::Absent,
            now,
        )?
        .unwrap()
        .0)
}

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
    fixture.sparse("x.exe.br", 11);
    let mut assets = fixture.assets();
    let now = Instant::now();
    for (name, mime, encoding) in cases {
        let url = format!("{ORIGIN}{name}");
        assert!(
            matches!(
                assets.request_http(&url, "HEAD", Places::TAKEN, ByteRange::Absent, now).unwrap(),
                Some((AssetBody::Metadata(11), actual_mime, actual_encoding))
                    if actual_mime == mime && actual_encoding == encoding
            ),
            "wrong representation metadata for {name}"
        );
    }
    assert!(
        assets
            .request_http(
                &format!("{ORIGIN}x.exe.br"),
                "GET",
                Places::FREE,
                ByteRange::Absent,
                now
            )
            .unwrap()
            .is_none()
    );
    for (name, mime, encoding) in cases {
        assert!(
            matches!(
                assets
                    .request_http(&format!("{ORIGIN}{name}"), "GET", Places::FREE, ByteRange::Absent, now)
                    .unwrap(),
                Some((AssetBody::Buffered(bytes), actual_mime, actual_encoding))
                    if bytes.len() == 11 && actual_mime == mime && actual_encoding == encoding
            ),
            "small {name} is served buffered with its declared encoding"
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
    let mut assets = fixture.assets();
    let now = Instant::now();

    for (name, encoding) in cases {
        let url = format!("{ORIGIN}{name}");
        assert!(
            matches!(
                assets.request_http(&url, "HEAD", Places::TAKEN, ByteRange::Absent, now).unwrap(),
                Some((AssetBody::Metadata(LENGTH), "application/octet-stream", Some(actual_encoding)))
                    if actual_encoding == encoding
            ),
            "wrong HEAD metadata for {name}"
        );
        assert!(
            matches!(
                assets.request_http(&url, "GET", Places::FREE, ByteRange::Absent, now).unwrap(),
                Some((AssetBody::Stream(body), "application/octet-stream", Some(actual_encoding)))
                    if body.length() == LENGTH && actual_encoding == encoding
            ),
            "wrong GET stream for {name}"
        );
    }
}

#[test]
fn unity_loader_and_binary_limits_apply_to_on_disk_length() {
    const UNITY_LOADER_LENGTH: u64 = 51_095_148;
    let fixture = Fixture::new();
    fixture.sparse("Release/UnityLoader.js", UNITY_LOADER_LENGTH);
    fixture.sparse("max.js", 64 * MIB);
    fixture.sparse("over.js", 64 * MIB + 1);
    fixture.sparse("max.data", 256 * MIB);
    fixture.sparse("over.data", 256 * MIB + 1);
    fixture.sparse("over.wasm.br", 256 * MIB + 1);
    fixture.sparse("over.unityweb.br", 256 * MIB + 1);
    fixture.sparse("over.unityweb.gz", 256 * MIB + 1);
    fixture.sparse("Build/game.wasm.br", 5 * MIB);
    fixture.sparse("ordinary.css", MAX_ASSET_BYTES + 1);
    let mut assets = fixture.assets();
    let start = Instant::now();

    for name in ["max.js", "max.data"] {
        assert!(
            matches!(
                assets.request_http(
                    &format!("{ORIGIN}{name}"),
                    "GET",
                    Places::TAKEN,
                    ByteRange::Absent,
                    start
                ),
                Ok(Some((AssetBody::Busy, "text/plain", None)))
            ),
            "large {name} is never buffered"
        );
    }
    for (name, length) in [
        ("Release/UnityLoader.js", UNITY_LOADER_LENGTH),
        ("max.js", 64 * MIB),
        ("max.data", 256 * MIB),
    ] {
        assert!(
            matches!(stream(&mut assets, name, start), Ok(AssetBody::Stream(body)) if body.length() == length),
            "stream admission failed for {name}"
        );
    }
    for name in [
        "over.js",
        "over.data",
        "over.wasm.br",
        "over.unityweb.br",
        "over.unityweb.gz",
    ] {
        assert!(
            matches!(stream(&mut assets, name, start), Err(WebError::Limit(_))),
            "over-limit {name} should be rejected"
        );
    }
    assert!(matches!(
        stream(&mut assets, "ordinary.css", start),
        Err(WebError::Asset(_))
    ));
    assert!(matches!(
        assets
            .request_http(
                &format!("{ORIGIN}Build/game.wasm.br"),
                "GET",
                Places::FREE,
                ByteRange::Ignored,
                start,
            )
            .unwrap(),
        Some((AssetBody::Stream(body), "application/wasm", Some(ContentEncoding::Brotli)))
            if body.length() == 5 * MIB
    ));
}

#[test]
fn cancelled_streams_keep_their_full_session_reservations() {
    let fixture = Fixture::new();
    fixture.sparse("first.data", 256 * MIB);
    fixture.sparse("second.data.gz", 256 * MIB);
    let mut assets = fixture.assets();
    let start = Instant::now();
    for name in ["first.data", "second.data.gz"] {
        let body = stream(&mut assets, name, start).unwrap();
        assert!(matches!(&body, AssetBody::Stream(body) if body.length() == 256 * MIB));
        drop(body);
    }
    assert!(matches!(
        stream(&mut assets, "first.data", start),
        Err(WebError::Limit(_))
    ));
    assert!(
        tests::buffered_get(&mut assets, &format!("{ORIGIN}small.css"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn continuous_stream_reservation_renews_at_sixty_seconds() {
    let fixture = Fixture::new();
    fixture.sparse("max.data", 256 * MIB);
    fixture.sparse("small.js", MAX_ASSET_BYTES);
    let mut assets = fixture.assets();
    assets.continuous();
    let start = Instant::now();
    for _ in 0..2 {
        drop(stream(&mut assets, "max.data", start).unwrap());
    }
    assert!(matches!(
        stream(&mut assets, "max.data", start + Duration::from_secs(59)),
        Err(WebError::Limit(_))
    ));
    assert!(matches!(
        stream(&mut assets, "max.data", start + Duration::from_secs(60)),
        Ok(AssetBody::Stream(_))
    ));
    let mut ordinary = fixture.assets();
    for _ in 0..7 {
        assert_eq!(
            tests::buffered_get(&mut ordinary, &format!("{ORIGIN}small.js"))
                .unwrap()
                .unwrap()
                .0
                .len() as u64,
            MAX_ASSET_BYTES
        );
    }
    assert!(
        tests::buffered_get(&mut ordinary, &format!("{ORIGIN}small.js")).is_err(),
        "entry plus eight 4 MiB reads exceeds the ordinary session budget"
    );
}
#[test]
fn admission_keeps_rooted_once_decoded_paths_and_explicit_busy_range_refusals() {
    let fixture = Fixture::new();
    fixture.sparse("big.js", MAX_ASSET_BYTES + 1);
    symlink("big.js", fixture.0.join("linked.js")).unwrap();
    std::fs::create_dir(fixture.0.join("directory.js")).unwrap();
    let mut assets = fixture.assets();
    let now = Instant::now();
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
                .request_http(
                    &format!("{ORIGIN}{path}"),
                    "GET",
                    Places::FREE,
                    ByteRange::Absent,
                    now
                )
                .unwrap()
                .is_none(),
            "{path}"
        );
    }
    for path in ["linked.js", "directory.js"] {
        assert!(
            assets
                .request_http(
                    &format!("{ORIGIN}{path}"),
                    "GET",
                    Places::FREE,
                    ByteRange::Absent,
                    now
                )
                .unwrap()
                .is_none(),
            "{path} is not served and ends nothing"
        );
    }
    assert!(
        assets
            .request_http(
                "file:///big.js",
                "GET",
                Places::FREE,
                ByteRange::Absent,
                now
            )
            .unwrap()
            .is_none()
    );
    assert!(
        assets
            .request_http(
                &format!("{ORIGIN}big.js"),
                "POST",
                Places::FREE,
                ByteRange::Absent,
                now
            )
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        assets
            .request_http(
                &format!("{ORIGIN}big.js"),
                "GET",
                Places::TAKEN,
                ByteRange::Absent,
                now
            )
            .unwrap()
            .unwrap()
            .0,
        AssetBody::Busy
    ));
    assert!(matches!(
        assets
            .request_http(
                &format!("{ORIGIN}big.js"),
                "GET",
                Places::FREE,
                ByteRange::Ignored,
                now
            )
            .unwrap()
            .unwrap()
            .0,
        AssetBody::RangeUnsupported
    ));
    fixture.sparse("max.data", 256 * MIB);
    for _ in 0..2 {
        // The whole budget is left: refusals were not admissions.
        stream(&mut assets, "max.data", now).unwrap();
    }
}
