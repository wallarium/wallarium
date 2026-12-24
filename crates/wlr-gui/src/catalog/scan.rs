//! Scanning catalog sources into entries, reusing the on-disk index cache.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use wlr_control::protocol::Dependency;
use wlr_host_env::{
    steam::{Source, SourceKind},
    wallpapers::Places,
};

use super::project::{ProjectMeta, ProjectType, read_project};

/// Most project directories read from one source.
pub const MAX_PROJECTS_PER_SOURCE: usize = 20_000;

/// One wallpaper project in the catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogEntry {
    /// Absolute project directory; the identity of the entry.
    pub dir: PathBuf,
    /// Source the entry was found in.
    pub source: EntrySource,
    /// Parsed metadata.
    pub meta: ProjectMeta,
    /// When the project directory appeared or changed (seconds since the epoch).
    pub added: u64,
    /// Fingerprint of `project.json` (mtime and size), for the cache.
    pub stamp: Stamp,
    /// The base project of a preset, if it is on this machine. Looked up on
    /// every read of the library ([`find_bases`]) and never cached.
    #[serde(skip)]
    pub base: Option<Base>,
    /// For a preset without [`Self::base`]: which project of the chain under it
    /// is not here.
    #[serde(skip)]
    pub missing: Option<String>,
    /// What the settings file calls it. As [`Self::base`], looked up on every
    /// read of the library.
    #[serde(skip)]
    pub name: Option<String>,
}

/// What a preset is laid over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base {
    /// The project it is made for, as the engine takes it.
    pub dependency: Dependency,
    /// The projects under that one, if it is a preset too; the wallpaper last.
    pub deeper: Vec<Dependency>,
    /// Type of the wallpaper.
    pub kind: ProjectType,
}

impl CatalogEntry {
    /// Workshop id: the declared one, or the directory name of a Workshop item.
    pub fn workshop_id(&self) -> Option<&str> {
        self.meta.workshop_id.as_deref().or_else(|| {
            (self.source == EntrySource::Workshop)
                .then(|| self.dir.file_name().and_then(|name| name.to_str()))
                .flatten()
        })
    }

    /// Directory of the base project, for a preset whose base is on this machine.
    pub fn preset_base(&self) -> Option<&Path> {
        self.base
            .as_ref()
            .filter(|_| self.meta.kind == ProjectType::Preset)
            .map(|base| base.dependency.root.as_path())
    }

    /// Directory of the wallpaper itself: under all the presets, for a preset.
    /// Sound belongs to it.
    pub fn wallpaper_dir(&self) -> &Path {
        self.base
            .as_ref()
            .map(|base| base.deeper.last().unwrap_or(&base.dependency))
            .map_or(&self.dir, |wallpaper| &wallpaper.root)
    }

    /// Whether the preview is an animated format the GUI can play.
    pub fn animated_preview(&self) -> bool {
        self.meta.preview.as_deref().is_some_and(|preview| {
            preview
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
        })
    }
}

/// Serializable copy of [`SourceKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntrySource {
    /// Steam Workshop.
    Workshop,
    /// Wallpaper Engine `myprojects`.
    MyProjects,
    /// User folder.
    UserFolder,
}

impl From<SourceKind> for EntrySource {
    fn from(kind: SourceKind) -> Self {
        match kind {
            SourceKind::Workshop => Self::Workshop,
            SourceKind::MyProjects => Self::MyProjects,
            SourceKind::UserFolder => Self::UserFolder,
        }
    }
}

/// Modification time and size of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Stamp {
    /// Nanoseconds since the epoch (0 when unknown).
    pub mtime_ns: u128,
    /// Size in bytes.
    pub size: u64,
}

impl Stamp {
    /// The stamp of `path`, or `None` when it cannot be read.
    pub fn of(path: &Path) -> Option<Self> {
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            mtime_ns: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_nanos()),
            size: metadata.len(),
        })
    }
}

/// Result of a scan.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Entries, in no particular order.
    pub entries: Vec<CatalogEntry>,
    /// Entries parsed from disk (not taken from the cache).
    pub parsed: usize,
    /// Directories skipped because their `project.json` was missing or invalid.
    pub skipped: usize,
}

