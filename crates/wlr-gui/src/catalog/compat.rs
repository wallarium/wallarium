//! Whether the engine can show a project: from the catalog alone or from `inspect`.

use serde::{Deserialize, Serialize};
use wlr_control::protocol::{KindStatus, UnavailableCode, Verdict};

use super::{
    project::ProjectType,
    scan::{CatalogEntry, engine_kind},
};

/// Support verdict shown on cards and in the details panel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Compat {
    /// Not known yet (no manager or not inspected).
    Unknown,
    /// Fully supported.
    Supported,
    /// Runs; listed parts are not supported.
    Partial {
        /// What is unsupported, as reported by the engine.
        reasons: Vec<String>,
    },
    /// Cannot run.
    Unsupported {
        /// Why.
        reason: UnsupportedReason,
    },
}

/// Why a project cannot run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum UnsupportedReason {
    /// Application wallpapers are never executed.
    Application,
    /// The project declares no known type.
    UnknownType,
    /// A preset whose base project is not installed.
    MissingDependency {
        /// Workshop id of the base project.
        id: String,
    },
    /// A Web wallpaper without the browser package the engine works with.
    BrowserPackage,
    /// The engine refused it (`inspect` verdict).
    Engine {
        /// Machine-readable category.
        code: String,
        /// Human-readable reason from the engine.
        reason: String,
    },
}

impl Compat {
    /// Whether the project can be applied.
    pub fn is_usable(&self) -> bool {
        !matches!(self, Self::Unsupported { .. })
    }
}

impl From<&Verdict> for Compat {
    fn from(verdict: &Verdict) -> Self {
        match verdict {
            Verdict::Supported {} => Self::Supported,
            Verdict::Partial { reasons } => Self::Partial {
                reasons: reasons.clone(),
            },
            Verdict::Unsupported { code, reason } => Self::Unsupported {
                reason: UnsupportedReason::Engine {
                    code: code.clone(),
                    reason: reason.clone(),
                },
            },
        }
    }
}

/// What the catalog alone can tell: definite refusals, otherwise [`Compat::Unknown`].
pub fn static_verdict(entry: &CatalogEntry) -> Compat {
    match entry.meta.kind {
        ProjectType::Application => Compat::Unsupported {
            reason: UnsupportedReason::Application,
        },
        ProjectType::Unknown => Compat::Unsupported {
            reason: UnsupportedReason::UnknownType,
        },
        ProjectType::Preset => match &entry.missing {
            Some(id) => Compat::Unsupported {
                reason: UnsupportedReason::MissingDependency { id: id.clone() },
            },
            None => Compat::Unknown,
        },
        ProjectType::Scene | ProjectType::Video | ProjectType::Web => Compat::Unknown,
    }
}

/// Whether Web wallpapers lack the browser package: it is not installed or is another build. Any
/// other code is a fault of the installation itself.
pub fn needs_browser_package(web: &KindStatus) -> bool {
    matches!(
        web.code,
        Some(UnavailableCode::RuntimeMissing | UnavailableCode::WrongVersion)
    )
}

