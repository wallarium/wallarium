//! Trusted helper paths of the installation (decisions `packaging/worker-paths-install-property`, `packaging/untrusted-path-type-unavailable`).
//!
//! The shader and SceneScript workers, the browser helper and its runtime and
//! the VA-API decode helper are a property of the installed engine, not of an
//! assignment: the manager
//! reads them once at `serve` from `install.json`, found by the rule of
//! platform decision `packaging/system-install-json` (the user's file whole, else the system one; never
//! merged), and admits each path by the trust rules of `wlr-host-env`
//! (decision `platform/trusted-external-tool`, `verify_owned`). A kind whose paths are missing or refused
//! is unavailable, and so is Web with a runtime of another CEF build (decision
//! `packaging/cef-build-checked-at-admission`): its assignments are refused `preflight-failed` with the
//! reason, and `status.installation` names the code and the file. Video is
//! always available: the decode helper (`workers.video_hwdec`, decision
//! `video/vaapi-helper-install-binary`) is optional, and without it Video
//! decodes on the CPU; the journal line at `serve` says why it is missing.
//!
//! The file is chosen and read by `wlr_host_env` ([`InstallCandidates`],
//! decision `packaging/install-record-shared-reader`): a found file that is
//! not admitted — not a regular file, over 64 KiB, another schema version, an
//! unknown, repeated or mistyped key, a relative path — makes Scene and Web
//! `install-file-invalid` with the reader's reason, and the next candidate is
//! not tried (decision `packaging/manager-install-error-codes`).

use std::path::{Path, PathBuf};

#[path = "manager_cef_runtime.rs"]
mod cef_runtime;

use crate::shader_cache::WorkerIdentity;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use wlr_content::ProjectKind;
use wlr_control::protocol::{InstallationStatus, KindStatus, UnavailableCode};
use wlr_host_env::{
    InstallCandidates, InstallError, InstallRecord, MAX_PATH_BYTES, SysError, TrustedExecutable,
};

/// Why a kind cannot start, for `status` and refusals.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Unavailable {
    pub(crate) code: UnavailableCode,
    pub(crate) reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScenePaths {
    shader: PathBuf,
    /// The shader worker's file and content hash: the engine of the scene
    /// disk cache. `None` turns the cache off, nothing else.
    shader_identity: Option<WorkerIdentity>,
    script: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WebPaths {
    helper: PathBuf,
    runtime: PathBuf,
}

/// The installation as the manager admitted it at `serve`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Installation {
    source: Option<PathBuf>,
    scene: Result<ScenePaths, Unavailable>,
    web: Result<WebPaths, Unavailable>,
    /// The VA-API decode helper of Video; its absence only moves Video to
    /// the CPU, so it never makes a kind unavailable.
    video_hwdec: Result<PathBuf, Unavailable>,
}

impl Installation {
    /// Returns the shader worker path from the admitted Scene installation.
    pub(crate) fn shader_worker(&self) -> Option<&Path> {
        self.scene.as_ref().ok().map(|paths| paths.shader.as_path())
    }

    /// The installation of this user: `$XDG_DATA_HOME` (absolute) or
    /// `~/.local/share`, then `/usr/share`; paths admitted for the effective user.
    pub(crate) fn locate() -> Self {
        Self::locate_in(
            &InstallCandidates::from_env(),
            rustix::process::geteuid().as_raw(),
        )
    }

    /// [`Self::locate`] with explicit candidates (tests and probes).
    pub(crate) fn locate_in(candidates: &InstallCandidates, uid: u32) -> Self {
        match candidates.load() {
            Ok(loaded) => Self::admit(&loaded.selected.path, &loaded.record, uid),
            Err(error) => Self::whole(error.path().map(Path::to_owned), unreadable(&error)),
        }
    }

