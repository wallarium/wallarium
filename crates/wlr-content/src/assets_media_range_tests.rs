use super::*;
use std::io::{Seek, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

impl Assets {
    /// [`Assets::media_range_optional`] of a name the test expects to exist.
    pub(crate) fn media_range(&self, name: &str) -> Result<OwnedMediaRange, ContentError> {
        self.media_range_optional(name)?.ok_or_else(|| {
            invalid(
                name,
                "asset not found in project, package, or shared assets",
            )
        })
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-content-media-range-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    fn assets(&self, shared: Option<&Temp>) -> Assets {
        Assets::open(
            &self.0,
            shared.map(|temp| temp.0.as_path()),
            Limits::default(),
        )
        .unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn package(entries: &[(&str, u32, u32)], payload: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&8u32.to_le_bytes());
    bytes.extend_from_slice(b"PKGV0003");
    bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, offset, len) in entries {
        bytes.extend_from_slice(&(name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(&len.to_le_bytes());
    }
    bytes.extend_from_slice(payload);
    bytes
}

fn read_all(source: &OwnedMediaRange) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut block = [0; 2];
    loop {
        let count = source.read_at(bytes.len() as u64, &mut block).unwrap();
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&block[..count]);
    }
    bytes
}

#[test]
fn range_relative_reads_hide_prefix_suffix_and_keep_cursor_unchanged() {
    let project = Temp::new();
    project.write("scene.pkg", &package(&[("sound", 3, 4)], b"BADtoneSUFFIX"));
    let assets = project.assets(None);
    let source = assets.media_range("sound").unwrap();
    assert_eq!(source.len(), 4);
    assert!(!source.is_empty());
    assert_eq!(read_all(&source), b"tone");
    let mut bytes = [0xa5; 7];
    assert_eq!(source.read_at(2, &mut bytes).unwrap(), 2);
    assert_eq!(bytes, [b'n', b'e', 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
    assert_eq!(source.read_at(4, &mut bytes).unwrap(), 0);
    assert_eq!(source.read_at(1, &mut []).unwrap(), 0);
    for offset in [5, u64::MAX] {
        assert!(
            matches!(source.read_at(offset, &mut bytes), Err(ContentError::Invalid { reason, .. }) if reason == "media offset exceeds range")
        );
        assert_eq!(&bytes[2..], &[0xa5; 5]);
    }
    let mut cursor = &source.file;
    assert_eq!(cursor.stream_position().unwrap(), 0);
    assert!(
        !format!("{source:?}").contains("fd:"),
        "Debug does not export the raw archive FD"
    );
}

#[test]
fn media_subrange_reads_exactly_its_window_and_nests() {
    let project = Temp::new();
    project.write(
        "scene.pkg",
        &package(&[("video", 3, 10)], b"BADheaderMP4!SUFFIX"),
    );
    let assets = project.assets(None);
    let source = assets.media_range("video").unwrap();
    assert_eq!(read_all(&source), b"headerMP4!");
    let window = source.subrange(6, 3).unwrap();
    assert_eq!(window.len(), 3);
    assert_eq!(read_all(&window), b"MP4");
    let mut bytes = [0xa5; 4];
    assert_eq!(window.read_at(1, &mut bytes).unwrap(), 2);
    assert_eq!(bytes, [b'P', b'4', 0xa5, 0xa5]);
    assert!(window.read_at(4, &mut bytes).is_err());
    assert_eq!(read_all(&window.subrange(1, 1).unwrap()), b"P");
    assert_ne!(
        std::os::fd::AsRawFd::as_raw_fd(&source.file),
        std::os::fd::AsRawFd::as_raw_fd(&window.file)
    );
    let empty = source.subrange(10, 0).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.read_at(0, &mut bytes).unwrap(), 0);
    assert_eq!(read_all(&source.subrange(0, 10).unwrap()), b"headerMP4!");
    drop(assets);
    drop(source);
    assert_eq!(read_all(&window), b"MP4");
}

#[test]
fn media_subrange_rejects_overflow_and_window_beyond_range() {
    let project = Temp::new();
    project.write("scene.pkg", &package(&[("video", 2, 4)], b"xxdataxx"));
    let source = project.assets(None).media_range("video").unwrap();
    for (offset, len, expected) in [
        (u64::MAX, 1, "media subrange overflow"),
        (1, u64::MAX, "media subrange overflow"),
        (5, 0, "media subrange extends beyond range"),
        (2, 3, "media subrange extends beyond range"),
        (0, 5, "media subrange extends beyond range"),
    ] {
        assert!(
            matches!(source.subrange(offset, len), Err(ContentError::Invalid { reason, .. }) if reason == expected),
            "{offset}+{len}"
        );
    }
}

#[test]
fn media_subrange_detects_file_change_after_creation() {
    for change in ["truncate", "grow", "overwrite"] {
        let project = Temp::new();
        let bytes = package(&[("video", 0, 8)], b"original");
        project.write("scene.pkg", &bytes);
        let source = project.assets(None).media_range("video").unwrap();
        let window = source.subrange(2, 4).unwrap();
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(project.0.join("scene.pkg"))
            .unwrap();
        match change {
            "truncate" => writer.set_len(bytes.len() as u64 - 1).unwrap(),
            "grow" => writer.set_len(bytes.len() as u64 + 1).unwrap(),
            "overwrite" => {
                writer.write_all_at(b"!", bytes.len() as u64 - 3).unwrap();
                writer
                    .set_times(
                        std::fs::FileTimes::new().set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
                        ),
                    )
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(window.read_at(0, &mut [0; 4]), Err(ContentError::Invalid { reason, .. }) if reason == "media source changed after resolution"),
            "{change}"
        );
        assert!(window.subrange(0, 1).is_err(), "{change}");
    }
}

#[test]
fn sparse_large_media_resolves_without_payload_read_and_generic_budget_stays_strict() {
    let project = Temp::new();
    let audio_len = 96u32 << 20;
    let index = package(&[("sound", 0, audio_len)], &[]);
    let mut writer = File::create(project.0.join("scene.pkg")).unwrap();
    writer.write_all(&index).unwrap();
    let total = index.len() as u64 + u64::from(audio_len);
    writer.set_len(total).unwrap();
    writer.write_all_at(b"L", index.len() as u64).unwrap();
    writer.write_all_at(b"R", total - 1).unwrap();
    assert!(writer.metadata().unwrap().blocks() * 512 < 1 << 20);
    let assets = project.assets(None);
    let source = assets.media_range("sound").unwrap();
    assert_eq!(source.len(), u64::from(audio_len));
    let mut cursor = &source.file;
    assert_eq!(
        cursor.stream_position().unwrap(),
        0,
        "resolution preserves the opened FD cursor"
    );
    let mut byte = [0];
    assert_eq!(source.read_at(0, &mut byte).unwrap(), 1);
    assert_eq!(byte, [b'L']);
    assert_eq!(source.read_at(source.len() - 1, &mut byte).unwrap(), 1);
    assert_eq!(byte, [b'R']);
    assert!(
        matches!(assets.read("sound"), Err(ContentError::Invalid { reason, .. }) if reason == "asset exceeds bounded read limit")
    );
    assert!(assets.json("sound").is_err());
}

#[test]
fn source_cap_is_exact_for_loose_and_package_sources_without_payload_loading() {
    for origin in ["project", "package", "shared"] {
        for len in [MEDIA_SOURCE_BYTES, MEDIA_SOURCE_BYTES + 1] {
            let project = Temp::new();
            let shared = Temp::new();
            match origin {
                "project" | "shared" => {
                    let dir = if origin == "project" {
                        &project
                    } else {
                        &shared
                    };
                    File::create(dir.0.join("sound"))
                        .unwrap()
                        .set_len(len)
                        .unwrap();
                }
                "package" => {
                    let index = package(&[("sound", 0, len as u32)], &[]);
                    let mut writer = File::create(project.0.join("scene.pkg")).unwrap();
                    writer.write_all(&index).unwrap();
                    writer.set_len(index.len() as u64 + len).unwrap();
                }
                _ => unreachable!(),
            }
            let assets = project.assets(Some(&shared));
            if len == MEDIA_SOURCE_BYTES {
                assert_eq!(assets.media_range("sound").unwrap().len(), len, "{origin}");
            } else {
                assert!(
                    matches!(assets.media_range("sound"), Err(ContentError::Invalid { asset, .. }) if asset == "sound"),
                    "{origin}"
                );
            }
        }
    }
}

#[test]
fn relative_range_construction_rejects_overflow_and_beyond_file() {
    let project = Temp::new();
    project.write("sound", b"1234");
    for (start, len, expected) in [
        (u64::MAX, 1, "media range overflow"),
        (3, 2, "media range extends beyond file"),
    ] {
        let file = File::open(project.0.join("sound")).unwrap();
        let stamp = PackageStamp::read_named(&file, "sound").unwrap();
        assert!(
            matches!(OwnedMediaRange::new(file, start, len, stamp, "sound"), Err(ContentError::Invalid { reason, .. }) if reason == expected)
        );
    }
    project.write(
        "scene.pkg",
        &package(&[("sound", u32::MAX, u32::MAX)], b"x"),
    );
    assert!(Assets::open(&project.0, None, Limits::default()).is_err());
}

#[test]
fn media_priority_is_project_package_shared_and_errors_never_fall_through() {
    let project = Temp::new();
    let shared = Temp::new();
    project.write("sound", b"project");
    project.write("scene.pkg", &package(&[("sound", 0, 7)], b"package"));
    shared.write("sound", b"shared");
    shared.write("only-shared", b"fallback");
    let assets = project.assets(Some(&shared));
    assert_eq!(read_all(&assets.media_range("sound").unwrap()), b"project");
    std::fs::remove_file(project.0.join("sound")).unwrap();
    assert_eq!(read_all(&assets.media_range("sound").unwrap()), b"package");
    assert_eq!(
        read_all(&assets.media_range("only-shared").unwrap()),
        b"fallback"
    );
    File::create(project.0.join("sound"))
        .unwrap()
        .set_len(MEDIA_SOURCE_BYTES + 1)
        .unwrap();
    assert!(
        assets.media_range("sound").is_err(),
        "oversize project does not fall through"
    );
    std::fs::remove_file(project.0.join("sound")).unwrap();
    // A declared oversize package entry must also outrank a small shared file.
    let index = package(&[("sound", 0, (MEDIA_SOURCE_BYTES + 1) as u32)], &[]);
    let mut writer = File::create(project.0.join("scene.pkg")).unwrap();
    writer.write_all(&index).unwrap();
    writer
        .set_len(index.len() as u64 + MEDIA_SOURCE_BYTES + 1)
        .unwrap();
    let assets = project.assets(Some(&shared));
    assert!(
        assets.media_range("sound").is_err(),
        "oversize package does not fall through"
    );
}

#[test]
fn media_resolution_preserves_namespace_and_secure_open_refusals() {
    let project = Temp::new();
    let outside = Temp::new();
    outside.write("sound", b"outside");
    project.write("scene.pkg", &package(&[("sound", 0, 7)], b"package"));
    std::os::unix::fs::symlink(outside.0.join("sound"), project.0.join("sound")).unwrap();
    let assets = project.assets(Some(&outside));
    assert!(
        assets.media_range("sound").is_err(),
        "symlink does not fall through"
    );
    for name in ["../sound", "/sound", "a\\sound", "a/../sound"] {
        assert!(
            matches!(assets.media_range(name), Err(ContentError::Invalid { reason, .. }) if reason == "expected a bounded relative asset path without traversal")
        );
    }
    project.write("not-directory", b"x");
    assert!(matches!(
        assets.media_range("not-directory/sound"),
        Err(ContentError::Io { .. })
    ));
    std::fs::create_dir(project.0.join("directory")).unwrap();
    assert!(matches!(
        assets.media_range("directory"),
        Err(ContentError::Invalid { .. })
    ));
    assert!(
        matches!(assets.media_range("missing"), Err(ContentError::Invalid { reason, .. }) if reason == "asset not found in project, package, or shared assets")
    );
}

#[test]
fn owned_range_survives_assets_drop_path_replacement_and_explicit_duplication() {
    for origin in ["project", "package", "shared"] {
        let project = Temp::new();
        let shared = Temp::new();
        let (dir, name) = match origin {
            "project" => {
                project.write("sound", b"original");
                (&project, "sound")
            }
            "package" => {
                project.write("scene.pkg", &package(&[("sound", 0, 8)], b"original"));
                (&project, "scene.pkg")
            }
            "shared" => {
                shared.write("sound", b"original");
                (&shared, "sound")
            }
            _ => unreachable!(),
        };
        let assets = project.assets(Some(&shared));
        let source = assets.media_range("sound").unwrap();
        let duplicate = source.try_duplicate().unwrap();
        assert_ne!(
            std::os::fd::AsRawFd::as_raw_fd(&source.file),
            std::os::fd::AsRawFd::as_raw_fd(&duplicate.file)
        );
        assert_eq!(
            source.file.metadata().unwrap().ino(),
            duplicate.file.metadata().unwrap().ino()
        );
        drop(assets);
        std::fs::rename(dir.0.join(name), dir.0.join("retired")).unwrap();
        if origin == "package" {
            dir.write(name, &package(&[("sound", 0, 8)], b"replaced"));
        } else {
            dir.write(name, b"replaced");
        }
        assert_eq!(read_all(&source), b"original", "{origin}");
        drop(source);
        assert_eq!(read_all(&duplicate), b"original", "{origin}");
        let fresh = project.assets(Some(&shared)).media_range("sound").unwrap();
        assert_eq!(read_all(&fresh), b"replaced", "{origin}");
    }
}

#[test]
fn source_mutation_refuses_verify_read_duplicate_and_stale_package_resolution() {
    for origin in ["project", "package"] {
        for change in ["truncate", "grow", "overwrite"] {
            let project = Temp::new();
            let name = if origin == "project" {
                "sound"
            } else {
                "scene.pkg"
            };
            let bytes = if origin == "project" {
                b"original".to_vec()
            } else {
                package(&[("sound", 0, 8)], b"original")
            };
            project.write(name, &bytes);
            let assets = project.assets(None);
            let source = assets.media_range("sound").unwrap();
            let writer = std::fs::OpenOptions::new()
                .write(true)
                .open(project.0.join(name))
                .unwrap();
            match change {
                "truncate" => writer.set_len(bytes.len() as u64 - 1).unwrap(),
                "grow" => writer.set_len(bytes.len() as u64 + 1).unwrap(),
                "overwrite" => {
                    writer.write_all_at(b"!", bytes.len() as u64 - 1).unwrap();
                    writer
                        .set_times(std::fs::FileTimes::new().set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
                        ))
                        .unwrap();
                }
                _ => unreachable!(),
            }
            assert!(source.verify_unchanged().is_err(), "{origin}/{change}");
            assert!(source.read_at(0, &mut [0; 2]).is_err(), "{origin}/{change}");
            assert!(source.try_duplicate().is_err(), "{origin}/{change}");
            if origin == "package" {
                assert!(
                    assets.media_range("sound").is_err(),
                    "stale package index/{change}"
                );
            }
        }
    }
}

#[test]
fn empty_range_has_validated_eof_and_generic_json_stays_bounded() {
    let project = Temp::new();
    project.write(
        "scene.pkg",
        &package(&[("empty", 0, 0), ("json", 0, 8)], br#"{"x":10}"#),
    );
    let assets = Assets::open(
        &project.0,
        None,
        Limits {
            asset_bytes: 7,
            json_bytes: 7,
            ..Limits::default()
        },
    )
    .unwrap();
    let source = assets.media_range("empty").unwrap();
    assert!(source.is_empty());
    assert_eq!(source.len(), 0);
    assert_eq!(source.read_at(0, &mut [0; 2]).unwrap(), 0);
    assert!(source.read_at(1, &mut []).is_err());
    assert_eq!(
        read_all(&assets.media_range("json").unwrap()),
        br#"{"x":10}"#
    );
    assert!(assets.read("json").is_err());
    assert!(assets.json("json").is_err());
}