/// Why the installation cannot run `entry` whatever the project holds, from the manager's `web`
/// status. `inspect` reads only the project, so its verdict does not say this.
pub fn installation_verdict(entry: &CatalogEntry, web: &KindStatus) -> Option<Compat> {
    if engine_kind(entry) != ProjectType::Web {
        return None;
    }
    let reason = match web.code {
        _ if needs_browser_package(web) => UnsupportedReason::BrowserPackage,
        // A part of the engine is missing or refused: the manager's reason names its path.
        Some(
            UnavailableCode::PathMissing | UnavailableCode::NotFound | UnavailableCode::Untrusted,
        ) => UnsupportedReason::Engine {
            code: "installation".into(),
            reason: web.reason.clone().unwrap_or_default(),
        },
        // Without a valid installation file no kind works; the window reports the file itself.
        _ => return None,
    };
    Some(Compat::Unsupported { reason })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::catalog::{
        project::parse_project,
        scan::{Base, EntrySource, Stamp},
    };
    use wlr_control::protocol::Dependency;

    fn entry(name: &str, json: &str) -> CatalogEntry {
        let dir = PathBuf::from("/nonexistent/431960").join(name);
        CatalogEntry {
            meta: parse_project(Path::new(&dir), json.as_bytes()).expect("meta"),
            dir,
            source: EntrySource::Workshop,
            added: 0,
            stamp: Stamp {
                mtime_ns: 0,
                size: 0,
            },
            base: None,
            missing: None,
            name: None,
        }
    }

    /// A preset whose base project is on this machine.
    fn preset_over(name: &str, base: &CatalogEntry) -> CatalogEntry {
        let id = base.workshop_id().expect("a Workshop item");
        let mut preset = entry(name, &format!(r#"{{"dependency":"{id}"}}"#));
        preset.base = Some(Base {
            dependency: Dependency {
                id: id.to_owned(),
                root: base.dir.clone(),
            },
            deeper: Vec::new(),
            kind: base.meta.kind,
        });
        preset
    }

    #[test]
    fn static_refusals() {
        let base = entry("10", r#"{"type":"scene"}"#);
        let app = entry("11", r#"{"type":"application"}"#);
        let odd = entry("12", r#"{"type":"gizmo"}"#);
        let preset_ok = preset_over("13", &base);
        let preset_missing = CatalogEntry {
            missing: Some("99".into()),
            ..entry("14", r#"{"dependency":"99"}"#)
        };
        assert_eq!(static_verdict(&base), Compat::Unknown);
        assert!(!static_verdict(&app).is_usable());
        assert!(matches!(
            static_verdict(&odd),
            Compat::Unsupported {
                reason: UnsupportedReason::UnknownType
            }
        ));
        assert_eq!(static_verdict(&preset_ok), Compat::Unknown);
        assert_eq!(
            static_verdict(&preset_missing),
            Compat::Unsupported {
                reason: UnsupportedReason::MissingDependency { id: "99".into() }
            }
        );
    }

    #[test]
    fn only_web_wallpapers_need_the_browser_package() {
        let web = entry("20", r#"{"type":"web"}"#);
        let scene = entry("21", r#"{"type":"scene"}"#);
        let video = entry("22", r#"{"type":"video"}"#);
        let web_preset = preset_over("23", &web);
        let all = [web, scene, video, web_preset];
        let status = |available, code| KindStatus {
            available,
            code,
            reason: Some("install.json: no workers.cef_helper".into()),
        };
        let verdicts = |status: &KindStatus| {
            all.iter()
                .map(|entry| installation_verdict(entry, status))
                .collect::<Vec<_>>()
        };
        let missing = Some(Compat::Unsupported {
            reason: UnsupportedReason::BrowserPackage,
        });
        for code in [
            UnavailableCode::RuntimeMissing,
            UnavailableCode::WrongVersion,
        ] {
            assert!(needs_browser_package(&status(false, Some(code))));
            assert_eq!(
                verdicts(&status(false, Some(code))),
                [missing.clone(), None, None, missing.clone()],
                "{code:?}"
            );
        }
        assert_eq!(verdicts(&status(true, None)), [None, None, None, None]);
        // Installing the package does not help here.
        let broken = Some(Compat::Unsupported {
            reason: UnsupportedReason::Engine {
                code: "installation".into(),
                reason: "install.json: no workers.cef_helper".into(),
            },
        });
        for code in [
            UnavailableCode::PathMissing,
            UnavailableCode::NotFound,
            UnavailableCode::Untrusted,
        ] {
            let status = status(false, Some(code));
            assert!(!needs_browser_package(&status));
            assert_eq!(
                verdicts(&status),
                [broken.clone(), None, None, broken.clone()],
                "{code:?}"
            );
        }
    }

    #[test]
    fn from_inspect_verdict() {
        assert_eq!(Compat::from(&Verdict::Supported {}), Compat::Supported);
        let partial = Compat::from(&Verdict::Partial {
            reasons: vec!["effect x".into()],
        });
        assert!(partial.is_usable());
        let refused = Compat::from(&Verdict::Unsupported {
            code: "c".into(),
            reason: "r".into(),
        });
        assert!(!refused.is_usable());
    }
}
