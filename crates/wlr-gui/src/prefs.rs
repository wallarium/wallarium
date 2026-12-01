//! The picker's own preferences: library folders, catalog view settings and
//! the interface language (which the tray reads too).
//!
//! These belong to the GUI (the catalog is its responsibility), not to the
//! engine: they never reach the manager and the manager never reads them.
//! Stored as `gui.json` next to the manager's configuration directory.

use std::{
    io::Read as _,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    a11y::{FontScale, ThemeChoice},
    catalog::{
        cache,
        query::{RatingFilter, Sort, SupportFilter},
    },
    i18n::LanguageChoice,
};

/// Most user library folders kept.
pub const MAX_FOLDERS: usize = 64;
/// Largest `gui.json` read; a bigger file is not preferences.
pub const MAX_PREFS_BYTES: u64 = 1 << 20;

/// Why `gui.json` could not be loaded or moved aside.
#[derive(Debug, thiserror::Error)]
pub enum PrefsError {
    /// Not a regular file (a directory, a FIFO, a device).
    #[error("not a regular file")]
    NotAFile,
    /// Could not be opened or read.
    #[error("{0}")]
    Io(#[from] std::io::Error),
    /// Larger than [`MAX_PREFS_BYTES`].
    #[error("larger than {MAX_PREFS_BYTES} bytes")]
    TooLarge,
    /// Invalid fields in the current schema.
    #[error("not preferences: {0}")]
    Invalid(#[source] serde_json::Error),
    /// The file is not a JSON object with a valid schema header.
    #[error("invalid preferences header: {0}")]
    InvalidHeader(#[source] serde_json::Error),
    /// No `version` field: every version of the picker wrote one.
    #[error("no schema version")]
    NoVersion,
    /// The version differs from the current schema.
    #[error("schema version {0} (expected {PREFS_VERSION})")]
    VersionMismatch(i128),
    /// The picker could not move an unsupported file aside.
    #[error("could not set aside preferences ({reason}): {source}")]
    Quarantine {
        /// Why the preferences were rejected.
        reason: Box<PrefsError>,
        /// Error from moving the file.
        source: std::io::Error,
    },
}
/// Current schema of `gui.json`.
const PREFS_VERSION: u32 = 3;

/// Saved GUI preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    version: u32,
    /// Extra folders scanned for projects.
    pub library_folders: Vec<PathBuf>,
    /// Catalog sort order.
    pub sort: SavedSort,
    /// Content rating filter.
    pub rating: SavedRating,
    /// Hide projects known to be unsupported.
    pub hide_unsupported: bool,
    /// Inspect the whole library in the background to show support badges.
    pub prefetch_verdicts: bool,
    /// Interface language of the picker and the tray.
    pub language: LanguageChoice,
    /// The first-run wizard was finished or skipped.
    pub setup_done: bool,
    /// Steam sources (Workshop, `myprojects`) the user switched off.
    pub disabled_sources: Vec<PathBuf>,
    /// Wallpaper Engine assets chosen by hand; `None` uses the ones found in Steam.
    pub assets_dir: Option<PathBuf>,
    /// Colour theme of the picker.
    pub theme: ThemeChoice,
    /// Font scale of the picker, 90–130 %.
    pub font_scale: FontScale,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            version: PREFS_VERSION,
            library_folders: Vec::new(),
            sort: SavedSort::Title,
            rating: SavedRating::All,
            hide_unsupported: false,
            prefetch_verdicts: true,
            language: LanguageChoice::System,
            setup_done: false,
            disabled_sources: Vec::new(),
            assets_dir: None,
            theme: ThemeChoice::System,
            font_scale: FontScale::NORMAL,
        }
    }
}

/// Serializable [`Sort`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SavedSort {
    /// By title.
    #[default]
    Title,
    /// Newest first.
    Recent,
    /// By type.
    Kind,
}

impl From<SavedSort> for Sort {
    fn from(sort: SavedSort) -> Self {
        match sort {
            SavedSort::Title => Self::Title,
            SavedSort::Recent => Self::Recent,
            SavedSort::Kind => Self::Kind,
        }
    }
}

impl From<Sort> for SavedSort {
    fn from(sort: Sort) -> Self {
        match sort {
            Sort::Title => Self::Title,
            Sort::Recent => Self::Recent,
            Sort::Kind => Self::Kind,
        }
    }
}

/// Serializable [`RatingFilter`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SavedRating {
    /// Everything.
    #[default]
    All,
    /// Hide mature.
    HideMature,
    /// Everyone only.
    EveryoneOnly,
}

