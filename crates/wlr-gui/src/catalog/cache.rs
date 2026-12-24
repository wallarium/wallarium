//! On-disk caches of the catalog: the project index and support verdicts.
//!
//! Both are plain JSON in the GUI cache directory, written atomically
//! (temporary file + rename). Files with an unreadable or foreign schema are set aside.
//! The catalog can always be rebuilt from disk.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, Error as _},
};

use super::{
    compat::Compat,
    scan::{CatalogEntry, Stamp},
};

/// Bump when the cached shapes change.
const INDEX_VERSION: u32 = 1;
const VERDICT_VERSION: u32 = 1;
/// Largest cache file read (bytes).
const MAX_CACHE_BYTES: u64 = 64 << 20;

#[derive(Default, Deserialize)]
struct IndexFile {
    entries: Vec<CatalogEntry>,
}

/// Loads the cached index from `path`; empty when absent or unusable.
///
/// # Errors
///
/// A cache with an unreadable or unsupported schema could not be moved aside.
pub fn load_index(path: &Path) -> io::Result<Vec<CatalogEntry>> {
    read_json::<IndexFile>(path, INDEX_VERSION).map(|file| file.entries)
}

/// Saves the index to `path` atomically.
///
/// # Errors
///
/// I/O errors creating the directory or writing the file.
pub fn save_index(path: &Path, entries: &[CatalogEntry]) -> std::io::Result<()> {
    #[derive(Serialize)]
    struct IndexRef<'a> {
        version: u32,
        entries: &'a [CatalogEntry],
    }
    write_json(
        path,
        &IndexRef {
            version: INDEX_VERSION,
            entries,
        },
    )
}

/// Support verdicts from manager `inspect`, keyed by project directory.
///
/// A verdict is valid for one `project.json` stamp and one manager build
/// (`server` string from its hello): a newer engine may support more.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerdictCache {
    version: u32,
    server: String,
    verdicts: HashMap<PathBuf, CachedVerdict>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CachedVerdict {
    stamp: Stamp,
    compat: Compat,
}

impl Default for VerdictCache {
    fn default() -> Self {
        Self {
            version: VERDICT_VERSION,
            server: String::new(),
            verdicts: HashMap::new(),
        }
    }
}

impl VerdictCache {
    /// Loads the cache from `path`; empty when absent or unusable.
    ///
    /// # Errors
    ///
    /// A cache with an unreadable or unsupported schema could not be moved aside.
    pub fn load(path: &Path) -> io::Result<Self> {
        read_json(path, VERDICT_VERSION)
    }

    /// Saves the cache to `path` atomically.
    ///
    /// # Errors
    ///
    /// I/O errors creating the directory or writing the file.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_json(path, self)
    }

    /// Forgets every verdict if they came from another manager build.
    pub fn bind_server(&mut self, server: &str) {
        if self.server != server {
            self.verdicts.clear();
            server.clone_into(&mut self.server);
        }
    }

    /// The verdict for `entry`, if one is cached for its current stamp.
    pub fn get(&self, entry: &CatalogEntry) -> Option<&Compat> {
        self.verdicts
            .get(&entry.dir)
            .filter(|cached| cached.stamp == entry.stamp)
            .map(|cached| &cached.compat)
    }

    /// Stores a verdict for `entry`.
    pub fn insert(&mut self, entry: &CatalogEntry, compat: Compat) {
        self.verdicts.insert(
            entry.dir.clone(),
            CachedVerdict {
                stamp: entry.stamp,
                compat,
            },
        );
    }

    /// Number of cached verdicts.
    pub fn len(&self) -> usize {
        self.verdicts.len()
    }

    /// Whether no verdict is cached.
    pub fn is_empty(&self) -> bool {
        self.verdicts.is_empty()
    }
}

fn read_cache_bytes(path: &Path) -> Option<Vec<u8>> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_CACHE_BYTES).then_some(bytes)
}

