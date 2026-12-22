//! Explicit local preset selection shared by CLI and owned manager sources.
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::{Path, PathBuf},
};

const MAX_DEPENDENCIES: usize = 32;

fn validate(id: &str, root: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
        "dependency ID must contain 1..128 ASCII letters/digits/underscore/hyphen"
    );
    ensure!(
        !root.is_empty()
            && root.len() <= 4096
            && !root.chars().any(char::is_control)
            && Path::new(root).is_absolute(),
        "dependency root must be an absolute UTF-8 path of at most4096 bytes without control characters"
    );
    Ok(())
}

pub(crate) fn insert(
    dependencies: &mut BTreeMap<String, PathBuf>,
    id: &str,
    root: &str,
) -> Result<()> {
    validate(id, root)?;
    ensure!(
        dependencies.len() < MAX_DEPENDENCIES,
        "dependency allowlist exceeds32 entries"
    );
    match dependencies.entry(id.to_owned()) {
        Entry::Vacant(entry) => {
            entry.insert(PathBuf::from(root));
        }
        Entry::Occupied(_) => anyhow::bail!("duplicate dependency ID"),
    }
    Ok(())
}

pub(crate) fn argument(dependencies: &mut BTreeMap<String, PathBuf>, value: &str) -> Result<()> {
    let (id, root) = value
        .split_once('=')
        .context("--dependency requires ID=ABS_ROOT")?;
    insert(dependencies, id, root)
}

/// The flags that pass a project's content inputs to another `wallarium`
/// process: each dependency as `--dependency ID=ROOT` (read back by
/// [`argument`]), then `--assets` and `--shader-worker`.
///
/// # Errors
///
/// A path that is not UTF-8.
pub(crate) fn content_arguments(
    dependencies: &BTreeMap<String, PathBuf>,
    assets: Option<&Path>,
    shader_worker: Option<&Path>,
) -> Result<Vec<String>> {
    fn utf8(path: &Path) -> Result<&str> {
        path.to_str()
            .with_context(|| format!("path is not UTF-8: {}", path.display()))
    }
    let mut args = Vec::new();
    for (id, root) in dependencies {
        args.extend(["--dependency".into(), format!("{id}={}", utf8(root)?)]);
    }
    if let Some(assets) = assets {
        args.extend(["--assets".into(), utf8(assets)?.to_owned()]);
    }
    if let Some(shader_worker) = shader_worker {
        args.extend(["--shader-worker".into(), utf8(shader_worker)?.to_owned()]);
    }
    Ok(args)
}

pub(crate) fn resolve(
    selected: &Path,
    dependencies: &BTreeMap<String, PathBuf>,
) -> Result<wlr_content::ResolvedProject> {
    // Validate programmatic assignments as well as parsed CLI/config inputs.
    ensure!(
        dependencies.len() <= MAX_DEPENDENCIES,
        "dependency allowlist exceeds32 entries"
    );
    for (id, root) in dependencies {
        validate(id, root.to_str().context("dependency root is not UTF-8")?)?;
    }
    wlr_content::resolve_project(selected, dependencies)
        .with_context(|| format!("wallpaper {}", selected.display()))
}

/// Resolves an optional explicit preset over `selected` (see
/// [`wlr_content::resolve_project_with_preset`]), else `selected` alone.
pub(crate) fn resolve_with_preset(
    selected: &Path,
    preset: Option<&Path>,
    dependencies: &BTreeMap<String, PathBuf>,
) -> Result<wlr_content::ResolvedProject> {
    let Some(preset) = preset else {
        return resolve(selected, dependencies);
    };
    ensure!(preset.is_absolute(), "preset must be an absolute path");
    ensure!(
        dependencies.len() < MAX_DEPENDENCIES,
        "dependency allowlist exceeds32 entries"
    );
    for (id, root) in dependencies {
        validate(id, root.to_str().context("dependency root is not UTF-8")?)?;
    }
    wlr_content::resolve_project_with_preset(selected, preset, dependencies).with_context(|| {
        format!(
            "preset {} over wallpaper {}",
            preset.display(),
            selected.display()
        )
    })
}

