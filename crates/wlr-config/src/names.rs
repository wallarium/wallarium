//! Names in the file: monitors and wallpapers.
//!
//! A name exists only if the file accepts it, so an edit cannot write one that
//! the reader would refuse.

use std::{fmt, num::NonZeroU64};

/// Longest name of a monitor or a wallpaper, in bytes.
const MAX_NAME_BYTES: usize = 4096;

fn plain(name: &str) -> bool {
    !name.trim().is_empty() && name.len() <= MAX_NAME_BYTES && !name.chars().any(char::is_control)
}

/// The name of one monitor: a connector (`DP-1`) or a model (`DELL U2720Q`).
/// Which of the two is known only next to a connected monitor.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OneMonitor(String);

impl OneMonitor {
    /// The monitor called `name`; `None` for `any` and for what no monitor can
    /// be called.
    pub fn parse(name: &str) -> Option<Self> {
        (plain(name) && name != MonitorName::ANY).then(|| Self(name.to_owned()))
    }

    /// The name as in the header, without quotes.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The name of a `[monitor.…]` section.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MonitorName {
    /// `any`: every monitor unless a stronger section says otherwise.
    Any,
    /// The monitors with this connector or model.
    Named(OneMonitor),
}

impl MonitorName {
    const ANY: &str = "any";

    /// The section `name`, unless no monitor can be called so.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            Self::ANY => Some(Self::Any),
            name => OneMonitor::parse(name).map(Self::Named),
        }
    }

    /// The name as in the header, without quotes.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Any => Self::ANY,
            Self::Named(name) => name.as_str(),
        }
    }
}

impl fmt::Display for MonitorName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A folder of a library: one path component.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FolderName(String);

impl FolderName {
    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A path from `~/` or `/`, as written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UserPath(String);

impl UserPath {
    /// `path`, if it starts with `~/` or `/`.
    pub fn new(path: impl Into<String>) -> Option<Self> {
        let path = path.into();
        (plain(&path) && (path.starts_with('/') || path.starts_with("~/"))).then_some(Self(path))
    }

    /// The path as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How the file names a wallpaper.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WallpaperName {
    /// Workshop number.
    Workshop(NonZeroU64),
    /// Folder in one of the library folders.
    Folder(FolderName),
    /// A path.
    Path(UserPath),
}

impl WallpaperName {
    /// `"none"` is the absence of a wallpaper, not a folder.
    pub(crate) const NONE: &str = "none";

    /// The wallpaper called `name`; `None` for a relative path, an empty name
    /// and `none`.
    pub fn parse(name: &str) -> Option<Self> {
        if !plain(name) || name == Self::NONE {
            return None;
        }
        // Only the usual spelling is a number: `007` is a folder.
        if let Some(id) = name.parse::<u64>().ok().filter(|id| id.to_string() == name) {
            return NonZeroU64::new(id).map(Self::Workshop);
        }
        if let Some(path) = UserPath::new(name) {
            return Some(Self::Path(path));
        }
        (!name.contains(['/', '\\']) && !matches!(name, "." | ".." | "~"))
            .then(|| Self::Folder(FolderName(name.to_owned())))
    }
}

impl fmt::Display for WallpaperName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workshop(id) => write!(f, "{id}"),
            Self::Folder(name) => f.write_str(name.as_str()),
            Self::Path(path) => f.write_str(path.as_str()),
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
