//! Per-user directories of the GUI (XDG on Linux, platform equivalents elsewhere).
//!
//! The rule per OS is [`wlr_host_env::user_dirs::base_dir`] (re-exported here):
//! cache and config roots, a relative value ignored, a relative home giving no
//! directory at all. This module names the GUI's own directories under them.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub use wlr_host_env::user_dirs::{Kind, Os, base_dir};

/// The user's home directory.
pub fn home() -> Option<PathBuf> {
    wlr_host_env::user_dirs::home(Os::CURRENT, &env)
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

/// The settings file, `<config>/wallarium/config.toml`.
pub fn settings_file() -> Option<PathBuf> {
    wlr_host_env::user_dirs::settings_file(&env)
}

/// What the programs remember on this machine: `<state>/wallarium`. The service
/// keeps its files there too.
pub fn state_dir() -> Option<PathBuf> {
    app_dir(Kind::State)
}

fn app_dir(kind: Kind) -> Option<PathBuf> {
    wlr_host_env::user_dirs::app_dir(kind, &env)
}

fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
