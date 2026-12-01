//! Unity WebGL detection for Web projects, before any page code runs.
//!
//! Unity WebGL wallpapers run as ordinary Web projects (decision
//! `web/unity-webgl-supported`); the evidence is only a load-time/memory hint
//! for the launcher and never a refusal. Detection reads only directory names and a bounded prefix of the entry HTML
//! through the anchored asset boundary; it never follows symlinks. It is
//! best-effort: an unreadable directory or entry is not Unity evidence, and the
//! Web loader reports its own errors later.

use std::fs::File;
use std::io::Read;

use crate::assets;
use crate::fs_beneath::{self, EntryKind};

/// Directory levels below the project root that are inspected.
const MAX_DEPTH: usize = 2;
/// Directories opened per project.
const MAX_DIRECTORIES: usize = 256;
/// Directory entries examined per project.
const MAX_ENTRIES: usize = 16_384;
/// Prefix of the entry HTML searched for a Unity loader call.
const ENTRY_PREFIX_BYTES: u64 = 1 << 20;

/// Entry HTML markers of the legacy (`UnityLoader.instantiate`) and current
/// (`createUnityInstance`) Unity WebGL templates.
const ENTRY_MARKERS: [&[u8]; 2] = [b"UnityLoader.instantiate", b"createUnityInstance("];

/// Why a Web project was recognised as a Unity WebGL build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnityEvidence {
    /// A `UnityLoader.js` file (Unity 5.6–2019 template).
    LegacyLoader,
    /// A `*.unityweb` compressed build file.
    UnityWebFile,
    /// A `<name>.loader.js` with the matching `<name>.framework.js*` (Unity 2020+).
    BuildLoader,
    /// The entry HTML calls a Unity loader.
    EntryLoaderCall,
}

impl UnityEvidence {
    pub(crate) fn describe(self) -> &'static str {
        match self {
            Self::LegacyLoader => "UnityLoader.js",
            Self::UnityWebFile => "*.unityweb build file",
            Self::BuildLoader => "Build/*.loader.js with matching *.framework.js",
            Self::EntryLoaderCall => "entry page calls a Unity loader",
        }
    }
}

/// Returns Unity WebGL evidence for the project rooted at `root`, if any.
pub(crate) fn detect(root: &File, entry: &str) -> Option<UnityEvidence> {
    let mut budget = Budget {
        directories: MAX_DIRECTORIES,
        entries: MAX_ENTRIES,
    };
    scan_directory(root, 0, &mut budget).or_else(|| entry_calls_loader(root, entry))
}

struct Budget {
    directories: usize,
    entries: usize,
}

fn scan_directory(directory: &File, depth: usize, budget: &mut Budget) -> Option<UnityEvidence> {
    budget.directories = budget.directories.checked_sub(1)?;
    let entries = fs_beneath::read_dir(directory).ok()?;
    let mut loaders = Vec::new();
    let mut frameworks = Vec::new();
    let mut children = Vec::new();
    for entry in entries {
        budget.entries = budget.entries.checked_sub(1)?;
        let Ok(entry) = entry else {
            break;
        };
        match entry.kind {
            EntryKind::Directory => {
                if depth < MAX_DEPTH {
                    children.push(entry.name);
                }
                continue;
            }
            EntryKind::Symlink => continue,
            EntryKind::Other => {}
        }
        let lower = entry.name.to_ascii_lowercase();
        if lower == b"unityloader.js" {
            return Some(UnityEvidence::LegacyLoader);
        }
        if lower.ends_with(b".unityweb") {
            return Some(UnityEvidence::UnityWebFile);
        }
        if let Some(stem) = lower.strip_suffix(b".loader.js") {
            loaders.push(stem.to_vec());
        } else if let Some(position) = find(&lower, b".framework.js") {
            frameworks.push(lower[..position].to_vec());
        }
    }
    if loaders
        .iter()
        .any(|stem| !stem.is_empty() && frameworks.contains(stem))
    {
        return Some(UnityEvidence::BuildLoader);
    }
    for child in children {
        let Some(child) = open_child_directory(directory, &child) else {
            continue;
        };
        if let Some(evidence) = scan_directory(&child, depth + 1, budget) {
            return Some(evidence);
        }
    }
    None
}

fn open_child_directory(parent: &File, name: &[u8]) -> Option<File> {
    fs_beneath::open_child_dir(parent, name).ok()
}

