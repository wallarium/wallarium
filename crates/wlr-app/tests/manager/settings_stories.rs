//! What a person sees when the settings file and the changes of clients meet, on
//! the server with the scripted processes of the launch storm.

use super::*;
use crate::manager_runtime::{control::ControlConn, settings::Desk};
use wlr_config::{Monitor, OneMonitor};
use wlr_control::protocol::ConfigState;

struct Story {
    world: World,
    path: PathBuf,
}

fn monitors(names: &[&str]) -> Vec<(Monitor, Option<bool>)> {
    names
        .iter()
        .map(|name| {
            let name = OneMonitor::parse(name).unwrap();
            (Monitor::new(name, None), Some(true))
        })
        .collect()
}

fn place(assignment: &Assignment) -> String {
    assignment.project.to_str().unwrap().to_owned()
}

fn video(world: &World, name: &str) -> String {
    let directory = world.fixture.root.join(name);
    fs::create_dir(&directory).unwrap();
    let project = br#"{"type":"video","file":"clip.mp4","title":"v"}"#;
    fs::write(directory.join("project.json"), project).unwrap();
    fs::write(directory.join("clip.mp4"), b"x").unwrap();
    directory.to_str().unwrap().to_owned()
}

fn file(first: &str, second: &str) -> String {
    format!("[monitor.A]\nwallpaper = \"{first}\"\n[monitor.B]\nwallpaper = \"{second}\"\n")
}

impl Story {
    /// The monitors A and B, and a file with the texts of two wallpapers.
    fn new(text: impl Fn(&World) -> String) -> Self {
        Self::in_world(World::new(), text)
    }

    fn in_world(world: World, text: impl Fn(&World) -> String) -> Self {
        let directory = world.fixture.root.join("settings");
        fs::create_dir(&directory).unwrap();
        let path = directory.join("config.toml");
        fs::write(&path, text(&world)).unwrap();
        let mut story = Self { world, path };
        story.start();
        story
    }

    fn start(&mut self) {
        let server = self.world.server();
        let copy = self.path.with_file_name("last-good.toml");
        let desk = Desk::new(&self.path, Some(copy), None).unwrap();
        server.follow_settings(desk).unwrap();
        let desk = server.settings.as_ref().unwrap();
        desk.set_monitors(monitors(&["A", "B"]));
        self.run(400);
    }

    /// Lets the service work for `steps` milliseconds and returns how many
    /// processes it started.
    fn run(&mut self, steps: usize) -> usize {
        let before = self.world.launches;
        let stop = wlr_platform::StopToken::default();
        for _ in 0..steps {
            let _ = self.world.server().poll_settings(&stop);
            self.world.note_launches();
            self.world.step();
            std::thread::sleep(Duration::from_millis(1));
        }
        self.world.launches - before
    }

    fn change(&mut self, change: serde_json::Value) {
        let change = serde_json::from_value(change).unwrap();
        let desk = self.world.server().settings.clone().unwrap();
        let prepared = desk.prepare(&change).ok().unwrap();
        let conn = &mut ControlConn::internal();
        let stop = wlr_platform::StopToken::default();
        self.world.server().adopt(conn, prepared, &stop).unwrap();
        self.world.note_launches();
    }

    fn shows(&self, output: &str, wallpaper: &str) -> bool {
        self.world
            .shows(output)
            .is_some_and(|shown| shown == Path::new(wallpaper))
    }

    fn fps(&self, output: &str) -> u32 {
        let desired = &self.world.fixture.server.desired[output];
        desired.value().unwrap()["fps"]
            .as_u64()
            .map_or(wlr_control::protocol::Assignment::DEFAULT_FPS, |fps| {
                u32::try_from(fps).unwrap()
            })
    }

    fn text(&self) -> String {
        fs::read_to_string(&self.path).unwrap()
    }

    fn state(&self) -> ConfigState {
        let desk = self.world.fixture.server.settings.as_ref();
        desk.unwrap().status().state
    }
}