impl From<SavedRating> for RatingFilter {
    fn from(rating: SavedRating) -> Self {
        match rating {
            SavedRating::All => Self::All,
            SavedRating::HideMature => Self::HideMature,
            SavedRating::EveryoneOnly => Self::EveryoneOnly,
        }
    }
}

impl From<RatingFilter> for SavedRating {
    fn from(rating: RatingFilter) -> Self {
        match rating {
            RatingFilter::All => Self::All,
            RatingFilter::HideMature => Self::HideMature,
            RatingFilter::EveryoneOnly => Self::EveryoneOnly,
        }
    }
}

/// `gui.json` in the configuration directory ([`crate::paths::config_dir`]).
pub fn file() -> Option<PathBuf> {
    crate::paths::config_dir().map(|dir| dir.join("gui.json"))
}

impl Prefs {
    /// Loads preferences for the read-only tray, falling back to defaults.
    pub fn load(path: &Path) -> Self {
        match Self::read_file(path) {
            Ok(prefs) => prefs.unwrap_or_default(),
            Err(error) => {
                eprintln!(
                    "wallarium-tray: {}: {error}; using defaults",
                    path.display()
                );
                Self::default()
            }
        }
    }

    /// Reads preferences for the picker and moves aside a file with an unreadable or foreign schema.
    ///
    /// Returns `Ok(None)` for an absent or successfully quarantined file.
    /// Only a regular file is opened, and at most [`MAX_PREFS_BYTES`] + 1 bytes
    /// of it are read.
    ///
    /// # Errors
    ///
    /// See [`PrefsError`].
    pub fn read(path: &Path) -> Result<Option<Self>, PrefsError> {
        let (version, reason) = match Self::read_file(path) {
            Err(error @ PrefsError::VersionMismatch(version)) => (Some(version), error),
            Err(error @ PrefsError::Invalid(_)) => (Some(i128::from(PREFS_VERSION)), error),
            Err(error @ (PrefsError::InvalidHeader(_) | PrefsError::NoVersion)) => (None, error),
            result => return result,
        };
        let saved = match cache::quarantine_version(path, version) {
            Ok(saved) => saved,
            Err(source) => {
                return Err(PrefsError::Quarantine {
                    reason: Box::new(reason),
                    source,
                });
            }
        };
        eprintln!(
            "wallarium-picker: {}: {reason}; moved to {}; using defaults",
            path.display(),
            saved.display(),
        );
        Ok(None)
    }

    fn read_file(path: &Path) -> Result<Option<Self>, PrefsError> {
        // Asked before opening: opening a FIFO would block until a writer comes.
        match std::fs::metadata(path) {
            Ok(meta) if !meta.is_file() => return Err(PrefsError::NotAFile),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(PrefsError::NotAFile);
        }
        let mut bytes = Vec::new();
        file.take(MAX_PREFS_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_PREFS_BYTES {
            return Err(PrefsError::TooLarge);
        }
        Self::parse(&bytes).map(Some)
    }

    /// Parses a `gui.json` document in the current schema.
    ///
    /// # Errors
    ///
    /// Missing or unsupported schema version, or invalid preferences.
    pub fn parse(bytes: &[u8]) -> Result<Self, PrefsError> {
        let version = cache::schema_version(bytes)
            .map_err(PrefsError::InvalidHeader)?
            .ok_or(PrefsError::NoVersion)?;
        if version != i128::from(PREFS_VERSION) {
            return Err(PrefsError::VersionMismatch(version));
        }
        let mut prefs: Self = serde_json::from_slice(bytes).map_err(PrefsError::Invalid)?;
        prefs.library_folders.retain(|folder| folder.is_absolute());
        prefs.library_folders.truncate(MAX_FOLDERS);
        prefs.disabled_sources.retain(|folder| folder.is_absolute());
        prefs.disabled_sources.truncate(MAX_FOLDERS);
        prefs.assets_dir = prefs.assets_dir.filter(|dir| dir.is_absolute());
        Ok(prefs)
    }

    /// Whether the Steam source at `path` is switched on.
    pub fn source_enabled(&self, path: &Path) -> bool {
        !self.disabled_sources.iter().any(|p| p == path)
    }

    /// Switches a Steam source on or off; `true` when this changed anything.
    pub fn set_source_enabled(&mut self, path: &Path, enabled: bool) -> bool {
        let listed = !self.source_enabled(path);
        match (enabled, listed) {
            (true, true) => {
                self.disabled_sources.retain(|p| p != path);
                true
            }
            (false, false) if path.is_absolute() && self.disabled_sources.len() < MAX_FOLDERS => {
                self.disabled_sources.push(path.to_path_buf());
                true
            }
            _ => false,
        }
    }

    /// Saves to `path` atomically.
    ///
    /// # Errors
    ///
    /// I/O errors.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        cache::write_json(path, self)
    }