fn entry_calls_loader(root: &File, entry: &str) -> Option<UnityEvidence> {
    // The prefix bound, not the file size, limits this read.
    let file = assets::open_file(root, entry, usize::MAX).ok()??;
    let mut prefix = Vec::new();
    file.take(ENTRY_PREFIX_BYTES)
        .read_to_end(&mut prefix)
        .ok()?;
    ENTRY_MARKERS
        .iter()
        .any(|marker| find(&prefix, marker).is_some())
        .then_some(UnityEvidence::EntryLoaderCall)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-content-unity-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn write(&self, name: &str, bytes: &[u8]) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        fn detect(&self) -> Option<UnityEvidence> {
            detect(&assets::open_root(&self.0, "test").unwrap(), "index.html")
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).unwrap();
        }
    }

    const PLAIN_PAGE: &[u8] = b"<html><script src=\"main.js\"></script></html>";

    #[test]
    fn legacy_unity_loader_is_detected() {
        let temp = Temp::new();
        temp.write("index.html", PLAIN_PAGE);
        temp.write("Release/UnityLoader.js", b"");
        assert_eq!(temp.detect(), Some(UnityEvidence::LegacyLoader));
    }

    #[test]
    fn modern_build_layout_and_unityweb_are_detected() {
        let temp = Temp::new();
        temp.write("index.html", PLAIN_PAGE);
        temp.write("Build/game.loader.js", b"");
        temp.write("Build/game.framework.js.br", b"");
        temp.write("Build/game.wasm.br", b"");
        assert_eq!(temp.detect(), Some(UnityEvidence::BuildLoader));

        let temp = Temp::new();
        temp.write("index.html", PLAIN_PAGE);
        temp.write("Build/game.data.unityweb", b"");
        assert_eq!(temp.detect(), Some(UnityEvidence::UnityWebFile));
    }

    #[test]
    fn entry_loader_call_is_detected() {
        let temp = Temp::new();
        temp.write(
            "index.html",
            b"<script>createUnityInstance(canvas, config)</script>",
        );
        assert_eq!(temp.detect(), Some(UnityEvidence::EntryLoaderCall));
    }

    #[test]
    fn ordinary_web_projects_are_not_unity() {
        let temp = Temp::new();
        temp.write("index.html", PLAIN_PAGE);
        temp.write("js/app.loader.js", b"");
        temp.write("js/unity.js", b"");
        temp.write("lib/three.module.js", b"");
        temp.write("lib/main.wasm", b"");
        assert_eq!(temp.detect(), None);
    }

    #[test]
    fn scan_is_depth_bounded_and_ignores_symlinks() {
        let temp = Temp::new();
        temp.write("index.html", PLAIN_PAGE);
        temp.write("a/b/c/UnityLoader.js", b"");
        assert_eq!(temp.detect(), None, "deeper than two levels");

        let outside = Temp::new();
        outside.write("UnityLoader.js", b"");
        std::os::unix::fs::symlink(&outside.0, temp.0.join("link")).unwrap();
        std::os::unix::fs::symlink(
            outside.0.join("UnityLoader.js"),
            temp.0.join("UnityLoader.js"),
        )
        .unwrap();
        assert_eq!(temp.detect(), None, "symlinks are not followed");
    }

    #[test]
    fn unity_web_projects_load_as_web_and_only_carry_evidence() {
        // Synthetic Unity 2020+ layout (no Steam assets): a small page, the
        // loader and compressed framework/wasm/data files.
        let modern = Temp::new();
        modern.write(
            "index.html",
            b"<script src=\"Build/game.loader.js\"></script>\
              <script>createUnityInstance(canvas, config)</script>",
        );
        modern.write("Build/game.loader.js", b"function createUnityInstance(){}");
        modern.write("Build/game.framework.js.br", b"\x1b\x00");
        modern.write("Build/game.wasm.br", b"\x1b\x00");
        modern.write("Build/game.data.gz", b"\x1f\x8b");
        modern.write("project.json", br#"{"type":"web","file":"index.html"}"#);
        // Legacy Unity 5.x layout of the target wallpaper: one UnityLoader.js.
        let legacy = Temp::new();
        legacy.write("index.html", PLAIN_PAGE);
        legacy.write("Release/UnityLoader.js", b"");
        legacy.write("project.json", br#"{"type":"web","file":"index.html"}"#);
        for (temp, evidence) in [
            (&modern, UnityEvidence::BuildLoader),
            (&legacy, UnityEvidence::LegacyLoader),
        ] {
            let loaded = crate::load_project(&temp.0).expect("Unity WebGL is not refused");
            let resolved = crate::resolve_project(&temp.0, &Default::default())
                .expect("Unity WebGL resolves like any Web project");
            for project in [&loaded, resolved.project()] {
                assert_eq!(project.kind(), crate::ProjectKind::Web);
                assert_eq!(project.file(), "index.html");
                assert_eq!(project.unity_webgl(), Some(evidence.describe()));
            }
        }

        // The same files in a scene project are ordinary assets without evidence.
        legacy.write("project.json", br#"{"type":"scene","file":"scene.json"}"#);
        assert_eq!(crate::load_project(&legacy.0).unwrap().unity_webgl(), None);

        let plain = Temp::new();
        plain.write("index.html", PLAIN_PAGE);
        plain.write("project.json", br#"{"type":"web","file":"index.html"}"#);
        assert_eq!(crate::load_project(&plain.0).unwrap().unity_webgl(), None);
    }
}
