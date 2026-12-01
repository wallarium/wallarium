//! Project analysis reported by `inspect`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{FitSupport, PropertySchema};

/// Result of `inspect`; also printed by `wallarium inspect --json` (without `type`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InspectV1 {
    /// Wallpaper kind.
    pub kind: ProjectKind,
    /// Project title.
    pub title: Option<String>,
    /// Support verdict; unsupported parts are listed, not lost.
    pub verdict: Verdict,
    /// Property schemas in project order; with effective values and their
    /// source when an output was inspected.
    pub properties: Vec<PropertySchema>,
    /// Selected preset project of the inspected output's saved assignment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<PathBuf>,
    /// What the wallpaper supports.
    pub capabilities: WallpaperCapabilities,
}

/// Wallpaper kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectKind {
    /// Scene project.
    Scene,
    /// Video project.
    Video,
    /// Web project.
    Web,
    /// Application project (recognized, never executed).
    Application,
    /// Unrecognized authored project kind.
    Unsupported,
}

/// Support verdict of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Verdict {
    /// Everything is supported.
    Supported {},
    /// Runs with listed parts unsupported.
    Partial {
        /// What is unsupported and where.
        reasons: Vec<String>,
    },
    /// Cannot run.
    Unsupported {
        /// Machine-readable category.
        code: String,
        /// Human-readable reason.
        reason: String,
    },
}

/// Per-wallpaper capabilities.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WallpaperCapabilities {
    /// Playback rate support.
    pub playback_rate: PlaybackRateSupport,
    /// Audio playback or reactivity.
    pub audio: Support,
    /// Whether the wallpaper declares that it reacts to sound, so that the
    /// output monitor is analysed for it (decision `audio/analysis-enabled-by-default`). `unsupported` names
    /// why not: a video, or a scene or page that reads no spectrum.
    pub audio_reactive: Support,
    /// Pointer input.
    pub pointer: Support,
    /// Whether a Shared process (one process, several outputs) can show the
    /// wallpaper, by the same static check the manager's topology plan uses
    /// (decision `shared/auto-topology`). Parts known only after preparation
    /// can still keep it separate (`refused-after-prepare`).
    pub shared: SharedSupport,
    /// Whether `fit` and `position` can be set.
    pub fit: FitSupport,
}

/// Whether a Shared process can show the wallpaper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum SharedSupport {
    /// Outputs with this wallpaper may share one process.
    Supported {},
    /// Outputs with this wallpaper run separately.
    Unsupported {
        /// Why. The static reasons are [`SeparateReason`](super::SeparateReason)
        /// codes, as `status.outputs[].process.reason` names them:
        /// `unsupported-kind` (Web and other kinds) or `pointer` (the content
        /// reads the pointer). Besides them the capability vocabulary has
        /// `unsupported-wallpaper`: the wallpaper does not run at all (never
        /// a `process.reason`).
        code: String,
        /// Human-readable reason.
        reason: String,
    },
}

/// Playback rate support and its accepted range, per project: a client takes
/// the limits from here and never builds them in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum PlaybackRateSupport {
    /// Rate may be set within `min..=max` on a grid of `step`; other values
    /// are refused `invalid-request`, never clamped.
    Supported {
        /// Lowest rate.
        min: f64,
        /// Highest rate.
        max: f64,
        /// Grid of accepted values (0.01).
        step: f64,
    },
    /// Rate cannot be changed: an assignment with `playback_rate` other than
    /// 1 is refused `invalid-request`.
    Unsupported {
        /// Machine-readable category (`web-unsupported`, `kind-unsupported`,
        /// `unsupported-wallpaper`).
        code: String,
        /// Human-readable reason.
        reason: String,
    },
}

/// Whether a feature is supported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Support {
    /// Supported.
    Supported {},
    /// Not supported.
    Unsupported {
        /// Why.
        reason: String,
    },
}
