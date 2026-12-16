//! CPU scene loading for the inspection CLI and the launcher that asks a
//! confined `inspect --verdict` child for the verdict.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use wlr_content::{ContentError, ProjectKind, ResolvedProject, Scene, SceneCpuBudget};
use wlr_control::protocol::Verdict;
use wlr_platform::StopToken;
use wlr_process::{
    limits::{Profile, Resource},
    supervisor::Supervised,
};

const UNSUPPORTED_CONTENT: &str = "unsupported-content";
const INVALID_CONTENT: &str = "invalid-content";

/// Applied before exec and again by `inspect --verdict` before loading content.
pub(crate) const PROFILE: Profile = Profile {
    limits: &[
        // Leave roughly 1.5 GiB beyond the 512 MiB scene budget for temporary
        // decoding buffers, the runtime and file mappings.
        #[cfg(target_os = "linux")]
        (Resource::AddressSpace, 2 << 30),
        // Match the scene preparation budget as a CPU backstop for standalone verdicts.
        (Resource::CpuSeconds, 30),
        // Verdicts use a pipe, so 8 MiB can cap incidental regular file writes.
        (Resource::FileSize, 8 << 20),
        // A failed load must not dump scene data or consume disk space for a core.
        (Resource::CoreSize, 0),
        // Allow several descriptors per dependency (up to 32), plus assets and worker pipes.
        (Resource::OpenFiles, 256),
    ],
    #[cfg(target_os = "linux")]
    no_new_privs: true,
};

// A single verdict needs at most one diagnostic string from the scene loader.
const MAX_VERDICT_BYTES: usize = 64 << 10;

#[derive(Debug)]
pub(crate) enum ChildError {
    DeadlineExceeded,
    Failed(String),
}

/// The manager's open engine executable and its installation's shader worker path.
#[derive(Clone, Debug)]
pub(crate) struct Launcher {
    /// The manager's engine descriptor, shared by clones of this launcher.
    /// Each child is spawned from a path pinned to it at that moment, which
    /// stays valid because this descriptor stays open while the launcher lives.
    engine: Arc<File>,
    shader_worker: Option<PathBuf>,
}

impl Launcher {
    pub(crate) fn new(engine: File, shader_worker: Option<PathBuf>) -> Self {
        Self {
            engine: Arc::new(engine),
            shader_worker,
        }
    }

