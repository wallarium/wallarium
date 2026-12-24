//! A settings file for a server under test: what the server wants already, written
//! as the person would, and the changes a client sends.
//!
//! No thread follows the file: what it does once a change has ended happens before
//! the next one ([`run_change`]). A wallpaper is named by its path.

use wlr_control::protocol::{
    self as wire, DesktopMode, Keys, ManagerSettings, MonitorsChange, Reply, Request, ServerFrame,
    WallpaperChange,
};

use std::os::unix::net::UnixStream;

use super::super::*;
use crate::{
    config::WallpaperAudio,
    manager_runtime::{
        control::{Dispatch, Incoming, Refusal},
        desktop_policy::Mode,
    },
};

fn name(directory: &Path) -> Value {
    directory.to_str().expect("a path in Unicode").into()
}

/// The wallpaper `assignment` shows.
fn shown(assignment: &Assignment) -> &Path {
    assignment.preset.as_ref().unwrap_or(&assignment.project)
}

fn wallpaper(directory: &Path, set: Keys) -> WallpaperChange {
    WallpaperChange {
        wallpaper: name(directory),
        set,
        properties: Keys::new(),
        outputs: None,
    }
}

fn properties(assignment: &Assignment) -> Keys {
    let values = assignment.to_wire().properties.into_iter();
    let spelled = |(name, value)| Some((name, wlr_config::property_key(&value)?));
    values.filter_map(spelled).collect()
}

/// The change that makes the monitors show `assignments`, each with all it says.
/// Assignments of one wallpaper agree on the keys that belong to the wallpaper.
pub(in crate::manager_runtime) fn choice<'a>(
    assignments: impl IntoIterator<Item = &'a Assignment>,
) -> SettingsChange {
    let mut change = SettingsChange::default();
    let mut told = BTreeMap::new();
    for assignment in assignments {
        let directory = shown(assignment);
        let mut set = wlr_config::monitor_keys(&assignment.to_wire());
        set.insert("wallpaper".into(), name(directory));
        change.monitors.push(MonitorsChange {
            outputs: vec![assignment.output.clone()],
            set,
        });
        let keys = wlr_config::wallpaper_keys(&assignment.to_wire());
        if let Some(told) = told.insert(directory, keys.clone()) {
            assert_eq!(told, keys, "one wallpaper has one set of keys");
        } else {
            change.wallpapers.push(wallpaper(directory, keys));
        }
        let properties = properties(assignment);
        if !properties.is_empty() {
            change.wallpapers.push(WallpaperChange {
                properties,
                outputs: Some(vec![assignment.output.clone()]),
                ..wallpaper(directory, Keys::new())
            });
        }
    }
    change
}

/// A client chooses the wallpapers of `assignments`.
pub(in crate::manager_runtime) fn choose<'a>(
    assignments: impl IntoIterator<Item = &'a Assignment>,
) -> Request {
    Request::Change(choice(assignments))
}

/// What `now` says otherwise than `before`.
fn difference(before: &Keys, mut now: Keys) -> Keys {
    for name in before.keys() {
        now.entry(name.clone()).or_insert(Value::Null);
    }
    now.retain(|name, value| before.get(name) != Some(value));
    now
}

/// Changes what the wallpapers do, from the first assignment of a pair to the
/// second, and chooses none.
pub(in crate::manager_runtime) fn edit<'a>(
    pairs: impl IntoIterator<Item = (&'a Assignment, &'a Assignment)>,
) -> Request {
    let mut change = SettingsChange::default();
    for (before, now) in pairs {
        let directory = shown(now);
        assert_eq!(directory, shown(before), "no choice");
        let outputs = vec![now.output.clone()];
        let (old, new) = (before.to_wire(), now.to_wire());
        let set = difference(
            &wlr_config::monitor_keys(&old),
            wlr_config::monitor_keys(&new),
        );
        change.monitors.push(MonitorsChange {
            outputs: outputs.clone(),
            set,
        });
        let keys = wlr_config::wallpaper_keys(&new);
        let entry = wallpaper(
            directory,
            difference(&wlr_config::wallpaper_keys(&old), keys),
        );
        if !entry.set.is_empty() && !change.wallpapers.contains(&entry) {
            change.wallpapers.push(entry);
        }
        let properties = difference(&properties(before), properties(now));
        if !properties.is_empty() {
            change.wallpapers.push(WallpaperChange {
                properties,
                outputs: Some(outputs),
                ..wallpaper(directory, Keys::new())
            });
        }
    }
    change.monitors.retain(|monitors| !monitors.set.is_empty());
    Request::Change(change)
}

/// `outputs` are to show nothing.
pub(in crate::manager_runtime) fn show_nothing(outputs: &[&str]) -> Request {
    set(outputs, json!({"wallpaper": "none"}))
}

