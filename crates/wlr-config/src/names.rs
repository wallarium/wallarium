//! Names in the file: monitors and wallpapers.

use std::fmt;

/// Longest name of a monitor or a wallpaper, in bytes.
const MAX_NAME_BYTES: usize = 4096;

fn plain(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

/// The name of a `[monitor.…]` section.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MonitorName {
    /// `any`: every monitor unless a stronger section says otherwise.
    Any,
    /// A connector (`DP-1`) or a model (`DELL U2720Q`). Which of the two is
    /// known only next to a connected monitor.
    Named(String),
}

impl MonitorName {
    /// The section `name`, unless no monitor can be called so.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "any" => Some(Self::Any),
            name => plain(name).then(|| Self::Named(name.to_owned())),
        }
    }

    /// The name as in the header, without quotes.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Any => "any",
            Self::Named(name) => name,
        }
    }
}

impl fmt::Display for MonitorName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the file names a wallpaper.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WallpaperName {
    /// Workshop number.
    Workshop(u64),
    /// Folder in one of the library folders: one path component.
    Folder(String),
    /// A path from `~/` or `/`, as written.
    Path(String),
}

impl WallpaperName {
    /// The wallpaper called `name`; `None` for a relative path, an empty name
    /// and `none`, which means no wallpaper.
    pub fn parse(name: &str) -> Option<Self> {
        if !plain(name) || name == "none" {
            return None;
        }
        // Only the usual spelling is a number: `007` is a folder.
        if let Some(id) = name.parse::<u64>().ok().filter(|id| id.to_string() == name) {
            return (id > 0).then_some(Self::Workshop(id));
        }
        if is_user_path(name) {
            return Some(Self::Path(name.to_owned()));
        }
        (!name.contains(['/', '\\']) && !matches!(name, "." | ".." | "~"))
            .then(|| Self::Folder(name.to_owned()))
    }
}

impl fmt::Display for WallpaperName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workshop(id) => write!(f, "{id}"),
            Self::Folder(name) | Self::Path(name) => f.write_str(name),
        }
    }
}

/// The value of `wallpaper`: what a monitor shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shown {
    /// `"none"`: no wallpaper.
    Nothing,
    /// This wallpaper.
    Wallpaper(WallpaperName),
}

/// Whether `path` starts at the home directory or at the root.
pub(crate) fn is_user_path(path: &str) -> bool {
    plain(path) && (path.starts_with('/') || path.starts_with("~/"))
}
