//! Inspection of whole-scene SceneScript scenes: every authored property
//! module (except the live Tint colour vertical) is read and the scene is
//! validated with authored values; no JavaScript runs. Capture and live
//! playback execute scripts through `scene_script_live`.
use std::path::Path;

use anyhow::{Context, Result};
use wlr_content::{ResolvedProject, Scene, SceneCpuBudget, SceneScriptPlan};

/// Returns the scene and program count, or `None` when no scene runtime is needed.
/// The caller can report the count in text inspection output.
pub(crate) fn load(
    resolved: &ResolvedProject,
    assets: Option<&Path>,
    budget: SceneCpuBudget,
    shader_worker: Option<crate::shader_host::ShaderWorker<'_>>,
    stop: &wlr_platform::StopToken,
) -> Result<Option<(Scene, usize)>> {
    let Some(plan) = SceneScriptPlan::read(resolved, assets)? else {
        return Ok(None);
    };
    let programs = plan.properties().count();
    let outcome = plan.authored_outcome();
    let load = |options: Option<&wlr_content::SceneLoadOptions<'_>>| {
        plan.load_with_options(resolved, assets, &outcome, budget, options)
    };
    let scene = if let Some(worker) = shader_worker {
        crate::shader_host::prepare_scene(worker, stop, None, |options| load(Some(options)))?
            .context("SceneScript scene preparation cancelled")?
    } else {
        load(None)?
    };
    Ok(Some((scene, programs)))
}