/// Scans `sources`; entries whose `project.json` stamp matches `cached` are reused.
///
/// A source directory that itself has a `project.json` is one project; otherwise
/// each subdirectory with a `project.json` is a project. The same canonical
/// directory found through two sources is listed once (first source wins).
pub fn scan(sources: &[Source], cached: &[CatalogEntry]) -> ScanResult {
    let by_dir: HashMap<&Path, &CatalogEntry> = cached
        .iter()
        .map(|entry| (entry.dir.as_path(), entry))
        .collect();
    let mut result = ScanResult::default();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for source in sources {
        for dir in project_dirs(&source.path) {
            let identity = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            if seen.contains(&identity) {
                continue;
            }
            let Some(stamp) = Stamp::of(&dir.join("project.json")) else {
                result.skipped += 1;
                continue;
            };
            seen.insert(identity);
            let source_kind = EntrySource::from(source.kind);
            if let Some(entry) = by_dir.get(dir.as_path())
                && entry.stamp == stamp
                && entry.source == source_kind
            {
                result.entries.push((*entry).clone());
                continue;
            }
            match read_project(&dir) {
                Ok(meta) => {
                    result.parsed += 1;
                    result.entries.push(CatalogEntry {
                        added: added_time(&dir),
                        dir,
                        source: source_kind,
                        meta,
                        stamp,
                        base: None,
                        missing: None,
                        name: None,
                    });
                }
                Err(_) => result.skipped += 1,
            }
        }
    }
    result
}

/// Project directories of one source.
fn project_dirs(path: &Path) -> Vec<PathBuf> {
    if path.join("project.json").is_file() {
        return vec![path.to_owned()];
    }
    let Ok(read) = fs::read_dir(path) else {
        return Vec::new();
    };
    read.flatten()
        .filter(|item| {
            !item.file_name().to_string_lossy().starts_with('.')
                && item
                    .file_type()
                    .is_ok_and(|kind| kind.is_dir() || kind.is_symlink())
        })
        .map(|item| item.path())
        .filter(|dir| dir.join("project.json").is_file())
        .take(MAX_PROJECTS_PER_SOURCE)
        .collect()
}

fn added_time(dir: &Path) -> u64 {
    fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs())
}

/// Finds the base project of every preset of `entries` in the known `places`.
///
/// The catalogue itself is not enough: the base may lie in a source the user
/// switched off, and the engine plays the preset all the same.
pub fn find_bases(entries: &mut [CatalogEntry], places: &Places<'_>) {
    let known: HashMap<PathBuf, (ProjectType, Option<String>)> = entries
        .iter()
        .map(|entry| {
            let meta = (entry.meta.kind, entry.meta.dependency.clone());
            (entry.dir.clone(), meta)
        })
        .collect();
    for entry in entries {
        let dependency = entry.meta.dependency.as_deref();
        let found = dependency.map(|id| find_base(id, places, &known));
        (entry.base, entry.missing) = match found {
            None => (None, None),
            Some(Ok(base)) => (Some(base), None),
            Some(Err(missing)) => (None, Some(missing)),
        };
    }
}

/// Names every one of `entries` as the settings file does.
pub fn name_all(entries: &mut [CatalogEntry], places: &Places<'_>) {
    for entry in entries {
        entry.name = places.name_of(&entry.dir);
    }
}

/// Follows presets of presets down to the wallpaper, as the engine does; an
/// error is the one that is not found.
fn find_base(
    id: &str,
    places: &Places<'_>,
    known: &HashMap<PathBuf, (ProjectType, Option<String>)>,
) -> Result<Base, String> {
    let mut chain: Vec<Dependency> = Vec::new();
    let mut id = id.to_owned();
    loop {
        let Some(root) = places.base(&id) else {
            return Err(id);
        };
        if chain.iter().any(|dependency| dependency.root == root) {
            return Err(id);
        }
        let (kind, next) = match known.get(&root) {
            Some(meta) => meta.clone(),
            None => match read_project(&root) {
                Ok(meta) => (meta.kind, meta.dependency),
                Err(_) => return Err(id),
            },
        };
        let dependency = Dependency {
            id: id.clone(),
            root,
        };
        if kind != ProjectType::Preset {
            chain.push(dependency);
            let deeper = chain.split_off(1);
            return Ok(Base {
                dependency: chain.remove(0),
                deeper,
                kind,
            });
        }
        chain.push(dependency);
        id = next.ok_or(id)?;
    }
}

/// Returns the project type of the engine that plays this wallpaper.
///
/// A preset uses the type of its base project, falling back to
/// [`ProjectType::Preset`] when the base is not on this machine.
pub fn engine_kind(entry: &CatalogEntry) -> ProjectType {
    match &entry.base {
        Some(base) if entry.meta.kind == ProjectType::Preset => base.kind,
        _ => entry.meta.kind,
    }
}

