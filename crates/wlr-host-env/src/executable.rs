//! Trusted external executables: explicit absolute setting or fixed system directories.
//!
//! Symlink policy. A path may traverse symlinks (merged-/usr: `/bin -> usr/bin`,
//! `/usr/bin/sh -> bash`). Each link is admitted only when the directory that holds
//! it passed the same root-owned, not group/world-writable check, so only root could
//! have created or changed it, exactly like the final file. The resolution is
//! walked component by component (bounded hops), not delegated to `canonicalize`,
//! so every traversed directory is checked. The caller spawns the path as found,
//! keeping `argv[0]` semantics of multi-call binaries; the resolved target is kept
//! for diagnostics.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::SysError;

/// System executable directories, searched in this order. The first existing
/// entry decides: a present but untrusted candidate is an error, never skipped.
pub const SYSTEM_BIN_DIRS: [&str; 6] = [
    "/usr/bin",
    "/bin",
    "/usr/local/bin",
    "/usr/sbin",
    "/sbin",
    "/usr/local/sbin",
];
/// Directories of a macOS app bundle, relative to the `.app` directory, that
/// may hold its helper executables (workers), searched in this order.
pub const BUNDLE_HELPER_DIRS: [&str; 2] = ["Contents/MacOS", "Contents/Helpers"];

/// The `.app` directory of an executable laid out as
/// `<Name>.app/Contents/MacOS/<executable>`, or `None` for any other layout
/// (a development build, a plain install). Pure path logic: nothing is read.
#[must_use]
pub fn bundle_root(executable: &Path) -> Option<&Path> {
    if !normal_absolute(executable) {
        return None;
    }
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let named = |path: &Path, name: &str| path.file_name().is_some_and(|file| file == name);
    let app = bundle
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() > ".app".len() && name.ends_with(".app"));
    (named(macos, "MacOS") && named(contents, "Contents") && app).then_some(bundle)
}

/// Outside Unix there is no owner/mode rule to check. The Windows rule (owner
/// and DACL of the file and every directory, install directory instead of
/// `/usr/bin`) waits for a Windows consumer; until then every lookup and
/// verification fails closed before touching the file system, so a Unix path
/// such as `/usr/bin` is never probed on the current drive.
const WINDOWS: &str = "trusted executable lookup (no Windows owner/ACL rule yet)";
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 64;

/// Where the executable will run, which limits the paths it may resolve through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    /// Runs on the host: any trusted absolute path.
    Host,
    /// Runs inside a sandbox that projects only the host `/usr`: the whole
    /// resolution (path, links, target) must stay beneath `/usr`.
    Usr,
}

/// How a trusted executable was chosen, for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutableSource {
    /// The named environment setting held an absolute path.
    Setting(&'static str),
    /// Found in [`SYSTEM_BIN_DIRS`].
    SystemDirectory,
    /// A path the caller passed to [`TrustedExecutable::verify`].
    Explicit,
    /// Found in [`BUNDLE_HELPER_DIRS`] of the app bundle.
    Bundle,
}

/// An absolute executable path whose file and resolution chain are root-controlled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedExecutable {
    path: PathBuf,
    target: PathBuf,
    source: ExecutableSource,
}

impl TrustedExecutable {
    /// Resolves `name` once: the absolute path in environment variable `setting`
    /// if it is set, otherwise the first entry of [`SYSTEM_BIN_DIRS`] holding
    /// `name` (only the `/usr` ones for [`Visibility::Usr`]). `PATH` is never used.
    ///
    /// # Errors
    /// A malformed or untrusted setting is an error (no fallback to discovery);
    /// so is a missing tool or a found candidate that fails the trust policy.
    pub fn resolve(
        name: &str,
        setting: &'static str,
        visibility: Visibility,
    ) -> Result<Self, SysError> {
        if cfg!(not(unix)) {
            return Err(SysError::Unsupported(WINDOWS));
        }
        let dirs: Vec<PathBuf> = SYSTEM_BIN_DIRS
            .iter()
            .map(PathBuf::from)
            .filter(|dir| visibility == Visibility::Host || dir.starts_with("/usr"))
            .collect();
        resolve_in(
            &Trust::system(),
            &dirs,
            name,
            setting,
            std::env::var_os(setting),
            visibility,
        )
    }