    /// Gets the verdict for a resolved project of `kind`. A Scene's comes from
    /// a child, reaped before returning; other kinds start no process.
    pub(crate) fn verdict(
        &self,
        kind: ProjectKind,
        project: &Path,
        dependencies: &BTreeMap<String, PathBuf>,
        assets: Option<&Path>,
        deadline: Instant,
    ) -> Result<Verdict, ChildError> {
        if !loads(kind) {
            return Ok(Verdict::Supported {});
        }
        let arguments = arguments(project, dependencies, assets, self.shader_worker.as_deref())?;
        if Instant::now() >= deadline {
            return Err(ChildError::DeadlineExceeded);
        }
        let engine =
            crate::process_supervisor::pinned_exec_path(&self.engine).map_err(|error| {
                ChildError::Failed(format!("scene admission could not pin the engine: {error}"))
            })?;
        let mut child = Supervised::spawn_piped(Command::new(engine).args(arguments), &PROFILE)
            .map_err(|error| {
                ChildError::Failed(format!("scene admission could not start: {error}"))
            })?;
        drop(child.take_stdin());
        let mut stdout = child
            .take_stdout()
            .expect("spawn_piped opens the child's stdout");
        let reap = |child: &mut Supervised| {
            child.kill_and_reap().map_err(|error| {
                ChildError::Failed(format!("scene admission could not be reaped: {error}"))
            })
        };
        // Drain to EOF concurrently so a full pipe cannot prevent the child from
        // exiting; output past the limit is discarded and refused after exit.
        // Reaping the child closes its writer. Helpers get their own stdout pipes.
        let reader = match thread::Builder::new()
            .name("scene-admission-stdout".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                stdout
                    .by_ref()
                    .take(MAX_VERDICT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)?;
                io::copy(&mut stdout, &mut io::sink())?;
                Ok::<_, std::io::Error>(bytes)
            }) {
            Ok(reader) => reader,
            Err(error) => {
                reap(&mut child)?;
                return Err(ChildError::Failed(format!(
                    "scene admission stdout reader could not start: {error}"
                )));
            }
        };
        let exit = loop {
            match child.wait_exit(deadline.saturating_duration_since(Instant::now())) {
                Ok(true) => break Ok(()),
                Ok(false) if Instant::now() >= deadline => break Err(ChildError::DeadlineExceeded),
                Ok(false) => (),
                Err(error) => {
                    break Err(ChildError::Failed(format!(
                        "scene admission exit could not be observed: {error}"
                    )));
                }
            }
        };
        let status = reap(&mut child);
        let output = reader.join();
        let status = status?;
        exit?;
        if !status.success() {
            return Err(ChildError::Failed(format!(
                "scene admission exited with {status}"
            )));
        }
        let output = output
            .map_err(|_| ChildError::Failed("scene admission stdout reader panicked".into()))?
            .map_err(|error| {
                ChildError::Failed(format!("scene admission stdout could not be read: {error}"))
            })?;
        if output.len() > MAX_VERDICT_BYTES {
            return Err(ChildError::Failed(
                "scene admission verdict exceeds 64 KiB".into(),
            ));
        }
        let verdict = output.trim_ascii();
        if verdict.is_empty() {
            return Err(ChildError::Failed(
                "scene admission printed no verdict".into(),
            ));
        }
        serde_json::from_slice(verdict).map_err(|error| {
            ChildError::Failed(format!("scene admission printed no valid verdict: {error}"))
        })
    }

    #[cfg(test)]
    pub(crate) fn scripted(dir: &Path, body: &str) -> Self {
        use std::{fs, os::unix::fs::PermissionsExt as _};

        // The child runs from a pinned descriptor path, so `$script` names the
        // script's own path for the files a test body leaves next to it.
        let path = dir.join("admission");
        fs::write(
            &path,
            format!("#!/bin/sh\nscript='{}'\n{body}\n", path.display()),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self::new(File::open(&path).unwrap(), None)
    }

    /// An engine that cannot be executed: any Scene admission fails to start.
    #[cfg(test)]
    pub(crate) fn absent() -> Self {
        Self::new(File::open("/dev/null").unwrap(), None)
    }
}

fn arguments(
    project: &Path,
    dependencies: &BTreeMap<String, PathBuf>,
    assets: Option<&Path>,
    shader_worker: Option<&Path>,
) -> Result<Vec<OsString>, ChildError> {
    let content = crate::project_selection::content_arguments(dependencies, assets, shader_worker)
        .map_err(|error| ChildError::Failed(format!("{error:#}")))?;
    let mut args = vec!["inspect".into(), "--verdict".into(), project.into()];
    args.extend(content.into_iter().map(OsString::from));
    Ok(args)
}

/// Whether a project of `kind` gets its verdict from loading the scene. Other
/// resolved kinds are supported without loading anything.
fn loads(kind: ProjectKind) -> bool {
    kind == ProjectKind::Scene
}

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
/// A loaded scene with skipped features is `partial`, one reason per feature
/// (decision `scene/puppet-simulation-partial`).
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
    if !loads(resolved.project().kind()) {
        return Ok(Verdict::Supported {});
    }
    match load(resolved, assets, shader_worker, stop) {
        Ok(Some(admitted)) => Ok(loaded(&admitted.scene)),
        Ok(None) => bail!("scene admission cancelled"),
        Err(error) => refusal(error),
    }
}

