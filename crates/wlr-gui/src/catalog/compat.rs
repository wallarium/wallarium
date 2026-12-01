//! Whether the engine can show a project: from the catalog alone or from `inspect`.

use serde::{Deserialize, Serialize};
use wlr_control::protocol::Verdict;

use super::{
    project::ProjectType,
    scan::{CatalogEntry, find_dependency},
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
pub fn static_verdict(entry: &CatalogEntry, all: &[CatalogEntry]) -> Compat {
    match entry.meta.kind {
        ProjectType::Application => Compat::Unsupported {
            reason: UnsupportedReason::Application,
        },
        ProjectType::Unknown => Compat::Unsupported {
            reason: UnsupportedReason::UnknownType,
        },
        ProjectType::Preset => match &entry.meta.dependency {
            Some(id) if find_dependency(all, id).is_none() => Compat::Unsupported {
                reason: UnsupportedReason::MissingDependency { id: id.clone() },
            },
            _ => Compat::Unknown,
        },
        ProjectType::Scene | ProjectType::Video | ProjectType::Web => Compat::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::catalog::{
        project::parse_project,
        scan::{EntrySource, Stamp},
    };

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
        }
    }

    #[test]
    fn static_refusals() {
        let base = entry("10", r#"{"type":"scene"}"#);
        let app = entry("11", r#"{"type":"application"}"#);
        let odd = entry("12", r#"{"type":"gizmo"}"#);
        let preset_ok = entry("13", r#"{"dependency":"10"}"#);
        let preset_missing = entry("14", r#"{"dependency":"99"}"#);
        let all = vec![
            base.clone(),
            app.clone(),
            odd.clone(),
            preset_ok.clone(),
            preset_missing.clone(),
        ];
        assert_eq!(static_verdict(&base, &all), Compat::Unknown);
        assert!(!static_verdict(&app, &all).is_usable());
        assert!(matches!(
            static_verdict(&odd, &all),
            Compat::Unsupported {
                reason: UnsupportedReason::UnknownType
            }
        ));
        assert_eq!(static_verdict(&preset_ok, &all), Compat::Unknown);
        assert_eq!(
            static_verdict(&preset_missing, &all),
            Compat::Unsupported {
                reason: UnsupportedReason::MissingDependency { id: "99".into() }
            }
        );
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
