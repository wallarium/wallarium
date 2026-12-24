//! KWin (KDE Plasma) adapter of the layout signal.
//!
//! KWin offers no window list with geometry to other processes: its D-Bus
//! interface `org.kde.KWin` answers only for one window by UUID
//! (`getWindowInfo`) and has no change signals, and the Wayland protocols
//! that list windows either carry no geometry (`ext-foreign-toplevel-list`)
//! or no output, window type, per-output desktop or activity
//! (`org_kde_plasma_window_management`). KWin's own scripting API has all
//! of it, so the seam is a small KWin script (`kwin_layout.js`) that reads
//! the layout inside KWin and hands a snapshot to this process.
//!
//! The connection is the common one of [`super::shell_feed`]; to subscribe,
//! this adapter writes the script with the connection's unique name into the
//! private runtime directory, `loadScript`s it under a plugin name derived
//! from that name and `start`s it. A stopped monitor unloads the script, and
//! a script whose monitor is no longer on the bus unloads itself.
use std::{os::unix::net::UnixStream, path::Path};

use super::DesktopError;
use super::kwin_script::{self, KWIN_NAME, LoadedScript};
use super::shell_feed::{Address, Feed, Link};
use super::snapshot::Sink;

/// KWin's well-known name and where the script delivers its snapshots.
pub(crate) const KWIN: Address = Address {
    name: KWIN_NAME,
    path: "/io/github/wallarium/KWinLayout",
    interface: "io.github.wallarium.KWinLayout1",
};

/// The layout part of the script (`kwin_script::text` adds the common part).
pub(crate) const SCRIPT: &str = include_str!("kwin_layout.js");

/// What one session knows and owns.
struct Layout<'a> {
    runtime: &'a Path,
    unique: String,
    plugin: String,
    script: Option<LoadedScript>,
}

/// One connection lifetime on the session bus at `bus`; `runtime` is the
/// private directory the script file is written to. `Ok(false)` once `stop`
/// is shut down.
pub(crate) fn session(
    bus: &Path,
    runtime: &Path,
    stop: &UnixStream,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    super::shell_feed::session(bus, stop, sink, |unique| {
        let plugin = kwin_script::plugin_name("layout", &unique)
            .ok_or(DesktopError::Message("unexpected unique bus name".into()))?;
        Ok(Layout {
            runtime,
            unique,
            plugin,
            script: None,
        })
    })
}

impl Feed for Layout<'_> {
    const ADDRESS: Address = KWIN;

    /// Writes and loads the script and starts it.
    fn subscribe(
        &mut self,
        link: &mut Link<'_, '_>,
        owner: &str,
    ) -> Result<Option<()>, DesktopError> {
        let text = kwin_script::text(SCRIPT, &self.unique, &self.plugin);
        self.script = LoadedScript::load(link, owner, self.runtime, self.plugin.clone(), &text)?;
        Ok(self.script.is_some().then_some(()))
    }

    fn delivered(&mut self) {
        if let Some(script) = &mut self.script {
            script.ran();
        }
    }

    fn close(self, link: &mut Link<'_, '_>, owner: Option<&str>) {
        if let Some(script) = self.script {
            script.unload(link, owner.unwrap_or(KWIN.name));
        }
    }
}

#[cfg(test)]
#[path = "kwin_tests.rs"]
pub(crate) mod tests;
