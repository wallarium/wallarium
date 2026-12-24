//! Whether the person has changed the same thing after a program did.

use toml_edit::{Document, Item, TableLike};

use crate::{Change, EffectiveMonitor, Monitor, Settings, edit, read};

/// Whether what the person did between the texts `before` and `now` is about the
/// same as `changes`, which were made in `before`: the same key, or, spelled in
/// another section, the same setting of one of `monitors`. The later one counts.
///
/// All texts have to be valid; `changes` that do not fit are about nothing.
pub fn overrides(before: &str, now: &str, changes: &[Change], monitors: &[Monitor]) -> bool {
    if before == now {
        return false;
    }
    let (Ok(old), Ok(new)) = (Document::parse(before), Document::parse(now)) else {
        return false;
    };
    let same_key = changes.iter().any(|change| {
        let (sections, key) = change.path();
        value(old.as_item(), &sections, &key) != value(new.as_item(), &sections, &key)
    });
    let Ok(changed) = edit(before, changes) else {
        return same_key;
    };
    let settings = |text: &str| read(text.as_bytes()).settings.unwrap_or_default();
    let (old, new, changed) = (settings(before), settings(now), settings(&changed));
    same_key
        || monitors
            .iter()
            .any(|monitor| both_differ(monitor, &old, &new, &changed))
}

/// Whether both texts give the monitor another value of one setting.
fn both_differ(monitor: &Monitor, old: &Settings, new: &Settings, changed: &Settings) -> bool {
    let of = |settings: &Settings| settings.monitor(monitor);
    let (old, new, changed) = (of(old), of(new), of(changed));
    let differ = |same: fn(&EffectiveMonitor, &EffectiveMonitor) -> bool| {
        !same(&old, &new) && !same(&old, &changed)
    };
    differ(|a, b| a.wallpaper.value == b.wallpaper.value)
        || differ(|a, b| a.fps.value == b.fps.value)
        || differ(|a, b| a.when_covered.value == b.when_covered.value)
        || differ(|a, b| a.when_fullscreen.value == b.when_fullscreen.value)
        || differ(|a, b| a.fit.value == b.fit.value)
        || differ(|a, b| a.position.value == b.position.value)
}

/// The value as written, without the spaces and comments around it.
fn value(root: &Item, sections: &[String], key: &str) -> Option<String> {
    let mut table: &dyn TableLike = root.as_table_like()?;
    for section in sections {
        table = table.get(section)?.as_table_like()?;
    }
    let value = table.get(key)?.as_value()?;
    let mut value = value.clone();
    value.decor_mut().clear();
    Some(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Fps, MonitorName, MonitorSetting, OneMonitor};

    fn fps(name: &str, fps: u32) -> Change {
        let name = MonitorName::Named(OneMonitor::parse(name).unwrap());
        Change::Monitor(name, MonitorSetting::Fps(Fps::cap(fps)))
    }

    #[test]
    fn a_later_edit_of_the_same_setting_counts_in_whatever_section() {
        let monitors =
            ["DP-1", "DP-2"].map(|name| Monitor::new(OneMonitor::parse(name).unwrap(), None));
        let before = "[monitor.DP-1]\nfps = 30 # calm\n";
        let mine = [fps("DP-1", 60)];
        let later = |now: &str| overrides(before, now, &mine, &monitors);
        assert!(later("[monitor.DP-1]\nfps = 40\n"));
        assert!(later("[monitor.any]\nfps = 40\n"), "the key is gone");
        // Another key, another monitor, a comment.
        assert!(!later(
            "[monitor.DP-1]\nfps = 30 # calmer\nfit = \"contain\"\n"
        ));
        assert!(!later(
            "[monitor.DP-1]\nfps = 30\n[monitor.DP-2]\nfps = 50\n"
        ));

        // Mine is in the common section, the later one is for one monitor.
        let mine = [Change::Monitor(
            MonitorName::Any,
            MonitorSetting::Fps(Fps::cap(60)),
        )];
        let now = "[monitor.DP-2]\nfps = 50\n";
        assert!(overrides("", now, &mine, &monitors));
        assert!(!overrides("", now, &mine, &monitors[..1]));
    }
}
