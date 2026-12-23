//! Media files made for one run, not kept in the repository.
use std::path::Path;
use std::process::Command;

/// Makes `file` with the installed FFmpeg.
pub fn ffmpeg(file: &Path, arguments: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-loglevel", "error"])
        .args(arguments)
        .arg(file)
        .status()
        .expect("FFmpeg makes the media files");
    assert!(status.success(), "{}", file.display());
}
