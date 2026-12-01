//! Per-user directories of the GUI (XDG on Linux, platform equivalents elsewhere).
//!
//! One rule per OS in [`base_dir`], a pure function of the OS and the
//! environment, so every variant is tested on any host:
//!
//! | kind   | Linux and other Unix                    | macOS                            | Windows          |
//! |--------|-----------------------------------------|----------------------------------|------------------|
//! | cache  | `$XDG_CACHE_HOME`, else `~/.cache`      | `~/Library/Caches`               | `%LOCALAPPDATA%` |
//! | config | `$XDG_CONFIG_HOME`, else `~/.config`    | `~/Library/Application Support`  | `%APPDATA%`      |
//!
//! The installation file `install.json` (under the data directory) is found by
//! `wlr_host_env::InstallCandidates`, not here.
//!
//! A relative value is ignored (XDG says so), and a relative home gives no
//! directory at all: nothing is written relative to the working directory.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Directory name under the platform cache, config and data roots.
const APP_DIR: &str = "wallarium";

/// Which directory convention applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Os {
    /// XDG base directories: Linux and the other Unix systems.
    Xdg,
    /// `~/Library/…`.
    MacOs,
    /// Known-folder environment variables.
    Windows,
}

impl Os {
    /// The convention of the running system.
    pub const CURRENT: Self = if cfg!(windows) {
        Self::Windows
    } else if cfg!(target_os = "macos") {
        Self::MacOs
    } else {
        Self::Xdg
    };
}

/// Which per-user directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Disposable data (thumbnails, the catalog cache).
    Cache,
    /// Settings the user may edit or back up.
    Config,
}

/// The user's home directory.
pub fn home() -> Option<PathBuf> {
    home_from(Os::CURRENT, &env).map(PathBuf::from)
}