fn read_json<T: DeserializeOwned + Default>(path: &Path, expected_version: u32) -> io::Result<T> {
    let Some(bytes) = read_cache_bytes(path) else {
        return Ok(T::default());
    };
    let (version, reason) = match schema_version(&bytes) {
        Ok(Some(version)) if version == i128::from(expected_version) => {
            return Ok(serde_json::from_slice(&bytes).unwrap_or_default());
        }
        Ok(Some(version)) => (
            Some(version),
            format!("schema version {version} (expected {expected_version})"),
        ),
        Ok(None) => (None, "no schema version".into()),
        Err(error) => (None, error.to_string()),
    };
    let saved = quarantine_version(path, version).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "{}: could not set aside cache ({reason}): {error}",
                path.display()
            ),
        )
    })?;
    eprintln!(
        "wallarium-picker: {}: {reason}; moved to {}; using an empty cache",
        path.display(),
        saved.display(),
    );
    Ok(T::default())
}

/// Reads the schema version without deserializing any of the payload fields.
pub(crate) fn schema_version(bytes: &[u8]) -> Result<Option<i128>, serde_json::Error> {
    #[derive(Deserialize)]
    struct Header {
        version: Option<i128>,
    }

    if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(serde_json::Error::custom("not a JSON object"));
    }
    // Serde skips unknown fields, so validate UTF-8 even inside those fields.
    let text = std::str::from_utf8(bytes).map_err(serde_json::Error::custom)?;
    serde_json::from_str::<Header>(text).map(|header| header.version)
}

/// Moves an unsupported state file to its first free versioned archive path.
pub(crate) fn quarantine_version(path: &Path, version: Option<i128>) -> io::Result<PathBuf> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".old-v");
    match version {
        Some(version) => name.push(version.to_string()),
        None => name.push("unknown"),
    }
    let mut saved = path.with_file_name(&name);
    let mut suffix = 1_u64;
    loop {
        // Reserve the name atomically so simultaneous quarantines cannot
        // replace an archive. Rename replaces only our own empty reservation.
        match fs::File::create_new(&saved) {
            Ok(reservation) => {
                drop(reservation);
                if let Err(error) = fs::rename(path, &saved) {
                    let _ = fs::remove_file(&saved);
                    return Err(error);
                }
                return Ok(saved);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            // On Windows, opening an occupied directory can report access denied.
            Err(_) if fs::symlink_metadata(&saved).is_ok() => {}
            Err(error) => return Err(error),
        }
        let mut numbered = name.clone();
        numbered.push(format!(".{suffix}"));
        saved.set_file_name(numbered);
        suffix += 1;
    }
}

