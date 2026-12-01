#[cfg(unix)]
fn main() -> std::io::Result<()> {
    match std::env::args_os().nth(1) {
        Some(mode) if mode == "--text-batch" => wlr_script::run_text_worker_stdio(),
        Some(mode) if mode == "--scene-snapshot" => wlr_script::run_scene_worker_stdio(),
        Some(mode) if mode == "--scene-live" => wlr_script::run_scene_live_stdio(),
        None => wlr_script::run_worker_stdio(),
        Some(_) => Err(std::io::ErrorKind::InvalidInput.into()),
    }
}

#[cfg(not(unix))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "SceneScript child supervision is not implemented for this platform",
    ))
}