/// `path` as the user reads it: under `home` it starts with `~` (the live
/// report showed `/home/<user>/.local/share/Steam/…` in full).
pub fn shown(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

/// Cache root of the GUI: `<cache>/wallarium/gui`.
pub fn cache_dir() -> Option<PathBuf> {
    app_dir(Kind::Cache).map(|dir| dir.join("gui"))
}

/// Config root of the GUI: `<config>/wallarium`.
pub fn config_dir() -> Option<PathBuf> {
    app_dir(Kind::Config)
}

fn app_dir(kind: Kind) -> Option<PathBuf> {
    base_dir(Os::CURRENT, kind, &env).map(|base| base.join(APP_DIR))
}

fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The per-user base directory of `kind` under the conventions of `os`, with
/// environment variables read through `var` (see the table in the module
/// documentation). `None` when the needed variable is unset or relative.
pub fn base_dir(os: Os, kind: Kind, var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| var(name).filter(|value| is_absolute(os, value));
    let under_home = |rest: &str| home_from(os, var).map(|home| PathBuf::from(home).join(rest));
    match (os, kind) {
        (Os::Xdg, Kind::Cache) => absolute("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| under_home(".cache")),
        (Os::Xdg, Kind::Config) => absolute("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| under_home(".config")),
        (Os::MacOs, Kind::Cache) => under_home("Library/Caches"),
        (Os::MacOs, Kind::Config) => under_home("Library/Application Support"),
        (Os::Windows, Kind::Cache) => absolute("LOCALAPPDATA").map(PathBuf::from),
        (Os::Windows, Kind::Config) => absolute("APPDATA").map(PathBuf::from),
    }
}

/// `$HOME` on Unix, `%USERPROFILE%` on Windows, only when absolute.
fn home_from(os: Os, var: &dyn Fn(&str) -> Option<OsString>) -> Option<OsString> {
    let name = match os {
        Os::Xdg | Os::MacOs => "HOME",
        Os::Windows => "USERPROFILE",
    };
    var(name).filter(|value| is_absolute(os, value))
}

/// Absoluteness by the rules of `os`, not of the host, so the Windows rules
/// are checked on Linux too: `/…` on Unix; `C:\…`, `C:/…` or `\\server\…` on
/// Windows.
fn is_absolute(os: Os, value: &OsString) -> bool {
    let bytes = value.as_encoded_bytes();
    match os {
        Os::Xdg | Os::MacOs => bytes.first() == Some(&b'/'),
        Os::Windows => match bytes {
            [drive, b':', b'\\' | b'/', ..] => drive.is_ascii_alphabetic(),
            [b'\\', b'\\', ..] => true,
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn base(os: Os, kind: Kind, pairs: &[(&str, &str)]) -> Option<PathBuf> {
        base_dir(os, kind, &vars(pairs))
    }

    #[test]
    fn home_is_shown_as_tilde() {
        let home = Path::new("/home/u");
        assert_eq!(
            shown(Path::new("/home/u/.local/share/Steam/x"), Some(home)),
            "~/.local/share/Steam/x"
        );
        assert_eq!(shown(home, Some(home)), "~");
        assert_eq!(
            shown(Path::new("/home/user2/a"), Some(home)),
            "/home/user2/a"
        );
        assert_eq!(shown(Path::new("/srv/w"), None), "/srv/w");
    }

    #[test]
    fn linux_uses_absolute_xdg_variables_and_falls_back_to_home() {
        let set = [
            ("HOME", "/home/u"),
            ("XDG_CACHE_HOME", "/c"),
            ("XDG_CONFIG_HOME", "/f"),
        ];
        assert_eq!(base(Os::Xdg, Kind::Cache, &set), Some("/c".into()));
        assert_eq!(base(Os::Xdg, Kind::Config, &set), Some("/f".into()));

        let relative = [
            ("HOME", "/home/u"),
            ("XDG_CACHE_HOME", "c"),
            ("XDG_CONFIG_HOME", ""),
        ];
        assert_eq!(
            base(Os::Xdg, Kind::Cache, &relative),
            Some("/home/u/.cache".into())
        );
        assert_eq!(
            base(Os::Xdg, Kind::Config, &relative),
            Some("/home/u/.config".into())
        );
    }

    #[test]
    fn macos_uses_the_library_under_home() {
        let set = [("HOME", "/Users/u"), ("XDG_CACHE_HOME", "/ignored")];
        assert_eq!(
            base(Os::MacOs, Kind::Cache, &set),
            Some("/Users/u/Library/Caches".into())
        );
        assert_eq!(
            base(Os::MacOs, Kind::Config, &set),
            Some("/Users/u/Library/Application Support".into())
        );
    }

    #[test]
    fn windows_uses_known_folder_variables() {
        let set = [
            ("USERPROFILE", r"C:\Users\u"),
            ("APPDATA", r"C:\Users\u\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
            ("XDG_CACHE_HOME", "/ignored"),
        ];
        assert_eq!(
            base(Os::Windows, Kind::Cache, &set),
            Some(r"C:\Users\u\AppData\Local".into())
        );
        assert_eq!(
            base(Os::Windows, Kind::Config, &set),
            Some(r"C:\Users\u\AppData\Roaming".into())
        );
        let unc = [("APPDATA", r"\\server\profiles\u")];
        assert_eq!(
            base(Os::Windows, Kind::Config, &unc),
            Some(r"\\server\profiles\u".into())
        );
    }

    #[test]
    fn missing_or_relative_roots_give_no_directory() {
        for os in [Os::Xdg, Os::MacOs, Os::Windows] {
            for kind in [Kind::Cache, Kind::Config] {
                assert_eq!(base(os, kind, &[]), None, "{os:?} {kind:?} unset");
            }
        }
        let relative_home = [("HOME", "u"), ("XDG_CACHE_HOME", "")];
        assert_eq!(base(Os::Xdg, Kind::Cache, &relative_home), None);
        assert_eq!(base(Os::MacOs, Kind::Cache, &relative_home), None);
        let relative_windows = [("APPDATA", r"AppData\Roaming"), ("LOCALAPPDATA", "C:x")];
        assert_eq!(base(Os::Windows, Kind::Config, &relative_windows), None);
        assert_eq!(base(Os::Windows, Kind::Cache, &relative_windows), None);
        assert_eq!(home_from(Os::Windows, &vars(&[("HOME", "/home/u")])), None);
    }

    #[test]
    fn the_running_system_uses_its_own_convention() {
        #[cfg(target_os = "linux")]
        assert_eq!(Os::CURRENT, Os::Xdg);
        #[cfg(target_os = "macos")]
        assert_eq!(Os::CURRENT, Os::MacOs);
        #[cfg(windows)]
        assert_eq!(Os::CURRENT, Os::Windows);
    }
}
