use std::path::Path;
use wlr_content::{ContentError, ProjectKind, load_project, load_scene};

#[test]
fn application_refusal_precedes_file_package_shared_and_scene_loading() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/application");
    for name in [
        "explicit",
        "mixed-case",
        "scene-reference",
        "missing-file",
        "null-file",
        "numeric-file",
        "traversal",
        "absolute",
        "windows-drive",
        "unc",
        "url",
        "shortcut",
        "command-text",
        "poison-package",
    ] {
        for (entry, result) in [
            ("load_project", load_project(&root.join(name)).map(|_| ())),
            (
                "load_scene",
                load_scene(
                    &root.join(name),
                    Some(Path::new("/nonexistent-shared-assets")),
                )
                .map(|_| ()),
            ),
        ] {
            let Err(ContentError::Unsupported { asset, feature }) = result else {
                panic!(
                    "application {name} must refuse before other assets via {entry}, got {result:?}"
                )
            };
            assert_eq!(asset, "project.json", "fixture {name} via {entry}");
            assert_eq!(
                feature,
                "application wallpapers execute external programs; execution and embedding are not supported",
                "fixture {name} via {entry}"
            );
        }
    }
    for name in ["legacy-no-type", "null-type"] {
        assert!(
            matches!(
                load_project(&root.join(name)),
                Err(ContentError::Invalid { .. })
            ),
            "{name}"
        );
    }
    assert!(matches!(
        load_project(&root.join("unknown-type")),
        Err(ContentError::Unsupported { .. })
    ));
    assert_eq!(
        load_project(&root.join("scene-exe")).unwrap().kind(),
        ProjectKind::Scene
    );
    assert_eq!(
        load_project(&root.join("web-exe")).unwrap().kind(),
        ProjectKind::Web
    );
}

#[test]
fn classifier_bounds_and_escapes_untrusted_type_diagnostics() {
    let root = std::env::temp_dir().join(format!("wlr-project-types-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for (kind, expected) in [
        ("SCENE", ProjectKind::Scene),
        ("Video", ProjectKind::Video),
        ("WEB", ProjectKind::Web),
    ] {
        std::fs::write(
            root.join("project.json"),
            serde_json::json!({"type":kind,"file":"entry.bin"}).to_string(),
        )
        .unwrap();
        assert_eq!(load_project(&root).unwrap().kind(), expected);
    }
    for kind in ["\u{1b}[31mBAD".to_owned(), "A".repeat(65)] {
        std::fs::write(
            root.join("project.json"),
            serde_json::json!({"type":kind}).to_string(),
        )
        .unwrap();
        let diagnostic = load_project(&root).unwrap_err().to_string();
        assert!(
            !diagnostic.contains('\u{1b}'),
            "raw terminal escape in {diagnostic:?}"
        );
        assert!(diagnostic.len() < 200, "bounded diagnostic");
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn media_handle_retains_opened_inode_and_rejects_symlink_fifo_and_traversal() {
    use std::io::Read;
    use std::os::unix::fs::symlink;
    let root = std::env::temp_dir().join(format!("wlr-media-boundary-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("clip.bin"), b"original").unwrap();
    let mut opened = wlr_content::open_project_file(&root, "clip.bin").unwrap();
    std::fs::rename(root.join("clip.bin"), root.join("old.bin")).unwrap();
    std::fs::write(root.join("clip.bin"), b"replacement").unwrap();
    let mut data = Vec::new();
    opened.read_to_end(&mut data).unwrap();
    assert_eq!(
        data, b"original",
        "owned descriptor cannot race a later path replacement"
    );
    symlink("clip.bin", root.join("link.bin")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        root.join("fifo.bin"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR,
        0,
    )
    .unwrap();
    for entry in ["link.bin", "fifo.bin", "../clip.bin", "/etc/passwd"] {
        assert!(
            wlr_content::open_project_file(&root, entry).is_err(),
            "reject {entry}"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}
