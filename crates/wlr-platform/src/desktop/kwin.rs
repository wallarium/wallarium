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
//! One connection to the D-Bus session bus:
//! 1. subscribe to `NameOwnerChanged` of `org.kde.KWin` and ask its owner
//!    (KWin may come up after the manager: then wait for it, no timer);
//! 2. write the script with this connection's unique name into the private
//!    runtime directory, `loadScript` it under a plugin name derived from
//!    that name, and `start` it;
//! 3. answer every `Snapshot(s)` call of the script on [`LAYOUT_PATH`]
//!    and publish the parsed snapshot through the [`Sink`].
//!
//! Only the current owner of `org.kde.KWin` may describe the layout: the
//! bus daemon sets the sender of every message, so another session client
//! cannot pass for KWin; its calls get no answer and change nothing. A lost
//! KWin ends the connection (every output `Unknown`); a stopped monitor
//! unloads the script, and a script whose snapshots stop being answered
//! unloads itself.
//!
//! The classification keeps the snapshot's facts and decides here: a window
//! covers an output when it is a normal window, dialog or utility window,
//! not in KWin's desktop layer (where this engine's own background
//! layer-surface and Plasma's desktop live), not minimized, hidden or hidden
//! by show-desktop, on the current virtual desktop of its output and on the
//! current activity.
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::Value;

use super::DesktopError;
use super::coverage::{OutputView, rect};
use super::snapshot::{Desktop, MAX_OUTPUTS, MAX_WINDOWS, Sink, valid_output};
use crate::dbus::{Connection, METHOD_CALL, METHOD_RETURN, Message, Next, SIGNAL};

/// KWin's well-known name on the session bus.
pub(crate) const KWIN: &str = "org.kde.KWin";
const SCRIPTING_PATH: &str = "/Scripting";
const SCRIPTING: &str = "org.kde.kwin.Scripting";
/// Where the script delivers its snapshots (`Snapshot`, one JSON string).
pub(crate) const LAYOUT_PATH: &str = "/io/github/wallarium/KWinLayout";
pub(crate) const LAYOUT_INTERFACE: &str = "io.github.wallarium.KWinLayout1";
pub(crate) const SNAPSHOT: &str = "Snapshot";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
/// Largest message accepted: a snapshot of [`MAX_WINDOWS`] windows at a few
/// hundred bytes each stays below it.
pub(crate) const MAX_MESSAGE: usize = 4 << 20;
/// Messages kept while waiting for a reply; a flood beyond ends the
/// connection.
const MAX_QUEUED: usize = 256;
/// Virtual desktops or activities one window may name.
const MAX_IDS: usize = 64;
/// `KWin::Layer::DesktopLayer`: layer-shell background surfaces (this
/// engine's wallpaper) and desktop windows (Plasma's desktop).
const DESKTOP_LAYER: i64 = 0;
/// A loaded script that sends no first snapshot within this bound failed
/// (a script error is only logged by KWin); the connection is retried.
const FIRST_SNAPSHOT: Duration = Duration::from_secs(10);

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

fn number(value: &Value, key: &str) -> Option<f64> {
    value[key].as_f64()
}

fn flag(value: &Value, key: &str) -> Result<bool, &'static str> {
    value[key].as_bool().ok_or("kwin window flag malformed")
}

fn ids(value: &Value) -> Result<Vec<&str>, &'static str> {
    let list = value.as_array().ok_or("kwin id list malformed")?;
    if list.len() > MAX_IDS {
        return Err("kwin id list exceeds bound");
    }
    list.iter()
        .map(|id| id.as_str().ok_or("kwin id malformed"))
        .collect()
}

