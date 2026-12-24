//! The user's whole wallpaper library: the Steam sources they left on and
//! their own folders, read through the catalog index. The window and the
//! picker's commands without a window read the same one.

use std::path::{Path, PathBuf};

use wlr_host_env::{
    steam::{self, Source, SourceKind, SteamLibraries},
    wallpapers::Places,
};

use super::{
    cache,
    scan::{self, CatalogEntry},
};
use crate::prefs::Prefs;

/// File of the catalog index under the cache directory.
const INDEX_FILE: &str = "index-v1.json";

/// What one read of the library found.
#[derive(Debug, Default)]
pub struct Library {
    /// Steam libraries, their sources (also those switched off) and assets.
    pub steam: SteamLibraries,
    /// The wallpapers, by directory.
    pub entries: Vec<CatalogEntry>,
}

/// Sources the catalog scans: the Steam ones the user did not switch off and
/// the own folders.
pub fn sources(steam: &SteamLibraries, prefs: &Prefs) -> Vec<Source> {
    let folders = prefs.library_folders.iter().map(|path| Source {
        kind: SourceKind::UserFolder,
        path: path.clone(),
    });
    steam
        .sources
        .iter()
        .filter(|source| prefs.source_enabled(&source.path))
        .cloned()
        .chain(folders)
        .collect()
}

/// Wallpaper Engine assets: the directory the user named, else the one found
/// in a Steam library.
pub fn assets(steam: &SteamLibraries, prefs: &Prefs) -> Option<PathBuf> {
    prefs
        .assets_dir
        .clone()
        .filter(|dir| dir.is_dir())
        .or_else(|| steam.assets.clone())
}

/// Reads the library under `home`, reusing and refreshing the index in
/// `cache_dir`. The index is a cache: trouble with it is logged only
/// (decision `gui/write-errors-reported`).
pub fn read(prefs: &Prefs, home: Option<&Path>, cache_dir: Option<&Path>) -> Library {
    let roots = home.map(steam::steam_roots).unwrap_or_default();
    let steam = steam::discover(&roots);
    let mut index = cache_dir.map(|dir| dir.join(INDEX_FILE));
    let cached = match index.as_deref().map(cache::load_index).transpose() {
        Ok(cached) => cached.unwrap_or_default(),
        Err(error) => {
            eprintln!("wallarium-picker: {error}; using an empty catalog index");
            index = None;
            Vec::new()
        }
    };
    let result = scan::scan(&sources(&steam, prefs), &cached);
    if (result.parsed > 0 || result.entries.len() != cached.len())
        && let Some(path) = &index
        && let Err(error) = cache::save_index(path, &result.entries)
    {
        eprintln!(
            "wallarium-picker: could not save the catalog index {}: {error}",
            path.display()
        );
    }
    let mut entries = result.entries;
    entries.sort_by(|a, b| a.dir.cmp(&b.dir));
    let places = Places {
        steam: &steam,
        folders: &prefs.library_folders,
        home,
    };
    scan::find_bases(&mut entries, &places);
    scan::name_all(&mut entries, &places);
    Library { steam, entries }
}
