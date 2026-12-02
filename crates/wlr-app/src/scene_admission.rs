//! CPU scene loading shared by `inspect`, `inspect --json` and `inspect --verdict` (decision `protocol/inspect-verdict-from-scene-admission`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use wlr_content::{ContentError, ProjectKind, ResolvedProject, Scene, SceneCpuBudget};
use wlr_control::protocol::Verdict;
use wlr_platform::StopToken;

const UNSUPPORTED_CONTENT: &str = "unsupported-content";
const INVALID_CONTENT: &str = "invalid-content";

/// A scene ready for inspection and its whole-scene script count, when applicable.
#[derive(Debug)]
pub(crate) struct Admitted {
    pub(crate) scene: Scene,
    /// Number of SceneScript programs if the scene requires the whole-scene runtime.
    pub(crate) scene_script_programs: Option<usize>,
}

/// Loads a scene for inspection. `Ok(None)` means `stop` cancelled preparation.
///
/// # Errors
///
/// Invalid or unsupported scene content, or failure of shader worker preparation.
pub(crate) fn load(
    resolved: &ResolvedProject,
    assets: Option<&Path>,
    shader_worker: Option<&Path>,
    stop: &StopToken,
) -> Result<Option<Admitted>> {
    let budget = SceneCpuBudget::default();
    if let Some((scene, programs)) =
        crate::capture_script::load(resolved, assets, budget, shader_worker, stop)?
    {
        return Ok(Some(Admitted {
            scene,
            scene_script_programs: Some(programs),
        }));
    }

    let scene = if let Some(worker) = shader_worker {
        crate::shader_host::load_scene_with_budget(resolved, assets, worker, stop, None, budget)?
    } else {
        Some(
            wlr_content::load_scene_from_resolved_with_budget(resolved, assets, budget, None)
                .context("loading wallpaper scene")?,
        )
    };
    Ok(scene.map(|scene| Admitted {
        scene,
        scene_script_programs: None,
    }))
}

/// Returns the CPU load verdict for Scene and a supported verdict for other resolved kinds.
///
/// # Errors
///
/// Preparation was cancelled or failed for a reason other than the scene's content.
pub(crate) fn verdict(
    resolved: &ResolvedProject,
    assets: Option<&Path>,
    shader_worker: Option<&Path>,
    stop: &StopToken,
) -> Result<Verdict> {
    if resolved.project().kind() != ProjectKind::Scene {
        return Ok(Verdict::Supported {});
    }
    match load(resolved, assets, shader_worker, stop) {
        Ok(Some(_)) => Ok(Verdict::Supported {}),
        Ok(None) => bail!("scene admission cancelled"),
        Err(error) => refusal(error),
    }
}

fn refusal(error: anyhow::Error) -> Result<Verdict> {
    let Some(content) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ContentError>())
    else {
        return Err(error);
    };
    let code = match content {
        ContentError::Unsupported { .. } => UNSUPPORTED_CONTENT,
        ContentError::Invalid { .. } | ContentError::Io { .. } => INVALID_CONTENT,
        ContentError::Cancelled { .. } | ContentError::ShaderWorkerCleanupUnconfirmed { .. } => {
            return Err(error);
        }
    };
    Ok(Verdict::Unsupported {
        code: code.to_owned(),
        reason: content.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{ContentError, refusal};

    #[test]
    fn wrapped_cancellation_is_an_error() {
        let error = anyhow::Error::new(ContentError::Cancelled {
            asset: "scene.json".into(),
        })
        .context("preparing scene");
        let returned = refusal(error).unwrap_err();
        assert!(matches!(
            returned.downcast_ref::<ContentError>(),
            Some(ContentError::Cancelled { asset }) if asset == "scene.json"
        ));
    }
}
