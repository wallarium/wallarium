use super::{Shelf, accepted, monitor, named, number, one, wallpaper};
use crate::{
    Change, Choice, Chosen, Fps, Machine, Monitor, MonitorName, MonitorSetting, Shown, Source,
    edit, read, unmatched_hint,
};

const DELL: &str = "DELL U2720Q";

#[test]
fn the_model_is_the_same_under_every_compositor() {
    // What wl_output reports for one monitor under niri, KWin with and
    // without a serial number, and GNOME.
    for reported in ["ATNA40HQ05-0 ", "ATNA40HQ05-0", "eDP-1-ATNA40HQ05-0"] {
        assert_eq!(
            monitor("eDP-1", reported).model(),
            Some("ATNA40HQ05-0"),
            "{reported}"
        );
    }
    // Only its own connector is a prefix.
    assert_eq!(monitor("DP-2", "eDP-1-X").model(), Some("eDP-1-X"));
}

#[test]
fn a_missing_model_is_not_a_name() {
    for reported in [
        "",
        "  ",
        "0x4242",
        "0xAB12",
        "unknown",
        "Unknown",
        "DP-1",
        "DP-1-",
        "DP-1-0x4242",
        "any",
    ] {
        assert_eq!(monitor("DP-1", reported).model(), None, "{reported:?}");
    }
    assert_eq!(Monitor::new(one("DP-1"), None).model(), None);
}

#[test]
fn a_new_section_is_called_by_the_model_only_when_it_is_the_only_one() {
    let (left, right) = (monitor("DP-1", DELL), monitor("DP-2", DELL));
    let laptop = monitor("eDP-1", "0x4242");
    let known = [left.clone(), laptop.clone()];
    assert_eq!(left.section_name(&known), named(DELL));
    assert_eq!(laptop.section_name(&known), named("eDP-1"));
    assert_eq!(left.section_name(&[left.clone(), right]), named("DP-1"));
}

#[test]
fn the_connector_is_stronger_than_the_model_and_the_model_than_any() {
    let settings = accepted(
        "[monitor.DP-1]\nfps = 10\n\
         [monitor.any]\nfps = 30\nwallpaper = 3\nfit = \"stretch\"\n\
         [monitor.\"DELL U2720Q\"]\nfps = 20\nwallpaper = 2\n",
    );
    let both = settings.monitor(&monitor("DP-1", DELL));
    assert_eq!(
        (both.fps.value, both.fps.source),
        (Fps::cap(10).unwrap(), Source::Connector)
    );
    assert_eq!(both.wallpaper.value, Shown::Wallpaper(wallpaper("2")));
    assert_eq!(both.wallpaper.source, Source::Model);
    assert_eq!(both.fit.source, Source::Any);
    assert_eq!(both.position.source, Source::Default);
    let other = settings.monitor(&monitor("HDMI-A-1", "LG TV"));
    assert_eq!(
        (other.fps.value, other.fps.source),
        (Fps::cap(30).unwrap(), Source::Any)
    );
    let none = accepted("").monitor(&monitor("DP-1", DELL));
    assert_eq!(
        (none.wallpaper.value, none.fps.value),
        (Shown::Nothing, Fps::cap(30).unwrap())
    );
}

#[test]
fn a_model_section_acts_on_every_monitor_of_the_model() {
    let settings = accepted("[monitor.\"DELL U2720Q\"]\nfps = 20\n");
    for connector in ["DP-1", "DP-2"] {
        assert_eq!(
            settings.monitor(&monitor(connector, DELL)).fps.source,
            Source::Model
        );
    }
    // The match is exact, letter case included.
    assert_eq!(
        settings.monitor(&monitor("DP-1", "Dell U2720Q")).fps.source,
        Source::Default
    );
}

#[test]
fn properties_of_one_monitor_lie_over_the_common_ones() {
    let settings = accepted(
        "[wallpaper.1.properties]\na = 1\nb = 1\nc = 1\n\
         [wallpaper.1.on.DP-1.properties]\nc = 3\n\
         [wallpaper.1.on.\"DELL U2720Q\".properties]\nb = 2\nc = 2\n",
    );
    let values = settings.properties(&wallpaper("1"), &monitor("DP-1", DELL));
    let shown: Vec<_> = values
        .iter()
        .map(|(name, value)| (*name, value.value.clone(), value.source))
        .collect();
    assert_eq!(
        shown,
        [
            ("a", number(1.0), Source::Any),
            ("b", number(2.0), Source::Model),
            ("c", number(3.0), Source::Connector),
        ]
    );
    assert!(
        settings
            .properties(&wallpaper("2"), &monitor("DP-1", DELL))
            .is_empty()
    );
}

#[test]
fn a_section_named_the_niri_way_gets_the_exact_name() {
    let connected = [monitor("DP-1", DELL), monitor("eDP-1", "U2720Q")];
    let hint = |name: &str| unmatched_hint(&named(name), &connected);
    assert_eq!(
        hint("Dell Inc. DELL U2720Q 1234"),
        Some(DELL),
        "the longest model wins"
    );
    assert_eq!(hint("dell u2720q"), Some(DELL));
    // It acts, or it is for another machine.
    assert_eq!(hint(DELL), None);
    assert_eq!(hint("DP-1"), None);
    assert_eq!(hint("HDMI-A-1"), None);
    assert_eq!(unmatched_hint(&MonitorName::Any, &connected), None);
    // For the file alone such a section is no problem.
    accepted("[monitor.\"Dell Inc. DELL U2720Q 1234\"]\nfps = 5\n");
}

