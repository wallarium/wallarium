//! Retained authored text programs and explicit host font aliases for one capture.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{
    ContentError, Limits, ResolvedProject, Scene, SceneCpuBudget,
    assets::Assets,
    invalid,
    scene::{BindingResolution, resolve_parameter},
};

/// One unchanged authored property program; its index is loader-owned.
#[derive(Debug)]
pub struct SceneTextProgram {
    /// Position in the original scene object array.
    pub object_index: usize,
    /// Original UTF-8 ES module source.
    pub source: String,
    /// Original initial property string.
    pub initial: String,
    /// Resolved bounded checkbox/text overrides, not executable source.
    pub properties: Vec<(String, SceneTextProperty)>,
}

/// Only the property kinds required by the supported text builder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneTextProperty {
    Checkbox(bool),
    Text(String),
}

/// Bounded retained JSON snapshot; loading refuses a changed scene or metadata.
#[derive(Debug)]
pub struct SceneTextPlan {
    pub(crate) data: Value,
    project: crate::Project,
    programs: Vec<SceneTextProgram>,
}

/// Explicit trusted alias-to-absolute-font mapping; it takes precedence over
/// host system-font substitutes.
pub type SceneFontAliases = BTreeMap<String, PathBuf>;

pub(crate) struct TextSceneInputs<'a> {
    pub plan: &'a SceneTextPlan,
    pub values: &'a [String],
    pub aliases: &'a SceneFontAliases,
}

impl SceneTextPlan {
    /// Reads visible text programs without executing scripts or reading fonts.
    ///
    /// # Errors
    /// Reports malformed input, unsupported indirect text scripts and size limits.
    pub fn read(
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
    ) -> Result<Self, ContentError> {
        let project = resolved.project();
        if project.kind() != crate::ProjectKind::Scene {
            return Err(invalid(
                "project.json",
                "text snapshot requires a Scene project",
            ));
        }
        let assets = Assets::open(resolved.base_root(), assets_dir, Limits::default())?;
        let data = assets.json(project.file())?;
        let objects = data["objects"]
            .as_array()
            .filter(|o| o.len() <= 4096)
            .ok_or_else(|| invalid(project.file(), "bounded objects array required"))?;
        let mut programs = Vec::new();
        for (object_index, object) in objects.iter().enumerate() {
            if !crate::scene::boolean(
                object.get("visible"),
                true,
                project.properties(),
                project.file(),
            )? {
                continue;
            }
            if object.get("image").and_then(Value::as_str).is_some() {
                continue;
            }
            let Some(text) = object.get("text") else {
                continue;
            };
            let Some(script) = text.get("script").filter(|v| !v.is_null()) else {
                continue;
            };
            if text.get("user").is_some() {
                return Err(invalid(
                    project.file(),
                    "scripted text with indirect user binding",
                ));
            }
            let source = script
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 65536)
                .ok_or_else(|| {
                    invalid(project.file(), "text script must be 1..65536 UTF-8 bytes")
                })?;
            let initial = text
                .get("value")
                .and_then(Value::as_str)
                .filter(|s| s.len() <= 4096 && !s.contains('\0'))
                .ok_or_else(|| invalid(project.file(), "text initial must be bounded UTF-8"))?;
            if programs.len() == 8 {
                return Err(invalid(project.file(), "more than eight text programs"));
            }
            programs.push(SceneTextProgram {
                object_index,
                source: source.to_owned(),
                initial: initial.to_owned(),
                properties: read_properties(
                    text.get("scriptproperties"),
                    project.properties(),
                    project.file(),
                )?,
            });
        }
        Ok(Self {
            data,
            project: project.clone(),
            programs,
        })
    }

    /// Returns unchanged programs in authored object order.
    pub fn programs(&self) -> &[SceneTextProgram] {
        &self.programs
    }

    /// Loads the normal Scene using one validated string snapshot and font aliases.
    ///
    /// Aliases are host configuration, never project JSON. Targets use the normal
    /// absolute operator-selected file and an8MiB read cap; malformed overrides never fall
    /// through to another font. No object field or program source is rewritten.
    ///
    /// # Errors
    /// Reports changed input, unbounded strings/aliases and ordinary loader errors.
    pub fn load(
        &self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
        values: &[String],
        aliases: &SceneFontAliases,
        budget: SceneCpuBudget,
    ) -> Result<Scene, ContentError> {
        self.load_with_options(resolved, assets_dir, values, aliases, budget, None)
    }

    /// Loads an atomic text snapshot with the existing trusted shader-worker policy.
    /// Worker cleanup guards remain owned by the caller on an uncertain retirement.
    pub fn load_with_options(
        &self,
        resolved: &ResolvedProject,
        assets_dir: Option<&Path>,
        values: &[String],
        aliases: &SceneFontAliases,
        budget: SceneCpuBudget,
        options: Option<&crate::SceneLoadOptions<'_>>,
    ) -> Result<Scene, ContentError> {
        if &self.project != resolved.project()
            || values.len() != self.programs.len()
            || values.iter().any(|s| s.len() > 4096 || s.contains('\0'))
        {
            return Err(invalid(
                "scene text",
                "snapshot identity or string bounds mismatch",
            ));
        }
        if aliases.values().any(|p| !p.is_absolute())
            || aliases.len() > 8
            || aliases
                .keys()
                .any(|s| !s.starts_with("systemfont_") || s.len() > 128)
        {
            return Err(invalid(
                "scene text",
                "font aliases require at most eight explicit systemfont names",
            ));
        }
        crate::scene::load_scene_text(
            resolved,
            assets_dir,
            budget,
            options,
            &TextSceneInputs {
                plan: self,
                values,
                aliases,
            },
        )
    }
}

impl TextSceneInputs<'_> {
    pub fn value(&self, object_index: usize) -> Option<&str> {
        self.plan
            .programs
            .iter()
            .position(|p| p.object_index == object_index)
            .map(|index| self.values[index].as_str())
    }
}

fn read_properties(
    value: Option<&Value>,
    props: &Value,
    asset: &str,
) -> Result<Vec<(String, SceneTextProperty)>, ContentError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let map = value
        .as_object()
        .filter(|m| m.len() <= 32)
        .ok_or_else(|| invalid(asset, "text scriptproperties requires at most32 entries"))?;
    let mut result = Vec::with_capacity(map.len());
    let mut bytes = 0usize;
    for (name, value) in map {
        if name.is_empty() || name.len() > 128 || name.contains('\0') {
            return Err(invalid(asset, "invalid text property name"));
        }
        let property = match resolve_parameter(value, props, asset)? {
            BindingResolution::DepthExceeded => continue,
            BindingResolution::Value(Value::Bool(value)) => SceneTextProperty::Checkbox(*value),
            BindingResolution::Value(Value::String(value))
                if value.len() <= 4096 && !value.contains('\0') =>
            {
                bytes += value.len();
                SceneTextProperty::Text(value.clone())
            }
            _ => {
                return Err(invalid(
                    asset,
                    "text properties support only bounded checkbox/text values",
                ));
            }
        };
        bytes += name.len();
        if bytes > 8192 {
            return Err(invalid(asset, "text property aggregate byte limit"));
        }
        result.push((name.clone(), property));
    }
    Ok(result)
}
