//! Per-user directories (XDG on Linux, platform equivalents elsewhere) and a
//! private directory opened without following symlinks.
//!
//! One rule per OS in [`base_dir`], a pure function of the OS and the
//! environment, so every variant is tested on any host:
//!
//! | kind   | Linux and other Unix                    | macOS                            | Windows          |
//! |--------|-----------------------------------------|----------------------------------|------------------|
//! | cache  | `$XDG_CACHE_HOME`, else `~/.cache`      | `~/Library/Caches`               | `%LOCALAPPDATA%` |
//! | config | `$XDG_CONFIG_HOME`, else `~/.config`    | `~/Library/Application Support`  | `%APPDATA%`      |
//! | state  | `$XDG_STATE_HOME`, else `~/.local/state` | `~/Library/Application Support` | `%LOCALAPPDATA%` |
//!
//! The installation file `install.json` (under the data directory) is found by
//! [`crate::InstallCandidates`], not here.
//!
//! A relative value is ignored (XDG says so), and a relative home gives no
//! directory at all: nothing is written relative to the working directory.
//!
//! [`open_private_dir`] opens a private directory of the product below such a
//! base: the base as the system resolves it, the rest without symlinks.

use std::{ffi::OsString, path::PathBuf};

/// Directory name under the platform cache, config and data roots.
pub const APP_DIR: &str = "wallarium";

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
    /// Disposable data (thumbnails, the catalog cache, scene-load results).
    Cache,
    /// Settings the user may edit or back up.
    Config,
    /// What a program remembers on this machine; not worth a backup.
    State,
}

/// `<base>/wallarium` of `kind` on the running system, with environment
/// variables read through `var`; `None` when [`base_dir`] gives none.
pub fn app_dir(kind: Kind, var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    base_dir(Os::CURRENT, kind, var).map(|base| base.join(APP_DIR))
}

/// The settings file of the person, which the application, the service and the
/// commands share; `None` as [`app_dir`].
pub fn settings_file(var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    app_dir(Kind::Config, var).map(|dir| dir.join("config.toml"))
}

