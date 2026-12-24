//! From what the user sees and wants on each monitor to one `change` of the
//! settings.
//!
//! The window edits whole assignments: a form shows every field. The service is
//! told only the keys that differ from what the form was filled with, spelled
//! as in the settings file ([`wlr_config::monitor_keys`]). So a change made
//! elsewhere meanwhile is neither refused nor lost.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde_json::Value;
use wlr_config::{monitor_keys, property_key, sound_keys, wallpaper_keys};
use wlr_control::protocol::{
    Assignment, Keys, MonitorsChange, SettingsChange, Status, WallpaperAudio, WallpaperChange,
};

use crate::assign::shown_dir;

/// What the user wants on some monitors.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    wishes: BTreeMap<String, Wish>,
    /// The wallpaper was chosen, even if it is the one there: a new try.
    choice: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Wish {
    /// The assignment the user started from.
    shown: Option<Assignment>,
    wanted: Assignment,
}

/// A wallpaper the settings file has no name for: its path is not Unicode.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the settings file cannot name {}", .0.display())]
pub struct Nameless(pub PathBuf);

impl Edit {
    /// The user chose the wallpapers of `wanted`.
    pub fn choice(wanted: Vec<Assignment>, shown: impl Fn(&str) -> Option<Assignment>) -> Self {
        Self::new(wanted, shown, true)
    }

    /// The user changed settings of the wallpapers that are there.
    pub fn settings(wanted: Vec<Assignment>, shown: impl Fn(&str) -> Option<Assignment>) -> Self {
        Self::new(wanted, shown, false)
    }

    fn new(
        wanted: Vec<Assignment>,
        shown: impl Fn(&str) -> Option<Assignment>,
        choice: bool,
    ) -> Self {
        let wish = |wanted: Assignment| {
            let shown = shown(&wanted.output);
            (wanted.output.clone(), Wish { shown, wanted })
        };
        Self {
            wishes: wanted.into_iter().map(wish).collect(),
            choice,
        }
    }

    /// The monitors, in name order.
    pub fn outputs(&self) -> impl Iterator<Item = &String> {
        self.wishes.keys()
    }

    /// What is wanted on each monitor.
    pub fn assignments(&self) -> impl Iterator<Item = &Assignment> {
        self.wishes.values().map(|wish| &wish.wanted)
    }

    /// Changes what is wanted; the monitor stays.
    pub fn each(&mut self, mut edit: impl FnMut(&mut Assignment)) {
        for (output, wish) in &mut self.wishes {
            edit(&mut wish.wanted);
            wish.wanted.output.clone_from(output);
        }
    }

    /// The change to ask for. `name_of` names a wallpaper by its directory (the
    /// preset's for a preset) as the settings file does.
    ///
    /// # Errors
    ///
    /// A wallpaper without a name.
    pub fn change(
        &self,
        name_of: impl Fn(&Path) -> Option<String>,
    ) -> Result<SettingsChange, Nameless> {
        let name = |assignment: &Assignment| {
            let directory = shown_dir(assignment);
            name_of(directory).ok_or_else(|| Nameless(directory.to_owned()))
        };
        // Key to its wanted value on each monitor, and whether that is news.
        let mut asked: BTreeMap<String, Vec<(&String, Value, bool)>> = BTreeMap::new();
        let mut wallpapers = Vec::new();
        for (output, wish) in &self.wishes {
            let shown = wish.shown.as_ref();
            let same_wallpaper =
                shown.is_some_and(|shown| shown_dir(shown) == shown_dir(&wish.wanted));
            let before = monitor_keys(shown.unwrap_or(&wish.fresh()));
            for (key, value) in monitor_keys(&wish.wanted) {
                let news = before.get(&key) != Some(&value);
                asked.entry(key).or_default().push((output, value, news));
            }
            if self.choice || !same_wallpaper {
                let value = Value::from(name(&wish.wanted)?);
                let wallpaper = asked.entry("wallpaper".to_owned()).or_default();
                wallpaper.push((output, value, true));
            }
            // Another wallpaper has settings of its own in the file.
            if let Some(shown) = shown.filter(|_| same_wallpaper) {
                let set = news(wallpaper_keys(shown), wallpaper_keys(&wish.wanted));
                let properties = news(properties(shown), properties(&wish.wanted));
                if !set.is_empty() {
                    merge(&mut wallpapers, name(&wish.wanted)?, None, set, Keys::new());
                }
                if !properties.is_empty() {
                    let name = name(&wish.wanted)?;
                    merge(&mut wallpapers, name, Some(output), Keys::new(), properties);
                }
            }
        }
        Ok(SettingsChange {
            monitors: by_monitors(asked),
            wallpapers,
            ..SettingsChange::default()
        })
    }
}

