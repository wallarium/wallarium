//! Inspect bounded scene loading without initializing a GPU.
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    // This example is its own host: the same Linux font roots as `wlr-app`.
    #[cfg(target_os = "linux")]
    wlr_content::set_system_font_roots(vec![
        "/usr/share/fonts".into(),
        "/usr/local/share/fonts".into(),
    ])
    .expect("system font roots are set once, first thing in main");
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    let mut json = false;
    let mut shader_worker = None;
    let mut cpu_budget = wlr_content::SceneCpuBudget::default();
    let mut explicit_budget = false;
    while let Some(option) = args.first() {
        if option == "--json" && !json {
            json = true;
            args.remove(0);
        } else if option == "--shader-worker" && shader_worker.is_none() {
            if args.len() < 2 {
                eprintln!("--shader-worker requires an absolute executable path");
                return ExitCode::from(2);
            }
            args.remove(0);
            shader_worker = Some(std::path::PathBuf::from(args.remove(0)));
        } else if option == "--scene-decoded-mib" && !explicit_budget {
            let Some(value) = args.get(1).and_then(|s| s.to_str()) else {
                eprintln!("--scene-decoded-mib requires an integer 1..1024");
                return ExitCode::from(2);
            };
            let parsed = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
                value
                    .parse::<u64>()
                    .ok()
                    .and_then(|mib| wlr_content::SceneCpuBudget::from_mib(mib).ok())
            } else {
                None
            };
            let Some(budget) = parsed else {
                eprintln!("--scene-decoded-mib requires an integer 1..1024");
                return ExitCode::from(2);
            };
            cpu_budget = budget;
            explicit_budget = true;
            args.drain(..2);
        } else if option.to_string_lossy().starts_with("--") {
            eprintln!(
                "unknown or duplicate inspect option: {}",
                option.to_string_lossy()
            );
            return ExitCode::from(2);
        } else {
            break;
        }
    }
    if shader_worker
        .as_ref()
        .is_some_and(|worker| !worker.is_absolute())
    {
        eprintln!("--shader-worker requires an absolute executable capability path");
        return ExitCode::from(2);
    }
    if args.is_empty() || args.len() > 2 {
        eprintln!(
            "usage: inspect [--json] [--shader-worker ABSOLUTE_PATH] [--scene-decoded-mib 1..1024] PROJECT [SHARED_ASSETS]"
        );
        return ExitCode::from(2);
    }
    // Retain one metadata snapshot: a later type change cannot dispatch a decoder.
    let scene = wlr_content::load_project(Path::new(&args[0])).and_then(|metadata| {
        if let Some(worker) = &shader_worker {
            let launcher = wlr_shader_worker::ShaderWorkerLauncher::new(worker);
            let options = wlr_content::SceneLoadOptions {
                shader_host: &launcher,
                deadline: std::time::Instant::now() + std::time::Duration::from_secs(30),
                // Standalone CPU inspection has a deadline; signal cancellation is a
                // separate managed-host contract, not evidence from this example.
                cancel: &(|| false),
            };
            wlr_content::load_scene_from_project_with_budget(
                Path::new(&args[0]),
                args.get(1).map(Path::new),
                &metadata,
                cpu_budget,
                Some(&options),
            )
        } else {
            wlr_content::load_scene_from_project_with_budget(
                Path::new(&args[0]),
                args.get(1).map(Path::new),
                &metadata,
                cpu_budget,
                None,
            )
        }
    });
    let scene = match scene {
        Ok(scene) => scene,
        Err(error) => {
            if json {
                let record = match &error {
                    wlr_content::ContentError::Cancelled { asset } => serde_json::json!({
                        "schema_version": 1, "status": "ERROR", "kind": "cancelled",
                        "asset": asset, "reason": "preparation cancelled",
                    }),
                    wlr_content::ContentError::Unsupported { asset, feature } => {
                        serde_json::json!({
                            "schema_version": 1, "status": "UNSUPPORTED", "kind": "unsupported",
                            "asset": asset, "reason": feature,
                        })
                    }
                    wlr_content::ContentError::Invalid { asset, reason } => serde_json::json!({
                        "schema_version": 1, "status": "ERROR", "kind": "invalid",
                        "asset": asset, "reason": reason,
                    }),
                    wlr_content::ContentError::ShaderWorkerCleanupUnconfirmed {
                        asset,
                        reason,
                        ..
                    } => {
                        serde_json::json!({
                            "schema_version":1,"status":"ERROR","kind":"cleanup_unconfirmed",
                            "asset":asset,"reason":reason,
                        })
                    }
                    wlr_content::ContentError::Io { asset, source } => serde_json::json!({
                        "schema_version": 1, "status": "ERROR", "kind": "io",
                        "asset": asset, "reason": source.to_string(),
                    }),
                };
                println!("{record}");
            } else {
                eprintln!("Error: {error}");
            }
            return ExitCode::FAILURE;
        }
    };
    if json {
        let mut record = serde_json::json!({
            "schema_version": 1, "status": "LOAD_SUPPORTED", "width": scene.width,
            "height": scene.height, "images": scene.images.len(),
            "particles": scene.particles.len(), "sounds": scene.sounds.len(),
        });
        record["scene_decoded_budget_bytes"] = serde_json::json!(cpu_budget.bytes());
        let snapshots=scene.images.iter().filter(|image| matches!(&image.source,wlr_content::ImageSource::AuthoredBase(pass) if pass.textures.values().any(|t| matches!(t,wlr_content::PassTexture::SceneSnapshot(_))))).count();
        if snapshots > 0 {
            record["scene_snapshot_contract"] = serde_json::json!({"consumers":snapshots,"format":"rgba8","levels":1,"sampling":"linear_clamp_to_edge","opaque_prefix":true,"upstream_default_pin":"a0ddce586e9ff12e9d31ca6b103f6036cc1b68fe","wlr_parity_proven":false,"limitations":["copybackground is a bounded port contract","custom clamp/border/repeat and parallax are not admitted"]});
        }
        let histories = scene
            .images
            .iter()
            .flat_map(|image| &image.effects)
            .filter(|effect| matches!(effect, wlr_content::ImageEffect::LocalCopy(_)))
            .count();
        if histories > 0 {
            record["local_history_contract"] = serde_json::json!({"copies":histories,"initial":"transparent","advance":"once_per_source_prepare","clock":"nondecreasing","reset":"source_recreate_or_extent_change","wlr_temporal_parity_proven":false,"limitations":["forward seek cannot be distinguished from elapsed monotonic time", "dynamic effect/object visibility unsupported", "authored rate has no inferred FPS law"]});
        }
        println!("{record}");
        return ExitCode::SUCCESS;
    }
    println!(
        "scene={}x{} images={} particles={}",
        scene.width,
        scene.height,
        scene.images.len(),
        scene.particles.len()
    );
    for image in &scene.images {
        let extent = image.source.extent();
        if let wlr_content::ImageSource::Raw(source) = &image.source {
            println!(
                "image={}x{} source=raw frames={} bytes={} effects={}",
                extent[0],
                extent[1],
                source.frame_count(),
                source.retained_bytes(),
                image.effects.len()
            );
        } else if let Some(texture) = image.source.as_texture() {
            println!(
                "image={}x{} bytes={} effects={}",
                extent[0],
                extent[1],
                texture.rgba.len(),
                image.effects.len()
            );
        } else if let wlr_content::ImageSource::TextureWithInfo { image: level, .. } = &image.source
        {
            println!(
                "image={}x{} bytes={} effects={}",
                extent[0],
                extent[1],
                level.bytes.len(),
                image.effects.len()
            );
        } else {
            println!(
                "image={}x{} source=authored-base effects={}",
                extent[0],
                extent[1],
                image.effects.len()
            );
        }
    }
    // Report all retained Raw frames for each authored binding as well. These
    // are per-binding bytes; shared immutable pixels may back multiple bindings.
    for pass in scene.images.iter().flat_map(|image| {
        let base = match &image.source {
            wlr_content::ImageSource::AuthoredBase(pass) => Some(pass.as_ref()),
            _ => None,
        };
        base.into_iter()
            .chain(image.effects.iter().filter_map(|effect| match effect {
                wlr_content::ImageEffect::AuthoredPass(pass) => Some(pass.as_ref()),
                _ => None,
            }))
    }) {
        for (slot, texture) in &pass.textures {
            if let wlr_content::PassTexture::SceneSnapshot(read) = texture {
                println!(
                    "scene-snapshot slot={slot} before-draw={} extent={}x{} policy=linear-clamp-rgba8-single-level port-contract=opaque-prefix",
                    read.before_draw, read.extent[0], read.extent[1]
                );
            }
            if let wlr_content::PassTexture::Raw(source) = texture {
                println!(
                    "raw-binding slot={} frames={} bytes={}",
                    slot,
                    source.frame_count(),
                    source.retained_bytes()
                );
            }
        }
    }
    for system in &scene.particles {
        println!(
            "particles capacity={} rate={} prewarm={}",
            system.max_count, system.rate, system.start_time
        );
    }
    ExitCode::SUCCESS
}
