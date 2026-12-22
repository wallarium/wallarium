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
//! a script whose snapshots stop being answered unloads itself.
use std::{
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
};

use super::DesktopError;
use super::shell_feed::{Address, Feed, Link};
use super::snapshot::Sink;
use crate::dbus::METHOD_RETURN;

const SCRIPTING_PATH: &str = "/Scripting";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
/// KWin's well-known name and where the script delivers its snapshots.
pub(crate) const KWIN: Address = Address {
    name: "org.kde.KWin",
    path: "/io/github/wallarium/KWinLayout",
    interface: "io.github.wallarium.KWinLayout1",
};

/// The script, with `"__PEER__"` and `"__PLUGIN__"` to fill in.
pub(crate) const SCRIPT: &str = include_str!("kwin_layout.js");

/// The KWin plugin name for the connection with unique bus name `unique`
/// (`:1.42` gives `wallarium-layout-1-42`); `None` for a name
/// that is not a unique bus name.
pub(crate) fn plugin_name(unique: &str) -> Option<String> {
    let rest = unique.strip_prefix(':')?;
    let valid = !rest.is_empty()
        && rest.len() <= 64
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    valid.then(|| format!("wallarium-layout-{}", rest.replace('.', "-")))
}

/// The script text for this connection: the placeholders replaced by JSON
/// string literals, so no value can end the string it is placed in.
pub(crate) fn script(unique: &str, plugin: &str) -> String {
    let quote = |value: &str| serde_json::to_string(value).expect("a string serializes");
    SCRIPT
        .replace("\"__PEER__\"", &quote(unique))
        .replace("\"__PLUGIN__\"", &quote(plugin))
}

/// What one session knows and owns.
struct Script<'a> {
    runtime: &'a Path,
    unique: String,
    plugin: String,
    /// The script file until KWin has run it.
    file: Option<PathBuf>,
    loaded: bool,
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
        let plugin = plugin_name(&unique)
            .ok_or(DesktopError::Message("unexpected unique bus name".into()))?;
        Ok(Script {
            runtime,
            unique,
            plugin,
            file: None,
            loaded: false,
        })
    })
}

impl Feed for Script<'_> {
    const ADDRESS: Address = KWIN;

    /// Writes and loads the script and starts it.
    fn subscribe(
        &mut self,
        link: &mut Link<'_, '_>,
        owner: &str,
    ) -> Result<Option<()>, DesktopError> {
        let file = write_script(
            self.runtime,
            &self.plugin,
            &script(&self.unique, &self.plugin),
        )?;
        let path = file
            .to_str()
            .ok_or(DesktopError::Message("script path is not UTF-8".into()))?
            .to_owned();
        self.file = Some(file);
        let Some(reply) = link.call(
            owner,
            SCRIPTING_PATH,
            SCRIPTING,
            "loadScript",
            &[&path, &self.plugin],
        )?
        else {
            return Ok(None);
        };
        if reply.kind != METHOD_RETURN {
            return Err(DesktopError::Message("KWin refused loadScript".into()));
        }
        if reply.int32()? < 0 {
            return Err(DesktopError::Message(
                format!("KWin already has a script named {}", self.plugin).into(),
            ));
        }
        self.loaded = true;
        // `start` runs every loaded script that is not running yet. `run` on
        // `/Scripting/Script<id>` is not used: KWin numbers scripts by the
        // length of its list, so after an unload two scripts can share an id
        // and the call reaches the other one.
        let Some(reply) = link.call(owner, SCRIPTING_PATH, SCRIPTING, "start", &[])? else {
            return Ok(None);
        };
        if reply.kind != METHOD_RETURN {
            return Err(DesktopError::Message(
                "KWin refused to start scripts".into(),
            ));
        }
        Ok(Some(()))
    }

    /// KWin has read the file once its script runs.
    fn delivered(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = fs::remove_file(file);
        }
    }

    fn close(mut self, link: &mut Link<'_, '_>, owner: Option<&str>) {
        if self.loaded {
            // Best effort, no reply awaited: a stopped monitor must not wait on
            // KWin, and a lost KWin took the script with it.
            let _ = link.connection.notify(
                owner.unwrap_or(KWIN.name),
                SCRIPTING_PATH,
                SCRIPTING,
                "unloadScript",
                &[&self.plugin],
            );
        }
        self.delivered();
    }
}

/// Writes `text` to a new file `<name>.js` in `runtime`, which is created
/// (mode 0700) if missing and must be a directory of this user that nobody
/// else can enter. The file is created exclusively: an existing file or
/// symlink at that path is an error, never followed or reused.
pub(crate) fn write_script(
    runtime: &Path,
    name: &str,
    text: &str,
) -> Result<PathBuf, DesktopError> {
    if !runtime.is_absolute() {
        return Err(DesktopError::Message(
            "runtime directory is not absolute".into(),
        ));
    }
    match fs::DirBuilder::new().mode(0o700).create(runtime) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(DesktopError::Context {
                message: "creating the runtime directory".into(),
                source: Box::new(error.into()),
            });
        }
    }
    let metadata = fs::symlink_metadata(runtime)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(DesktopError::Message(
            "runtime directory is not private".into(),
        ));
    }
    let path = runtime.join(format!("{name}.js"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(|error| DesktopError::Context {
            message: format!("creating {}", path.display()).into(),
            source: Box::new(error.into()),
        })?;
    file.write_all(text.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
#[path = "kwin_tests.rs"]
pub(crate) mod tests;
