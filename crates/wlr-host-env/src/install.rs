//! The installation record `install.json`: which service runs the manager and
//! where the installed release keeps its launcher, engine, workers and browser
//! runtime (`docs/behavior/app.md`, "Файл установки").
//!
//! One reader for every consumer (GUI, tray, manager): [`InstallCandidates`]
//! names the per-user file and the read-only system file of a package, picks
//! the first one that exists — whole, never merged (decision `packaging/system-install-json`) — and
//! [`read_install_record`] admits it:
//!
//! - only a regular file, opened without following a symbolic link in its last
//!   component and without blocking on a FIFO; the type is checked on the open
//!   descriptor (`fstat`), so the file read is the file checked;
//! - at most [`MAX_INSTALL_BYTES`], checked from the size before reading and
//!   again while reading;
//! - schema version [`INSTALL_SCHEMA`] only, reported as such before any field;
//! - a JSON object without unknown or repeated keys; every path absolute and
//!   normalized; `service_unit` the service of this OS ([`ServiceNaming`]): a
//!   plain `*.service` systemd unit on Linux, a launchd label on macOS, or
//!   `null`.
//!
//! Per OS: Linux and macOS read the file (macOS has no system file: the
//! system candidate never exists there, decision `platform/macos-launchd-service`).
//! Elsewhere there is no installation file yet: [`read_install_record`]
//! answers [`InstallError::Unsupported`] (the path rules and
//! [`InstallRecord::from_json`] work everywhere).

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use serde::Deserialize;

/// Schema version of `install.json` this build understands.
pub const INSTALL_SCHEMA: u64 = 2;
/// The per-user file under the user's data directory.
pub const USER_INSTALL_FILE: &str = "wallarium/install.json";
/// The read-only file of a package (AUR, deb, rpm), relative to the
/// filesystem root (decision `packaging/system-install-json`). Linux only.
pub const SYSTEM_INSTALL_FILE: &str = "usr/share/wallarium/install.json";
/// Largest installation file read.
pub const MAX_INSTALL_BYTES: u64 = 64 << 10;
/// Longest path accepted in a field.
pub const MAX_PATH_BYTES: usize = 4096;
/// Longest unit name or label accepted (systemd's own limit is 255 bytes).
pub const MAX_UNIT_BYTES: usize = 250;

/// What `service_unit` names on an OS: the service manager that runs the
/// manager there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceNaming {
    /// A systemd user unit, plain `NAME.service` (Linux).
    SystemdUnit,
    /// A launchd job label, reverse-DNS style (macOS): ASCII letters, digits,
    /// `.`, `-`, `_`; the LaunchAgent is `~/Library/LaunchAgents/<label>.plist`.
    LaunchdLabel,
}

impl ServiceNaming {
    /// The naming of the OS this build runs on (systemd elsewhere: no other OS
    /// reads the file yet).
    pub const HOST: Self = if cfg!(target_os = "macos") {
        Self::LaunchdLabel
    } else {
        Self::SystemdUnit
    };

    /// Whether `name` is a valid `service_unit` under this naming.
    pub fn admits(self, name: &str) -> bool {
        match self {
            Self::SystemdUnit => valid_unit(name),
            Self::LaunchdLabel => valid_label(name),
        }
    }

    /// The rule as an error text.
    fn rule(self) -> &'static str {
        match self {
            Self::SystemdUnit => "not a plain NAME.service unit name",
            Self::LaunchdLabel => "not a launchd label (ASCII letters, digits, '.', '-', '_')",
        }
    }
}

/// An admitted `install.json` of schema version 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallRecord {
    service_unit: Option<String>,
    launcher: Option<PathBuf>,
    engine: Option<PathBuf>,
    workers: InstallWorkers,
    cef_runtime: Option<PathBuf>,
}

/// `workers` of an [`InstallRecord`]: the trusted helper binaries of the release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallWorkers {
    shader: Option<PathBuf>,
    script: Option<PathBuf>,
    cef_helper: Option<PathBuf>,
    video_hwdec: Option<PathBuf>,
}

impl InstallRecord {
    /// Admits the bytes of an installation file (no file system access).
    ///
    /// # Errors
    /// [`RecordError`]: not a JSON object, another schema version, an unknown,
    /// repeated, missing or mistyped field, or a field value out of its rules.
    pub fn from_json(bytes: &[u8]) -> Result<Self, RecordError> {
        Self::from_json_as(bytes, ServiceNaming::HOST)
    }