    /// The support filter.
    pub fn support(&self) -> SupportFilter {
        if self.hide_unsupported {
            SupportFilter::HideUnsupported
        } else {
            SupportFilter::All
        }
    }

    /// Adds an absolute folder; `false` if it is relative, already listed or the list is full.
    pub fn add_folder(&mut self, folder: PathBuf) -> bool {
        if !folder.is_absolute()
            || self.library_folders.contains(&folder)
            || self.library_folders.len() >= MAX_FOLDERS
        {
            return false;
        }
        self.library_folders.push(folder);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn round_trip_and_validation() {
        let dir = TempDir::new();
        let path = dir.path().join("gui.json");
        let mut prefs = Prefs::default();
        assert!(prefs.add_folder("/data/walls".into()));
        assert!(!prefs.add_folder("/data/walls".into()));
        assert!(!prefs.add_folder("relative".into()));
        prefs.sort = SavedSort::Recent;
        prefs.language = LanguageChoice::Russian;
        prefs.save(&path).expect("save");
        assert_eq!(Prefs::load(&path), prefs);

        std::fs::write(
            &path,
            br#"{"version":3,"library_folders":["rel","/abs"],"unknown":1}"#,
        )
        .expect("write");
        let loaded = Prefs::load(&path);
        assert_eq!(loaded.library_folders, [PathBuf::from("/abs")]);
        assert!(loaded.prefetch_verdicts, "missing keys use defaults");
        assert_eq!(loaded.language, LanguageChoice::System);

        assert_eq!(Prefs::load(&dir.path().join("none.json")), Prefs::default());
    }

    #[test]
    fn current_theme_and_font_scale_round_trip() {
        let prefs =
            Prefs::parse(br#"{"version":3,"setup_done":true,"theme":"light","font_scale":120}"#)
                .expect("current preferences");
        assert_eq!(prefs.theme, ThemeChoice::Light);
        assert_eq!(prefs.font_scale.percent(), 120);

        let wild = Prefs::parse(br#"{"version":3,"font_scale":"huge","sort":"recent"}"#)
            .expect("a bad scale does not reject the file");
        assert_eq!(wild.font_scale, FontScale::NORMAL);
        assert_eq!(wild.sort, SavedSort::Recent);
        let dir = TempDir::new();
        let path = dir.path().join("gui.json");
        prefs.save(&path).expect("save");
        assert_eq!(Prefs::read(&path).expect("read"), Some(prefs));
    }

    #[test]
    fn old_and_future_prefs_start_clean_and_picker_sets_them_aside() {
        for version in [-1, 1, 2, 99, i128::from(u64::MAX)] {
            let dir = TempDir::new();
            let path = dir.path().join("gui.json");
            // These fields would fail to deserialize in the current schema.
            let text =
                format!(r#"{{"library_folders":false,"setup_done":[],"version":{version}}}"#);
            std::fs::write(&path, &text).expect("write");
            assert!(matches!(
                Prefs::parse(text.as_bytes()),
                Err(PrefsError::VersionMismatch(found)) if found == version
            ));

            assert_eq!(
                Prefs::load(&path),
                Prefs::default(),
                "tray defaults for {version}"
            );
            assert_eq!(std::fs::read_to_string(&path).expect("read original"), text);

            let prefs = Prefs::read(&path).expect("quarantine succeeded");
            assert_eq!(
                prefs, None,
                "picker sees no preferences after rejecting {version}"
            );
            assert!(!path.exists());
            let saved = dir.path().join(format!("gui.json.old-v{version}"));
            assert_eq!(
                std::fs::read_to_string(&saved).expect("read quarantined"),
                text
            );

            let prefs = prefs.unwrap_or_default();
            assert!(!prefs.setup_done, "the picker starts with the wizard");
            prefs.save(&path).expect("save fresh preferences");
            assert_eq!(
                Prefs::read(&path).expect("read fresh preferences"),
                Some(Prefs::default())
            );
        }
    }

    #[test]
    fn only_the_picker_sets_aside_files_with_unknown_versions() {
        for bytes in [
            &br#"{"sort":"recent"}"#[..],
            br#"{"version":"3"}"#,
            br#"{"version":3.0}"#,
            br#"{"version":null}"#,
            b"[1,2]",
            br#"{"version":3,"sort":}"#,
            b"{\"version\":3,\"extra\":\"\xff\"}",
        ] {
            let dir = TempDir::new();
            let path = dir.path().join("gui.json");
            let saved = dir.path().join("gui.json.old-vunknown");
            std::fs::write(&path, bytes).expect("write original");

            assert_eq!(Prefs::load(&path), Prefs::default());
            assert_eq!(std::fs::read(&path).expect("read original"), bytes);
            assert!(!saved.exists(), "the tray does not archive preferences");
            assert_eq!(Prefs::read(&path).expect("set aside"), None);
            assert!(!path.exists());
            assert_eq!(std::fs::read(&saved).expect("read archive"), bytes);
        }
    }

    #[test]
    fn preferences_use_the_first_free_archive_suffix() {
        let dir = TempDir::new();
        let path = dir.path().join("gui.json");
        let first = dir.path().join("gui.json.old-v99");
        let second = dir.path().join("gui.json.old-v99.1");
        let third = dir.path().join("gui.json.old-v99.2");
        let bytes = br#"{"version":99}"#;
        std::fs::write(&path, bytes).expect("write original");
        std::fs::write(&first, b"first").expect("first archive");
        std::fs::write(&second, b"second").expect("second archive");

        assert_eq!(Prefs::read(&path).expect("set aside"), None);
        assert!(!path.exists());
        assert_eq!(std::fs::read(first).expect("read first archive"), b"first");
        assert_eq!(
            std::fs::read(second).expect("read second archive"),
            b"second"
        );
        assert_eq!(std::fs::read(third).expect("read third archive"), bytes);
    }

    #[test]
    fn invalid_fields_in_current_preferences_are_archived_and_use_defaults() {
        for bytes in [
            &br#"{"version":3,"theme":"sepia","setup_done":true}"#[..],
            br#"{"version":3,"language":"de","setup_done":true}"#,
            br#"{"version":3,"library_folders":false}"#,
        ] {
            let dir = TempDir::new();
            let path = dir.path().join("gui.json");
            let archive = dir.path().join("gui.json.old-v3");
            std::fs::write(&path, bytes).expect("write original");

            assert_eq!(Prefs::load(&path), Prefs::default());
            assert!(!archive.exists(), "the tray reads without archiving");
            let prefs = Prefs::read(&path).expect("archive invalid preferences");
            assert!(prefs.is_none());
            assert_eq!(prefs.unwrap_or_default(), Prefs::default());
            assert!(!path.exists());
            assert_eq!(std::fs::read(archive).expect("read archive"), bytes);
        }
    }

    #[test]
    fn only_a_regular_file_of_bounded_size_is_read() {
        let dir = TempDir::new();
        // A directory in place of the file.
        let folder = dir.path().join("gui.json");
        std::fs::create_dir(&folder).expect("mkdir");
        assert!(matches!(Prefs::read(&folder), Err(PrefsError::NotAFile)));
        assert!(folder.is_dir());

        // One byte over the limit is refused without reading further.
        let big = dir.path().join("big.json");
        let mut text = br#"{"version":3,"pad":""#.to_vec();
        let limit = usize::try_from(MAX_PREFS_BYTES).expect("small limit");
        text.resize(limit - 2, b'x');
        text.extend_from_slice(br#""}"#);
        std::fs::write(&big, &text).expect("write");
        assert!(Prefs::read(&big).expect("at the limit").is_some());
        text.insert(limit - 3, b'x');
        std::fs::write(&big, &text).expect("write");
        assert!(matches!(Prefs::read(&big), Err(PrefsError::TooLarge)));
        assert_eq!(std::fs::read(&big).expect("read original"), text);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_not_read() {
        let dir = TempDir::new();
        let fifo = dir.path().join("gui.json");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("run mkfifo");
        assert!(made.success());
        // Opening a FIFO for reading blocks until a writer appears; the read
        // runs aside so a regression fails here instead of hanging the run.
        let (tx, rx) = std::sync::mpsc::channel();
        let reader_path = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(matches!(
                Prefs::read(&reader_path),
                Err(PrefsError::NotAFile)
            ));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(refused) => assert!(refused, "a FIFO is not preferences"),
            Err(_) => {
                // Unblock the reader before failing.
                let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
                panic!("reading gui.json blocked on a FIFO");
            }
        }
    }

    #[test]
    fn steam_sources_switch_off_and_on() {
        let mut prefs = Prefs::default();
        let workshop = Path::new("/s/431960");
        assert!(prefs.source_enabled(workshop));
        assert!(prefs.set_source_enabled(workshop, false));
        assert!(!prefs.set_source_enabled(workshop, false), "already off");
        assert!(!prefs.source_enabled(workshop));
        assert!(!prefs.set_source_enabled(Path::new("rel"), false));
        assert!(prefs.set_source_enabled(workshop, true));
        assert!(prefs.source_enabled(workshop));
        assert!(prefs.disabled_sources.is_empty());
    }
}
