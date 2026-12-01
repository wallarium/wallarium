//! Typed project analysis: the manager's protocol 2 `inspect` request and
//! `wallarium inspect --json PROJECT` print the same [`InspectV1`].
//!
//! Like the text `inspect`, it opens no GPU, window or audio device and runs
//! nothing from the project: it resolves the project (and its preset chain)
//! and reports kind, title, a support verdict and typed property schemas.
//! The verdict reuses the existing resolve preflight; it does not prepare the
//! scene, so effect-level gaps are not yet reported as `partial`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use wlr_control::protocol::{
    InspectV1, PlaybackRateSupport, ProjectKind, PropertySchema, SharedSupport, Support,
    ValueSource, Verdict, WallpaperCapabilities,
};

/// Analyses `project` with explicit preset `dependencies`.
///
/// An unsupported project kind (Application or unknown type) is a
/// result with an `unsupported` verdict, not an error.
///
/// `assets` is the shared assets directory: the audio reactivity analysis
/// reads scene materials and shaders that may live there.
///
/// # Errors
///
/// The project cannot be read or resolved (missing or malformed metadata,
/// unsafe paths, a broken preset chain, invalid dependencies).
pub(crate) fn inspect(
    project: &Path,
    dependencies: &BTreeMap<String, PathBuf>,
    assets: Option<&Path>,
) -> Result<InspectV1> {
    if let Some(assets) = assets {
        ensure!(
            assets.is_absolute(),
            "assets directory must be an absolute path"
        );
    }
    let resolved = match crate::project_selection::resolve(project, dependencies) {
        Ok(resolved) => resolved,
        Err(error) => return unsupported(&error).ok_or(error),
    };
    analyse(&resolved, Values::Schema, assets)
}

/// Analyses the saved `assignment` of an output: its project, preset and user
/// values, with each property's effective value and the layer supplying it.
///
/// # Errors
///
/// As [`inspect`], plus saved user values that no longer validate.
pub(crate) fn inspect_assignment(assignment: &crate::config::Assignment) -> Result<InspectV1> {
    let resolved = match crate::project_selection::resolve_assignment(assignment) {
        Ok(resolved) => resolved,
        Err(error) => return unsupported(&error).ok_or(error),
    };
    analyse(
        &resolved,
        Values::Effective {
            preset: assignment.preset.clone(),
        },
        assignment.assets.as_deref(),
    )
}

/// What the result reports besides the schema.
enum Values {
    /// Schema only (a project directory).
    Schema,
    /// Effective values and their sources (an output's saved assignment).
    Effective { preset: Option<PathBuf> },
}

fn analyse(
    resolved: &wlr_content::ResolvedProject,
    values: Values,
    assets: Option<&Path>,
) -> Result<InspectV1> {
    let metadata = resolved.project();
    let kind = metadata.kind();
    let effective = matches!(values, Values::Effective { .. });
    let properties = resolved
        .properties()
        .schemas()
        .into_iter()
        .map(|schema| property_schema(resolved, schema, effective))
        .collect::<Result<_>>()?;
    let takes_pointer = crate::pointer_input::content_takes_pointer(resolved, assets);
    let pointer = match &takes_pointer {
        Ok(true) => Support::Supported {},
        Ok(false) => Support::Unsupported {
            reason: match kind {
                wlr_content::ProjectKind::Scene => "the scene does not read pointer input",
                wlr_content::ProjectKind::Video => "video wallpapers do not read pointer input",
                _ => "this wallpaper kind does not read pointer input",
            }
            .into(),
        },
        Err(error) => Support::Unsupported {
            reason: format!("pointer analysis failed: {error:#}"),
        },
    };
    Ok(InspectV1 {
        kind: match kind {
            wlr_content::ProjectKind::Scene => ProjectKind::Scene,
            wlr_content::ProjectKind::Video => ProjectKind::Video,
            wlr_content::ProjectKind::Web => ProjectKind::Web,
            _ => ProjectKind::Unsupported,
        },
        title: metadata.title().map(str::to_owned),
        verdict: Verdict::Supported {},
        properties,
        preset: match values {
            Values::Schema => None,
            Values::Effective { preset } => preset,
        },
        capabilities: WallpaperCapabilities {
            playback_rate: crate::playback_rate::support(kind),
            audio: Support::Supported {},
            audio_reactive: audio_reactive(resolved, assets),
            pointer,
            // The static reasons are `SeparateReason` codes (decision
            // `protocol/v2-without-groups`): the kind, and content that
            // reads the pointer.
            shared: match crate::config::shared::shared_compatibility(resolved).and_then(|()| {
                match takes_pointer {
                    Ok(true) => Err(crate::config::shared::SharedRefusal {
                        code: "pointer",
                        reason: "the wallpaper reads the pointer".into(),
                    }),
                    Ok(false) | Err(_) => Ok(()),
                }
            }) {
                Ok(()) => SharedSupport::Supported {},
                Err(refusal) => SharedSupport::Unsupported {
                    code: refusal.code.to_owned(),
                    reason: refusal.reason,
                },
            },
            fit: crate::placement::support(kind),
        },
    })
}