fn fps(value: u32) -> MonitorSetting {
    MonitorSetting::Fps(Fps::cap(value))
}

/// Sections written for a choice, after checking that the choice then acts.
fn places(text: &str, chosen: &[Monitor], connected: &[Monitor], known: &[Monitor]) -> Vec<String> {
    let settings = read(text.as_bytes()).settings.expect("TOML");
    let machine = Machine {
        connected,
        known,
        library: &Shelf::default(),
    };
    let outputs = chosen.iter().map(|monitor| one(monitor.connector()));
    let choice = Choice::new(outputs.collect(), Chosen::Monitor(fps(99))).expect("monitors");
    let changes = choice.placed(&settings, &machine);
    let after = edit(text, &changes).expect("a valid text");
    let after_settings = accepted(&after);
    for monitor in known {
        let is_chosen = chosen.contains(monitor);
        let (before, now) = (
            settings.monitor(monitor).fps,
            after_settings.monitor(monitor).fps,
        );
        if is_chosen {
            assert_eq!(now.value, Fps::cap(99).unwrap(), "{monitor:?}\n{after}");
        } else if connected.contains(monitor) || !chosen.iter().all(|one| connected.contains(one)) {
            assert_eq!(
                now.value, before.value,
                "an unchosen monitor changed\n{after}"
            );
        }
    }
    changes
        .iter()
        .map(|change| match change {
            Change::Monitor(name, setting) if *setting == fps(99) => name.to_string(),
            Change::Monitor(name, _) => format!("-{name}"),
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn all_connected_monitors_share_any_and_lose_their_own_values() {
    let (dell, lg) = (monitor("DP-1", DELL), monitor("DP-2", "LG"));
    let all = [dell, lg];
    let text =
        "[monitor.any]\nfps = 1\n[monitor.DP-1]\nfps = 2\nfit = \"cover\"\n[monitor.LG]\nfps = 3\n";
    assert_eq!(places(text, &all, &all, &all), ["-DP-1", "-LG", "any"]);
}

#[test]
fn unplugged_monitors_are_not_all_the_connected_ones() {
    let (left, right) = (monitor("DP-1", "A"), monitor("DP-2", "B"));
    let tv = monitor("HDMI-A-1", "TV");
    let known = [left.clone(), right.clone(), tv.clone()];
    let chosen = [left, right];
    let text = "[monitor.any]\nfps = 1\n";
    // Nothing is plugged in, or only a monitor that was not chosen.
    for connected in [&[][..], &[tv.clone()][..]] {
        assert_eq!(places(text, &chosen, connected, &known), ["A", "B"]);
    }
    // One of the chosen ones is unplugged.
    assert_eq!(places(text, &chosen, &chosen[..1], &known), ["A", "B"]);
}

#[test]
fn a_value_of_its_own_is_changed_where_it_is() {
    let (dell, lg) = (monitor("DP-1", DELL), monitor("DP-2", "LG"));
    let all = [dell.clone(), lg];
    let one = std::slice::from_ref(&dell);
    assert_eq!(
        places("[monitor.\"DELL U2720Q\"]\nfps = 2\n", one, &all, &all),
        [DELL]
    );
    assert_eq!(
        places("[monitor.DP-1]\nfps = 2\n", one, &all, &all),
        ["DP-1"]
    );
    let both = "[monitor.\"DELL U2720Q\"]\nfps = 2\n[monitor.DP-1]\nfps = 2\n";
    assert_eq!(places(both, one, &all, &all), ["DP-1"], "the stronger one");
}

#[test]
fn the_only_known_monitor_writes_into_any() {
    let laptop = [monitor("eDP-1", "ATNA40HQ05-0")];
    assert_eq!(places("", &laptop, &laptop, &laptop), ["any"]);
    // Its own value would hide `any`.
    assert_eq!(
        places("[monitor.eDP-1]\nfps = 1\n", &laptop, &laptop, &laptop),
        ["eDP-1"]
    );
}

#[test]
fn a_laptop_away_from_its_dock_leaves_the_other_monitors_alone() {
    let laptop = monitor("eDP-1", "ATNA40HQ05-0");
    let known = [laptop.clone(), monitor("DP-3", DELL)];
    let connected = std::slice::from_ref(&laptop);
    let text = "[monitor.any]\nfps = 1\n[monitor.eDP-1]\nwallpaper = 1\nfps = 2\n";
    assert_eq!(places(text, connected, connected, &known), ["eDP-1"]);
    let text = "[monitor.any]\nfps = 1\n[monitor.eDP-1]\nwallpaper = 1\n";
    assert_eq!(
        places(text, connected, connected, &known),
        ["eDP-1"],
        "the existing section"
    );
    assert_eq!(
        places("[monitor.any]\nfps = 1\n", connected, connected, &known),
        ["ATNA40HQ05-0"],
        "a new section by the model"
    );
}

#[test]
fn one_of_two_identical_monitors_is_written_by_its_connector() {
    let (left, right) = (monitor("DP-1", DELL), monitor("DP-2", DELL));
    let laptop = monitor("eDP-1", "ATNA40HQ05-0");
    let all = [left.clone(), right.clone(), laptop];
    let one = std::slice::from_ref(&left);
    for text in ["", "[monitor.\"DELL U2720Q\"]\nfps = 2\n"] {
        assert_eq!(places(text, one, &all, &all), ["DP-1"], "{text}");
    }
    // Both were chosen: the person's section for the model is theirs.
    let text = "[monitor.\"DELL U2720Q\"]\nfps = 2\n";
    assert_eq!(places(text, &[left, right], &all, &all), [DELL]);
}
