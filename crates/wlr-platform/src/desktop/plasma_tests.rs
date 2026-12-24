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
use std::{fs, path::PathBuf};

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

/// How plasmashell answers `evaluateScript`.
#[derive(Default)]
enum Shell {
    Says(&'static str),
    /// An error reply: it is still starting.
    #[default]
    Refuses,
    Hangs,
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
    wallpaper: Shell,
    /// Serials of the questions left without an answer.
    unanswered: Vec<u32>,
    questions: usize,
}

const IMAGE: &str = r#"[["DP-1","org.kde.image"]]"#;
const OURS: &str = r#"[["DP-1","io.github.wallarium"]]"#;

/// A holder on a fake bus with KWin and a plasmashell that says [`IMAGE`].
struct Session {
    directory: PathBuf,
    runtime: PathBuf,
    world: Arc<Mutex<World>>,
    wakes: Arc<Wakes>,
    // Dropped before the bus, whose thread ends with the connection.
    desktop: PlasmaDesktop,
    bus: FakeSessionBus,
}

impl Session {
    fn start(name: &str) -> Self {
        let directory = temp_dir(name);
        let bus_path = directory.join("bus");
        let runtime = directory.join("wallarium");
        let world = Arc::new(Mutex::new(World {
            wallpaper: Shell::Says(IMAGE),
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
                        match world.wallpaper {
                            Shell::Says(answer) => {
                                let (_, body) = strings(&[answer]);
                                Some(Reply::Return("s", body))
                            }
                            Shell::Refuses => Some(Reply::Refuse),
                            Shell::Hangs => {
                                world.unanswered.push(call.serial);
                                None
                            }
                        }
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
        Self {
            directory,
            runtime,
            world,
            wakes,
            desktop,
            bus,
        }
    }

    /// Waits for script number `count` and checks its rules.
    fn loaded(&self, count: usize, rules: &str) {
        wait_until(rules, || self.world.lock().unwrap().loaded.len() == count);
        let text = self.world.lock().unwrap().loaded[count - 1].clone();
        assert!(
            text.contains(&format!("const TRANSPARENT = {rules};")),
            "{rules}"
        );
    }

    /// Waits until the wallpaper of DP-1 stands by `rule`.
    fn stands(&self, rule: StackingRule) {
        wait_until("rule", || {
            self.desktop
                .stacking("DP-1")
                .is_some_and(|profile| profile.rule == rule)
        });
    }

    fn says(&self, wallpaper: Shell) {
        self.world.lock().unwrap().wallpaper = wallpaper;
    }

    fn questions(&self) -> usize {
        self.world.lock().unwrap().questions
    }

    /// KWin's script number `script` reports DP-1 with both windows.
    fn shown(&self, script: u32) -> u32 {
        let text = report(script, "a", &[("DP-1", true, true, true)]);
        self.bus.deliver(OWNER, REPORT, &text)
    }
}

#[test]
fn plasma_session_reloads_the_script_when_the_wallpaper_type_changes() {
    let session = Session::start("desktop-plasma");
    let (bus, desktop) = (&session.bus, &session.desktop);

    // The first script only looks; nothing is asked before it reported.
    session.loaded(1, "null");
    assert_eq!(session.questions(), 0);
    // Another client cannot pass for KWin.
    let shown = report(1, "a", &[("DP-1", true, true, true)]);
    bus.deliver(":1.99", REPORT, &shown);
    let first = session.shown(1);
    wait_until("answered", || bus.seen(|seen| seen.answered == [first]));

    // An opaque Plasma desktop: the wallpaper belongs above it.
    session.loaded(2, "[]");
    assert_eq!(desktop.stacking("DP-1"), None, "no report by the rules yet");
    // A late report of the first script is answered and changes nothing: KWin
    // may not have read the second script's file yet.
    let late = session.shown(1);
    wait_until("late answered", || {
        bus.seen(|seen| seen.answered == [first, late])
    });
    assert!(session.runtime.join("wallarium-desktop-1-7-2.js").exists());
    assert_eq!(desktop.stacking("DP-1"), None);
    session.shown(2);
    session.stands(StackingRule::AboveManager);
    wait_until("a changed profile wakes", || session.wakes.count() >= 1);
    assert_eq!(session.questions(), 1, "the same desktops");

    // The user chooses the engine's wallpaper type.
    session.says(Shell::Says(OURS));
    bus.signal(":1.99", SHELL_PATH, SHELL, "wallpaperChanged");
    bus.signal(PLASMASHELL, SHELL_PATH, SHELL, "wallpaperChanged");
    session.loaded(3, r#"["DP-1"]"#);
    assert_eq!(session.questions(), 2);
    session.shown(3);
    session.stands(StackingRule::BelowManager);

    // plasmashell restarts and does not answer at first: its desktop keeps
    // its place, and it is asked again.
    session.says(Shell::Refuses);
    bus.name_changed(SHELL_NAME, PLASMASHELL, "");
    let without = report(3, "a", &[("DP-1", false, true, true)]);
    bus.deliver(OWNER, REPORT, &without);
    session.stands(StackingRule::Bottom);
    bus.name_changed(SHELL_NAME, "", ":1.12");
    session.shown(3);
    wait_until("asked again", || session.questions() >= 4);
    assert_eq!(
        session.world.lock().unwrap().loaded.len(),
        3,
        "the rules stand"
    );

    // KWin leaving the bus ends the connection and the profiles.
    bus.owner_changed(OWNER, "");
    wait_until("lost", || desktop.stacking("DP-1").is_none());
    let Session {
        directory,
        runtime,
        world,
        desktop,
        bus,
        ..
    } = session;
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
    let _ = fs::remove_dir_all(directory);
}

/// `plasma-apply-wallpaperimage` and other scripts change the type without
/// `wallpaperChanged`; then only the type itself says that it came or left.
#[test]
fn plasma_type_changed_without_a_signal_is_asked_again() {
    let session = Session::start("desktop-plasma-silent");
    session.loaded(1, "null");
    session.shown(1);
    session.loaded(2, "[]");
    session.shown(2);
    session.stands(StackingRule::AboveManager);

    session.says(Shell::Says(OURS));
    // Another client cannot make this process ask.
    session.bus.deliver(":1.99", TYPE_CHANGED, "");
    session.bus.deliver(PLASMASHELL, TYPE_CHANGED, "");
    session.loaded(3, r#"["DP-1"]"#);
    assert_eq!(session.questions(), 2);
    session.shown(3);
    session.stands(StackingRule::BelowManager);

    session.says(Shell::Says(IMAGE));
    session.bus.deliver(PLASMASHELL, TYPE_CHANGED, "");
    session.loaded(4, "[]");
    session.shown(4);
    session.stands(StackingRule::AboveManager);
    let _ = fs::remove_dir_all(&session.directory);
}

/// The wallpaper type announces itself where this process listens.
#[test]
fn plasma_type_announces_itself_to_this_process() {
    let announce = include_str!("../../../wlr-gui/data/plasma/Announce.qml");
    for (key, value) in [
        ("service", ANNOUNCE_NAME),
        ("path", REPORT_PATH),
        ("iface", REPORT_INTERFACE),
        ("member", TYPE_CHANGED),
    ] {
        assert!(announce.contains(&format!("{key}: \"{value}\"")), "{key}");
    }
}

/// A plasmashell that hangs is not a lost bus: the script and its rules stay,
/// and its late answer opens the question again.
#[test]
fn plasma_shell_that_hangs_keeps_the_connection_and_the_rules() {
    let session = Session::start("desktop-plasma-hung");
    session.says(Shell::Says(OURS));
    session.loaded(1, "null");
    session.shown(1);
    session.loaded(2, r#"["DP-1"]"#);
    session.shown(2);
    session.stands(StackingRule::BelowManager);

    session.says(Shell::Hangs);
    session.bus.deliver(PLASMASHELL, TYPE_CHANGED, "");
    wait_until("asked", || session.questions() == 2);
    // Reported while the answer is awaited, answered after giving up on it.
    let waiting = session.shown(2);
    wait_until("gave up", || {
        session.bus.seen(|seen| seen.answered.contains(&waiting))
    });
    session.stands(StackingRule::BelowManager);
    assert_eq!(session.world.lock().unwrap().loaded.len(), 2);
    assert_eq!(session.questions(), 2, "a hung plasmashell is not pressed");

    session.says(Shell::Says(IMAGE));
    let unanswered = session.world.lock().unwrap().unanswered[0];
    session.bus.late_reply(PLASMASHELL, unanswered, OURS);
    session.loaded(3, "[]");
    let _ = fs::remove_dir_all(&session.directory);
}