    /// One admitted record of the file at `path`: its helper paths admitted for `uid`.
    fn admit(path: &Path, record: &InstallRecord, uid: u32) -> Self {
        let file = path.display();
        let executable = |key: &str, value: Option<&Path>| -> Result<PathBuf, Unavailable> {
            let value = value.ok_or_else(|| Unavailable {
                code: UnavailableCode::PathMissing,
                reason: format!("{file}: no {key}"),
            })?;
            TrustedExecutable::verify_owned(value, uid)
                .map(|found| found.path().to_owned())
                .map_err(|error| refused(&file, key, &error))
        };
        let workers = record.workers();
        let scene = executable("workers.shader", workers.shader()).and_then(|shader| {
            Ok(ScenePaths {
                shader_identity: shader_identity(&shader),
                shader,
                script: executable("workers.script", workers.script())?,
            })
        });
        let web = executable("workers.cef_helper", workers.cef_helper()).and_then(|helper| {
            let runtime = record.cef_runtime().ok_or_else(|| {
                needs_cef(Unavailable {
                    code: UnavailableCode::RuntimeMissing,
                    reason: format!("{file}: no cef_runtime"),
                })
            })?;
            TrustedExecutable::verify_owned_directory(runtime, uid)
                .map_err(|error| {
                    let why = refused(&file, "cef_runtime", &error);
                    match why.code {
                        UnavailableCode::NotFound => Unavailable {
                            code: UnavailableCode::RuntimeMissing,
                            ..why
                        },
                        _ => why,
                    }
                })
                .and_then(|_| cef_build(&file, runtime))
                .map_err(needs_cef)?;
            Ok(WebPaths {
                helper,
                runtime: runtime.to_owned(),
            })
        });
        let video_hwdec = executable("workers.video_hwdec", workers.video_hwdec());
        Self {
            source: Some(path.to_owned()),
            scene,
            web,
            video_hwdec,
        }
    }

    fn whole(source: Option<PathBuf>, why: Unavailable) -> Self {
        Self {
            source,
            scene: Err(why.clone()),
            web: Err(why.clone()),
            video_hwdec: Err(why),
        }
    }

    /// No installation: Scene and Web unavailable. The state of a `Server`
    /// until `serve` locates the real one.
    pub(crate) fn unconfigured() -> Self {
        Self::whole(
            None,
            Unavailable {
                code: UnavailableCode::NoInstallFile,
                reason: "installation not located yet".into(),
            },
        )
    }

    /// Fixed paths without admission, for CPU tests of the manager.
    #[cfg(test)]
    pub(crate) fn fixture(root: &Path) -> Self {
        Self {
            source: Some(root.join("install.json")),
            scene: Ok(ScenePaths {
                shader: root.join("bin/wlr-shader-worker"),
                shader_identity: None,
                script: root.join("bin/wlr-script-worker"),
            }),
            web: Ok(WebPaths {
                helper: root.join("bin/wlr-cef-helper"),
                runtime: root.join("cef"),
            }),
            video_hwdec: Ok(root.join("bin/wlr-video-hwdec")),
        }
    }

    /// Whether wallpapers of `kind` can start; why not.
    pub(crate) fn check(&self, kind: ProjectKind) -> Result<(), Unavailable> {
        match kind {
            ProjectKind::Scene => self.scene.as_ref().map(drop).map_err(Clone::clone),
            ProjectKind::Web => self.web.as_ref().map(drop).map_err(Clone::clone),
            // Video, and any later kind, needs no helper of the installation:
            // without its decode helper Video decodes on the CPU.
            _ => Ok(()),
        }
    }

    /// The refusal text of an unavailable `kind`.
    pub(crate) fn refusal(kind: ProjectKind, why: &Unavailable) -> String {
        format!(
            "{} wallpapers are unavailable ({}): {}",
            kind_name(kind),
            code_name(why.code),
            why.reason
        )
    }

    /// A Video worker gets the hardware decode helper: it does not decode in
    /// software.
    pub(crate) fn video_hwdec_available(&self) -> bool {
        self.video_hwdec.is_ok()
    }

