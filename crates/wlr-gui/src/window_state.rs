//! What the window remembers on this machine: how the catalog is sorted and
//! filtered, and that the wizard is done. Not settings, so not in the person's
//! file: losing it costs a click.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalog::{
    cache,
    query::{RatingFilter, Sort, SupportFilter},
};

/// Schema of `window.json`. A file of another one is not read.
const VERSION: u32 = 1;
const FILE: &str = "window.json";

/// `window.json` in the state directory ([`crate::paths::state_dir`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowState {
    version: u32,
    /// Catalog sort order.
    pub sort: SavedSort,
    /// Content rating filter.
    pub rating: SavedRating,
    /// Hide projects known to be unsupported.
    pub hide_unsupported: bool,
    /// The first-run wizard was finished or skipped.
    pub setup_done: bool,
    /// Why the last change of the settings was not written when the window
    /// closed; the next one says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_lost: Option<String>,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            version: VERSION,
            sort: SavedSort::Title,
            rating: SavedRating::All,
            hide_unsupported: false,
            setup_done: false,
            settings_lost: None,
        }
    }
}

impl WindowState {
    /// What was remembered; the defaults when that cannot be read.
    pub fn load(path: &Path) -> Self {
        let text = match std::fs::read(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(error) => {
                eprintln!("wallarium-picker: {}: {error}", path.display());
                return Self::default();
            }
        };
        serde_json::from_slice(&text)
            .ok()
            .filter(|state: &Self| state.version == VERSION)
            .unwrap_or_default()
    }

    /// Writes it into the private state directory, which the service shares.
    ///
    /// # Errors
    ///
    /// The directory or the file cannot be written.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        if let Some(private) = path.parent()
            && let (Some(base), Some(name)) = (private.parent(), private.file_name())
        {
            wlr_host_env::user_dirs::open_private_dir(base, Path::new(name))
                .map_err(std::io::Error::other)?;
        }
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
}

/// The path of `window.json`.
pub fn file() -> Option<PathBuf> {
    crate::paths::state_dir().map(|dir| dir.join(FILE))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    #[test]
    fn it_comes_back_and_a_foreign_file_does_not_matter() {
        let dir = TempDir::new();
        let path = dir.path().join("state/wallarium").join(FILE);
        assert_eq!(WindowState::load(&path), WindowState::default());
        let state = WindowState {
            sort: SavedSort::Recent,
            setup_done: true,
            ..WindowState::default()
        };
        state.save(&path).unwrap();
        assert_eq!(WindowState::load(&path), state);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let directory = std::fs::metadata(path.parent().unwrap()).unwrap();
            assert_eq!(
                directory.permissions().mode() & 0o777,
                0o700,
                "the service asks for it"
            );
        }
        for foreign in ["{", "[]", "{\"version\":2}"] {
            std::fs::write(&path, foreign).unwrap();
            assert_eq!(
                WindowState::load(&path),
                WindowState::default(),
                "{foreign}"
            );
        }
    }
}