    /// [`Self::from_json`] with `service_unit` checked under `naming` (tests
    /// of another OS's rule).
    fn from_json_as(bytes: &[u8], naming: ServiceNaming) -> Result<Self, RecordError> {
        // The version first, so a newer schema is reported as such and not as
        // unknown or missing fields. `Value` also proves the text is a JSON object:
        // the derived reader below would take an array as a struct.
        let value: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|error| RecordError::Malformed(format!("not JSON: {error}")))?;
        let object = value
            .as_object()
            .ok_or_else(|| RecordError::Malformed("not a JSON object".to_owned()))?;
        let version = object.get("version");
        if version.and_then(serde_json::Value::as_u64) != Some(INSTALL_SCHEMA) {
            return Err(RecordError::UnsupportedVersion {
                found: version.map(serde_json::Value::to_string),
            });
        }
        // Unknown keys before the typed reader: they mean "another installer
        // version", which callers advise on differently from a corrupted file.
        if let Some(field) = unknown_field(object) {
            return Err(RecordError::UnknownField { field });
        }
        // From the bytes again, not from `value`: a map keeps only the last of
        // repeated keys, the derived reader refuses them.
        let raw: RawRecord = serde_json::from_slice(bytes)
            .map_err(|error| RecordError::Malformed(error.to_string()))?;
        let service_unit = string("service_unit", Some(raw.service_unit))?;
        if let Some(unit) = &service_unit
            && !naming.admits(unit)
        {
            return Err(RecordError::InvalidField {
                field: "service_unit",
                reason: format!("{}: {unit:?}", naming.rule()),
            });
        }
        let path = |field, value| absolute(field, string(field, value)?);
        let workers = raw.workers.unwrap_or_default();
        Ok(Self {
            service_unit,
            launcher: path("launcher", raw.launcher)?,
            engine: path("engine", raw.engine)?,
            workers: InstallWorkers {
                shader: path("workers.shader", workers.shader)?,
                script: path("workers.script", workers.script)?,
                cef_helper: path("workers.cef_helper", workers.cef_helper)?,
                video_hwdec: path("workers.video_hwdec", workers.video_hwdec)?,
            },
            cef_runtime: path("cef_runtime", raw.cef_runtime)?,
        })
    }

    /// The service that runs the manager — a systemd user unit on Linux, a
    /// launchd label on macOS ([`ServiceNaming::HOST`]); `None` — installed without one.
    pub fn service_unit(&self) -> Option<&str> {
        self.service_unit.as_deref()
    }

    /// The launcher the unit's `Exec*` point at, if recorded.
    pub fn launcher(&self) -> Option<&Path> {
        self.launcher.as_deref()
    }

    /// The engine binary of the installed release, if recorded.
    pub fn engine(&self) -> Option<&Path> {
        self.engine.as_deref()
    }

    /// The trusted helper binaries; absent `workers` is all `None`.
    pub fn workers(&self) -> &InstallWorkers {
        &self.workers
    }

    /// The browser runtime directory, if recorded.
    pub fn cef_runtime(&self) -> Option<&Path> {
        self.cef_runtime.as_deref()
    }
}

impl InstallWorkers {
    /// `workers.shader`: the Scene shader compiler worker.
    pub fn shader(&self) -> Option<&Path> {
        self.shader.as_deref()
    }

    /// `workers.script`: the SceneScript worker.
    pub fn script(&self) -> Option<&Path> {
        self.script.as_deref()
    }

    /// `workers.cef_helper`: the browser helper.
    pub fn cef_helper(&self) -> Option<&Path> {
        self.cef_helper.as_deref()
    }

    /// `workers.video_hwdec`: the VA-API video decode helper (Linux).
    pub fn video_hwdec(&self) -> Option<&Path> {
        self.video_hwdec.as_deref()
    }
}

/// Why the contents of an installation file were not admitted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RecordError {
    /// `version` is absent or not [`INSTALL_SCHEMA`]; checked before any other field.
    #[error("schema version {} is not supported (needs {INSTALL_SCHEMA})", found.as_deref().unwrap_or("missing"))]
    UnsupportedVersion {
        /// The `version` value as JSON text; `None` when absent.
        found: Option<String>,
    },
    /// A key schema 2 does not have, for example `future` or `workers.extra`:
    /// most likely written by an installer of another version, not corrupted.
    #[error("unknown field `{field}` (not in schema {INSTALL_SCHEMA})")]
    UnknownField {
        /// The key, dotted inside `workers`.
        field: String,
    },
    /// Not JSON, not an object, or a field repeated, missing or mistyped.
    #[error("{0}")]
    Malformed(String),
    /// A field has the right type but breaks its rule.
    #[error("{field}: {reason}")]
    InvalidField {
        /// The field, for example `workers.shader`.
        field: &'static str,
        /// The violated rule.
        reason: String,
    },
}