    /// The helper paths a worker of `kind` gets in its bootstrap message
    /// (`WorkerPaths`); empty for a kind without helpers or when unavailable.
    pub(crate) fn bootstrap(&self, kind: Option<ProjectKind>) -> Value {
        let text = |path: &Path| path.to_str().map(str::to_owned);
        match kind {
            Some(ProjectKind::Scene) => match &self.scene {
                Ok(scene) => {
                    let mut paths = json!({"shader_worker":text(&scene.shader),
                        "script_worker":text(&scene.script)});
                    if let Some(identity) = &scene.shader_identity {
                        paths["shader_worker_identity"] = identity.to_string().into();
                    }
                    paths
                }
                Err(_) => json!({}),
            },
            Some(ProjectKind::Web) => match &self.web {
                Ok(web) => json!({"web_helper":text(&web.helper),"web_runtime":text(&web.runtime)}),
                Err(_) => json!({}),
            },
            Some(ProjectKind::Video) => match &self.video_hwdec {
                Ok(helper) => json!({"video_hwdec":text(helper)}),
                Err(_) => json!({}),
            },
            _ => json!({}),
        }
    }

    /// `status.installation`.
    pub(crate) fn status(&self) -> InstallationStatus {
        let kind = |result: Result<(), &Unavailable>| match result {
            Ok(()) => KindStatus {
                available: true,
                code: None,
                reason: None,
            },
            Err(why) => KindStatus {
                available: false,
                code: Some(why.code),
                reason: Some(why.reason.clone()),
            },
        };
        InstallationStatus {
            source: self.source.as_ref().map(|path| path.display().to_string()),
            scene: kind(self.scene.as_ref().map(drop)),
            web: kind(self.web.as_ref().map(drop)),
        }
    }

    /// One journal line at `serve`. `video-hwdec unavailable` means Video
    /// decodes on the CPU, not that Video is unavailable.
    pub(crate) fn summary(&self) -> String {
        let kind = |name: &str, result: Result<(), &Unavailable>| match result {
            Ok(()) => format!("{name} available"),
            Err(why) => format!(
                "{name} unavailable ({}): {}",
                code_name(why.code),
                why.reason
            ),
        };
        format!(
            "manager: installation {}: {}; {}; {}",
            self.source
                .as_ref()
                .map_or_else(|| "none".to_owned(), |path| path.display().to_string()),
            kind("scene", self.scene.as_ref().map(drop)),
            kind("web", self.web.as_ref().map(drop)),
            kind("video-hwdec", self.video_hwdec.as_ref().map(drop))
        )
    }
}

/// Trusted helper paths a manager worker received with its bootstrap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkerPaths {
    pub(crate) shader_worker: Option<PathBuf>,
    pub(crate) shader_worker_identity: Option<WorkerIdentity>,
    pub(crate) script_worker: Option<PathBuf>,
    pub(crate) web_helper: Option<PathBuf>,
    pub(crate) web_runtime: Option<PathBuf>,
    pub(crate) video_hwdec: Option<PathBuf>,
}

impl WorkerPaths {
    /// From `input["installation"]` of the bootstrap: absolute paths the
    /// manager admitted; an absent object carries none.
    pub(crate) fn from_bootstrap(value: &Value) -> Result<Self> {
        let fields = match value {
            Value::Null => return Ok(Self::default()),
            Value::Object(fields) => fields,
            _ => anyhow::bail!("worker installation paths must be an object"),
        };
        let path = |key: &str| -> Result<Option<PathBuf>> {
            fields
                .get(key)
                .map(|value| {
                    let text = value
                        .as_str()
                        .with_context(|| format!("worker {key} must be a string"))?;
                    ensure!(
                        normal_absolute(text),
                        "worker {key} must be an absolute normalized path"
                    );
                    Ok(PathBuf::from(text))
                })
                .transpose()
        };
        ensure!(
            fields.keys().all(|key| matches!(
                key.as_str(),
                "shader_worker"
                    | "shader_worker_identity"
                    | "script_worker"
                    | "web_helper"
                    | "web_runtime"
                    | "video_hwdec"
            )),
            "unknown worker installation path"
        );
        let shader_worker_identity = fields
            .get("shader_worker_identity")
            .map(|value| {
                value
                    .as_str()
                    .context("worker shader_worker_identity must be a string")?
                    .parse()
                    .map_err(anyhow::Error::msg)
            })
            .transpose()?;
        ensure!(
            shader_worker_identity.is_none() || fields.contains_key("shader_worker"),
            "worker shader_worker_identity without shader_worker"
        );
        Ok(Self {
            shader_worker: path("shader_worker")?,
            shader_worker_identity,
            script_worker: path("script_worker")?,
            web_helper: path("web_helper")?,
            web_runtime: path("web_runtime")?,
            video_hwdec: path("video_hwdec")?,
        })
    }
}