/// Writes `value` as JSON to `path` through a temporary file and a rename.
pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp = dir.join(temp_name);
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    let result = (|| {
        let mut file = fs::File::create(&temp)?;
        // No fsync: losing a cache or preference write on power loss is harmless,
        // and fsync on a busy disk would stall the GUI for seconds.
        file.write_all(&bytes)?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::{
            project::parse_project,
            scan::{CatalogEntry, EntrySource},
        },
        test_support::TempDir,
    };

    fn entry(dir: &Path, size: u64) -> CatalogEntry {
        CatalogEntry {
            dir: dir.to_owned(),
            source: EntrySource::UserFolder,
            meta: parse_project(dir, br#"{"title":"T","type":"video"}"#).expect("meta"),
            added: 1,
            stamp: Stamp { mtime_ns: 5, size },
            base: None,
            missing: None,
            name: None,
        }
    }

    #[test]
    fn index_round_trip_and_corruption() {
        let dir = TempDir::new();
        let path = dir.path().join("cache/index.json");
        let entries = vec![entry(dir.path(), 10)];
        save_index(&path, &entries).expect("save");
        assert_eq!(load_index(&path).expect("load"), entries);
        fs::write(&path, b"{garbage").expect("corrupt");
        assert!(load_index(&path).expect("load corrupt cache").is_empty());
        assert!(!path.exists());
        assert_eq!(
            fs::read(path.with_file_name("index.json.old-vunknown")).expect("read corrupt archive"),
            b"{garbage"
        );
        assert!(
            load_index(&dir.path().join("missing.json"))
                .expect("load absent cache")
                .is_empty()
        );
    }

    #[test]
    fn old_and_future_index_versions_start_empty_and_are_set_aside() {
        let dir = TempDir::new();
        let path = dir.path().join("index-v1.json");
        for version in [0, 99] {
            let content = format!(r#"{{"entries":false,"version":{version}}}"#);
            fs::write(&path, &content).expect("write");
            assert!(
                load_index(&path).expect("quarantine succeeded").is_empty(),
                "schema version {version}"
            );
            assert!(!path.exists());
            let saved = dir.path().join(format!("index-v1.json.old-v{version}"));
            assert_eq!(
                fs::read_to_string(saved).expect("read quarantined"),
                content
            );
        }
    }

    #[test]
    fn old_and_future_verdict_versions_start_empty_and_are_set_aside() {
        let dir = TempDir::new();
        let path = dir.path().join("verdicts-v1.json");
        for version in [0, 99] {
            let content = format!(r#"{{"verdicts":[],"server":false,"version":{version}}}"#);
            fs::write(&path, &content).expect("write");
            assert_eq!(
                VerdictCache::load(&path).expect("quarantine succeeded"),
                VerdictCache::default(),
                "schema version {version}"
            );
            assert!(!path.exists());
            let saved = dir.path().join(format!("verdicts-v1.json.old-v{version}"));
            assert_eq!(
                fs::read_to_string(saved).expect("read quarantined"),
                content
            );
        }

        let fresh = VerdictCache::default();
        fresh.save(&path).expect("save fresh verdicts");
        assert_eq!(
            VerdictCache::load(&path).expect("load fresh verdicts"),
            fresh
        );
        assert!(path.is_file(), "fresh cache uses the current schema");
    }

    #[test]
    fn an_existing_archive_is_preserved_and_the_next_suffix_is_used() {
        let dir = TempDir::new();
        let path = dir.path().join("index-v1.json");
        let saved = dir.path().join("index-v1.json.old-v99");
        let occupied = dir.path().join("index-v1.json.old-v99.1");
        let original = br#"{"version":99,"entries":false}"#;
        fs::write(&path, original).expect("write original");
        fs::write(&saved, "earlier copy").expect("write earlier copy");
        fs::create_dir(&occupied).expect("occupy next name");

        assert!(load_index(&path).expect("quarantine succeeded").is_empty());
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(&saved).expect("read earlier copy"),
            "earlier copy"
        );
        assert_eq!(
            fs::read(dir.path().join("index-v1.json.old-v99.2")).expect("read new archive"),
            original
        );
        assert!(occupied.is_dir());
    }

    #[test]
    fn failed_move_releases_the_reserved_archive_name() {
        let dir = TempDir::new();
        let path = dir.path().join("index-v1.json");
        let error = quarantine_version(&path, None).expect_err("index is absent");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!dir.path().join("index-v1.json.old-vunknown").exists());
    }

    #[test]
    fn unsupported_verdict_headers_use_successive_unknown_archives() {
        let dir = TempDir::new();
        let path = dir.path().join("verdicts-v1.json");
        for (name, bytes) in [
            (
                "verdicts-v1.json.old-vunknown",
                &br#"{"server":"test"}"#[..],
            ),
            ("verdicts-v1.json.old-vunknown.1", br#"{"version":1.5}"#),
            ("verdicts-v1.json.old-vunknown.2", b"[]"),
        ] {
            fs::write(&path, bytes).expect("write cache");
            assert_eq!(
                VerdictCache::load(&path).expect("set aside"),
                VerdictCache::default()
            );
            assert!(!path.exists());
            assert_eq!(
                fs::read(dir.path().join(name)).expect("read archive"),
                bytes
            );
        }
    }

    #[test]
    fn verdicts_follow_stamp_and_server() {
        let dir = TempDir::new();
        let path = dir.path().join("verdicts.json");
        let mut cache = VerdictCache::default();
        cache.bind_server("engine/1");
        let e = entry(dir.path(), 10);
        cache.insert(&e, Compat::Supported);
        cache.save(&path).expect("save");

        let mut loaded = VerdictCache::load(&path).expect("load");
        assert_eq!(loaded.get(&e), Some(&Compat::Supported));
        assert_eq!(loaded.get(&entry(dir.path(), 11)), None, "stamp changed");
        loaded.bind_server("engine/1");
        assert_eq!(loaded.len(), 1);
        loaded.bind_server("engine/2");
        assert!(loaded.is_empty(), "another manager build");
    }
}