/// Dependency roots the engine needs to read `entry`: for a preset, every
/// project under it (`[[id, root]]`), so `inspect` and `apply` pass the manager's
/// explicit allowlist instead of failing with `preflight-failed`; empty for
/// other projects and for a preset whose base is not installed.
pub fn dependencies_of(entry: &CatalogEntry) -> Vec<Dependency> {
    entry
        .base
        .iter()
        .flat_map(|base| std::iter::once(&base.dependency).chain(&base.deeper))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use wlr_host_env::steam::SteamLibraries;

    use super::*;
    use crate::test_support::TempDir;

    /// The entries of one Workshop directory with their bases.
    fn workshop_entries(workshop: PathBuf) -> Vec<CatalogEntry> {
        let steam = SteamLibraries {
            sources: vec![Source {
                kind: SourceKind::Workshop,
                path: workshop,
            }],
            ..SteamLibraries::default()
        };
        let mut entries = scan(&steam.sources, &[]).entries;
        find_bases(&mut entries, &places(&steam));
        entries
    }

    fn places(steam: &SteamLibraries) -> Places<'_> {
        Places {
            steam,
            folders: &[],
            home: None,
        }
    }

    fn project(root: &Path, name: &str, json: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("project.json"), json).expect("write");
        dir
    }

    /// The engine lays presets over presets, so the window must hand it all of
    /// them; a circle has no wallpaper.
    #[test]
    fn a_preset_of_a_preset_reaches_the_wallpaper() {
        let dir = TempDir::new();
        let workshop = dir.path().join("431960");
        let preset = |of: u32| format!(r#"{{"preset":{{}},"dependency":"{of}"}}"#);
        project(&workshop, "1", r#"{"type":"video","file":"a.mp4"}"#);
        project(&workshop, "2", &preset(1));
        project(&workshop, "3", &preset(2));
        project(&workshop, "4", &preset(5));
        project(&workshop, "5", &preset(4));
        project(&workshop, "6", r#"{"preset":{},"dependency":"aurora"}"#);
        project(&workshop, "7", &preset(8));
        project(&workshop, "8", &preset(9));
        let entries = workshop_entries(workshop);
        let entry = |name: &str| {
            let named = |entry: &&CatalogEntry| entry.dir.ends_with(name);
            entries.iter().find(named).expect("an entry")
        };
        let ids = |name: &str| -> Vec<String> {
            let all = dependencies_of(entry(name));
            all.into_iter().map(|one| one.id).collect()
        };
        assert_eq!(ids("3"), ["2", "1"]);
        assert_eq!(engine_kind(entry("3")), ProjectType::Video);
        assert!(entry("3").wallpaper_dir().ends_with("1"));
        assert!(entry("1").wallpaper_dir().ends_with("1"));
        for lost in ["4", "5", "6", "7"] {
            assert_eq!(engine_kind(entry(lost)), ProjectType::Preset, "{lost}");
        }
        // The one that is not here, not the preset between.
        assert_eq!(entry("7").missing.as_deref(), Some("9"));
        assert_eq!(entry("3").missing, None);
    }

    #[test]
    fn scans_subdirectories_and_single_projects() {
        let root = TempDir::new();
        let workshop = root.path().join("431960");
        project(&workshop, "111", r#"{"title":"A","type":"video"}"#);
        project(&workshop, "222", r#"{"title":"B","type":"scene"}"#);
        project(&workshop, ".hidden", r#"{"title":"H"}"#);
        project(&workshop, "bad", "nope");
        fs::create_dir_all(workshop.join("empty")).expect("mkdir");
        let single = project(root.path(), "single", r#"{"title":"S","type":"web"}"#);

        let sources = [
            Source {
                kind: SourceKind::Workshop,
                path: workshop.clone(),
            },
            Source {
                kind: SourceKind::UserFolder,
                path: single.clone(),
            },
            // The same directory through a second source is listed once.
            Source {
                kind: SourceKind::UserFolder,
                path: workshop.join("111"),
            },
        ];
        let result = scan(&sources, &[]);
        let mut titles: Vec<&str> = result
            .entries
            .iter()
            .map(|e| e.meta.title.as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, ["A", "B", "S"]);
        assert_eq!(result.parsed, 3);
        assert_eq!(result.skipped, 1, "the invalid project.json");
        let a = result
            .entries
            .iter()
            .find(|e| e.meta.title == "A")
            .expect("A");
        assert_eq!(a.workshop_id(), Some("111"));
    }

    #[test]
    fn reuses_cache_until_project_json_changes() {
        let root = TempDir::new();
        let dir = project(root.path(), "p", r#"{"title":"Old"}"#);
        let sources = [Source {
            kind: SourceKind::UserFolder,
            path: dir.clone(),
        }];
        let first = scan(&sources, &[]);
        let mut cached = first.entries.clone();
        cached[0].meta.title = "From cache".into();
        let second = scan(&sources, &cached);
        assert_eq!(second.parsed, 0);
        assert_eq!(second.entries[0].meta.title, "From cache");

        fs::write(dir.join("project.json"), r#"{"title":"New title"}"#).expect("rewrite");
        let third = scan(&sources, &cached);
        assert_eq!(third.parsed, 1);
        assert_eq!(third.entries[0].meta.title, "New title");
    }

    #[test]
    fn finds_preset_dependency_by_workshop_id() {
        let root = TempDir::new();
        let workshop = root.path().join("431960");
        let base = project(&workshop, "555", r#"{"title":"Base","type":"scene"}"#);
        project(&workshop, "556", r#"{"title":"Preset","dependency":"555"}"#);
        project(
            &workshop,
            "558",
            r#"{"title":"Outside","dependency":"../555"}"#,
        );
        let entries = workshop_entries(workshop);
        let base_of = |title: &str| {
            let entry = entries.iter().find(|entry| entry.meta.title == title);
            entry.expect("entry").base.clone()
        };
        assert_eq!(
            base_of("Preset").map(|found| found.dependency.root),
            Some(base)
        );
        for title in ["Base", "Outside"] {
            assert_eq!(base_of(title), None, "{title}");
        }
    }

    #[test]
    fn the_base_is_found_in_a_source_that_is_switched_off() {
        let root = TempDir::new();
        let (shown, off) = (root.path().join("shown"), root.path().join("off"));
        let base = project(&off, "555", r#"{"title":"Base","type":"web"}"#);
        project(&shown, "556", r#"{"title":"Preset","dependency":"555"}"#);
        let source = |path: &Path| Source {
            kind: SourceKind::Workshop,
            path: path.to_owned(),
        };
        let steam = SteamLibraries {
            sources: vec![source(&shown), source(&off)],
            ..SteamLibraries::default()
        };
        // The catalogue reads only the first one.
        let mut entries = scan(&steam.sources[..1], &[]).entries;
        find_bases(&mut entries, &places(&steam));
        assert_eq!(entries.len(), 1);
        assert_eq!(engine_kind(&entries[0]), ProjectType::Web);
        assert_eq!(dependencies_of(&entries[0])[0].root, base);
    }

    #[test]
    fn preset_engine_kind_is_its_installed_base() {
        let root = TempDir::new();
        let workshop = root.path().join("431960");
        project(&workshop, "555", r#"{"title":"Web Base","type":"web"}"#);
        project(
            &workshop,
            "556",
            r#"{"title":"Web Preset","dependency":"555"}"#,
        );
        project(&workshop, "557", r#"{"title":"Scene Base","type":"scene"}"#);
        project(
            &workshop,
            "558",
            r#"{"title":"Scene Preset","dependency":"557"}"#,
        );
        project(&workshop, "559", r#"{"title":"Orphan","dependency":"999"}"#);
        let entries = workshop_entries(workshop);
        let engine_kind_by_title = |title: &str| {
            let entry = entries
                .iter()
                .find(|entry| entry.meta.title == title)
                .expect("preset is in the catalog");
            assert_eq!(entry.meta.kind, ProjectType::Preset, "{title}");
            engine_kind(entry)
        };

        let web = engine_kind_by_title("Web Preset");
        assert_eq!(web, ProjectType::Web);

        let scene = engine_kind_by_title("Scene Preset");
        assert_eq!(scene, ProjectType::Scene);

        let orphan = engine_kind_by_title("Orphan");
        assert_eq!(orphan, ProjectType::Preset);
    }

    #[test]
    fn standalone_web_project_uses_the_web_engine() {
        let root = TempDir::new();
        let dir = project(root.path(), "web", r#"{"title":"Web","type":"web"}"#);
        let entries = scan(
            &[Source {
                kind: SourceKind::UserFolder,
                path: dir,
            }],
            &[],
        )
        .entries;
        let entry = entries.first().expect("Web project is in the catalog");
        assert_eq!(engine_kind(entry), ProjectType::Web);
    }

    #[test]
    fn a_preset_names_its_base_root_for_the_engine() {
        // Live report: `inspect` of a preset without `dependencies` is
        // `preflight-failed`.
        let root = TempDir::new();
        let workshop = root.path().join("431960");
        let base_dir = project(&workshop, "555", r#"{"title":"Base","type":"scene"}"#);
        project(&workshop, "556", r#"{"title":"Preset","dependency":"555"}"#);
        project(&workshop, "557", r#"{"title":"Orphan","dependency":"999"}"#);
        let entries = workshop_entries(workshop);
        let by_title = |title: &str| {
            entries
                .iter()
                .find(|e| e.meta.title == title)
                .expect("entry")
        };
        let deps = dependencies_of(by_title("Preset"));
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].id, "555");
        assert_eq!(deps[0].root, base_dir);
        assert!(dependencies_of(by_title("Base")).is_empty());
        assert!(dependencies_of(by_title("Orphan")).is_empty());
    }
}