/// The identity of the admitted shader worker at `path`, hashed once per
/// `serve`. A failure only turns the scene disk cache off (journaled).
fn shader_identity(path: &Path) -> Option<WorkerIdentity> {
    crate::trusted_worker::Executable::open(path)
        .and_then(|executable| Ok(WorkerIdentity::of(&executable)?))
        .inspect_err(|error| {
            eprintln!("manager: scene disk cache off: shader worker identity: {error:#}");
        })
        .ok()
}

/// An absolute path without empty, `.` or `..` components and without NUL.
fn normal_absolute(path: &str) -> bool {
    path.len() <= MAX_PATH_BYTES
        && !path.contains('\0')
        && path.starts_with('/')
        && path != "/"
        && path[1..]
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

/// Why no record was obtained, as the code `status.installation` names
/// (decision `packaging/manager-install-error-codes`).
fn unreadable(error: &InstallError) -> Unavailable {
    let code = match error {
        InstallError::NotFound { .. } | InstallError::Unsupported => UnavailableCode::NoInstallFile,
        InstallError::NotRegular { .. }
        | InstallError::TooLarge { .. }
        | InstallError::Io { .. }
        | InstallError::Record { .. } => UnavailableCode::InstallFileInvalid,
    };
    Unavailable {
        code,
        reason: error.to_string(),
    }
}

fn refused(file: &impl std::fmt::Display, key: &str, error: &SysError) -> Unavailable {
    let not_found = matches!(error, SysError::Io { source, .. }
        if source.kind() == std::io::ErrorKind::NotFound);
    Unavailable {
        code: if not_found {
            UnavailableCode::NotFound
        } else {
            UnavailableCode::Untrusted
        },
        reason: format!("{file}: {key}: {error}"),
    }
}

/// Refuses a runtime of another CEF build: the browser helper would stop at its start.
fn cef_build(file: &impl std::fmt::Display, runtime: &Path) -> Result<(), Unavailable> {
    let library = format!("{file}: cef_runtime: {}/libcef.so", runtime.display());
    match cef_runtime::is_expected(runtime) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Unavailable {
            code: UnavailableCode::WrongVersion,
            reason: format!("{library} is another version"),
        }),
        Err(error) => Err(Unavailable {
            code: if error.kind() == std::io::ErrorKind::NotFound {
                UnavailableCode::RuntimeMissing
            } else {
                UnavailableCode::Untrusted
            },
            reason: format!("{library}: {error}"),
        }),
    }
}

/// Adds which browser runtime to install.
fn needs_cef(why: Unavailable) -> Unavailable {
    Unavailable {
        reason: format!(
            "{}; Web wallpapers need the CEF {} runtime",
            why.reason,
            cef_runtime::VERSION
        ),
        ..why
    }
}

fn kind_name(kind: ProjectKind) -> &'static str {
    match kind {
        ProjectKind::Scene => "scene",
        ProjectKind::Web => "web",
        ProjectKind::Video => "video",
        _ => "these",
    }
}

fn code_name(code: UnavailableCode) -> &'static str {
    match code {
        UnavailableCode::NoInstallFile => "no-install-file",
        UnavailableCode::InstallFileInvalid => "install-file-invalid",
        UnavailableCode::PathMissing => "path-missing",
        UnavailableCode::NotFound => "not-found",
        UnavailableCode::Untrusted => "untrusted",
        UnavailableCode::RuntimeMissing => "runtime-missing",
        UnavailableCode::WrongVersion => "wrong-version",
    }
}

#[cfg(test)]
#[path = "../tests/manager/install.rs"]
mod tests;