/// Why no installation record was obtained.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    /// None of the candidate files exists.
    #[error("no install.json (searched: {})", join(searched))]
    NotFound {
        /// The candidates in the order they were tried.
        searched: Vec<PathBuf>,
    },
    /// The file exists but is not a regular file (a symbolic link, FIFO, directory...).
    #[error("{}: not a regular file ({kind})", path.display())]
    NotRegular {
        /// The installation file.
        path: PathBuf,
        /// What it is instead.
        kind: &'static str,
    },
    /// The file is larger than [`MAX_INSTALL_BYTES`].
    #[error("{}: larger than {MAX_INSTALL_BYTES} bytes", path.display())]
    TooLarge {
        /// The installation file.
        path: PathBuf,
    },
    /// The file system refused to open or read the file.
    #[error("{}: {source}", path.display())]
    Io {
        /// The installation file.
        path: PathBuf,
        /// Underlying error.
        source: std::io::Error,
    },
    /// The contents were not admitted.
    #[error("{}: {source}", path.display())]
    Record {
        /// The installation file.
        path: PathBuf,
        /// What is wrong with the contents.
        source: RecordError,
    },
    /// This operating system has no installation file yet.
    #[error("install.json is unsupported on this operating system")]
    Unsupported,
}

impl InstallError {
    /// The file the error is about; `None` for [`Self::NotFound`] and [`Self::Unsupported`].
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::NotRegular { path, .. }
            | Self::TooLarge { path }
            | Self::Io { path, .. }
            | Self::Record { path, .. } => Some(path),
            Self::NotFound { .. } | Self::Unsupported => None,
        }
    }
}

fn join(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Which of the two installation files was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallSource {
    /// The per-user file ([`user_install_file`]).
    User,
    /// The read-only file of a package ([`SYSTEM_INSTALL_FILE`]).
    System,
}

/// The installation file chosen by [`InstallCandidates::select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedInstall {
    /// Which candidate.
    pub source: InstallSource,
    /// Its path, for `status` and diagnostics.
    pub path: PathBuf,
}

/// A chosen and admitted installation file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedInstall {
    /// Which file was taken.
    pub selected: SelectedInstall,
    /// Its contents.
    pub record: InstallRecord,
}

/// The installation files in the order they are tried: the per-user one (when
/// its directory is known), then the system one (decision `packaging/system-install-json`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallCandidates {
    user: Option<PathBuf>,
    system: PathBuf,
}

impl InstallCandidates {
    /// The candidates of this process: [`user_install_file`] from the
    /// environment, and [`SYSTEM_INSTALL_FILE`] under `/`.
    pub fn from_env() -> Self {
        Self::new(
            user_install_file(&|name| std::env::var_os(name)),
            Path::new("/"),
        )
    }

    /// Explicit candidates: the per-user file and the filesystem root the
    /// system file is under (tests and probes substitute both).
    pub fn new(user: Option<PathBuf>, system_root: &Path) -> Self {
        Self {
            user,
            system: system_root.join(SYSTEM_INSTALL_FILE),
        }
    }

    /// The per-user candidate; `None` when its directory is unknown.
    pub fn user(&self) -> Option<&Path> {
        self.user.as_deref()
    }

    /// The system candidate.
    pub fn system(&self) -> &Path {
        &self.system
    }