/// What the settings file calls the wallpaper in `dir`, if `status` shows it or
/// keeps its sound.
pub fn name_in(status: &Status, dir: &Path) -> Option<String> {
    // `wallpaper` of an output is the one of the file, which it may not show.
    let mut showing = status.outputs.iter().filter(|o| o.absent.is_none());
    let shown = showing.find(|output| {
        let desired = output.desired.as_ref();
        desired.is_some_and(|desired| shown_dir(desired) == dir)
    });
    let sound = || status.wallpapers.iter().find(|sound| sound.key == dir);
    shown
        .and_then(|output| output.wallpaper.clone())
        .or_else(|| sound()?.name.clone())
}

/// Own values of wallpapers on `outputs`, as `status` shows them there. `values`
/// says which of a wallpaper; `null` returns to the wallpaper's value.
///
/// A value for every monitor that shows the wallpaper belongs to the wallpaper:
/// it holds on the next monitor too, and differences between monitors go.
///
/// # Errors
///
/// A wallpaper without a name.
pub fn properties_on(
    status: &Status,
    outputs: &[String],
    values: impl Fn(&[&Assignment]) -> Keys,
    name_of: impl Fn(&Path) -> Option<String>,
) -> Result<SettingsChange, Nameless> {
    let shown = || {
        let desired = status.outputs.iter().filter_map(|o| o.desired.as_ref());
        desired.map(|assignment| (shown_dir(assignment), assignment))
    };
    let mut wallpapers: BTreeMap<&Path, Vec<&Assignment>> = BTreeMap::new();
    for (directory, assignment) in shown() {
        if outputs.contains(&assignment.output) {
            wallpapers.entry(directory).or_default().push(assignment);
        }
    }
    let mut change = SettingsChange::default();
    for (directory, on) in wallpapers {
        let properties = values(&on);
        if properties.is_empty() {
            continue;
        }
        let name = name_of(directory).ok_or_else(|| Nameless(directory.to_owned()))?;
        let everywhere = shown().filter(|(dir, _)| *dir == directory).count() == on.len();
        change.wallpapers.push(WallpaperChange {
            wallpaper: name.into(),
            set: Keys::new(),
            properties,
            outputs: (!everywhere).then(|| on.iter().map(|a| a.output.clone()).collect()),
        });
    }
    Ok(change)
}

/// The sound `after` instead of `before` for the wallpaper called `name`.
pub fn sound(name: String, before: &WallpaperAudio, after: &WallpaperAudio) -> WallpaperChange {
    WallpaperChange {
        wallpaper: name.into(),
        set: news(sound_keys(before), sound_keys(after)),
        properties: Keys::new(),
        outputs: None,
    }
}

impl Wish {
    /// A monitor without a wallpaper has the defaults.
    fn fresh(&self) -> Assignment {
        Assignment::new(self.wanted.output.clone(), PathBuf::new())
    }
}

/// One entry per set of monitors. A value wanted on all of them is asked for all
/// of them, also where it is already: then it can become the common one, and
/// the next monitor and the next machine get it too.
fn by_monitors(asked: BTreeMap<String, Vec<(&String, Value, bool)>>) -> Vec<MonitorsChange> {
    let mut entries: Vec<MonitorsChange> = Vec::new();
    for (key, wanted) in asked {
        if !wanted.iter().any(|(.., news)| *news) {
            continue;
        }
        let common = wanted.iter().all(|(_, value, _)| *value == wanted[0].1);
        let mut values: Vec<(Vec<String>, Value)> = Vec::new();
        for (output, value, _) in wanted.into_iter().filter(|(.., news)| common || *news) {
            match values.iter_mut().find(|(_, known)| *known == value) {
                Some((outputs, _)) => outputs.push(output.clone()),
                None => values.push((vec![output.clone()], value)),
            }
        }
        for (outputs, value) in values {
            let entry = match entries.iter_mut().find(|entry| entry.outputs == outputs) {
                Some(entry) => entry,
                None => {
                    entries.push(MonitorsChange {
                        outputs,
                        set: Keys::new(),
                    });
                    entries.last_mut().expect("just added")
                }
            };
            entry.set.insert(key.clone(), value);
        }
    }
    entries
}

