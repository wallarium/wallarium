//! A script of this engine inside KWin: written to the private runtime
//! directory, loaded over `org.kde.kwin.Scripting` and unloaded again.
//!
//! The text of every script is [`PEER`] (how it talks to this process) and
//! its own part, with the connection's unique bus name and the plugin name
//! filled in. A script unloads itself when that bus name is gone; a manager that
//! does not answer for a while keeps its scripts.
use std::{
    fs,
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::DesktopError;
use super::shell_feed::Link;
use crate::dbus::METHOD_RETURN;

/// KWin's well-known name on the session bus.
pub(crate) const KWIN_NAME: &str = "org.kde.KWin";
const SCRIPTING_PATH: &str = "/Scripting";
const SCRIPTING: &str = "org.kde.kwin.Scripting";

/// The common part of the scripts, with `"__PEER__"` and `"__PLUGIN__"`.
const PEER: &str = include_str!("kwin_peer.js");

/// The KWin plugin name of the `role` script for the connection with unique
/// bus name `unique` (`layout` and `:1.42` give `wallarium-layout-1-42`);
/// `None` for a name that is not a unique bus name.
pub(crate) fn plugin_name(role: &str, unique: &str) -> Option<String> {
    let rest = unique.strip_prefix(':')?;
    let valid = !rest.is_empty()
        && rest.len() <= 64
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    valid.then(|| format!("wallarium-{role}-{}", rest.replace('.', "-")))
}

/// The whole script text of `part` for this connection: the placeholders
/// replaced by JSON string literals, so no value can end the string it is
/// placed in.
pub(crate) fn text(part: &str, unique: &str, plugin: &str) -> String {
    let quote = |value: &str| serde_json::to_string(value).expect("a string serializes");
    let peer = PEER
        .replace("\"__PEER__\"", &quote(unique))
        .replace("\"__PLUGIN__\"", &quote(plugin));
    peer + part
}

/// One script loaded into KWin.
pub(crate) struct LoadedScript {
    plugin: String,
    /// The script file until KWin has run it.
    file: Option<PathBuf>,
}

impl LoadedScript {
    /// Writes `text` to a file in the private directory `runtime`, loads it
    /// into the KWin that is `owner` under the name `plugin` and starts it.
    /// `None` on stop. After a failure or stop nothing stays loaded.
    pub(crate) fn load(
        link: &mut Link<'_, '_>,
        owner: &str,
        runtime: &Path,
        plugin: String,
        text: &str,
    ) -> Result<Option<Self>, DesktopError> {
        let file = write_script(runtime, &plugin, text)?;
        let mut script = Self {
            plugin,
            file: Some(file),
        };
        let started = script.start(link, owner);
        if !matches!(started, Ok(Some(()))) {
            script.unload(link, owner);
            return started.map(|_| None);
        }
        Ok(Some(script))
    }

    fn start(&mut self, link: &mut Link<'_, '_>, owner: &str) -> Result<Option<()>, DesktopError> {
        let path = self
            .file
            .as_deref()
            .and_then(Path::to_str)
            .ok_or(DesktopError::Message("script path is not UTF-8".into()))?;
        let Some(reply) = link.call(
            owner,
            SCRIPTING_PATH,
            SCRIPTING,
            "loadScript",
            &[path, &self.plugin],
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

    /// The name it is loaded under.
    pub(crate) fn plugin(&self) -> &str {
        &self.plugin
    }

    /// The script answered: KWin has read the file.
    pub(crate) fn ran(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = fs::remove_file(file);
        }
    }

    /// Unloads the script and waits until KWin did, so that the script that
    /// replaces it never runs next to it: KWin deletes an unloaded script
    /// only when it returns to its event loop, and until then the old one
    /// still answers KWin's signals. `None` on stop.
    pub(crate) fn remove(
        mut self,
        link: &mut Link<'_, '_>,
        owner: &str,
    ) -> Result<Option<()>, DesktopError> {
        self.ran();
        let reply = link.call(
            owner,
            SCRIPTING_PATH,
            SCRIPTING,
            "unloadScript",
            &[&self.plugin],
        )?;
        Ok(reply.map(drop))
    }

    /// Best effort, no reply awaited: a stopped monitor must not wait on
    /// KWin, and a lost KWin took the script with it.
    pub(crate) fn unload(mut self, link: &mut Link<'_, '_>, owner: &str) {
        let _ = link.connection.notify(
            owner,
            SCRIPTING_PATH,
            SCRIPTING,
            "unloadScript",
            &[&self.plugin],
        );
        self.ran();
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
#[path = "kwin_script_tests.rs"]
mod tests;