    /// The first candidate that exists (`lstat`: a symbolic link, even a dangling
    /// one, exists and is refused later, not skipped). Reads nothing.
    ///
    /// # Errors
    /// [`InstallError::NotFound`] when neither exists.
    pub fn select(&self) -> Result<SelectedInstall, InstallError> {
        let candidates = self
            .user
            .iter()
            .map(|path| (InstallSource::User, path))
            .chain([(InstallSource::System, &self.system)]);
        for (source, path) in candidates {
            match std::fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                // Any other answer, an error included, means "here": the read
                // reports it with this path instead of silently trying the next.
                _ => {
                    return Ok(SelectedInstall {
                        source,
                        path: path.clone(),
                    });
                }
            }
        }
        Err(InstallError::NotFound {
            searched: self.user.iter().chain([&self.system]).cloned().collect(),
        })
    }

    /// [`Self::select`], then [`read_install_record`] of that file only: a file
    /// that exists but is not admitted is the answer, the next one is not tried.
    ///
    /// # Errors
    /// [`InstallError::NotFound`], or the error of the chosen file.
    pub fn load(&self) -> Result<LoadedInstall, InstallError> {
        let selected = self.select()?;
        let record = read_install_record(&selected.path)?;
        Ok(LoadedInstall { selected, record })
    }
}

/// `$XDG_DATA_HOME/wallarium/install.json`, with `$HOME/.local/share`
/// when `XDG_DATA_HOME` is unset or not absolute; `None` without an absolute
/// `HOME` then. Variables are read through `var`.
pub fn user_install_file(var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let absolute = |name: &str| {
        var(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    let data = absolute("XDG_DATA_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/share")))?;
    Some(data.join(USER_INSTALL_FILE))
}

/// Opens, checks and admits one installation file (rules in the module documentation).
///
/// # Errors
/// [`InstallError::Io`] (including a missing file), [`InstallError::NotRegular`],
/// [`InstallError::TooLarge`], [`InstallError::Record`]; outside Linux and
/// macOS [`InstallError::Unsupported`].
pub fn read_install_record(path: &Path) -> Result<InstallRecord, InstallError> {
    let bytes = read_bounded(path)?;
    InstallRecord::from_json(&bytes).map_err(|source| InstallError::Record {
        path: path.to_owned(),
        source,
    })
}

// Unix: the same flags and checks on Linux and macOS (rustix maps both).
#[cfg(unix)]
fn read_bounded(path: &Path) -> Result<Vec<u8>, InstallError> {
    use rustix::fs::{FileType, Mode, OFlags};
    use std::io::Read;

    let io = |source: std::io::Error| InstallError::Io {
        path: path.to_owned(),
        source,
    };
    // NOFOLLOW: a symbolic link as the last component is ELOOP, not followed.
    // NONBLOCK: a FIFO opens at once instead of waiting for a writer; it is
    // then refused by its type. It changes nothing for a regular file.
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(|errno| {
        if errno == rustix::io::Errno::LOOP {
            InstallError::NotRegular {
                path: path.to_owned(),
                kind: "symbolic link",
            }
        } else {
            io(errno.into())
        }
    })?;
    let stat = rustix::fs::fstat(&fd).map_err(|errno| io(errno.into()))?;
    let kind = match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => None,
        FileType::Directory => Some("directory"),
        FileType::Symlink => Some("symbolic link"),
        FileType::Fifo => Some("FIFO"),
        FileType::Socket => Some("socket"),
        FileType::CharacterDevice => Some("character device"),
        FileType::BlockDevice => Some("block device"),
        FileType::Unknown => Some("unknown file type"),
    };
    if let Some(kind) = kind {
        return Err(InstallError::NotRegular {
            path: path.to_owned(),
            kind,
        });
    }
    let too_large = || InstallError::TooLarge {
        path: path.to_owned(),
    };
    let size = u64::try_from(stat.st_size).map_err(|_| too_large())?;
    if size > MAX_INSTALL_BYTES {
        return Err(too_large());
    }
    // The size may change after fstat: the read stops one byte past the limit.
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    std::fs::File::from(fd)
        .take(MAX_INSTALL_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() as u64 > MAX_INSTALL_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_bounded(_path: &Path) -> Result<Vec<u8>, InstallError> {
    Err(InstallError::Unsupported)
}

/// A unit name systemd accepts as a plain `NAME.service` (no template, no option).
fn valid_unit(unit: &str) -> bool {
    let Some(stem) = unit.strip_suffix(".service") else {
        return false;
    };
    unit.len() <= MAX_UNIT_BYTES
        && !stem.is_empty()
        && !stem.starts_with('-')
        && !stem.ends_with('@')
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b":_.-@".contains(&b))
}

/// A launchd label safe as a job name and as a file name: 1..=[`MAX_UNIT_BYTES`]
/// of ASCII letters, digits, `.`, `-`, `_`; not starting with `.` or `-`, no
/// `..` (it becomes `<label>.plist` in `~/Library/LaunchAgents`, so it never
/// names a path outside it, and `launchctl` never takes it for an option).
fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= MAX_UNIT_BYTES
        && !label.starts_with(['.', '-'])
        && !label.contains("..")
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