/// Adds to the entry of the wallpaper with the same keys, or a new one.
fn merge(
    entries: &mut Vec<WallpaperChange>,
    name: String,
    output: Option<&String>,
    set: Keys,
    properties: Keys,
) {
    let name = Value::from(name);
    let same = entries.iter_mut().find(|entry| {
        entry.wallpaper == name
            && entry.outputs.is_some() == output.is_some()
            && entry.properties == properties
    });
    match (same, output) {
        (Some(entry), Some(output)) => {
            entry.outputs.get_or_insert_default().push(output.clone());
        }
        // The last monitor wins: the file has one value for all of them.
        (Some(entry), None) => entry.set.extend(set),
        (None, _) => entries.push(WallpaperChange {
            wallpaper: name,
            set,
            properties,
            outputs: output.map(|output| vec![output.clone()]),
        }),
    }
}

/// The keys of `after` that `before` says differently; one that is gone is `null`.
pub fn news(before: Keys, mut after: Keys) -> Keys {
    for key in before.keys() {
        after.entry(key.clone()).or_insert(Value::Null);
    }
    after.retain(|key, value| before.get(key) != Some(value));
    after
}

fn properties(assignment: &Assignment) -> Keys {
    let values = assignment.properties.iter();
    values
        .filter_map(|(name, value)| Some((name.clone(), property_key(value)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wlr_control::protocol::{Fit, PropertyValue};

    use super::*;

    fn on(output: &str, project: &str) -> Assignment {
        Assignment::new(output, project)
    }

    fn change(edit: &Edit) -> Value {
        let name = |path: &Path| Some(path.to_str()?.trim_start_matches("/w/").into());
        serde_json::to_value(edit.change(name).expect("names")).expect("JSON")
    }

    #[test]
    fn only_what_the_user_changed_is_asked_for() {
        let shown = Assignment {
            fps: Some(60),
            fit: Fit::Contain,
            ..on("DP-1", "/w/a")
        };
        let mut edit = Edit::settings(vec![shown.clone()], |_| Some(shown.clone()));
        assert_eq!(change(&edit), json!({}));
        edit.each(|wanted| {
            wanted.fps = None;
            wanted.pointer = Some(false);
            let city = PropertyValue::Text("Казань".into());
            wanted.properties.insert("city".into(), city);
        });
        assert_eq!(
            change(&edit),
            json!({
                "monitors": [{"outputs": ["DP-1"], "set": {"fps": null}}],
                "wallpapers": [
                    {"wallpaper": "a", "set": {"mouse": false}},
                    {"wallpaper": "a", "outputs": ["DP-1"], "properties": {"city": "Казань"}},
                ],
            })
        );
    }

    /// One monitor has the value already; for the file it is a choice for both.
    #[test]
    fn a_value_for_all_chosen_monitors_is_asked_for_all() {
        let fast = |output: &str| Assignment {
            fps: Some(144),
            ..on(output, "/w/a")
        };
        let shown = |output: &str| {
            Some(if output == "DP-1" {
                fast(output)
            } else {
                on(output, "/w/a")
            })
        };
        let edit = Edit::settings(vec![fast("DP-1"), fast("DP-2")], shown);
        assert_eq!(
            change(&edit),
            json!({"monitors": [{"outputs": ["DP-1", "DP-2"], "set": {"fps": 144}}]})
        );
    }

    #[test]
    fn a_choice_names_the_wallpaper_and_leaves_its_settings_to_the_file() {
        let shown = Assignment {
            pointer: Some(false),
            ..on("DP-1", "/w/a")
        };
        let next = Assignment {
            preset: Some("/w/p".into()),
            ..on("DP-1", "/w/b")
        };
        let edit = Edit::choice(vec![next], |_| Some(shown.clone()));
        let asked = json!({"monitors": [{"outputs": ["DP-1"], "set": {"wallpaper": "p"}}]});
        assert_eq!(change(&edit), asked);
        // The same wallpaper again is a new try.
        let again = Edit::choice(vec![shown.clone()], |_| Some(shown.clone()));
        let asked = json!({"monitors": [{"outputs": ["DP-1"], "set": {"wallpaper": "a"}}]});
        assert_eq!(change(&again), asked);
        let nameless = again.change(|_| None);
        assert_eq!(nameless, Err(Nameless("/w/a".into())));
    }

    #[test]
    fn a_value_belongs_to_the_wallpaper_unless_some_monitors_are_left_out() {
        let mut night = on("DP-3", "/w/a");
        night.preset = Some("/w/night".into());
        let outputs = [on("DP-1", "/w/a"), on("DP-2", "/w/a"), night];
        let status = Status {
            outputs: outputs
                .iter()
                .map(|desired| wlr_control::protocol::OutputStatus {
                    name: desired.output.clone(),
                    desired: Some(desired.clone()),
                    ..Default::default()
                })
                .collect(),
            ..crate::test_support::empty_status()
        };
        let ask = |outputs: &[&str]| {
            let outputs: Vec<_> = outputs.iter().map(|name| (*name).to_owned()).collect();
            let rays = |_: &[&Assignment]| Keys::from([("rays".into(), json!(7))]);
            let name = |path: &Path| Some(path.file_name()?.to_str()?.to_owned());
            let change = properties_on(&status, &outputs, rays, name).expect("names");
            serde_json::to_value(change).expect("JSON")
        };
        assert_eq!(
            ask(&["DP-1", "DP-2", "DP-3"]),
            json!({"wallpapers": [
                {"wallpaper": "a", "properties": {"rays": 7}},
                {"wallpaper": "night", "properties": {"rays": 7}}]})
        );
        assert_eq!(
            ask(&["DP-2"]),
            json!({"wallpapers": [
                {"wallpaper": "a", "outputs": ["DP-2"], "properties": {"rays": 7}}]})
        );
        assert_eq!(ask(&["DP-9"]), json!({}));
    }

    #[test]
    fn a_change_of_sound_names_what_changed() {
        let before = WallpaperAudio {
            volume: Some(30),
            sink: Some("hdmi".into()),
            ..WallpaperAudio::default()
        };
        let after = WallpaperAudio {
            volume: Some(40),
            ..before.clone()
        };
        let change = sound("a".into(), &before, &after);
        assert_eq!(
            serde_json::to_value(change).expect("JSON"),
            json!({"wallpaper": "a", "set": {"volume": 40}})
        );
    }

    /// The file names 777, which is not here; the monitor still shows `/w/old`,
    /// and an edit of that one must not go to 777.
    #[test]
    fn a_missing_wallpaper_does_not_lend_its_name_to_the_one_on_screen() {
        use wlr_control::protocol::{AbsentCode, AbsentWallpaper, OutputStatus, WallpaperStatus};

        let output = |name: &str, wallpaper: &str, dir: &str| OutputStatus {
            name: name.into(),
            wallpaper: Some(wallpaper.into()),
            desired: Some(on(name, dir)),
            ..OutputStatus::default()
        };
        let mut status = Status {
            outputs: vec![
                OutputStatus {
                    absent: Some(AbsentWallpaper {
                        code: AbsentCode::NotFound,
                        base: None,
                        reason: None,
                    }),
                    ..output("DP-1", "777", "/w/old")
                },
                output("DP-2", "12", "/w/b"),
            ],
            ..crate::test_support::empty_status()
        };
        let name = |status: &Status, dir: &str| name_in(status, Path::new(dir));
        assert_eq!(name(&status, "/w/old"), None);
        assert_eq!(name(&status, "/w/b").as_deref(), Some("12"));
        status.wallpapers.push(WallpaperStatus {
            key: "/w/old".into(),
            name: Some("old".into()),
            audio: WallpaperAudio::default(),
            sound: None,
        });
        assert_eq!(name(&status, "/w/old").as_deref(), Some("old"));
    }
}