/// The per-output view of one script snapshot.
///
/// # Errors
/// An unknown version, a malformed snapshot or one over the output or
/// window bounds.
pub(crate) fn parse_snapshot(root: &Value) -> Result<Desktop, &'static str> {
    if root["version"].as_u64() != Some(1) {
        return Err("unsupported kwin snapshot version");
    }
    let activity = root["activity"].as_str().ok_or("kwin activity missing")?;
    let outputs = root["outputs"].as_array().ok_or("kwin outputs missing")?;
    if outputs.len() > MAX_OUTPUTS {
        return Err("kwin snapshot exceeds output bound");
    }
    let mut desktop = Desktop::new();
    // Current virtual desktop per output (KWin may switch them per output).
    let mut current = BTreeMap::new();
    for output in outputs {
        let name = output["name"].as_str().ok_or("kwin output name missing")?;
        let area = rect(
            number(output, "x").ok_or("kwin output rect malformed")?,
            number(output, "y").ok_or("kwin output rect malformed")?,
            number(output, "width").ok_or("kwin output rect malformed")?,
            number(output, "height").ok_or("kwin output rect malformed")?,
        )
        .ok_or("kwin output rect malformed")?;
        let virtual_desktop = output["desktop"]
            .as_str()
            .ok_or("kwin output desktop missing")?;
        if current.insert(name, virtual_desktop).is_some() {
            return Err("duplicate kwin output");
        }
        // An output whose name the policy would refuse is never watched.
        if valid_output(name) {
            desktop.insert(name.to_owned(), OutputView::new(area));
        }
    }
    let windows = root["windows"].as_array().ok_or("kwin windows missing")?;
    if windows.len() > MAX_WINDOWS {
        return Err("kwin snapshot exceeds window bound");
    }
    for window in windows {
        let kind = window["kind"].as_str().ok_or("kwin window kind missing")?;
        let layer = window["layer"]
            .as_i64()
            .ok_or("kwin window layer missing")?;
        let output = window["output"]
            .as_str()
            .ok_or("kwin window output missing")?;
        let shown = !(flag(window, "minimized")?
            || flag(window, "hidden")?
            || flag(window, "showDesktop")?);
        let fullscreen = flag(window, "fullscreen")?;
        let desktops = ids(&window["desktops"])?;
        let activities = ids(&window["activities"])?;
        let area = rect(
            number(window, "x").ok_or("kwin window rect malformed")?,
            number(window, "y").ok_or("kwin window rect malformed")?,
            number(window, "width").ok_or("kwin window rect malformed")?,
            number(window, "height").ok_or("kwin window rect malformed")?,
        )
        .ok_or("kwin window rect malformed")?;
        if !matches!(kind, "normal" | "dialog" | "utility") || layer == DESKTOP_LAYER || !shown {
            continue;
        }
        // KWin decides desktop membership by the window's own output
        // (`Window::isOnCurrentDesktop`); an empty list is every desktop,
        // as is an empty activity list or no activity service.
        let Some(&virtual_desktop) = current.get(output) else {
            continue;
        };
        if !desktops.is_empty() && !desktops.contains(&virtual_desktop) {
            continue;
        }
        if !activities.is_empty() && !activity.is_empty() && !activities.contains(&activity) {
            continue;
        }
        for (name, view) in &mut desktop {
            let (x0, y0, x1, y1) = view.area;
            if area.0 < x1 && x0 < area.2 && area.1 < y1 && y0 < area.3 {
                view.windows.push(area);
            }
            if fullscreen && name == output {
                view.fullscreen = true;
            }
        }
    }
    Ok(desktop)
}

/// What one session knows and owns.
struct State {
    unique: String,
    plugin: String,
    /// Unique name of the current `org.kde.KWin` owner.
    owner: Option<String>,
    /// The script file until KWin has run it.
    file: Option<PathBuf>,
    loaded: bool,
    /// Until the first snapshot after a load: when to give up.
    first_by: Option<Instant>,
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
    let stream = super::ipc::connect_owned(bus, "D-Bus session bus")?;
    let mut connection = Connection::new(stream, stop, MAX_MESSAGE);
    let Some(unique) = connection.authenticate()? else {
        return Ok(false);
    };
    let plugin =
        plugin_name(&unique).ok_or(DesktopError::Message("unexpected unique bus name".into()))?;
    let mut state = State {
        unique,
        plugin,
        owner: None,
        file: None,
        loaded: false,
        first_by: None,
    };
    let result = watch(&mut connection, runtime, &mut state, sink);
    if state.loaded {
        // Best effort, no reply awaited: a stopped monitor must not wait on
        // KWin, and a lost KWin took the script with it.
        let destination = state.owner.as_deref().unwrap_or(KWIN);
        let _ = connection.notify(
            destination,
            SCRIPTING_PATH,
            SCRIPTING,
            "unloadScript",
            &[&state.plugin],
        );
    }
    if let Some(file) = state.file.take() {
        let _ = fs::remove_file(file);
    }
    result
}

/// A method call whose reply is awaited; messages in between are queued.
fn call(
    connection: &mut Connection<'_>,
    queued: &mut Vec<Message>,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    arguments: &[&str],
) -> Result<Option<Message>, DesktopError> {
    let mut overflow = false;
    let reply = connection.call(
        destination,
        path,
        interface,
        member,
        arguments,
        &mut |message| {
            if queued.len() < MAX_QUEUED {
                queued.push(message);
            } else {
                overflow = true;
            }
        },
    )?;
    if overflow {
        return Err(DesktopError::Message(
            format!("D-Bus message flood while waiting for {member}").into(),
        ));
    }
    Ok(reply)
}

