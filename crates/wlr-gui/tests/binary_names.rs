//! Every workspace binary has its own 15-byte process name (`comm`).
//!
//! Linux truncates a process name to 15 bytes, so `pkill -x`, `pgrep -x` and
//! `/proc/PID/comm` cannot tell apart binaries whose names share their first
//! 15 bytes. A GUI once shared its truncated name with the live manager, and a
//! name-based kill stopped the manager (decision `gui/binary-names-pid-stop`).
//! Stop processes only by PID and keep names distinguishable.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// Bytes of a process name the kernel keeps (`TASK_COMM_LEN - 1`).
const COMM_BYTES: usize = 15;
/// The engine binary; the only one allowed to have its `comm`.
const ENGINE: &str = "wallarium";

fn comm(name: &str) -> &str {
    let mut end = name.len().min(COMM_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crates/wlr-gui sits two levels below the workspace root")
        .to_owned()
}

/// Quoted strings of a `key = [...]` or `key = "..."` line set in a TOML text.
fn quoted(text: &str) -> Vec<String> {
    text.split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

fn members(root: &Path) -> Vec<PathBuf> {
    let manifest = fs::read_to_string(root.join("Cargo.toml")).expect("workspace Cargo.toml");
    let start = manifest.find("members").expect("workspace members");
    let list = &manifest[start
        ..manifest[start..]
            .find(']')
            .map_or(manifest.len(), |e| start + e)];
    quoted(list).into_iter().map(|m| root.join(m)).collect()
}

/// Binary names of one crate: explicit `[[bin]]` targets, then Cargo's
/// automatic ones (`src/main.rs`, `src/bin/NAME.rs`, `src/bin/NAME/main.rs`).
fn binaries(krate: &Path) -> Vec<String> {
    let manifest = fs::read_to_string(krate.join("Cargo.toml")).expect("crate Cargo.toml");
    let package = manifest
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("name = ")
                .map(|v| v.trim_matches('"').to_owned())
        })
        .expect("package name");
    let mut by_path: BTreeMap<PathBuf, String> = BTreeMap::new();
    for section in manifest.split("[[bin]]").skip(1) {
        let section = section.split("\n[").next().unwrap_or_default();
        let field = |key: &str| {
            section.lines().find_map(|line| {
                line.trim()
                    .strip_prefix(key)
                    .and_then(|rest| rest.trim().strip_prefix('='))
                    .map(|v| v.trim().trim_matches('"').to_owned())
            })
        };
        let name = field("name").expect("[[bin]] name");
        let path = field("path").unwrap_or_else(|| format!("src/bin/{name}.rs"));
        by_path.insert(krate.join(path), name);
    }
    let main = krate.join("src/main.rs");
    if main.is_file() {
        by_path.entry(main).or_insert(package);
    }
    if let Ok(read) = fs::read_dir(krate.join("src/bin")) {
        for entry in read.flatten() {
            let path = entry.path();
            let (file, name) = if path.is_dir() {
                (
                    path.join("main.rs"),
                    entry.file_name().to_string_lossy().into_owned(),
                )
            } else if path.extension().is_some_and(|e| e == "rs") {
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
                (path.clone(), stem.unwrap_or_default())
            } else {
                continue;
            };
            if file.is_file() {
                by_path.entry(file).or_insert(name);
            }
        }
    }
    by_path.into_values().collect()
}

#[test]
fn process_names_are_distinct_after_truncation() {
    let root = workspace_root();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut all = Vec::new();
    for krate in members(&root) {
        for name in binaries(&krate) {
            all.push(name.clone());
            if let Some(other) = seen.insert(comm(&name).to_owned(), name.clone()) {
                panic!(
                    "{name} and {other} share the process name {:?}",
                    comm(&name)
                );
            }
        }
    }
    assert!(
        all.iter().any(|n| n == ENGINE),
        "engine binary found: {all:?}"
    );
    for required in ["wallarium-picker", "wallarium-tray"] {
        assert!(
            all.iter().any(|n| n == required),
            "{required} found: {all:?}"
        );
    }
    for name in &all {
        assert!(
            name == ENGINE || comm(name) != comm(ENGINE),
            "{name} would look like the engine ({:?}) to pkill/pgrep",
            comm(ENGINE)
        );
    }
}

#[test]
fn truncation_matches_the_kernel() {
    assert_eq!(comm(ENGINE), "wallarium");
    assert_eq!(comm("wallarium-picker"), "wallarium-picke");
    assert_eq!(comm("wallarium-tray"), "wallarium-tray");
}
