use super::*;
use std::io::{Seek, Write};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wlr-content-package-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).unwrap();
    }
    fn file(&self, bytes: &[u8]) -> File {
        self.write("scene.pkg", bytes);
        File::open(self.0.join("scene.pkg")).unwrap()
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn parse(bytes: &[u8], limits: Limits) -> Result<Package, ContentError> {
    let temp = Temp::new();
    Package::parse(temp.file(bytes), "scene.pkg", limits)
}

fn package(entries: &[(&str, u32, u32)], payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&8u32.to_le_bytes());
    b.extend_from_slice(b"PKGV0003");
    b.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, offset, len) in entries {
        b.extend_from_slice(&(name.len() as u32).to_le_bytes());
        b.extend_from_slice(name.as_bytes());
        b.extend_from_slice(&offset.to_le_bytes());
        b.extend_from_slice(&len.to_le_bytes());
    }
    b.extend_from_slice(payload);
    b
}
#[test]
fn pkg_rejects_truncation_duplicate_and_escaping_names() {
    let valid = package(&[("x", 0, 1)], &[42]);
    let p = parse(&valid, Limits::default()).unwrap();
    assert_eq!(p.read("x", 1).unwrap().unwrap(), [42]);
    for n in 0..valid.len() {
        assert!(
            parse(&valid[..n], Limits::default()).is_err(),
            "truncation {n}"
        );
    }
    for bad in [
        package(&[("x", 0, 1), ("x", 0, 1)], &[42]),
        package(&[("../x", 0, 1)], &[42]),
        package(&[("x", u32::MAX, 1)], &[42]),
    ] {
        assert!(parse(&bad, Limits::default()).is_err());
    }
}
#[test]
fn decimal_package_family_uses_bounded_relative_entry_layout() {
    for version in [
        b"PKGV0000",
        b"PKGV0001",
        b"PKGV0002",
        b"PKGV0003",
        b"PKGV0004",
        b"PKGV0006",
        b"PKGV0007",
        b"PKGV0008",
        b"PKGV0009",
        b"PKGV0010",
        b"PKGV0011",
        b"PKGV0012",
        b"PKGV0013",
        b"PKGV0015",
        b"PKGV0017",
        b"PKGV0018",
        b"PKGV0019",
        b"PKGV0021",
        b"PKGV0022",
        b"PKGV0023",
        b"PKGV0024",
        b"PKGV9999",
    ] {
        let mut bytes = package(&[("a", 1, 2), ("b", 0, 1)], &[9, 8, 7]);
        bytes[4..12].copy_from_slice(version);
        let parsed = parse(&bytes, Limits::default()).expect("decimal package");
        assert_eq!(parsed.read("a", 2).unwrap().unwrap(), [8, 7]);
        assert_eq!(parsed.read("b", 1).unwrap().unwrap(), [9]);
        bytes.pop();
        assert!(
            parse(&bytes, Limits::default()).is_err(),
            "truncated {version:?}"
        );
    }
}
#[test]
fn package_header_requires_exact_ascii_decimal_family() {
    for header in [
        "",
        "PKGV",
        "PKGV123",
        "PKGV12345",
        "PKGV000x",
        "PKGV-001",
        "PKGV 001",
        "PKGV１２",
        "PKGV0001\0",
        "OTHER001",
        "pkgv0001",
    ] {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(header.len() as u32).to_le_bytes());
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        assert!(
            matches!(
                parse(&bytes, Limits::default()),
                Err(ContentError::Unsupported { .. })
            ),
            "header {header:?}"
        );
    }
}
#[test]
fn package_family_preserves_limits_and_table_validation() {
    for header in [b"PKGV0004", b"PKGV0024", b"PKGV9999"] {
        let mut valid = package(&[("a", 1, 2), ("b", 0, 1)], &[9, 8, 7]);
        valid[4..12].copy_from_slice(header);
        for n in 0..valid.len() {
            assert!(
                parse(&valid[..n], Limits::default()).is_err(),
                "truncation {header:?} at {n}"
            );
        }
        for entries in [
            vec![("a", 0, 1), ("a", 0, 1)],
            vec![("../a", 0, 1)],
            vec![("/a", 0, 1)],
            vec![("a\\b", 0, 1)],
            vec![("a", u32::MAX, u32::MAX)],
            vec![("a", u32::MAX, 1)],
            vec![("a", 0, 2)],
        ] {
            let mut bytes = package(&entries, &[9]);
            bytes[4..12].copy_from_slice(header);
            assert!(parse(&bytes, Limits::default()).is_err());
        }
        assert!(
            parse(
                &valid,
                Limits {
                    package_bytes: valid.len(),
                    asset_bytes: 2,
                    ..Limits::default()
                }
            )
            .is_ok()
        );
        assert!(
            parse(
                &valid,
                Limits {
                    package_bytes: valid.len() - 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        let indexed = parse(
            &valid,
            Limits {
                asset_bytes: 1,
                ..Limits::default()
            },
        )
        .unwrap();
        assert!(
            indexed.read("a", 1).is_err(),
            "oversize is a requested-read refusal"
        );
        assert_eq!(indexed.read("b", 1).unwrap().unwrap(), [9]);
        valid[12..16].copy_from_slice(&16_385u32.to_le_bytes());
        assert!(
            matches!(parse(&valid, Limits::default()), Err(ContentError::Invalid { reason, .. }) if reason == "more than 16384 entries")
        );
    }
}
#[test]
fn namespace_rejects_absolute_parent_and_windows_separators() {
    for s in ["", "/etc/passwd", "../x", "a/../x", "a\\x", "a\0b"] {
        assert!(validate_name(s).is_err(), "{s:?}");
    }
    assert!(validate_name("materials/a.tex").is_ok());
}

#[test]
fn sparse_large_archive_reads_only_requested_range_and_defers_entry_cap() {
    let temp = Temp::new();
    let offset = 300u32 << 20;
    let index = package(&[("large.bin", 0, offset), ("tiny.bin", offset, 1)], &[]);
    let mut writer = File::create(temp.0.join("scene.pkg")).unwrap();
    writer.write_all(&index).unwrap();
    let total = index.len() as u64 + u64::from(offset) + 1;
    writer.set_len(total).unwrap();
    writer.write_all_at(&[73], total - 1).unwrap();
    // This fixture is sparse: it neither commits nor writes a large payload.
    assert!(writer.metadata().unwrap().blocks() * 512 < 1 << 20);
    let assets = Assets::open(
        &temp.0,
        None,
        Limits {
            package_bytes: 320 << 20,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(
        assets.read_with_origin("tiny.bin").unwrap(),
        (vec![73], "package")
    );
    assert!(
        matches!(assets.read("large.bin"), Err(ContentError::Invalid { reason, .. }) if reason == "asset exceeds bounded read limit")
    );
    let mut cursor = &assets.packages[0].file;
    assert_eq!(
        cursor.stream_position().unwrap(),
        0,
        "index and payload use positional I/O"
    );
    assert!(
        Assets::open(
            &temp.0,
            None,
            Limits {
                package_bytes: 256 << 20,
                ..Limits::default()
            }
        )
        .is_err()
    );
}

#[test]
fn caller_bound_and_generic_bound_apply_before_package_payload_read() {
    let temp = Temp::new();
    temp.write(
        "scene.pkg",
        &package(&[("a", 0, 3), ("b", 3, 1)], &[1, 2, 3, 4]),
    );
    let assets = Assets::open(
        &temp.0,
        None,
        Limits {
            asset_bytes: 2,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(
        assets.read_with_origin_bounded("a", 100).is_err(),
        "caller cannot raise generic cap"
    );
    assert!(assets.read_with_origin_bounded("b", 0).is_err());
    assert_eq!(
        assets.read_with_origin_bounded("b", 1).unwrap(),
        (vec![4], "package")
    );
}

#[test]
fn index_rejects_oversized_strings_invalid_utf8_and_nonwrapping_ranges() {
    let mut oversized = package(&[], &[]);
    oversized[12..16].copy_from_slice(&1u32.to_le_bytes());
    oversized.extend_from_slice(&1025u32.to_le_bytes());
    assert!(
        matches!(parse(&oversized, Limits::default()), Err(ContentError::Invalid { reason, .. }) if reason == "string exceeds 1024 bytes")
    );
    let mut invalid_utf8 = package(&[("x", 0, 1)], &[4]);
    invalid_utf8[20] = 0xff;
    assert!(
        matches!(parse(&invalid_utf8, Limits::default()), Err(ContentError::Invalid { reason, .. }) if reason.starts_with("invalid UTF-8"))
    );
    let wrapped = package(&[("x", u32::MAX, u32::MAX)], &[4]);
    assert!(
        matches!(parse(&wrapped, Limits::default()), Err(ContentError::Invalid { reason, .. }) if reason == "package entry extends beyond file")
    );
}

#[test]
fn replacing_path_keeps_original_opened_package_and_new_open_sees_replacement() {
    let temp = Temp::new();
    temp.write("scene.pkg", &package(&[("x", 0, 1)], &[11]));
    let old = Assets::open(&temp.0, None, Limits::default()).unwrap();
    std::fs::rename(temp.0.join("scene.pkg"), temp.0.join("retired.pkg")).unwrap();
    temp.write("scene.pkg", &package(&[("x", 0, 1)], &[29]));
    assert_eq!(old.read("x").unwrap(), [11]);
    let new = Assets::open(&temp.0, None, Limits::default()).unwrap();
    assert_eq!(new.read("x").unwrap(), [29]);
}

#[test]
fn truncate_grow_and_in_place_change_refuse_stale_package_index() {
    for change in ["truncate", "grow", "overwrite"] {
        let temp = Temp::new();
        let bytes = package(&[("x", 0, 1)], &[11]);
        temp.write("scene.pkg", &bytes);
        let assets = Assets::open(&temp.0, None, Limits::default()).unwrap();
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(temp.0.join("scene.pkg"))
            .unwrap();
        match change {
            "truncate" => writer.set_len(bytes.len() as u64 - 1).unwrap(),
            "grow" => writer.set_len(bytes.len() as u64 + 1).unwrap(),
            "overwrite" => {
                writer.write_all_at(&[29], bytes.len() as u64 - 1).unwrap();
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
        assert!(assets.read("x").is_err(), "{change}");
    }
}

#[test]
fn positional_reader_rejects_eof_after_index_metadata_was_observed() {
    let temp = Temp::new();
    let file = temp.file(&[1, 2, 3, 4]);
    let mut reader = PackageReader {
        name: "scene.pkg",
        file: &file,
        pos: 0,
        len: 4,
    };
    std::fs::OpenOptions::new()
        .write(true)
        .open(temp.0.join("scene.pkg"))
        .unwrap()
        .set_len(2)
        .unwrap();
    assert!(
        matches!(reader.u32(), Err(ContentError::Invalid { reason, .. }) if reason == "truncated package read")
    );
}

#[test]
fn project_package_shared_precedence_and_no_error_fallback_are_unchanged() {
    let project = Temp::new();
    let shared = Temp::new();
    project.write(
        "scene.pkg",
        &package(&[("x", 0, 1), ("package-only", 1, 1)], &[2, 8]),
    );
    project.write("x", &[1]);
    shared.write("x", &[3]);
    shared.write("package-only", &[4]);
    shared.write("shared-only", &[5]);
    let assets = Assets::open(&project.0, Some(&shared.0), Limits::default()).unwrap();
    assert_eq!(assets.read_with_origin("x").unwrap(), (vec![1], "project"));
    std::fs::remove_file(project.0.join("x")).unwrap();
    assert_eq!(assets.read_with_origin("x").unwrap(), (vec![2], "package"));
    assert_eq!(
        assets.read_with_origin("package-only").unwrap(),
        (vec![8], "package")
    );
    assert_eq!(
        assets.read_with_origin("shared-only").unwrap(),
        (vec![5], "shared")
    );
    project.write("x", &[1, 2]);
    assert!(
        assets.read_with_origin_bounded("x", 1).is_err(),
        "oversize project does not fall back to package"
    );
    std::fs::remove_file(project.0.join("x")).unwrap();
    assert!(
        assets.read_with_origin_bounded("package-only", 0).is_err(),
        "oversize package does not fall back to shared"
    );
}

#[test]
fn secure_open_refuses_package_and_asset_symlinks() {
    let project = Temp::new();
    let outside = Temp::new();
    outside.write("payload", &package(&[("x", 0, 1)], &[9]));
    std::os::unix::fs::symlink(outside.0.join("payload"), project.0.join("scene.pkg")).unwrap();
    assert!(Assets::open(&project.0, None, Limits::default()).is_err());
    std::fs::remove_file(project.0.join("scene.pkg")).unwrap();
    project.write("scene.pkg", &package(&[("x", 0, 1)], &[9]));
    std::os::unix::fs::symlink(outside.0.join("payload"), project.0.join("x")).unwrap();
    let assets = Assets::open(&project.0, None, Limits::default()).unwrap();
    assert!(
        assets.read("x").is_err(),
        "symlink is an error, not package fallback"
    );
}

#[test]
fn json_custom_cap_and_exact_bound_apply_in_each_source_namespace() {
    for origin in ["project", "package", "shared"] {
        let project = Temp::new();
        let shared = Temp::new();
        match origin {
            "project" => {
                project.write("exact.json", br#"{"x":1}"#);
                project.write("large.json", br#"{"x":10}"#);
            }
            "package" => project.write(
                "scene.pkg",
                &package(
                    &[("exact.json", 0, 7), ("large.json", 7, 8)],
                    br#"{"x":1}{"x":10}"#,
                ),
            ),
            "shared" => {
                shared.write("exact.json", br#"{"x":1}"#);
                shared.write("large.json", br#"{"x":10}"#);
            }
            _ => unreachable!(),
        }
        let assets = Assets::open(
            &project.0,
            Some(&shared.0),
            Limits {
                json_bytes: 7,
                ..Limits::default()
            },
        )
        .unwrap();
        assert_eq!(
            assets.json("exact.json").unwrap(),
            serde_json::json!({"x":1}),
            "{origin}"
        );
        let reason = match assets.json("large.json") {
            Err(ContentError::Invalid { asset, reason }) => {
                assert_eq!(asset, "large.json");
                reason
            }
            other => panic!("expected bounded-source refusal for {origin}, got {other:?}"),
        };
        assert_eq!(
            reason,
            if origin == "package" {
                "asset exceeds bounded read limit"
            } else {
                "not a regular file or exceeds byte limit"
            },
            "{origin}"
        );
    }
}

#[test]
fn json_custom_bound_cannot_raise_generic_asset_cap() {
    for origin in ["project", "package", "shared"] {
        let project = Temp::new();
        let shared = Temp::new();
        match origin {
            "project" => project.write("value.json", br#"{"x":10}"#),
            "package" => project.write(
                "scene.pkg",
                &package(&[("value.json", 0, 8)], br#"{"x":10}"#),
            ),
            "shared" => shared.write("value.json", br#"{"x":10}"#),
            _ => unreachable!(),
        }
        let assets = Assets::open(
            &project.0,
            Some(&shared.0),
            Limits {
                json_bytes: 8,
                asset_bytes: 7,
                ..Limits::default()
            },
        )
        .unwrap();
        assert!(
            matches!(assets.json("value.json"), Err(ContentError::Invalid { reason, .. }) if reason == if origin == "package" { "asset exceeds bounded read limit" } else { "not a regular file or exceeds byte limit" }),
            "generic cap: {origin}"
        );
    }
}

#[test]
fn json_limit_error_does_not_fall_back_to_lower_priority_valid_json() {
    let project = Temp::new();
    let shared = Temp::new();
    project.write("value.json", br#"{"x":10}"#);
    project.write(
        "scene.pkg",
        &package(
            &[("value.json", 0, 7), ("package.json", 7, 8)],
            br#"{"x":2}{"x":20}"#,
        ),
    );
    shared.write("value.json", br#"{"x":3}"#);
    shared.write("package.json", br#"{"x":3}"#);
    let assets = Assets::open(
        &project.0,
        Some(&shared.0),
        Limits {
            json_bytes: 7,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(
        matches!(assets.json("value.json"), Err(ContentError::Invalid { reason, .. }) if reason == "not a regular file or exceeds byte limit")
    );
    std::fs::remove_file(project.0.join("value.json")).unwrap();
    assert_eq!(
        assets.json("value.json").unwrap(),
        serde_json::json!({"x":2})
    );
    assert!(
        matches!(assets.json("package.json"), Err(ContentError::Invalid { reason, .. }) if reason == "asset exceeds bounded read limit")
    );
}

#[test]
fn json_keeps_traversal_io_syntax_and_depth_errors_distinct_from_size_refusal() {
    let project = Temp::new();
    project.write("not-directory", b"x");
    project.write("syntax.json", b"{");
    // Small enough for the byte cap, but beyond serde_json's default nesting cap.
    project.write(
        "depth.json",
        format!("{}0{}", "[".repeat(130), "]".repeat(130)).as_bytes(),
    );
    let assets = Assets::open(
        &project.0,
        None,
        Limits {
            json_bytes: 1024,
            ..Limits::default()
        },
    )
    .unwrap();
    assert!(
        matches!(assets.json("../value.json"), Err(ContentError::Invalid { reason, .. }) if reason == "expected a bounded relative asset path without traversal")
    );
    assert!(
        matches!(assets.json("not-directory/value.json"), Err(ContentError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotADirectory)
    );
    assert!(
        matches!(assets.json("syntax.json"), Err(ContentError::Invalid { reason, .. }) if reason.starts_with("JSON:"))
    );
    assert!(
        matches!(assets.json("depth.json"), Err(ContentError::Invalid { reason, .. }) if reason.starts_with("JSON:") && reason.contains("recursion limit exceeded"))
    );
}

#[test]
fn gifscene_package_is_mounted_after_scene_package() {
    let temp = Temp::new();
    temp.write("gifscene.pkg", &package(&[("gifscene.json", 0, 2)], b"{}"));
    let assets = Assets::open(&temp.0, None, Limits::default()).unwrap();
    assert_eq!(
        assets.read_with_origin("gifscene.json").unwrap(),
        (b"{}".to_vec(), "package")
    );
    assert_eq!(assets.audio_range("gifscene.json").unwrap().len(), 2);

    temp.write("scene.pkg", &package(&[("x", 0, 1), ("y", 1, 1)], &[1, 2]));
    temp.write(
        "gifscene.pkg",
        &package(&[("x", 0, 1), ("z", 1, 1)], &[7, 8]),
    );
    let assets = Assets::open(&temp.0, None, Limits::default()).unwrap();
    assert_eq!(
        assets.read("x").unwrap(),
        [1],
        "scene.pkg is looked up first"
    );
    assert_eq!(assets.read("y").unwrap(), [2]);
    assert_eq!(assets.read("z").unwrap(), [8]);
}

#[test]
fn malformed_gifscene_package_is_refused_with_its_name() {
    let temp = Temp::new();
    // Valid header, truncated before the entry count.
    temp.write("gifscene.pkg", b"\x08\x00\x00\x00PKGV0003");
    assert!(matches!(
        Assets::open(&temp.0, None, Limits::default()),
        Err(ContentError::Invalid { asset, .. }) if asset == "gifscene.pkg"
    ));
}
