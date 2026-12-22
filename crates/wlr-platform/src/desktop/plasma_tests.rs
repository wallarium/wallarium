//! The Plasma desktop holder: the script's rules, the profiles and one
//! session on a fake bus with KWin and plasmashell on it.
use super::super::shell_feed::{
    Address,
    fake::{Answer as Reply, FakeSessionBus, OWNER},
};
use super::super::sway::tests::{Wakes, temp_dir, wait_until};
use super::*;
use crate::dbus::{Writer, strings};
use crate::desktop_stacking::StackingWarning;
use serde_json::{Value, json};
use std::fs;

const REPORTS: Address = Address {
    name: KWIN_NAME,
    path: REPORT_PATH,
    interface: REPORT_INTERFACE,
};
const PLASMASHELL: &str = ":1.11";

fn report(script: u32, activity: &str, outputs: &[(&str, bool, bool, bool)]) -> String {
    let outputs: Vec<Value> = outputs
        .iter()
        .map(|(name, plasma, wallpaper, held)| {
            json!({"name":name,"plasma":plasma,"wallpaper":wallpaper,"held":held})
        })
        .collect();
    json!({"version":1,"script":format!("wallarium-desktop-1-7-{script}"),"activity":activity,
        "outputs":outputs})
    .to_string()
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn plasma_script_gets_its_rules_as_json() {
    assert!(script(None).contains("const TRANSPARENT = null;"));
    assert!(
        script(Some(&names(&["DP-1", "a\"b"]))).contains(r#"const TRANSPARENT = ["DP-1","a\"b"];"#)
    );
    let text = script(Some(&names(&[])));
    assert!(text.contains("const TRANSPARENT = [];"));
    assert!(!text.contains("__TRANSPARENT__"));
    // The script reports where this process listens.
    assert!(text.contains(&format!("const PATH = \"{REPORT_PATH}\";")));
    assert!(text.contains(&format!("const INTERFACE = \"{REPORT_INTERFACE}\";")));
    assert!(text.contains(&format!("\"{REPORT}\"")));
    assert!(
        question(&BTreeSet::from(["a\"b"])).starts_with(r#"print(JSON.stringify(["a\"b"].map("#)
    );
}

#[test]
fn plasma_profile_follows_the_wallpaper_type() {
    let report = Report::parse(&report(
        1,
        "a",
        &[
            ("DP-1", true, true, true),
            ("DP-2", true, true, true),
            ("DP-3", false, true, true),
            ("DP-4", true, false, true),
        ],
    ))
    .unwrap();
    let profiles = report.profiles(&names(&["DP-1"]));
    assert_eq!(profiles.len(), 3, "no wallpaper, no profile");
    let of = |name: &str| (profiles[name].manager, profiles[name].rule);
    assert_eq!(
        of("DP-1"),
        (Some(DesktopManager::Plasma), StackingRule::BelowManager)
    );
    assert!(profiles["DP-1"].warnings().is_empty());
    assert_eq!(
        of("DP-2"),
        (Some(DesktopManager::Plasma), StackingRule::AboveManager)
    );
    assert_eq!(
        profiles["DP-2"].warnings(),
        [StackingWarning::DesktopIconsHidden]
    );
    assert_eq!(of("DP-3"), (None, StackingRule::Bottom));
}

#[test]
fn plasma_answer_changes_only_the_outputs_it_names() {
    let answer =
        Answer::parse(r#"[["DP-1","io.github.wallarium"],["DP-2","org.kde.image"],["DP-3",null]]"#)
            .unwrap();
    assert!(!answer.covers(&BTreeSet::from(["DP-1", "DP-3"])));
    assert!(answer.covers(&BTreeSet::from(["DP-1", "DP-2"])));
    assert_eq!(
        answer.applied_to(Some(&names(&["DP-2", "DP-3"]))),
        names(&["DP-1", "DP-3"])
    );
    assert_eq!(Answer::default().applied_to(None), names(&[]));
    for refused in ["", "{}", r#"[["DP-1"]]"#] {
        assert!(Answer::parse(refused).is_err(), "{refused:?}");
    }
    for refused in [
        r#"{"version":2,"script":"","activity":"","outputs":[]}"#.to_owned(),
        report(1, "a", &vec![("DP-1", true, true, true); MAX_OUTPUTS + 1]),
    ] {
        assert!(Report::parse(&refused).is_err());
    }
}

/// What KWin and plasmashell were asked on the fake bus.
#[derive(Default)]
struct World {
    /// Script texts, in load order.
    loaded: Vec<String>,
    /// Scripts of this process KWin has, and the most it had at once.
    running: usize,
    most: usize,
    unloaded: Vec<String>,
    /// The answer to `evaluateScript`; `None` is an error reply.
    wallpaper: Option<&'static str>,
    questions: usize,
}

#[test]
fn plasma_session_reloads_the_script_when_the_wallpaper_type_changes() {
    let directory = temp_dir("desktop-plasma");
    let bus_path = directory.join("bus");
    let runtime = directory.join("wallarium");
    let world = Arc::new(Mutex::new(World {
        wallpaper: Some(r#"[["DP-1","org.kde.image"]]"#),
        ..World::default()
    }));
    let kept = Arc::clone(&world);
    let bus = FakeSessionBus::with_names(
        &bus_path,
        REPORTS,
        &[(KWIN_NAME, Some(OWNER)), (SHELL_NAME, Some(PLASMASHELL))],
        Box::new(move |call| {
            let arguments = call.strings().unwrap();
            let mut world = kept.lock().unwrap();
            match call.member.as_deref() {
                Some("loadScript") => {
                    world.loaded.push(fs::read_to_string(arguments[0]).unwrap());
                    world.running += 1;
                    world.most = world.most.max(world.running);
                    let mut body = Writer::default();
                    body.u32(0);
                    Some(Reply::Return("i", body.bytes))
                }
                Some("start") => Some(Reply::Return("", Vec::new())),
                // Replacing a script waits for this answer, stopping does not.
                Some("unloadScript") => {
                    world.unloaded.push(arguments[0].into());
                    world.running -= 1;
                    let mut body = Writer::default();
                    body.u32(1);
                    Some(Reply::Return("b", body.bytes))
                }
                Some("evaluateScript") => {
                    world.questions += 1;
                    Some(match world.wallpaper {
                        Some(answer) => {
                            let (_, body) = strings(&[answer]);
                            Reply::Return("s", body)
                        }
                        None => Reply::Refuse,
                    })
                }
                _ => Some(Reply::Refuse),
            }
        }),
    );
    let wakes = Arc::new(Wakes::default());
    let desktop = PlasmaDesktop::start(
        PlasmaEndpoint {
            bus: bus_path,
            runtime: runtime.clone(),
        },
        Waker::from(Arc::clone(&wakes)),
    )
    .unwrap();
    let loaded = |count: usize, rules: &str| {
        wait_until(rules, || world.lock().unwrap().loaded.len() == count);
        let text = world.lock().unwrap().loaded[count - 1].clone();
        assert!(
            text.contains(&format!("const TRANSPARENT = {rules};")),
            "{rules}"
        );
    };

    // The first script only looks; nothing is asked before it reported.
    loaded(1, "null");
    assert_eq!(world.lock().unwrap().questions, 0);
    let shown = |script| report(script, "a", &[("DP-1", true, true, true)]);
    // Another client cannot pass for KWin.
    bus.deliver(":1.99", REPORT, &shown(1));
    let first = bus.deliver(OWNER, REPORT, &shown(1));
    wait_until("answered", || bus.seen(|seen| seen.answered == [first]));

    // An opaque Plasma desktop: the wallpaper belongs above it.
    loaded(2, "[]");
    assert_eq!(
        desktop.stacking("DP-1"),
        None,
        "no report under the rules yet"
    );
    // A late report of the first script is answered and changes nothing: KWin
    // may not have read the second script's file yet.
    let late = bus.deliver(OWNER, REPORT, &shown(1));
    wait_until("late answered", || {
        bus.seen(|seen| seen.answered == [first, late])
    });
    assert!(runtime.join("wallarium-desktop-1-7-2.js").exists());
    assert_eq!(desktop.stacking("DP-1"), None);
    bus.deliver(OWNER, REPORT, &shown(2));
    wait_until("above", || {
        desktop
            .stacking("DP-1")
            .is_some_and(|profile| profile.rule == StackingRule::AboveManager)
    });
    assert!(wakes.count() >= 1);
    assert_eq!(world.lock().unwrap().questions, 1, "the same desktops");

    // The user chooses the engine's wallpaper type.
    world.lock().unwrap().wallpaper = Some(r#"[["DP-1","io.github.wallarium"]]"#);
    bus.signal(":1.99", SHELL_PATH, SHELL, "wallpaperChanged");
    bus.signal(PLASMASHELL, SHELL_PATH, SHELL, "wallpaperChanged");
    loaded(3, r#"["DP-1"]"#);
    assert_eq!(world.lock().unwrap().questions, 2);
    bus.deliver(OWNER, REPORT, &shown(3));
    wait_until("below", || {
        desktop
            .stacking("DP-1")
            .is_some_and(|profile| profile.rule == StackingRule::BelowManager)
    });

    // plasmashell restarts and does not answer at first: its desktop keeps
    // its place, and it is asked again.
    world.lock().unwrap().wallpaper = None;
    bus.name_changed(SHELL_NAME, PLASMASHELL, "");
    bus.deliver(
        OWNER,
        REPORT,
        &report(3, "a", &[("DP-1", false, true, true)]),
    );
    wait_until("bottom", || {
        desktop
            .stacking("DP-1")
            .is_some_and(|profile| profile.rule == StackingRule::Bottom)
    });
    bus.name_changed(SHELL_NAME, "", ":1.12");
    bus.deliver(OWNER, REPORT, &shown(3));
    wait_until("asked again", || world.lock().unwrap().questions >= 4);
    assert_eq!(world.lock().unwrap().loaded.len(), 3, "the rules stand");

    // KWin leaving the bus ends the connection and the profiles.
    bus.owner_changed(OWNER, "");
    wait_until("lost", || desktop.stacking("DP-1").is_none());
    drop(desktop);
    drop(bus);
    let world = world.lock().unwrap();
    assert_eq!(
        world.unloaded,
        [1, 2, 3].map(|load| format!("wallarium-desktop-1-7-{load}"))
    );
    assert_eq!(world.most, 1, "two scripts with different rules fight");
    assert!(
        runtime.read_dir().unwrap().next().is_none(),
        "no script file left"
    );
    drop(world);
    let _ = fs::remove_dir_all(directory);
}