/// A wallpaper that fails is tried once: another change does not start it again
/// and does not fail with it.
#[test]
fn a_bad_wallpaper_written_by_hand_does_not_undo_later_changes() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let good = place(&story.world.good[0]);
    let text = file(&place(&story.world.broken), &place(&story.world.good[1]));
    fs::write(&story.path, &text).unwrap();
    assert_eq!(story.run(400), 1);
    assert!(story.shows("A", &good), "the one of before");

    let before = story.world.launches;
    story.change(json!({"monitors": [{"outputs": ["B"], "set": {"fps": 50}}]}));
    story.run(400);
    let launches = story.world.launches - before;
    assert_eq!(launches, 1, "only the process of B");
    assert_eq!(story.fps("B"), 50);
    assert!(story.text().contains("fps = 50"), "{}", story.text());
    assert!(story.text().starts_with(&text), "{}", story.text());

    let desk = story.world.server().settings.clone().unwrap();
    desk.set_monitors(monitors(&["A", "B", "C"]));
    assert_eq!(story.run(300), 0, "another monitor is no reason either");
}

/// Each monitor of the file stands for itself.
#[test]
fn a_wallpaper_that_cannot_run_here_holds_up_no_other_monitor() {
    let mut world = World::new();
    world.server().installation = crate::manager_runtime::install::Installation::unconfigured();
    let clips = [video(&world, "clip-1"), video(&world, "clip-2")];
    let mut story = Story::in_world(world, |world| file(&place(&world.good[0]), &clips[0]));
    assert!(story.shows("B", &clips[0]));
    let output = &story.world.fixture.server.state.outputs["A"];
    let failure = output.last_failure.as_ref().expect("the reason");
    assert!(failure.message.as_ref().unwrap().contains("unavailable"));

    story.change(json!({"monitors": [{"outputs": ["B"], "set": {"wallpaper": &clips[1]}}]}));
    story.run(300);
    assert!(story.shows("B", &clips[1]));
    assert!(story.text().contains(&clips[1]), "{}", story.text());
}

/// What is on screen and could not be written stays, and the next write takes it
/// along.
#[test]
fn a_change_that_cannot_be_written_stays_and_is_written_later() {
    use std::os::unix::fs::PermissionsExt;

    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    story.world.start_up.set(60);
    story.change(json!({"monitors": [{"outputs": ["A"], "set": {"fps": 50}}]}));
    let directory = story.path.parent().unwrap().to_owned();
    let mode = |mode| fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o500);
    story.run(400);
    assert_eq!(story.fps("A"), 50);
    assert!(matches!(story.state(), ConfigState::Failed { .. }));
    mode(0o700);
    story.change(json!({"sound": {"mute_when_other_apps_play": false}}));
    story.run(300);
    assert_eq!(story.fps("A"), 50);
    let text = story.text();
    assert!(
        text.contains("fps = 50") && text.contains("mute_when_other_apps_play"),
        "{text}"
    );
    assert_eq!(story.state(), ConfigState::Saved {});
}

/// The later one of the person's edit and the choice of a client counts.
#[test]
fn the_person_writes_another_wallpaper_while_a_choice_loads() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    story.world.start_up.set(120);
    let chosen = place(&story.world.good[1]);
    story.change(json!({"monitors": [{"outputs": ["A"], "set": {"wallpaper": chosen}}]}));
    story.run(20);
    let late = place(&story.world.late);
    let text = file(&late, &place(&story.world.good[1]));
    fs::write(&story.path, &text).unwrap();
    story.run(700);
    let wanted = &story.world.fixture.server.desired["A"].project;
    assert_eq!(wanted, Path::new(&late));
    assert_eq!(story.text(), text);
}

/// Only another wallpaper starts what the user has stopped.
#[test]
fn an_edit_of_the_file_starts_a_stopped_monitor_only_with_another_wallpaper() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    story.world.stop(&["A"]).unwrap();
    story.run(200);
    let text = story.text().replace("[monitor.B]", "fps = 44\n[monitor.B]");
    fs::write(&story.path, &text).unwrap();
    assert_eq!(story.run(300), 0);
    assert_eq!(story.fps("A"), 44);
    assert!(!story.world.fixture.server.enabled.contains("A"));

    let (old, new) = (place(&story.world.good[0]), place(&story.world.good[1]));
    fs::write(&story.path, text.replace(&old, &new)).unwrap();
    story.run(300);
    assert!(story.shows("A", &new));
}