    /// Admits one explicit absolute path under the same policy as [`Self::resolve`].
    ///
    /// # Errors
    /// Rejects relative or non-normal paths and anything failing the trust policy.
    pub fn verify(path: &Path, visibility: Visibility) -> Result<Self, SysError> {
        let trust = Trust::system();
        let target = admit(&trust, path, visibility)?;
        Ok(Self {
            path: path.to_owned(),
            target,
            source: ExecutableSource::Explicit,
        })
    }

    /// Admits an executable that `user` installed for itself, such as a service
    /// launcher in the home directory: the file and every directory on its
    /// resolution belong to root or to `user` and are not group/world-writable.
    /// A sticky directory of root or `user` (like `/tmp`) may be crossed when
    /// the entry in it also belongs to root or `user`, because the sticky bit
    /// keeps everybody else from renaming or replacing that entry.
    ///
    /// # Errors
    /// Rejects relative or non-normal paths and anything failing that policy.
    pub fn verify_owned(path: &Path, user: u32) -> Result<Self, SysError> {
        let trust = Trust::user(user);
        let target = admit(&trust, path, Visibility::Host)?;
        Ok(Self {
            path: path.to_owned(),
            target,
            source: ExecutableSource::Explicit,
        })
    }

    /// Admits a directory that `user` installed for itself (a bundled runtime
    /// such as CEF next to the helper) under the rule of [`Self::verify_owned`]:
    /// the directory and every directory and link on its resolution belong to
    /// root or to `user` and are not group/world-writable. Returns the
    /// resolved directory. Its contents are checked by their consumer.
    ///
    /// # Errors
    /// Rejects relative or non-normal paths, a path that is not a directory,
    /// and anything failing that policy.
    pub fn verify_owned_directory(path: &Path, user: u32) -> Result<PathBuf, SysError> {
        admit_entry(&Trust::user(user), path, Visibility::Host, Entry::Directory)
    }

    /// Admits helper `name` shipped inside the app bundle `bundle` (from
    /// [`bundle_root`] of the running executable): the first of
    /// [`BUNDLE_HELPER_DIRS`] that holds `name` decides, as in
    /// [`Self::resolve`]. The rule is anchored at the bundle: the `.app`
    /// directory and everything on the resolution beneath it belong to root
    /// or `user` and are not group/world-writable, and links stay inside the
    /// bundle. Directories above the bundle (such as `/Applications`, which is
    /// writable by the admin group) are not checked: they carry exactly the
    /// trust of the host executable, which was itself started from that
    /// bundle. The path is spawned as found, so a swap between this check and
    /// `exec` is possible only for root or `user`, who own the bundle anyway;
    /// code-signature verification would close it once the bundle is signed.
    ///
    /// # Errors
    /// A non-normal bundle path, an invalid name, a missing helper, or a found
    /// candidate that fails the rule (no fallback to the next directory).
    pub fn verify_bundled(bundle: &Path, name: &str, user: u32) -> Result<Self, SysError> {
        if cfg!(not(unix)) {
            return Err(SysError::Unsupported(WINDOWS));
        }
        if !normal_absolute(bundle) {
            return Err(SysError::Untrusted {
                path: bundle.to_owned(),
                reason: "bundle must be an absolute path without . or .. components",
            });
        }
        let trust = Trust {
            anchor: bundle.to_owned(),
            owners: [0, user],
            sticky: false,
        };
        verify_bundled_in(&trust, name)
    }

    /// The path to spawn, as found or configured.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The regular file the path resolves to.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// How the executable was chosen.
    pub fn source(&self) -> ExecutableSource {
        self.source
    }
}

/// The trust anchor: production walks from `/` and requires root (and, for a
/// user's own executable, that user). Tests anchor a private directory and
/// their own uid, because they cannot create root files.
#[cfg_attr(not(unix), allow(dead_code, reason = "admission is unix-only"))]
struct Trust {
    anchor: PathBuf,
    /// Accepted owners of every file, directory and link on the resolution.
    owners: [u32; 2],
    /// Whether a sticky group/world-writable directory of an accepted owner
    /// may be crossed (its entry must then belong to an accepted owner).
    sticky: bool,
}