/// `value` as a path when absolute and normalized: no empty, `.` or `..`
/// component, no NUL, not `/` itself, at most [`MAX_PATH_BYTES`].
fn absolute(field: &'static str, value: Option<String>) -> Result<Option<PathBuf>, RecordError> {
    let Some(text) = value else {
        return Ok(None);
    };
    let normal = text.len() <= MAX_PATH_BYTES
        && !text.contains('\0')
        && text.len() > 1
        && text
            .strip_prefix('/')
            .is_some_and(|rest| rest.split('/').all(|part| !matches!(part, "" | "." | "..")));
    if normal {
        Ok(Some(PathBuf::from(text)))
    } else {
        Err(RecordError::InvalidField {
            field,
            reason: format!("needs an absolute normalized path, got {text:?}"),
        })
    }
}

/// `value` when a string; `None` when absent or `null`.
fn string(field: &str, value: Option<serde_json::Value>) -> Result<Option<String>, RecordError> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(RecordError::Malformed(format!(
            "{field}: needs a string or null, got {other}"
        ))),
    }
}

const RECORD_KEYS: [&str; 6] = [
    "version",
    "service_unit",
    "launcher",
    "engine",
    "workers",
    "cef_runtime",
];
const WORKER_KEYS: [&str; 4] = ["shader", "script", "cef_helper", "video_hwdec"];

/// The first key (in key order) that schema 2 does not have; inside
/// `workers` it is dotted. Must match [`RawRecord`] and [`RawWorkers`].
fn unknown_field(object: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(key) = object
        .keys()
        .find(|key| !RECORD_KEYS.contains(&key.as_str()))
    {
        return Some(key.clone());
    }
    object
        .get("workers")
        .and_then(serde_json::Value::as_object)?
        .keys()
        .find(|key| !WORKER_KEYS.contains(&key.as_str()))
        .map(|key| format!("workers.{key}"))
}

/// Schema version 2 as written: which keys exist, each at most once. Values
/// are typed by hand afterwards, so a type error names its field (serde's
/// messages do not). `service_unit` must be present (`null` states "no
/// service"); for the other optional fields `null` and absence are the same.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecord {
    #[serde(rename = "version")]
    _version: serde_json::Value,
    service_unit: serde_json::Value,
    #[serde(default)]
    launcher: Option<serde_json::Value>,
    #[serde(default)]
    engine: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "object")]
    workers: Option<RawWorkers>,
    #[serde(default)]
    cef_runtime: Option<serde_json::Value>,
}

/// `workers`, or `null`, as a JSON object only: a derived struct would also
/// take an array (`[]` read as "no workers"). The map is handed to the derived
/// reader, which still refuses unknown and repeated keys.
fn object<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<RawWorkers>, D::Error> {
    struct Object;
    impl<'de> serde::de::Visitor<'de> for Object {
        type Value = Option<RawWorkers>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("workers as an object or null")
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            RawWorkers::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
    }
    d.deserialize_any(Object)
}