/// Resolves a saved assignment: project, preset, dependencies and user values.
///
/// # Errors
/// Resolution failures, or a stored user value the wallpaper schema rejects
/// (the message carries the rejection code).
pub(crate) fn resolve_assignment(
    assignment: &crate::config::Assignment,
) -> Result<wlr_content::ResolvedProject> {
    let mut resolved = resolve_with_preset(
        &assignment.project,
        assignment.preset.as_deref(),
        &assignment.dependencies,
    )?;
    resolved
        .apply_user_values(&assignment.properties)
        .map_err(rejection_error)?;
    Ok(resolved)
}

pub(crate) fn rejection_error(rejection: wlr_content::PropertyRejection) -> anyhow::Error {
    let code = serde_json::to_value(rejection.code)
        .ok()
        .and_then(|code| code.as_str().map(str::to_owned))
        .unwrap_or_default();
    anyhow::anyhow!("property rejected ({code}): {}", rejection.message)
}

/// `--preset` and repeated `--set NAME=VALUE` of preview, background and capture.
#[derive(Debug, Default)]
pub(crate) struct PropertyArguments {
    preset: Option<PathBuf>,
    values: BTreeMap<String, String>,
}

impl PropertyArguments {
    /// Handles one property flag; false when `flag` is not a property flag.
    ///
    /// # Errors
    /// Flag for another command, repeated `--preset` or name, malformed text.
    pub(crate) fn argument(&mut self, command: &str, flag: &str, value: &str) -> Result<bool> {
        if !matches!(flag, "--set" | "--preset") {
            return Ok(false);
        }
        ensure!(
            matches!(command, "capture" | "preview" | "background"),
            "{flag} is only valid for capture, preview and background"
        );
        if flag == "--preset" {
            ensure!(self.preset.is_none(), "--preset may be given once");
            ensure!(
                !value.is_empty()
                    && value.len() <= 4096
                    && !value.chars().any(char::is_control)
                    && Path::new(value).is_absolute(),
                "--preset requires an absolute preset project directory"
            );
            self.preset = Some(PathBuf::from(value));
            return Ok(true);
        }
        let (name, text) = value.split_once('=').context("--set requires NAME=VALUE")?;
        ensure!(
            !name.is_empty() && name.len() <= 1024 && !name.chars().any(char::is_control),
            "--set property name must contain 1..1024 bytes without control characters"
        );
        ensure!(
            self.values.len() < 4096,
            "--set accepts at most 4096 properties"
        );
        ensure!(
            self.values
                .insert(name.to_owned(), text.to_owned())
                .is_none(),
            "--set {name} given more than once"
        );
        Ok(true)
    }

    /// Resolves the project with the preset and typed `--set` values.
    ///
    /// # Errors
    /// Resolution failures; a value the wallpaper schema rejects.
    pub(crate) fn resolve(
        &self,
        selected: &Path,
        dependencies: &BTreeMap<String, PathBuf>,
    ) -> Result<wlr_content::ResolvedProject> {
        let mut resolved = resolve_with_preset(selected, self.preset.as_deref(), dependencies)?;
        let values = self.typed(&resolved)?;
        resolved
            .apply_user_values(&values)
            .map_err(rejection_error)?;
        Ok(resolved)
    }

    fn typed(
        &self,
        resolved: &wlr_content::ResolvedProject,
    ) -> Result<BTreeMap<String, wlr_content::PropertyValue>> {
        self.values
            .iter()
            .map(|(name, text)| {
                let schema = resolved.properties().schema(name).ok_or_else(|| {
                    rejection_error(wlr_content::PropertyRejection::new(
                        wlr_content::RejectionCode::UnknownProperty,
                        format!("wallpaper has no user property {name:?}"),
                    ))
                })?;
                let value = schema
                    .parse_text(text)
                    .map_err(rejection_error)
                    .with_context(|| format!("--set {name}"))?;
                Ok((name.clone(), value))
            })
            .collect()
    }
}

/// Worker arguments that reproduce an assignment's preset and user values.
pub(crate) fn worker_arguments(assignment: &crate::config::Assignment) -> Result<Vec<String>> {
    let mut args = Vec::new();
    if let Some(preset) = &assignment.preset {
        args.push("--preset".into());
        args.push(
            preset
                .to_str()
                .context("manager worker path is not UTF-8")?
                .to_owned(),
        );
    }
    for (name, value) in &assignment.properties {
        args.push("--set".into());
        args.push(format!("{name}={}", value.to_text()));
    }
    Ok(args)
}

#[cfg(test)]
#[path = "../tests/project_selection/selection.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/project_selection/properties.rs"]
mod property_tests;