impl Trust {
    fn system() -> Self {
        Self {
            anchor: PathBuf::from("/"),
            owners: [0, 0],
            sticky: false,
        }
    }

    fn user(user: u32) -> Self {
        Self {
            anchor: PathBuf::from("/"),
            owners: [0, user],
            sticky: true,
        }
    }

    #[cfg_attr(not(unix), allow(dead_code, reason = "admission is unix-only"))]
    fn confine(&self, visibility: Visibility) -> Option<PathBuf> {
        (visibility == Visibility::Usr).then(|| self.anchor.join("usr"))
    }
}

fn resolve_in(
    trust: &Trust,
    dirs: &[PathBuf],
    name: &str,
    setting: &'static str,
    value: Option<OsString>,
    visibility: Visibility,
) -> Result<TrustedExecutable, SysError> {
    if let Some(value) = value {
        if value.is_empty() {
            return Err(SysError::InvalidSetting {
                setting,
                reason: "empty value",
            });
        }
        let path = PathBuf::from(value);
        if !normal_absolute(&path) {
            return Err(SysError::InvalidSetting {
                setting,
                reason: "must be an absolute path without . or .. components",
            });
        }
        let target = admit(trust, &path, visibility)?;
        return Ok(TrustedExecutable {
            path,
            target,
            source: ExecutableSource::Setting(setting),
        });
    }
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.contains('/')
        || name == "."
        || name == ".."
    {
        return Err(SysError::Untrusted {
            path: PathBuf::from(name),
            reason: "invalid executable name",
        });
    }
    for dir in dirs {
        let candidate = dir.join(name);
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => {
                let target = admit(trust, &candidate, visibility)?;
                return Ok(TrustedExecutable {
                    path: candidate,
                    target,
                    source: ExecutableSource::SystemDirectory,
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(SysError::io(candidate, error)),
        }
    }
    Err(SysError::NotFound {
        name: name.to_owned(),
        searched: dirs
            .iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
    })
}

fn verify_bundled_in(trust: &Trust, name: &str) -> Result<TrustedExecutable, SysError> {
    let dirs: Vec<PathBuf> = BUNDLE_HELPER_DIRS
        .iter()
        .map(|dir| trust.anchor.join(dir))
        .collect();
    // No setting is consulted for bundled helpers: the bundle is the source.
    let found = resolve_in(trust, &dirs, name, "", None, Visibility::Host)?;
    Ok(TrustedExecutable {
        source: ExecutableSource::Bundle,
        ..found
    })
}

fn normal_absolute(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= MAX_PATH_BYTES
        && path
            .components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
}

/// What the admitted path must resolve to.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code, reason = "admission is unix-only"))]
enum Entry {
    /// An executable regular file.
    Executable,
    /// A directory.
    Directory,
}

fn admit(trust: &Trust, path: &Path, visibility: Visibility) -> Result<PathBuf, SysError> {
    admit_entry(trust, path, visibility, Entry::Executable)
}

#[cfg(unix)]
fn admit_entry(
    trust: &Trust,
    path: &Path,
    visibility: Visibility,
    entry: Entry,
) -> Result<PathBuf, SysError> {
    use std::os::unix::fs::MetadataExt;
    /// Symlinks followed while resolving one path (Linux uses 40 for ELOOP).
    const MAX_LINK_HOPS: usize = 16;
    /// Components pending in one resolution, including expanded link targets.
    const MAX_COMPONENTS: usize = 128;

    let untrusted = |reason| SysError::Untrusted {
        path: path.to_owned(),
        reason,
    };
    if !normal_absolute(path) {
        return Err(untrusted(
            "must be an absolute path without . or .. components",
        ));
    }
    let relative = path
        .strip_prefix(&trust.anchor)
        .map_err(|_| untrusted("outside the trust anchor"))?;
    let confine = trust.confine(visibility);
    let owned = |metadata: &std::fs::Metadata| trust.owners.contains(&metadata.uid());
    let trusted = |metadata: &std::fs::Metadata| owned(metadata) && metadata.mode() & 0o022 == 0;
    // A sticky directory lets others add entries but not rename or remove
    // ours, so it is crossed only when the entry itself is owned.
    let sticky = |metadata: &std::fs::Metadata| {
        trust.sticky && owned(metadata) && metadata.mode() & 0o1000 != 0
    };
    let mut current = trust.anchor.clone();
    let anchor = std::fs::symlink_metadata(&current).map_err(|e| SysError::io(&current, e))?;
    if !anchor.is_dir() || !trusted(&anchor) {
        return Err(untrusted("root directory is not root-owned and protected"));
    }
    // Whether `current` is a crossed sticky directory whose entries must be owned.
    let mut shared = false;
    // Pending components, last to process on top.
    let mut pending: Vec<OsString> = relative
        .components()
        .rev()
        .map(|component| component.as_os_str().to_owned())
        .collect();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        if part == ".." {
            if current == trust.anchor {
                return Err(untrusted("symlink escapes the trust anchor"));
            }
            current.pop();
            // The parent was admitted on the way down; only whether it is a
            // crossed sticky directory has to be known again.
            let parent =
                std::fs::symlink_metadata(&current).map_err(|e| SysError::io(&current, e))?;
            if !parent.is_dir() || !(trusted(&parent) || sticky(&parent)) {
                return Err(untrusted("directory on the path changed during resolution"));
            }
            shared = !trusted(&parent);
            continue;
        }
        if part == "." || part.is_empty() {
            continue;
        }
        let next = current.join(&part);
        if confine.as_ref().is_some_and(|root| !next.starts_with(root)) {
            return Err(untrusted("resolves outside the sandbox-visible /usr"));
        }
        let metadata = std::fs::symlink_metadata(&next).map_err(|e| SysError::io(&next, e))?;
        if shared && !owned(&metadata) {
            return Err(untrusted(
                "entry in a shared sticky directory belongs to another user",
            ));
        }
        let kind = metadata.file_type();
        if kind.is_symlink() {
            // `current` is trusted (or sticky with this link owned), so only an
            // accepted owner controls this link.
            hops += 1;
            if hops > MAX_LINK_HOPS {
                return Err(untrusted("too many symlinks"));
            }
            let target = std::fs::read_link(&next).map_err(|e| SysError::io(&next, e))?;
            let target = if target.is_absolute() {
                current.clone_from(&trust.anchor);
                shared = false;
                target
                    .strip_prefix(&trust.anchor)
                    .map_err(|_| untrusted("symlink escapes the trust anchor"))?
                    .to_owned()
            } else {
                target
            };
            for component in target.components().rev() {
                match component {
                    Component::Normal(_) | Component::ParentDir | Component::CurDir => {
                        pending.push(component.as_os_str().to_owned());
                    }
                    Component::RootDir | Component::Prefix(_) => {}
                }
            }
            if pending.len() > MAX_COMPONENTS {
                return Err(untrusted("symlink expansion exceeds the component budget"));
            }
        } else if kind.is_dir() {
            shared = !trusted(&metadata);
            if shared && !sticky(&metadata) {
                return Err(untrusted(
                    "directory on the path is not root-owned or is group/world-writable",
                ));
            }
            current = next;
        } else if kind.is_file() {
            if entry == Entry::Directory {
                return Err(untrusted("resolves to a file, not a directory"));
            }
            if !pending.is_empty() {
                return Err(untrusted("a path component is not a directory"));
            }
            if !trusted(&metadata) {
                return Err(untrusted(
                    "executable is not root-owned or is group/world-writable",
                ));
            }
            if metadata.mode() & 0o111 == 0 {
                return Err(untrusted("file is not executable"));
            }
            return Ok(next);
        } else {
            return Err(untrusted("not a regular file"));
        }
    }
    if entry == Entry::Directory {
        if shared {
            // The directory itself is a sticky shared one (like `/tmp`).
            return Err(untrusted("directory is group/world-writable"));
        }
        return Ok(current);
    }
    Err(untrusted("resolves to a directory, not a file"))
}

#[cfg(not(unix))]
fn admit_entry(_: &Trust, _: &Path, _: Visibility, _: Entry) -> Result<PathBuf, SysError> {
    Err(SysError::Unsupported(WINDOWS))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    struct Root(PathBuf);
    impl Root {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-host-env-exec-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            for dir in ["usr/bin", "usr/local/bin", "opt"] {
                std::fs::create_dir_all(path.join(dir)).unwrap();
            }
            Self(path)
        }
        fn trust(&self) -> Trust {
            let owner = std::fs::metadata(&self.0).unwrap().uid();
            Trust {
                anchor: self.0.clone(),
                owners: [owner, owner],
                sticky: false,
            }
        }
        fn user_trust(&self) -> Trust {
            Trust {
                sticky: true,
                ..self.trust()
            }
        }
        fn tool(&self, relative: &str, mode: u32) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::write(&path, b"#!/bin/false\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        }
        fn dirs(&self) -> Vec<PathBuf> {
            ["usr/bin", "bin", "usr/local/bin"]
                .iter()
                .map(|dir| self.0.join(dir))
                .collect()
        }
        fn resolve(&self, name: &str, value: Option<&Path>) -> Result<TrustedExecutable, SysError> {
            resolve_in(
                &self.trust(),
                &self.dirs(),
                name,
                "WLR_TOOL_TEST",
                value.map(|path| path.as_os_str().to_owned()),
                Visibility::Host,
            )
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discovery_takes_first_system_directory_and_never_path() {
        let root = Root::new();
        let first = root.tool("usr/bin/ffmpeg", 0o755);
        root.tool("usr/local/bin/ffmpeg", 0o755);
        let found = root.resolve("ffmpeg", None).unwrap();
        assert_eq!(found.path(), first);
        assert_eq!(found.target(), first);
        assert_eq!(found.source(), ExecutableSource::SystemDirectory);
        std::fs::remove_file(&first).unwrap();
        assert_eq!(
            root.resolve("ffmpeg", None).unwrap().path(),
            root.0.join("usr/local/bin/ffmpeg")
        );
        assert!(matches!(
            root.resolve("missing", None),
            Err(SysError::NotFound { .. })
        ));
        for name in ["", ".", "..", "a/b"] {
            assert!(root.resolve(name, None).is_err(), "{name:?}");
        }
    }

    #[test]
    fn bundle_root_accepts_only_the_app_contents_macos_layout() {
        for (executable, expected) in [
            (
                "/Applications/Wallarium.app/Contents/MacOS/wallarium",
                Some("/Applications/Wallarium.app"),
            ),
            (
                "/Users/a/Applications/Sample App.app/Contents/MacOS/x",
                Some("/Users/a/Applications/Sample App.app"),
            ),
            ("/usr/local/bin/wallarium", None),
            ("/Applications/Wallarium.app/Contents/Helpers/x", None),
            ("/Applications/Wallarium/Contents/MacOS/x", None),
            ("/Applications/.app/Contents/MacOS/x", None),
            (
                "/Applications/Wallarium.app/Contents/MacOS/../MacOS/x",
                None,
            ),
            ("Wallarium.app/Contents/MacOS/x", None),
            ("/Contents/MacOS/x", None),
        ] {
            assert_eq!(
                bundle_root(Path::new(executable)),
                expected.map(Path::new),
                "{executable}"
            );
        }
    }

    /// A fake `Wallarium.app` under the test root, anchored like production.
    fn bundle(root: &Root) -> (PathBuf, Trust) {
        let bundle = root.0.join("opt/Wallarium.app");
        for dir in BUNDLE_HELPER_DIRS {
            std::fs::create_dir_all(bundle.join(dir)).unwrap();
        }
        let owner = std::fs::metadata(&root.0).unwrap().uid();
        let trust = Trust {
            anchor: bundle.clone(),
            owners: [0, owner],
            sticky: false,
        };
        (bundle, trust)
    }

    #[test]
    fn bundled_helper_is_found_in_macos_then_helpers_with_bundle_source() {
        let root = Root::new();
        let (bundle, trust) = bundle(&root);
        let helper = root.tool(
            "opt/Wallarium.app/Contents/Helpers/wlr-script-worker",
            0o755,
        );
        let found = verify_bundled_in(&trust, "wlr-script-worker").unwrap();
        assert_eq!(found.path(), helper);
        assert_eq!(found.source(), ExecutableSource::Bundle);
        let main = root.tool("opt/Wallarium.app/Contents/MacOS/wlr-script-worker", 0o755);
        assert_eq!(
            verify_bundled_in(&trust, "wlr-script-worker")
                .unwrap()
                .path(),
            main
        );
        assert!(matches!(
            verify_bundled_in(&trust, "missing"),
            Err(SysError::NotFound { .. })
        ));
        for name in ["", "..", "a/b"] {
            assert!(verify_bundled_in(&trust, name).is_err(), "{name:?}");
        }
        // Above the bundle nothing is checked: a group-writable parent (like
        // /Applications for the admin group) does not refuse the helper.
        std::fs::set_permissions(root.0.join("opt"), std::fs::Permissions::from_mode(0o775))
            .unwrap();
        assert!(verify_bundled_in(&trust, "wlr-script-worker").is_ok());
        drop(bundle);
    }

    #[test]
    fn bundled_helper_refuses_writable_entries_and_links_out_of_the_bundle() {
        let root = Root::new();
        let (bundle, trust) = bundle(&root);
        // The first candidate decides: a writable one is not skipped.
        root.tool("opt/Wallarium.app/Contents/MacOS/wlr-shader-worker", 0o775);
        root.tool(
            "opt/Wallarium.app/Contents/Helpers/wlr-shader-worker",
            0o755,
        );
        assert!(matches!(
            verify_bundled_in(&trust, "wlr-shader-worker"),
            Err(SysError::Untrusted { .. })
        ));
        std::fs::set_permissions(
            bundle.join("Contents/MacOS/wlr-shader-worker"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert!(verify_bundled_in(&trust, "wlr-shader-worker").is_ok());
        // A group-writable directory inside the bundle refuses.
        std::fs::set_permissions(
            bundle.join("Contents"),
            std::fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        assert!(verify_bundled_in(&trust, "wlr-shader-worker").is_err());
        std::fs::set_permissions(
            bundle.join("Contents"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        // So does the bundle directory itself.
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(verify_bundled_in(&trust, "wlr-shader-worker").is_err());
        std::fs::set_permissions(&bundle, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A link leaving the bundle refuses, even to a trusted file.
        let outside = root.tool("usr/bin/wlr-video-tool", 0o755);
        symlink(&outside, bundle.join("Contents/MacOS/wlr-video-tool")).unwrap();
        assert!(matches!(
            verify_bundled_in(&trust, "wlr-video-tool"),
            Err(SysError::Untrusted { .. })
        ));
        symlink(
            "../../../../usr/bin/wlr-video-tool",
            bundle.join("Contents/MacOS/relative"),
        )
        .unwrap();
        assert!(verify_bundled_in(&trust, "relative").is_err());
    }

    #[test]
    fn present_but_untrusted_candidate_is_an_error_not_skipped() {
        let root = Root::new();
        root.tool("usr/bin/ffmpeg", 0o775);
        root.tool("usr/local/bin/ffmpeg", 0o755);
        assert!(matches!(
            root.resolve("ffmpeg", None),
            Err(SysError::Untrusted { .. })
        ));
        root.tool("usr/bin/ffmpeg", 0o644);
        assert!(root.resolve("ffmpeg", None).is_err(), "not executable");
        root.tool("usr/bin/ffmpeg", 0o757);
        assert!(root.resolve("ffmpeg", None).is_err(), "world-writable");
        std::fs::remove_file(root.0.join("usr/bin/ffmpeg")).unwrap();
        std::fs::create_dir(root.0.join("usr/bin/ffmpeg")).unwrap();
        assert!(root.resolve("ffmpeg", None).is_err(), "directory");
    }

    #[test]
    fn writable_directory_on_the_path_is_refused() {
        let root = Root::new();
        root.tool("usr/bin/bwrap", 0o755);
        assert!(root.resolve("bwrap", None).is_ok());
        let dir = root.0.join("usr/bin");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(root.resolve("bwrap", None).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(root.resolve("bwrap", None).is_err());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let usr = root.0.join("usr");
        std::fs::set_permissions(&usr, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(root.resolve("bwrap", None).is_err(), "ancestor directory");
        std::fs::set_permissions(&usr, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn merged_usr_symlinks_resolve_through_trusted_directories_only() {
        let root = Root::new();
        let bash = root.tool("usr/bin/bash", 0o755);
        // /bin -> usr/bin and /usr/bin/sh -> bash, as on merged-/usr systems.
        symlink("usr/bin", root.0.join("bin")).unwrap();
        symlink("bash", root.0.join("usr/bin/sh")).unwrap();
        let sh = root.resolve("sh", None).unwrap();
        assert_eq!(sh.path(), root.0.join("usr/bin/sh"), "spawned as found");
        assert_eq!(sh.target(), bash);
        let explicit = root.resolve("x", Some(&root.0.join("bin/sh"))).unwrap();
        assert_eq!(explicit.target(), bash);
        assert_eq!(
            explicit.source(),
            ExecutableSource::Setting("WLR_TOOL_TEST")
        );
        // A link into a writable directory resolves to an untrusted location.
        let drop_dir = root.0.join("opt/drop");
        std::fs::create_dir(&drop_dir).unwrap();
        std::fs::set_permissions(&drop_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(drop_dir.join("evil"), b"").unwrap();
        std::fs::set_permissions(
            drop_dir.join("evil"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        symlink("../../opt/drop/evil", root.0.join("usr/bin/evil")).unwrap();
        assert!(root.resolve("evil", None).is_err());
        // Escaping the anchor and link loops are refused.
        symlink("../../../../../../etc/passwd", root.0.join("usr/bin/up")).unwrap();
        assert!(root.resolve("up", None).is_err());
        symlink("loop", root.0.join("usr/bin/loop")).unwrap();
        assert!(root.resolve("loop", None).is_err());
        symlink("/etc/passwd", root.0.join("usr/bin/abs")).unwrap();
        assert!(
            root.resolve("abs", None).is_err(),
            "absolute link leaves anchor"
        );
    }

    #[test]
    fn explicit_setting_is_absolute_normal_and_never_falls_back() {
        let root = Root::new();
        root.tool("usr/bin/ffmpeg", 0o755);
        let custom = root.tool("opt/ffmpeg-custom", 0o755);
        assert_eq!(
            root.resolve("ffmpeg", Some(&custom)).unwrap().path(),
            custom
        );
        for bad in ["", "ffmpeg", "relative/ffmpeg"] {
            assert!(matches!(
                root.resolve("ffmpeg", Some(Path::new(bad))),
                Err(SysError::InvalidSetting { .. })
            ));
        }
        let dotted = root.0.join("usr/bin/../bin/ffmpeg");
        assert!(matches!(
            root.resolve("ffmpeg", Some(&dotted)),
            Err(SysError::InvalidSetting { .. })
        ));
        // A configured but missing path does not fall back to /usr/bin.
        assert!(
            root.resolve("ffmpeg", Some(&root.0.join("opt/missing")))
                .is_err()
        );
    }

    #[test]
    fn usr_visibility_confines_the_whole_resolution() {
        let root = Root::new();
        let timeout = root.tool("usr/bin/timeout", 0o755);
        let trust = root.trust();
        assert_eq!(admit(&trust, &timeout, Visibility::Usr).unwrap(), timeout);
        let outside = root.tool("opt/timeout", 0o755);
        assert!(admit(&trust, &outside, Visibility::Usr).is_err());
        symlink("../../opt/timeout", root.0.join("usr/bin/linked")).unwrap();
        assert!(admit(&trust, &root.0.join("usr/bin/linked"), Visibility::Usr).is_err());
        assert!(admit(&trust, &root.0.join("usr/bin/linked"), Visibility::Host).is_ok());
    }

    #[test]
    fn user_trust_crosses_owned_sticky_directories_only() {
        let root = Root::new();
        let shared = root.0.join("opt/shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::create_dir(shared.join("mine")).unwrap();
        let tool = root.tool("opt/shared/mine/launcher", 0o700);
        let user = root.user_trust();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(admit(&user, &tool, Visibility::Host).unwrap(), tool);
        assert!(
            admit(&root.trust(), &tool, Visibility::Host).is_err(),
            "system executables never cross a writable directory"
        );
        // Relative links that climb back through the sticky directory too.
        symlink("../mine/launcher", root.0.join("opt/shared/mine/up")).unwrap();
        assert_eq!(
            admit(&user, &root.0.join("opt/shared/mine/up"), Visibility::Host).unwrap(),
            tool
        );
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            admit(&user, &tool, Visibility::Host).is_err(),
            "writable directory without the sticky bit"
        );
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o720)).unwrap();
        assert!(
            admit(&user, &tool, Visibility::Host).is_err(),
            "group-writable launcher"
        );
        std::fs::set_permissions(shared.join("mine"), std::fs::Permissions::from_mode(0o770))
            .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            admit(&user, &tool, Visibility::Host).is_err(),
            "group-writable launcher directory"
        );
    }

    #[test]
    fn verify_owned_admits_this_users_file_and_refuses_writable_ones() {
        let root = Root::new();
        let launcher = root.tool("opt/launcher", 0o700);
        let user = std::fs::metadata(&root.0).unwrap().uid();
        // The real anchor: the system temporary directory is a root sticky one.
        match TrustedExecutable::verify_owned(&launcher, user) {
            Ok(found) => assert_eq!(found.target(), launcher),
            Err(error) => println!("temporary directory not admissible here: {error}"),
        }
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o722)).unwrap();
        assert!(TrustedExecutable::verify_owned(&launcher, user).is_err());
        assert!(
            TrustedExecutable::verify_owned(&launcher, user.wrapping_add(1)).is_err(),
            "file of another user"
        );
    }

    #[test]
    fn owned_directory_admission_wants_a_protected_directory() {
        let root = Root::new();
        let user = root.user_trust();
        let runtime = root.0.join("opt/runtime");
        std::fs::create_dir(&runtime).unwrap();
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let entry = |path: &Path| admit_entry(&user, path, Visibility::Host, Entry::Directory);
        assert_eq!(entry(&runtime).unwrap(), runtime);
        symlink("runtime", root.0.join("opt/linked")).unwrap();
        assert_eq!(entry(&root.0.join("opt/linked")).unwrap(), runtime);
        let tool = root.tool("opt/tool", 0o700);
        assert!(entry(&tool).is_err(), "a file is not a directory");
        assert!(entry(&root.0.join("opt/missing")).is_err());
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(entry(&runtime).is_err(), "group-writable directory");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(entry(&runtime).is_err(), "a shared sticky directory itself");
        // The real anchor, as `verify_owned`: the system temporary directory.
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = std::fs::metadata(&root.0).unwrap().uid();
        match TrustedExecutable::verify_owned_directory(&runtime, owner) {
            Ok(found) => assert_eq!(found, runtime),
            Err(error) => println!("temporary directory not admissible here: {error}"),
        }
    }

    #[test]
    fn this_host_resolves_the_tools_the_engine_uses() {
        // Not an assertion about other machines: prints what discovery finds here.
        for name in [
            "ffmpeg",
            "ffprobe",
            "bwrap",
            "systemd-run",
            "systemctl",
            "timeout",
            "sh",
        ] {
            match TrustedExecutable::resolve(name, "WLR_TOOL_UNSET_IN_TESTS", Visibility::Host) {
                Ok(found) => println!(
                    "{name}: {} -> {}",
                    found.path().display(),
                    found.target().display()
                ),
                Err(error) => println!("{name}: {error}"),
            }
        }
    }
}

/// Windows fails closed without probing Unix paths. Compiled by the cross
/// check; runs only on Windows.
#[cfg(all(test, not(unix)))]
mod unsupported_tests {
    use super::*;

    #[test]
    fn every_entry_point_is_unsupported() {
        let unsupported = |result: Result<TrustedExecutable, SysError>| {
            matches!(result, Err(SysError::Unsupported(_)))
        };
        assert!(unsupported(TrustedExecutable::resolve(
            "ffmpeg",
            "WLR_TOOL_FFMPEG",
            Visibility::Host
        )));
        assert!(unsupported(TrustedExecutable::verify(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            Visibility::Host
        )));
        assert!(unsupported(TrustedExecutable::verify_owned(
            Path::new(r"C:\Windows\System32\cmd.exe"),
            0
        )));
    }
}