/// `workers`; the container name is what a type error calls it.
#[derive(Default, Deserialize)]
#[serde(rename = "workers", deny_unknown_fields)]
struct RawWorkers {
    #[serde(default)]
    shader: Option<serde_json::Value>,
    #[serde(default)]
    script: Option<serde_json::Value>,
    #[serde(default)]
    cef_helper: Option<serde_json::Value>,
    #[serde(default)]
    video_hwdec: Option<serde_json::Value>,
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    const VALID: &str = r#"{"version":2,"service_unit":"wallarium.service"}"#;

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wlr-host-env-install-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn write(&self, relative: &str, text: &str) -> PathBuf {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            path
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn record_error(text: &str) -> RecordError {
        InstallRecord::from_json(text.as_bytes()).expect_err(text)
    }

    #[test]
    fn a_full_record_is_admitted() {
        let record = InstallRecord::from_json(
            br#"{"version":2,"service_unit":"wallarium@main.service",
                 "launcher":"/h/.local/bin/s","engine":"/r/bin/e",
                 "workers":{"shader":"/r/bin/sh","script":"/r/bin/sc","cef_helper":"/r/bin/h",
                            "video_hwdec":"/r/bin/v"},
                 "cef_runtime":"/opt/cef"}"#,
        )
        .unwrap();
        assert_eq!(record.service_unit(), Some("wallarium@main.service"));
        assert_eq!(record.launcher(), Some(Path::new("/h/.local/bin/s")));
        assert_eq!(record.engine(), Some(Path::new("/r/bin/e")));
        assert_eq!(record.workers().shader(), Some(Path::new("/r/bin/sh")));
        assert_eq!(record.workers().script(), Some(Path::new("/r/bin/sc")));
        assert_eq!(record.workers().cef_helper(), Some(Path::new("/r/bin/h")));
        assert_eq!(record.workers().video_hwdec(), Some(Path::new("/r/bin/v")));
        assert_eq!(record.cef_runtime(), Some(Path::new("/opt/cef")));

        let minimal = InstallRecord::from_json(
            br#"{"version":2,"service_unit":null,"engine":null,"workers":{"shader":null}}"#,
        )
        .unwrap();
        assert_eq!(minimal.service_unit(), None);
        assert_eq!(minimal.engine(), None);
        assert_eq!(minimal.workers(), &InstallWorkers::default());
        let null_workers =
            InstallRecord::from_json(br#"{"version":2,"service_unit":null,"workers":null}"#)
                .unwrap();
        assert_eq!(null_workers.workers(), &InstallWorkers::default());
    }

    #[test]
    fn an_unknown_or_missing_version_is_refused_before_fields() {
        for (text, found) in [
            (r#"{"version":1,"future":1}"#, Some("1")),
            (r#"{"version":"2","service_unit":null}"#, Some("\"2\"")),
            (r#"{"version":2.0,"service_unit":null}"#, Some("2.0")),
            (r#"{"service_unit":null}"#, None),
        ] {
            assert_eq!(
                record_error(text),
                RecordError::UnsupportedVersion {
                    found: found.map(str::to_owned)
                },
                "{text}"
            );
        }
        assert!(
            record_error(r#"{"version":1}"#)
                .to_string()
                .contains("schema version 1 is not supported (needs 2)")
        );
    }

    #[test]
    fn unknown_and_repeated_fields_are_refused() {
        for (text, field) in [
            (r#"{"version":2,"service_unit":null,"future":1}"#, "future"),
            (
                r#"{"version":2,"service_unit":null,"workers":{"extra":"/a"}}"#,
                "workers.extra",
            ),
        ] {
            match record_error(text) {
                RecordError::UnknownField { field: found } => assert_eq!(found, field, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
        }
        for text in [
            r#"{"version":2,"service_unit":null,"workers":{"shader":"/a","shader":"/b"}}"#,
            r#"{"version":2,"version":2,"service_unit":null}"#,
        ] {
            assert!(
                matches!(record_error(text), RecordError::Malformed(_)),
                "{text}"
            );
        }
        assert!(
            record_error(r#"{"version":2,"service_unit":null,"future":1}"#)
                .to_string()
                .contains("future")
        );
    }

    #[test]
    fn malformed_fields_are_refused() {
        for (text, needle) in [
            ("[", "not JSON"),
            ("[1,null,0]", "not a JSON object"),
            (r#"{"version":2}"#, "service_unit"),
            (
                r#"{"version":2,"service_unit":null,"workers":[]}"#,
                "workers",
            ),
            (
                r#"{"version":2,"service_unit":null,"workers":"x"}"#,
                "workers",
            ),
            (r#"{"version":2,"service_unit":null,"engine":1}"#, "engine"),
        ] {
            let error = record_error(text);
            assert!(
                matches!(error, RecordError::Malformed(_)),
                "{text}: {error:?}"
            );
            assert!(error.to_string().contains(needle), "{text}: {error}");
        }
    }

    #[test]
    fn field_rules_are_checked() {
        for unit in [
            "a.timer",
            "-a.service",
            "a@.service",
            "a b.service",
            "../a.service",
            ".service",
        ] {
            let text = format!(r#"{{"version":2,"service_unit":"{unit}"}}"#);
            assert!(
                matches!(
                    record_error(&text),
                    RecordError::InvalidField {
                        field: "service_unit",
                        ..
                    }
                ),
                "{unit}"
            );
        }
        let long = format!(
            r#"{{"version":2,"service_unit":"{}.service"}}"#,
            "a".repeat(MAX_UNIT_BYTES)
        );
        assert!(matches!(
            record_error(&long),
            RecordError::InvalidField {
                field: "service_unit",
                ..
            }
        ));
        for (key, field) in [
            ("launcher", "launcher"),
            ("engine", "engine"),
            ("cef_runtime", "cef_runtime"),
        ] {
            for bad in [
                "bin/x",
                "/a/../b",
                "/a//b",
                "/a/./b",
                "/",
                "/a/",
                "/a\\u0000b",
            ] {
                let text = format!(r#"{{"version":2,"service_unit":null,"{key}":"{bad}"}}"#);
                let error = record_error(&text);
                assert!(
                    matches!(error, RecordError::InvalidField { field: f, .. } if f == field),
                    "{key}={bad}: {error:?}"
                );
            }
        }
        for (key, field) in [
            ("shader", "workers.shader"),
            ("script", "workers.script"),
            ("cef_helper", "workers.cef_helper"),
            ("video_hwdec", "workers.video_hwdec"),
        ] {
            let text =
                format!(r#"{{"version":2,"service_unit":null,"workers":{{"{key}":"rel"}}}}"#);
            let error = record_error(&text);
            assert!(
                matches!(error, RecordError::InvalidField { field: f, .. } if f == field),
                "{key}: {error:?}"
            );
        }
        let long_path = format!("/{}", "a".repeat(MAX_PATH_BYTES));
        let text = format!(r#"{{"version":2,"service_unit":null,"engine":"{long_path}"}}"#);
        assert!(matches!(
            record_error(&text),
            RecordError::InvalidField {
                field: "engine",
                ..
            }
        ));
    }

    #[test]
    fn a_regular_file_is_read() {
        let dir = Dir::new();
        let path = dir.write("install.json", VALID);
        let record = read_install_record(&path).unwrap();
        assert_eq!(record.service_unit(), Some("wallarium.service"));
        let broken = dir.write("broken.json", r#"{"version":3}"#);
        let error = read_install_record(&broken).unwrap_err();
        assert!(
            matches!(
                &error,
                InstallError::Record {
                    source: RecordError::UnsupportedVersion { .. },
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(error.path(), Some(broken.as_path()));
        assert!(error.to_string().contains("broken.json"), "{error}");
    }

    #[test]
    fn an_oversized_file_is_refused() {
        let dir = Dir::new();
        let exact = dir.write(
            "exact.json",
            &format!(
                "{VALID}{}",
                " ".repeat(MAX_INSTALL_BYTES as usize - VALID.len())
            ),
        );
        read_install_record(&exact).expect("exactly the limit is admitted");
        let big = dir.write(
            "big.json",
            &format!(
                "{VALID}{}",
                " ".repeat(MAX_INSTALL_BYTES as usize - VALID.len() + 1)
            ),
        );
        assert!(matches!(
            read_install_record(&big),
            Err(InstallError::TooLarge { .. })
        ));
    }

    #[test]
    fn a_symlink_fifo_or_directory_is_refused() {
        let dir = Dir::new();
        let target = dir.write("target.json", VALID);
        let link = dir.0.join("link.json");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            read_install_record(&link),
            Err(InstallError::NotRegular {
                kind: "symbolic link",
                ..
            })
        ));
        let fifo = dir.0.join("fifo.json");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap();
        // Would block forever if opened for reading without O_NONBLOCK.
        assert!(matches!(
            read_install_record(&fifo),
            Err(InstallError::NotRegular { kind: "FIFO", .. })
        ));
        assert!(matches!(
            read_install_record(&dir.0),
            Err(InstallError::NotRegular {
                kind: "directory",
                ..
            })
        ));
        assert!(matches!(
            read_install_record(&dir.0.join("absent.json")),
            Err(InstallError::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn the_user_file_wins_whole_over_the_system_file() {
        let dir = Dir::new();
        let root = dir.0.join("root");
        let user = dir.0.join("data/wallarium/install.json");
        let candidates = InstallCandidates::new(Some(user.clone()), &root);
        assert_eq!(candidates.system(), root.join(SYSTEM_INSTALL_FILE));

        let error = candidates.load().unwrap_err();
        match &error {
            InstallError::NotFound { searched } => {
                assert_eq!(searched, &[user.clone(), root.join(SYSTEM_INSTALL_FILE)]);
            }
            other => panic!("{other:?}"),
        }

        let system = dir.write(
            "root/usr/share/wallarium/install.json",
            r#"{"version":2,"service_unit":"system.service","engine":"/usr/lib/e"}"#,
        );
        let loaded = candidates.load().unwrap();
        assert_eq!(
            loaded.selected,
            SelectedInstall {
                source: InstallSource::System,
                path: system
            }
        );
        assert_eq!(loaded.record.service_unit(), Some("system.service"));

        dir.write("data/wallarium/install.json", VALID);
        let loaded = candidates.load().unwrap();
        assert_eq!(
            loaded.selected,
            SelectedInstall {
                source: InstallSource::User,
                path: user.clone()
            }
        );
        // Whole file, no merge: the system engine does not fill the user's gap.
        assert_eq!(loaded.record.engine(), None);
        assert_eq!(candidates.select().unwrap().source, InstallSource::User);

        // A broken user file is the answer; the system file is not tried.
        dir.write("data/wallarium/install.json", r#"{"version":3}"#);
        let error = candidates.load().unwrap_err();
        assert_eq!(error.path(), Some(user.as_path()));

        // So is a user symlink, even a dangling one.
        std::fs::remove_file(&user).unwrap();
        symlink(dir.0.join("nowhere"), &user).unwrap();
        assert_eq!(candidates.select().unwrap().source, InstallSource::User);
        assert!(matches!(
            candidates.load(),
            Err(InstallError::NotRegular { .. })
        ));

        // Without a user directory only the system file is tried.
        let system_only = InstallCandidates::new(None, &root);
        assert_eq!(system_only.select().unwrap().source, InstallSource::System);
    }

    #[test]
    fn the_user_file_is_under_the_xdg_data_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            user_install_file(&env(&[("XDG_DATA_HOME", "/x"), ("HOME", "/h")])),
            Some(PathBuf::from("/x/wallarium/install.json"))
        );
        assert_eq!(
            user_install_file(&env(&[("XDG_DATA_HOME", "rel"), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share/wallarium/install.json"))
        );
        assert_eq!(
            user_install_file(&env(&[("XDG_DATA_HOME", ""), ("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share/wallarium/install.json"))
        );
        assert_eq!(user_install_file(&env(&[("HOME", "h")])), None);
        assert_eq!(user_install_file(&env(&[])), None);
    }
}

/// `service_unit` under each OS's naming; pure, so it runs on every OS.
#[cfg(test)]
mod naming_tests {
    use super::*;

    fn unit_error(text: &str, naming: ServiceNaming) -> Option<RecordError> {
        let json = format!(r#"{{"version":2,"service_unit":"{text}"}}"#);
        InstallRecord::from_json_as(json.as_bytes(), naming).err()
    }

    #[test]
    fn a_launchd_label_is_admitted_only_under_launchd_naming() {
        for label in ["local.wallarium.manager", "wallarium", "a_b.c-d", "x"] {
            assert_eq!(
                unit_error(label, ServiceNaming::LaunchdLabel),
                None,
                "{label}"
            );
            assert!(ServiceNaming::LaunchdLabel.admits(label), "{label}");
        }
        // A label is not a systemd unit, and a unit with `@` or `:` is not a label.
        assert!(unit_error("local.wallarium.manager", ServiceNaming::SystemdUnit).is_some());
        assert!(unit_error("wallarium@main.service", ServiceNaming::LaunchdLabel).is_some());
        assert_eq!(
            unit_error("wallarium.service", ServiceNaming::SystemdUnit),
            None
        );
    }

    /// The label becomes `<label>.plist` beside other agents and an argument of
    /// `launchctl`: nothing that leaves the directory or reads as an option.
    #[test]
    fn a_launchd_label_never_names_a_path_or_an_option() {
        let long = "a".repeat(MAX_UNIT_BYTES + 1);
        for label in [
            "", "../evil", "a/b", "..", "a..b", ".hidden", "-h", "a b", "a\nb", "ä.b", &long,
        ] {
            assert!(!ServiceNaming::LaunchdLabel.admits(label), "{label:?}");
        }
        let json = r#"{"version":2,"service_unit":"a/b"}"#;
        match InstallRecord::from_json_as(json.as_bytes(), ServiceNaming::LaunchdLabel) {
            Err(RecordError::InvalidField { field, reason }) => {
                assert_eq!(field, "service_unit");
                assert!(reason.contains("launchd label"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_host_naming_follows_the_os() {
        let expected = if cfg!(target_os = "macos") {
            ServiceNaming::LaunchdLabel
        } else {
            ServiceNaming::SystemdUnit
        };
        assert_eq!(ServiceNaming::HOST, expected);
    }
}