fn watch(
    connection: &mut Connection<'_>,
    runtime: &Path,
    state: &mut State,
    sink: &mut Sink<'_>,
) -> Result<bool, DesktopError> {
    let mut queued = Vec::new();
    // Subscribed before asking: no owner change falls between the two.
    let rule = format!(
        "type='signal',sender='{BUS}',path='{BUS_PATH}',interface='{BUS}',member='NameOwnerChanged',arg0='{KWIN}'"
    );
    let Some(added) = call(
        connection,
        &mut queued,
        BUS,
        BUS_PATH,
        BUS,
        "AddMatch",
        &[&rule],
    )?
    else {
        return Ok(false);
    };
    if added.kind != METHOD_RETURN {
        return Err(DesktopError::Message("AddMatch refused".into()));
    }
    let Some(owner) = call(
        connection,
        &mut queued,
        BUS,
        BUS_PATH,
        BUS,
        "GetNameOwner",
        &[KWIN],
    )?
    else {
        return Ok(false);
    };
    // An error (`NameHasNoOwner`): KWin is not on the bus yet.
    if owner.kind == METHOD_RETURN {
        match owner.strings()?.as_slice() {
            [name] if !name.is_empty() => state.owner = Some((*name).to_owned()),
            _ => return Err(DesktopError::Message("malformed GetNameOwner reply".into())),
        }
    }
    loop {
        for message in std::mem::take(&mut queued) {
            handle(connection, state, sink, &message)?;
        }
        if state.owner.is_some() && !state.loaded {
            if load(connection, &mut queued, runtime, state)?.is_none() {
                return Ok(false);
            }
            state.first_by = Some(Instant::now() + FIRST_SNAPSHOT);
            continue;
        }
        if !queued.is_empty() {
            continue;
        }
        match connection.next(state.first_by)? {
            Next::Stop => return Ok(false),
            Next::Timeout => {
                return Err(DesktopError::Message(
                    "the KWin layout script sent no snapshot".into(),
                ));
            }
            Next::Message(message) => queued.push(message),
        }
    }
}

/// Writes and loads the script and starts it; `None` on stop.
fn load(
    connection: &mut Connection<'_>,
    queued: &mut Vec<Message>,
    runtime: &Path,
    state: &mut State,
) -> Result<Option<()>, DesktopError> {
    let owner = state.owner.clone().expect("loaded only with a KWin owner");
    let file = write_script(
        runtime,
        &state.plugin,
        &script(&state.unique, &state.plugin),
    )?;
    let path = file
        .to_str()
        .ok_or(DesktopError::Message("script path is not UTF-8".into()))?
        .to_owned();
    state.file = Some(file);
    let Some(reply) = call(
        connection,
        queued,
        &owner,
        SCRIPTING_PATH,
        SCRIPTING,
        "loadScript",
        &[&path, &state.plugin],
    )?
    else {
        return Ok(None);
    };
    if reply.kind != METHOD_RETURN {
        return Err(DesktopError::Message("KWin refused loadScript".into()));
    }
    if reply.int32()? < 0 {
        return Err(DesktopError::Message(
            format!("KWin already has a script named {}", state.plugin).into(),
        ));
    }
    state.loaded = true;
    // `start` runs every loaded script that is not running yet. `run` on
    // `/Scripting/Script<id>` is not used: KWin numbers scripts by the
    // length of its list, so after an unload two scripts can share an id
    // and the call reaches the other one.
    let Some(reply) = call(
        connection,
        queued,
        &owner,
        SCRIPTING_PATH,
        SCRIPTING,
        "start",
        &[],
    )?
    else {
        return Ok(None);
    };
    if reply.kind != METHOD_RETURN {
        return Err(DesktopError::Message(
            "KWin refused to start scripts".into(),
        ));
    }
    Ok(Some(()))
}

fn handle(
    connection: &mut Connection<'_>,
    state: &mut State,
    sink: &mut Sink<'_>,
    message: &Message,
) -> Result<(), DesktopError> {
    let is = |path: &str, interface: &str, member: &str| {
        message.path.as_deref() == Some(path)
            && message.interface.as_deref() == Some(interface)
            && message.member.as_deref() == Some(member)
    };
    if message.kind == SIGNAL
        && message.sender.as_deref() == Some(BUS)
        && is(BUS_PATH, BUS, "NameOwnerChanged")
    {
        let arguments = message.strings()?;
        let [name, _, new] = arguments[..] else {
            return Err(DesktopError::Message("malformed NameOwnerChanged".into()));
        };
        if name != KWIN {
            return Ok(());
        }
        match &state.owner {
            Some(owner) if owner != new => {
                return Err(DesktopError::Message("KWin left the session bus".into()));
            }
            Some(_) => {}
            None if !new.is_empty() => state.owner = Some(new.to_owned()),
            None => {}
        }
        return Ok(());
    }
    if message.kind != METHOD_CALL || !is(LAYOUT_PATH, LAYOUT_INTERFACE, SNAPSHOT) {
        return Ok(());
    }
    sink.events(1);
    let (Some(owner), Some(sender)) = (&state.owner, &message.sender) else {
        return Ok(());
    };
    if owner != sender {
        return Ok(());
    }
    let desktop = match message.strings().ok().as_deref() {
        Some([text]) => serde_json::from_str::<Value>(text)
            .map_err(|_| "kwin snapshot is not JSON")
            .and_then(|root| parse_snapshot(&root)),
        _ => Err("kwin snapshot is not one string"),
    };
    sink.snapshot(desktop);
    // KWin has read the file once its script runs.
    if let Some(file) = state.file.take() {
        let _ = fs::remove_file(file);
    }
    state.first_by = None;
    connection.reply(message.serial, sender)?;
    Ok(())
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