/// Keys of `[monitor.…]` for `outputs`.
pub(in crate::manager_runtime) fn set(outputs: &[&str], keys: Value) -> Request {
    Request::Change(SettingsChange {
        monitors: vec![MonitorsChange {
            outputs: outputs.iter().map(|&output| output.to_owned()).collect(),
            set: serde_json::from_value(keys).unwrap(),
        }],
        ..SettingsChange::default()
    })
}

/// All of the sound of the wallpaper in `directory`.
pub(in crate::manager_runtime) fn sound(directory: &Path, audio: &wire::WallpaperAudio) -> Request {
    Request::Change(SettingsChange {
        wallpapers: vec![wallpaper(directory, wlr_config::sound_keys(audio))],
        ..SettingsChange::default()
    })
}

/// Property values of the wallpaper in `directory` on `outputs`; `null` takes a
/// value back.
pub(in crate::manager_runtime) fn property_of(
    directory: &Path,
    outputs: &[&str],
    values: &Value,
) -> Request {
    let outputs = outputs.iter().map(|&output| output.to_owned()).collect();
    Request::Change(SettingsChange {
        wallpapers: vec![values_of(directory, outputs, values)],
        ..SettingsChange::default()
    })
}

fn values_of(directory: &Path, outputs: Vec<String>, values: &Value) -> WallpaperChange {
    WallpaperChange {
        properties: serde_json::from_value(values.clone()).unwrap(),
        outputs: Some(outputs),
        ..wallpaper(directory, Keys::new())
    }
}

/// [`property_of`] what `outputs` show now.
pub(in crate::manager_runtime) fn property(
    server: &Server,
    outputs: &[&str],
    values: &Value,
) -> Request {
    let mut shows: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
    for output in outputs {
        let directory = shown(&server.desired[*output]);
        shows.entry(directory).or_default().push((*output).into());
    }
    let entries = shows.into_iter();
    let entries = entries.map(|(directory, outputs)| values_of(directory, outputs, values));
    Request::Change(SettingsChange {
        wallpapers: entries.collect(),
        ..SettingsChange::default()
    })
}

/// All settings of the service itself.
pub(in crate::manager_runtime) fn service(manager: &ManagerSettings) -> Request {
    choose_with(&[], manager)
}

/// [`choose`] and [`service`] in one change.
pub(in crate::manager_runtime) fn choose_with(
    assignments: &[Assignment],
    manager: &ManagerSettings,
) -> Request {
    let mut service = wlr_config::service_keys(manager, DesktopMode::Auto);
    // Whether the power rules act at all is no part of these settings.
    service.power.remove("automatic");
    let chosen = choice(assignments);
    Request::Change(SettingsChange {
        monitors: chosen.monitors,
        wallpapers: chosen.wallpapers,
        ..service
    })
}

/// [`choose`] with all of the sound of the wallpaper.
pub(in crate::manager_runtime) fn choose_with_sound(
    assignment: &Assignment,
    audio: &wire::WallpaperAudio,
) -> Request {
    let mut change = choice([assignment]);
    let keys = change.wallpapers.iter_mut();
    let entry = keys.into_iter().find(|entry| entry.outputs.is_none());
    let entry = entry.expect("a choice says all keys of the wallpaper");
    entry.set.extend(wlr_config::sound_keys(audio));
    Request::Change(change)
}

/// The text that acts in the service.
pub(in crate::manager_runtime) fn text(server: &Server) -> String {
    let desk = server.settings.as_ref().expect("a settings file");
    let text = desk.state().text();
    text.expect("a text")
}

/// The revision of an accepted change.
pub(in crate::manager_runtime) fn revision(reply: &ServerFrame) -> u64 {
    match reply {
        ServerFrame::Result {
            reply: Reply::Changed { revision, .. },
            ..
        } => *revision,
        reply => panic!("expected an accepted change, got {reply:?}"),
    }
}

/// What the file says when it asks for what `server` wants now.
fn wanted(server: &Server) -> SettingsChange {
    let mut change = choice(server.desired.values());
    let mut heard = BTreeSet::new();
    for project in server.desired.values().map(|wanted| &wanted.project) {
        let audio = server.wallpapers.audio(project);
        if heard.insert(project) && audio != WallpaperAudio::default() {
            let keys = wlr_config::sound_keys(&audio.wire());
            change.wallpapers.push(wallpaper(project, keys));
        }
    }
    // Two entries of one wallpaper may not name the same key twice.
    let mut merged: Vec<WallpaperChange> = Vec::new();
    for entry in change.wallpapers {
        let same = merged
            .iter_mut()
            .find(|one| one.wallpaper == entry.wallpaper && one.outputs == entry.outputs);
        match same {
            Some(one) => {
                let given = entry.set.into_iter().filter(|(_, value)| !value.is_null());
                one.set.extend(given);
            }
            None => merged.push(entry),
        }
    }
    let status = server.wire_status(&mut Default::default());
    let mode = match server.desktop.mode {
        Mode::Off => DesktopMode::Off,
        Mode::Auto => DesktopMode::Auto,
    };
    SettingsChange {
        monitors: change.monitors,
        wallpapers: merged,
        ..wlr_config::service_keys(&status.settings, mode)
    }
}