/// The per-user base directory of `kind` under the conventions of `os`, with
/// environment variables read through `var` (see the table in the module
/// documentation). `None` when the needed variable is unset or relative.
pub fn base_dir(os: Os, kind: Kind, var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| var(name).filter(|value| is_absolute(os, value));
    let under_home = |rest: &str| home(os, var).map(|home| home.join(rest));
    match (os, kind) {
        (Os::Xdg, Kind::Cache) => absolute("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| under_home(".cache")),
        (Os::Xdg, Kind::Config) => absolute("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| under_home(".config")),
        (Os::Xdg, Kind::State) => absolute("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| under_home(".local/state")),
        (Os::MacOs, Kind::Cache) => under_home("Library/Caches"),
        (Os::MacOs, Kind::Config | Kind::State) => under_home("Library/Application Support"),
        (Os::Windows, Kind::Cache | Kind::State) => absolute("LOCALAPPDATA").map(PathBuf::from),
        (Os::Windows, Kind::Config) => absolute("APPDATA").map(PathBuf::from),
    }
}

/// `$HOME` on Unix, `%USERPROFILE%` on Windows, only when absolute.
pub fn home(os: Os, var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let name = match os {
        Os::Xdg | Os::MacOs => "HOME",
        Os::Windows => "USERPROFILE",
    };
    var(name)
        .filter(|value| is_absolute(os, value))
        .map(PathBuf::from)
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

/// Opens the directory `base/below`, creating missing directories with mode
/// 0700.
///
/// `base` is the user's own root, such as the cache base of [`base_dir`]: it
/// is opened as the system resolves it, so a symlinked `~/.cache` (another
/// disk) works, and it must be an absolute directory. Every component of
/// `below` is opened through its pinned parent without following symlinks, so
/// a link there is refused. Existing directories are not chmodded. The final
/// directory must belong to the current UID and have mode 0700 exactly. The
/// returned descriptor pins that inode: a later swap of the path does not
/// redirect work done relative to it.
///
/// Ancestors belong to the user or to root; another process of the same UID is
/// outside the threat model, so links above `below` are the user's choice.
///
/// # Errors
/// [`SysError::Untrusted`] for a relative `base`, for an empty, non-normal or
/// too deep `below`, and for a final directory with another owner or mode;
/// [`SysError::Io`] when a directory cannot be created or opened (a symlink in
/// `below` gives `ELOOP` or `ENOTDIR`).
///
/// [`SysError::Untrusted`]: crate::SysError::Untrusted
/// [`SysError::Io`]: crate::SysError::Io
#[cfg(unix)]
pub fn open_private_dir(
    base: &std::path::Path,
    below: &std::path::Path,
) -> Result<std::fs::File, crate::SysError> {
    use std::{
        fs::{DirBuilder, File},
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::Component,
    };

    use rustix::{
        fs::{Mode, OFlags},
        io::Errno,
    };

    use crate::SysError;

    const MAX_COMPONENTS: usize = 128;
    let path = base.join(below);
    let untrusted = |reason| SysError::Untrusted {
        path: path.clone(),
        reason,
    };
    let io = |error: Errno| SysError::io(&path, error.into());
    if !base.is_absolute() {
        return Err(untrusted("a private directory needs an absolute base"));
    }
    let mut names = Vec::new();
    for component in below.components() {
        let Component::Normal(name) = component else {
            return Err(untrusted(
                "a private directory path has non-normal components",
            ));
        };
        names.push(name);
    }
    if names.is_empty() {
        return Err(untrusted("a private directory needs a name below its base"));
    }
    if names.len() > MAX_COMPONENTS {
        return Err(untrusted("a private directory path is too deep"));
    }
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(base)
        .map_err(|error| SysError::io(base, error))?;
    let opened = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut parent = File::from(rustix::fs::open(base, opened, Mode::empty()).map_err(io)?);
    for name in names {
        match rustix::fs::mkdirat(&parent, name, Mode::RWXU) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(io(error)),
        }
        parent = File::from(
            rustix::fs::openat(&parent, name, opened | OFlags::NOFOLLOW, Mode::empty())
                .map_err(io)?,
        );
    }
    let metadata = parent
        .metadata()
        .map_err(|error| SysError::io(&path, error))?;
    if !metadata.is_dir() || metadata.uid() != rustix::process::getuid().as_raw() {
        return Err(untrusted(
            "a private directory must belong to the current UID",
        ));
    }
    if metadata.mode() & 0o7777 != 0o700 {
        return Err(untrusted("a private directory must have mode 0700"));
    }
    Ok(parent)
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
        assert_eq!(home(Os::Windows, &vars(&[("HOME", "/home/u")])), None);
    }

    #[test]
    fn app_dir_is_wallarium_under_the_base_of_the_running_system() {
        let set = [
            ("HOME", "/home/u"),
            ("USERPROFILE", r"C:\Users\u"),
            ("LOCALAPPDATA", r"C:\Users\u\AppData\Local"),
        ];
        let base = base(Os::CURRENT, Kind::Cache, &set).expect("every OS has a cache base here");
        assert_eq!(
            app_dir(Kind::Cache, &vars(&set)),
            Some(base.join("wallarium"))
        );
        assert_eq!(app_dir(Kind::Cache, &vars(&[])), None);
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

    #[cfg(unix)]
    #[test]
    fn private_dir_is_created_0700_and_refuses_links_below_the_base() {
        use std::{
            os::unix::fs::{PermissionsExt, symlink},
            path::Path,
        };

        let root = tempfile::tempdir().expect("temporary directory");
        // The base is followed: a symlinked cache root (and macOS's /var ->
        // /private/var under the temporary directory) is the user's choice.
        let base = root.path().join("base");
        symlink(root.path(), &base).expect("symlink");
        let path = root.path().join("a/b");
        let directory =
            open_private_dir(&base, Path::new("a/b")).expect("missing components are created");
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("created directory")
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode(&root.path().join("a")), 0o700);
        assert_eq!(mode(&path), 0o700);
        let fresh = root.path().join("missing/base");
        open_private_dir(&fresh, Path::new("c")).expect("a missing base is created");
        assert_eq!(mode(&fresh), 0o700);

        symlink(&path, root.path().join("link")).expect("symlink");
        assert!(open_private_dir(root.path(), Path::new("link")).is_err());
        assert!(open_private_dir(root.path(), Path::new("link/c")).is_err());
        assert!(open_private_dir(Path::new("relative"), Path::new("dir")).is_err());
        assert!(open_private_dir(root.path(), Path::new("a/../a/b")).is_err());
        assert!(open_private_dir(root.path(), Path::new("/a")).is_err());
        assert!(open_private_dir(root.path(), Path::new("")).is_err());

        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).expect("chmod");
        assert!(open_private_dir(root.path(), Path::new("a/b")).is_err());
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).expect("chmod");

        // The descriptor stays on the original inode after the path is swapped.
        std::fs::rename(&path, root.path().join("a/old")).expect("rename");
        symlink(root.path().join("a/old"), &path).expect("symlink");
        assert!(open_private_dir(root.path(), Path::new("a/b")).is_err());
        rustix::fs::mkdirat(&directory, "inside", rustix::fs::Mode::RWXU).expect("mkdirat");
        assert!(root.path().join("a/old/inside").is_dir());
    }
}