/// An empty file at the start is a broken one, not a wish for no wallpapers.
#[test]
fn an_empty_file_at_the_start_leaves_the_wallpapers() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    fs::write(&story.path, "").unwrap();
    story.world.server().finish_settings(Instant::now());
    story.start();
    let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
    assert!(story.shows("A", &first) && story.shows("B", &second));
    let desk = story.world.fixture.server.settings.as_ref();
    assert!(desk.unwrap().status().earlier_text.is_some());
}

/// The wallpaper of the file fails right after the start, with nothing to go back
/// to: the one that ran last comes, and the file stays.
#[test]
fn the_wallpaper_shown_last_comes_when_the_one_of_the_file_fails_at_the_start() {
    let mut world = World::new();
    let last = place(&world.good[0]);
    let registry = &mut world.server().seen_outputs;
    assert!(registry.set_last_shown("A", last.clone()));
    let mut story = Story::in_world(world, |world| {
        file(&place(&world.broken), &place(&world.good[1]))
    });
    story.run(400);
    assert!(story.shows("A", &last));
    assert!(story.text().contains(&place(&story.world.broken)));
    assert_eq!(story.run(300), 0, "it is not tried again");
    let status = crate::manager_runtime::control::initial_snapshot(&story.world.fixture.server);
    let output = status.outputs.iter().find(|output| output.name == "A");
    let output = output.unwrap();
    assert!(output.last_failure.is_some(), "why it is not there");
    let named = output.wallpaper.clone();
    assert_eq!(
        named,
        Some(place(&story.world.broken)),
        "the name of the file"
    );
}

/// The file names a wallpaper that is not here: the one on screen stays, and what
/// the file says about it still acts.
#[test]
fn the_wallpaper_on_screen_keeps_its_settings_while_the_file_names_a_missing_one() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let shown = place(&story.world.good[0]);
    let text = story.text().replacen(&shown, "/nowhere/at/all", 1);
    fs::write(&story.path, &text).unwrap();
    assert_eq!(story.run(300), 0);
    assert!(story.shows("A", &shown));

    story.change(json!({"wallpapers": [{"wallpaper": shown, "set": {"volume": 30}}]}));
    story.run(300);
    assert!(story.text().contains("volume = 30"), "{}", story.text());
    let status = crate::manager_runtime::control::initial_snapshot(&story.world.fixture.server);
    let output = status.outputs.iter().find(|output| output.name == "A");
    let output = output.unwrap();
    assert_eq!(output.wallpaper.as_deref(), Some("/nowhere/at/all"));
    assert!(output.absent.is_some());
    let mut known = status.wallpapers.iter();
    let sound = known.find(|known| known.key == Path::new(&shown)).unwrap();
    assert_eq!(sound.name.as_deref(), Some(shown.as_str()));
    assert_eq!(sound.audio.volume, Some(30));
}

/// Nothing was there before and nothing ran there last: the monitor keeps the
/// wallpaper of the file and waits for `recover`. It can be stopped, and the
/// wallpaper can be taken off.
#[test]
fn a_wallpaper_of_the_file_that_fails_with_nothing_before_it_stays_the_monitors() {
    let mut story = Story::new(|world| file(&place(&world.broken), &place(&world.good[1])));
    let broken = place(&story.world.broken);
    let server = &story.world.fixture.server;
    assert_eq!(server.desired["A"].project, Path::new(&broken));
    assert!(server.enabled.contains("A"));
    assert!(server.output_requires_recovery("A"));
    assert_eq!(story.run(300), 0, "it is not tried again");

    story.world.stop(&["A"]).unwrap();
    story.run(100);
    assert!(!story.world.fixture.server.enabled.contains("A"));

    story.change(json!({"monitors": [{"outputs": ["A"], "set": {"wallpaper": "none"}}]}));
    story.run(200);
    assert!(!story.world.fixture.server.desired.contains_key("A"));
    assert!(!story.text().contains(&broken), "{}", story.text());
}