impl Desk {
    /// The monitors a client can name, all connected.
    fn know(&self, outputs: impl IntoIterator<Item = String>) {
        let mut state = self.state();
        for output in outputs {
            let known = |(one, _): &(Monitor, _)| one.connector() == output;
            if !state.monitors.iter().any(known) {
                let monitor = OneMonitor::parse(&output).expect("the name of a monitor");
                state
                    .monitors
                    .push((Monitor::new(monitor, None), Some(true)));
            }
        }
    }
}

/// From now on `server` has a settings file, which says what the server wants
/// already. `others` are monitors without a wallpaper.
pub(in crate::manager_runtime) fn follow(server: &mut Server, others: &[&str]) -> Arc<Desk> {
    // An empty file would be a broken one.
    follow_with(server, others, "# Settings\n")
}

/// [`follow`] with a file that begins with `head`.
pub(in crate::manager_runtime) fn follow_with(
    server: &mut Server,
    others: &[&str],
    head: &str,
) -> Arc<Desk> {
    let directory = server.directory.join("settings");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.toml");
    std::fs::write(&path, head).unwrap();
    let desk = Desk::new(&path, None, None).unwrap();
    desk.know(server.desired.keys().cloned());
    desk.know(others.iter().map(|&output| output.to_owned()));

    let prepared = desk.prepare(&wanted(server));
    let prepared = prepared.unwrap_or_else(|error| panic!("{error:?}"));
    let text = edited(head, &prepared.changes);
    std::fs::write(&path, &text).unwrap();
    for (output, wanted) in &server.desired {
        let assignment = match &prepared.resolved.monitors[output] {
            Planned::Show { assignment, .. } => assignment,
            Planned::Absent { .. } if !shown(wanted).exists() => continue,
            planned => panic!("{output} by this file: {planned:?}\n{text}"),
        };
        let planned = Assignment::from_wire(assignment).unwrap();
        assert_eq!(planned, *wanted, "{output} by this file:\n{text}");
    }
    let resolved = prepared.resolved.clone();
    drop(prepared);
    let mut state = desk.state();
    state.settled = Some(text);
    state.resolved = Some(resolved);
    drop(state);
    server.settings = Some(Arc::clone(&desk));
    desk
}

/// One pass of the loop over the settings, with what the thread of the file does
/// beside it once a change has ended. The file itself is not written: what
/// waits for that acts all the same.
pub(in crate::manager_runtime) fn pass(server: &mut Server) -> Result<()> {
    let Some(desk) = server.settings.clone() else {
        return Ok(());
    };
    if std::mem::take(&mut desk.state().stale) {
        let turn = desk.turn().expect("nobody else prepares");
        desk.offer_current(turn, false);
    }
    server.poll_settings(&wlr_platform::StopToken::default())
}

/// The directory of the wallpaper the settings have for `output`, with the
/// changes that are not in the file yet. `None` while they are being worked out.
pub(in crate::manager_runtime) fn wished(server: &Server, output: &str) -> Option<Option<PathBuf>> {
    let desk = server.settings.as_ref()?;
    let state = desk.state();
    if state.stale || state.taken || state.offer.is_some() || !state.failed.is_empty() {
        return None;
    }
    let planned = state.resolved.as_ref()?.monitors.get(output);
    Some(planned.and_then(|planned| match planned {
        Planned::Show { assignment, .. } => Some(assignment.project.clone()),
        _ => None,
    }))
}

/// Runs `change` as the service does for the client on `stream`: prepared around
/// the loop, then taken by it. A server without a settings file gets one
/// ([`follow`]).
///
/// # Errors
///
/// It is refused before the loop. A refusal by the loop is a reply.
pub(in crate::manager_runtime) fn run_change(
    server: &mut Server,
    stream: &UnixStream,
    id: u64,
    change: &SettingsChange,
) -> Result<()> {
    let desk = match &server.settings {
        Some(desk) => Arc::clone(desk),
        None => follow(server, &[]),
    };
    let stop = wlr_platform::StopToken::default();
    pass(server)?;
    let named = change.monitors.iter();
    desk.know(named.flat_map(|monitors| monitors.outputs.clone()));
    let prepared = desk.prepare(change).map_err(|error| {
        let message = format!("{}: {:?}", error.message, error.refused);
        Refusal::new(error.code, message)
    })?;
    let now = Instant::now();
    let dispatch = Dispatch {
        stream: stream.try_clone()?,
        incoming: Incoming::Change {
            id,
            prepared: Box::new(prepared),
            contract: wire::Contract::PROTOCOL,
            real_since: now,
        },
        since: now,
        dequeued: now,
    };
    server.dispatch(dispatch, &stop);
    Ok(())
}
