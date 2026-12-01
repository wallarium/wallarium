//! Linux media source and optional worker delivery.

use std::os::unix::net::UnixStream;

use anyhow::{Result, ensure};

#[path = "media_art.rs"]
mod art;
#[path = "media_mpris.rs"]
mod mpris;
pub(crate) use art::{ThumbnailFile, read_thumbnail};
pub(crate) use mpris::Source;

pub(crate) const DIAGNOSTIC_PREFIX: &str = "manager MPRIS";

/// Checks that Linux can send the entire optional frame as one chunk.
pub(crate) fn check_media_frame(stream: &UnixStream, frame: &[u8]) -> Result<()> {
    // Linux splits Unix stream writes above half SO_SNDBUF minus 64 bytes.
    // A single chunk keeps a failed optional send from corrupting later commands.
    let buffer = rustix::net::sockopt::socket_send_buffer_size(stream)?;
    ensure!(
        frame.len() <= (buffer / 2).saturating_sub(64),
        "socket cannot fit a media frame in one write"
    );
    Ok(())
}