/// Whether the wallpaper reads the sound spectrum (decision `audio/reactivity-static-file-check`), by the
/// same static analysis the manager uses to pass the analysis source.
/// A project that cannot be analysed is reported unsupported with the cause;
/// the manager still passes it the source (`analysis_source`).
fn audio_reactive(resolved: &wlr_content::ResolvedProject, assets: Option<&Path>) -> Support {
    match wlr_content::audio_reactivity(resolved, assets) {
        Ok(wlr_content::AudioReactivity::Reactive(_)) => Support::Supported {},
        Ok(wlr_content::AudioReactivity::NotReactive(reason)) => Support::Unsupported {
            reason: reason.to_owned(),
        },
        Err(error) => Support::Unsupported {
            reason: format!("audio reactivity unknown: {error}"),
        },
    }
}

/// The wire schema of one property: the same JSON as the wlr-content schema
/// (decision `protocol/inspect-typed-property-schema`), plus the effective value and its source when asked.
fn property_schema(
    resolved: &wlr_content::ResolvedProject,
    schema: wlr_content::PropertySchema,
    effective: bool,
) -> Result<PropertySchema> {
    let (value, source) = if effective {
        let value = resolved
            .properties()
            .definitions()
            .get(&schema.name)
            .and_then(wlr_content::PropertyDefinition::value)
            .and_then(|value| schema.typed_value(value))
            .map(|value| serde_json::from_value(serde_json::to_value(value)?))
            .transpose()?;
        let source = resolved
            .value_source(&schema.name)
            .map(|source| match source {
                wlr_content::ValueSource::Default => ValueSource::Default,
                wlr_content::ValueSource::Preset => ValueSource::Preset,
                wlr_content::ValueSource::User => ValueSource::User,
            });
        (value, source)
    } else {
        (None, None)
    };
    let mut wire: PropertySchema = serde_json::from_value(serde_json::to_value(&schema)?)
        .with_context(|| format!("property {:?} has no wire schema", schema.name))?;
    wire.value = value;
    wire.source = source;
    Ok(wire)
}

/// An `unsupported` result for a resolve error caused by an unsupported
/// capability; `None` for any other error.
fn unsupported(error: &anyhow::Error) -> Option<InspectV1> {
    let (asset, feature) = error.chain().find_map(|cause| {
        match cause.downcast_ref::<wlr_content::ContentError>()? {
            wlr_content::ContentError::Unsupported { asset, feature } => {
                Some((asset.as_str(), feature.as_str()))
            }
            _ => None,
        }
    })?;
    let (kind, code) = if feature.starts_with("application") {
        (ProjectKind::Application, "application")
    } else {
        (ProjectKind::Unsupported, "unsupported-type")
    };
    let unsupported = |reason: &str| Support::Unsupported {
        reason: reason.to_owned(),
    };
    Some(InspectV1 {
        kind,
        title: None,
        verdict: Verdict::Unsupported {
            code: code.to_owned(),
            reason: format!("{asset}: {feature}"),
        },
        properties: Vec::new(),
        preset: None,
        capabilities: WallpaperCapabilities {
            playback_rate: PlaybackRateSupport::Unsupported {
                code: "kind-unsupported".to_owned(),
                reason: "unsupported wallpaper".to_owned(),
            },
            audio: unsupported("unsupported wallpaper"),
            audio_reactive: unsupported("unsupported wallpaper"),
            pointer: unsupported("unsupported wallpaper"),
            shared: SharedSupport::Unsupported {
                code: "unsupported-wallpaper".to_owned(),
                reason: "unsupported wallpaper".to_owned(),
            },
            fit: wlr_control::protocol::FitSupport::Unsupported {
                code: "unsupported-wallpaper".to_owned(),
                reason: "unsupported wallpaper".to_owned(),
            },
        },
    })
}

/// `wallarium inspect --json PROJECT [--assets DIR] [--dependency ID=ROOT]…`:
/// prints the [`InspectV1`] object (without `type`) to stdout.
pub(crate) fn cli(args: &[String]) -> Result<()> {
    let mut project = None;
    let mut assets = None;
    let mut dependencies = BTreeMap::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--json" => {}
            "--assets" => {
                assets = Some(PathBuf::from(
                    args.next().context("missing value after --assets")?,
                ));
            }
            "--dependency" => crate::project_selection::argument(
                &mut dependencies,
                args.next().context("missing value after --dependency")?,
            )?,
            other if other.starts_with("--") => {
                bail!("inspect --json accepts only PROJECT, --assets and --dependency, not {other}")
            }
            other => {
                ensure!(project.is_none(), "inspect --json takes one PROJECT");
                project = Some(PathBuf::from(other));
            }
        }
    }
    let project = project.context("project directory is required; use --help for usage")?;
    let assets = assets
        .map(|assets| std::path::absolute(&assets))
        .transpose()
        .context("resolving --assets")?;
    let result = inspect(&project, &dependencies, assets.as_deref())?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

#[cfg(test)]
#[path = "../tests/inspect_json/inspect.rs"]
mod tests;
