//! Corpus check of audio reactivity (decision `audio/reactivity-static-file-check`). Steam content is not in
//! the repository, so the test is ignored; it reads `WLR_CORPUS_ROOT` (default:
//! the Steam workshop directory of Wallpaper Engine) and `WLR_ASSETS_ROOT`
//! (default: the Steam Wallpaper Engine `assets`).
//!
//! For every Scene it compares three answers: the author's
//! `supportsaudioprocessing` flag, the static analysis the manager uses, and
//! the prepared scene (`Scene::reads_audio_spectrum`, or a script calling
//! `registerAudioBuffers`). The static analysis must never miss a scene the
//! prepared one reads the spectrum in.
#[path = "support/shader_host.rs"]
mod shader_host;

use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};

fn steam(variable: &str, relative: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(
        || {
            PathBuf::from(std::env::var_os("HOME").expect("HOME"))
                .join(".local/share/Steam/steamapps")
                .join(relative)
        },
        PathBuf::from,
    )
}

#[test]
#[ignore = "reads the Steam workshop corpus (WLR_CORPUS_ROOT, WLR_ASSETS_ROOT)"]
fn corpus_static_audio_reactivity_covers_every_scene_that_reads_the_spectrum() {
    let root = steam("WLR_CORPUS_ROOT", "workshop/content/431960");
    let assets = steam("WLR_ASSETS_ROOT", "common/wallpaper_engine/assets");
    let assets = assets.is_dir().then_some(assets);
    let mut entries: Vec<_> = std::fs::read_dir(&root)
        .expect("corpus root")
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    let (mut scenes, mut flagged, mut reactive, mut prepared, mut loaded) = (0, 0, 0, 0, 0);
    let (mut flag_only, mut static_only) = (Vec::new(), Vec::new());
    let mut missed = Vec::new();
    for project in entries {
        let id = project.file_name().unwrap().to_string_lossy().into_owned();
        let Ok(resolved) = wlr_content::resolve_project(&project, &BTreeMap::new()) else {
            continue;
        };
        if resolved.project().kind() != wlr_content::ProjectKind::Scene {
            continue;
        }
        scenes += 1;
        let flag = resolved.project().supports_audio_processing();
        flagged += usize::from(flag);
        let started = Instant::now();
        let analysis = wlr_content::audio_reactivity(&resolved, assets.as_deref());
        let took = started.elapsed();
        let is_reactive = match &analysis {
            Ok(analysis) => analysis.is_reactive(),
            Err(_) => true,
        };
        reactive += usize::from(is_reactive);
        if flag && !is_reactive {
            flag_only.push(id.clone());
        }
        if !flag && is_reactive {
            static_only.push(id.clone());
        }
        let scripts = wlr_content::SceneScriptPlan::read(&resolved, assets.as_deref())
            .ok()
            .flatten()
            .is_some_and(|plan| plan.reads_audio_buffers());
        let options = wlr_content::SceneLoadOptions {
            shader_host: &shader_host::InProcess,
            deadline: Instant::now() + Duration::from_secs(120),
            cancel: &(|| false),
        };
        let scene = wlr_content::load_scene_from_resolved_with_options(
            &resolved,
            assets.as_deref(),
            &options,
        );
        let exact = match &scene {
            Ok(scene) => {
                loaded += 1;
                Some(scene.reads_audio_spectrum() || scripts)
            }
            Err(_) => scripts.then_some(true),
        };
        prepared += usize::from(exact == Some(true));
        if exact == Some(true) && !is_reactive {
            missed.push(id.clone());
        }
        println!(
            "{id}\tflag={flag}\tstatic={}\tprepared={}\t{:.1} ms",
            match &analysis {
                Ok(wlr_content::AudioReactivity::Reactive(reader)) => format!("yes ({reader})"),
                Ok(wlr_content::AudioReactivity::NotReactive(_)) => "no".into(),
                Err(error) => format!("error ({error})"),
            },
            match exact {
                Some(value) => value.to_string(),
                None => "not loaded".into(),
            },
            took.as_secs_f64() * 1000.0,
        );
    }
    println!(
        "scenes {scenes}: flag {flagged}, static {reactive}, prepared {prepared} of {loaded} loaded"
    );
    println!("flag but static no: {flag_only:?}");
    println!("static but no flag: {static_only:?}");
    assert!(scenes > 0, "no Scene in {}", root.display());
    assert!(
        missed.is_empty(),
        "static analysis misses spectrum readers: {missed:?}"
    );
}