fn loaded(scene: &Scene) -> Verdict {
    let skipped = scene.skipped_features();
    if skipped.is_empty() {
        Verdict::Supported {}
    } else {
        Verdict::Partial {
            reasons: skipped.iter().map(ToString::to_string).collect(),
        }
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
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use wlr_content::test_support::Mdl;
    use wlr_control::protocol::Verdict;
    use wlr_platform::StopToken;

    use super::{BTreeMap, ContentError, OsString, Path, arguments, refusal, verdict};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    /// A scene project with one puppet image layer, removed on drop. The
    /// material and shader come from the layered-anchors fixture as assets.
    struct PuppetScene(PathBuf);

    impl PuppetScene {
        fn new(mdl: &Mdl) -> Self {
            let root = std::env::temp_dir().join(format!(
                "wlr-scene-admission-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(root.join("models")).unwrap();
            std::fs::write(
                root.join("project.json"),
                br#"{"type":"scene","file":"scene.json"}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("scene.json"),
                br#"{"general":{"orthogonalprojection":{"width":8,"height":8}},
                    "objects":[{"image":"models/rig.json","origin":"4 4 0","size":"8 8"},
                               {"image":"models/rig.json","origin":"2 2 0","size":"4 4"}]}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("models/rig.json"),
                br#"{"material":"materials/blue.json","puppet":"models/rig.mdl"}"#,
            )
            .unwrap();
            std::fs::write(root.join("models/rig.mdl"), mdl.bytes()).unwrap();
            Self(root)
        }

        fn verdict(&self) -> Verdict {
            let resolved = crate::project_selection::resolve(&self.0, &BTreeMap::new()).unwrap();
            let assets =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/scenes/layered-anchors");
            verdict(&resolved, Some(&assets), None, &StopToken::default()).unwrap()
        }
    }

    impl Drop for PuppetScene {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn verdict_is_partial_for_simulated_bone() {
        let mdl = Mdl::two_bones()
            .with_clip("loop")
            .with_simulation(1, r#"{"a":null,"s":0,"r":true,"t":false}"#);
        assert_eq!(
            PuppetScene::new(&mdl).verdict(),
            Verdict::Partial {
                reasons: vec![
                    "puppet bone simulation is not played (models/rig.mdl, bone 1)".into()
                ],
            },
            "one model on two layers is one reason"
        );
    }

    #[test]
    fn verdict_is_supported_without_skipped_features() {
        let mdl = Mdl::two_bones()
            .with_clip("loop")
            .with_simulation(1, r#"{"a":null,"s":null,"r":true}"#);
        assert_eq!(PuppetScene::new(&mdl).verdict(), Verdict::Supported {});
    }

    #[test]
    fn arguments_carry_project_dependencies_assets_and_shader_worker() {
        let dependencies = BTreeMap::from([
            ("123".into(), "/wallpapers/base".into()),
            ("456".into(), "/wallpapers/another=base".into()),
        ]);
        let args = arguments(
            Path::new("/wallpapers/aurora"),
            &dependencies,
            Some(Path::new("/opt/wallarium/assets")),
            Some(Path::new("/opt/wallarium/shader-worker")),
        )
        .unwrap();
        assert_eq!(
            args,
            [
                "inspect",
                "--verdict",
                "/wallpapers/aurora",
                "--dependency",
                "123=/wallpapers/base",
                "--dependency",
                "456=/wallpapers/another=base",
                "--assets",
                "/opt/wallarium/assets",
                "--shader-worker",
                "/opt/wallarium/shader-worker",
            ]
            .map(OsString::from),
        );
        let mut parsed = BTreeMap::new();
        for [flag, value] in args[3..].as_chunks::<2>().0 {
            if flag == "--dependency" {
                crate::project_selection::argument(&mut parsed, value.to_str().unwrap()).unwrap();
            }
        }
        assert_eq!(parsed, dependencies);
    }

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
