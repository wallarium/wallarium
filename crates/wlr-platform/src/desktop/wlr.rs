//! Layout adapter for wlroots compositors without a layout IPC of their
//! own: `wlr-foreign-toplevel-management` through `wlr_platform` (decision
//! `platform/wlr-foreign-toplevel-layout`). The protocol has no geometry,
//! so an output is `Fullscreen` while a focused fullscreen toplevel is on it
//! and `Unknown` otherwise; `occluded` never acts here.
use std::os::unix::net::UnixStream;

use super::DesktopError;
use super::snapshot::Sink;

/// One connection lifetime; `Ok(false)` once stopped.
pub(crate) fn session(stop: &UnixStream, sink: &mut Sink<'_>) -> Result<bool, DesktopError> {
    crate::watch_toplevels(stop, |layout| {
        sink.fullscreen(&layout.fullscreen, layout.toplevels);
    })?;
    Ok(false)
}
