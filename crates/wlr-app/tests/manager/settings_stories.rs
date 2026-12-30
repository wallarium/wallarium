//! What a person sees when the settings file and the changes of clients meet, on
//! the server with the scripted processes of the launch storm.

use super::*;
use crate::manager_runtime::{control::ControlConn, settings::Desk};
use wlr_config::{
    Change, Fps, Monitor, MonitorName, MonitorSetting, OneMonitor, Shown, WallpaperName,
};
use wlr_control::protocol::ConfigState;

#[path = "settings_orders.rs"]
mod orders;

struct Story {
    world: World,
    path: PathBuf,
    copy: PathBuf,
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

impl Drop for Story {
    /// The thread of the file goes with the service, and with it what it watches.
    fn drop(&mut self) {
        self.directory_mode(0o700);
        self.world.server().finish_settings(Instant::now());
    }
}

fn setting(output: &str, setting: MonitorSetting) -> Change {
    Change::Monitor(
        MonitorName::Named(OneMonitor::parse(output).unwrap()),
        setting,
    )
}

fn wallpaper(output: &str, name: &str) -> Change {
    let name = WallpaperName::parse(name).unwrap();
    setting(
        output,
        MonitorSetting::Wallpaper(Some(Shown::Wallpaper(name))),
    )
}

fn fps(output: &str, value: u32) -> Change {
    setting(output, MonitorSetting::Fps(Fps::cap(value)))
}

/// A shows the first wallpaper, B nothing.
fn one_monitor() -> Story {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[0])));
    story.change(choice(&["B"], "none"));
    story.run(50);
    story
}

fn choice(outputs: &[&str], wallpaper: &str) -> serde_json::Value {
    json!({"monitors": [{"outputs": outputs, "set": {"wallpaper": wallpaper}}]})
}

fn rate(outputs: &[&str], fps: u32) -> serde_json::Value {
    json!({"monitors": [{"outputs": outputs, "set": {"fps": fps}}]})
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
        let copy = path.with_file_name("last-good.toml");
        let mut story = Self { world, path, copy };
        story.start();
        story
    }

    fn start(&mut self) {
        self.begin(400);
    }

    fn begin(&mut self, steps: usize) {
        let copy = self.copy.clone();
        let server = self.world.server();
        let desk = Desk::new(&self.path, Some(copy), None).unwrap();
        server.follow_settings(desk).unwrap();
        let desk = server.settings.as_ref().unwrap();
        desk.set_monitors(monitors(&["A", "B"]));
        self.run(steps);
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
            // The publisher of the loop does it after every pass.
            self.world.server().settle_transactions();
            self.what_shows_is_wanted();
            std::thread::sleep(Duration::from_millis(1));
        }
        self.world.launches - before
    }

    /// What a monitor shows by the wish of the service is what its settings say, in the
    /// file or on the way there: no later change can take it away.
    fn what_shows_is_wanted(&self) {
        let server = &self.world.fixture.server;
        let desk = server.settings.as_ref().unwrap();
        for output in ["A", "B"] {
            let shows = server.output_shows_its_wallpaper(output);
            if !shows || server.rejections.owes(output) {
                continue;
            }
            if let Some(wish) = desk.wish(output) {
                let wish = wish.map(|wish| wish.project);
                let wanted = server.desired.get(output).map(|one| one.project.clone());
                assert_eq!(wanted, wish, "{output}: {}", self.text());
            }
        }
    }

    fn change(&mut self, change: serde_json::Value) {
        self.try_change(change).unwrap();
    }

    /// As a client does it: the service goes on while the change is prepared.
    fn try_change(&mut self, change: serde_json::Value) -> Result<()> {
        let change = serde_json::from_value(change).unwrap();
        let desk = self.world.server().settings.clone().unwrap();
        let preparing = std::thread::spawn(move || desk.prepare(&change));
        while !preparing.is_finished() {
            self.run(1);
        }
        let prepared = preparing.join().unwrap();
        let prepared = prepared.map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let conn = &mut ControlConn::internal();
        let stop = wlr_platform::StopToken::default();
        let result = self.world.server().adopt(conn, prepared, &stop);
        self.world.note_launches();
        result
    }

    /// The person saves this over the file.
    fn save(&self, changes: &[Change]) {
        let text = wlr_config::edit(&self.text(), changes).unwrap();
        let fresh = self.path.with_extension("fresh");
        if fs::write(&fresh, &text).is_err() {
            // A locked directory: the file itself can still be written.
            fs::write(&self.path, text).unwrap();
            return;
        }
        fs::rename(&fresh, &self.path).unwrap();
    }

    /// The wallpaper and the frame rate of `output` in the file.
    fn in_file(&self, output: &str) -> (String, u32) {
        let settings = wlr_config::read(self.text().as_bytes()).settings.unwrap();
        let monitor = settings.monitor(&Monitor::new(OneMonitor::parse(output).unwrap(), None));
        let Shown::Wallpaper(wallpaper) = monitor.wallpaper.value else {
            return (String::new(), 30);
        };
        (
            wallpaper.to_string(),
            monitor.fps.value.as_cap().unwrap_or(30),
        )
    }

    /// The service ends and keeps its files elsewhere from the next start on, as it
    /// does for the user.
    fn keep_apart(&mut self) {
        self.end();
        let kept = self.world.fixture.root.join("kept");
        fs::create_dir(&kept).unwrap();
        self.copy = kept.join("last-good.toml");
        self.start();
    }

    fn end(&mut self) {
        let far = Instant::now() + Duration::from_secs(30);
        self.world.server().finish_settings(far);
    }

    /// Lets the service take what the file says by now.
    fn read_all(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let desk = self.world.server().settings.clone().unwrap();
        while !desk.has_read(&self.text()) && Instant::now() < deadline {
            self.run(1);
        }
    }

    fn runs(&self, output: &str) -> bool {
        self.world.fixture.server.enabled.contains(output)
    }

    fn directory_mode(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let directory = self.path.parent().unwrap();
        fs::set_permissions(directory, fs::Permissions::from_mode(mode)).unwrap();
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

    /// The process that takes A over has its frame up, the old one has left, and
    /// it does nothing any more. Returns its pid.
    fn hangs_after_the_handoff(&mut self) -> u32 {
        for _ in 0..400 {
            self.run(1);
            let Some(next) = self.world.fixture.server.candidates.get("A") else {
                continue;
            };
            let (pid, stage) = (next.owned.id(), next.stage);
            if matches!(stage, Stage::RetiringOld | Stage::Confirming) {
                self.hangs(pid);
            }
            if stage == Stage::Confirming {
                return pid;
            }
        }
        panic!("the old wallpaper never left");
    }

    /// Process `pid` says nothing more and does not hear a stop.
    fn hangs(&mut self, pid: u32) {
        self.world.processes.get_mut(&pid).unwrap().silent = usize::MAX;
        self.world.deaf.insert(pid);
    }

    /// The hung process `pid` closes its channel: the service gives it up.
    fn hangs_up(&mut self, pid: u32) {
        let process = self.world.processes.get_mut(&pid).unwrap();
        process.peer = UnixStream::pair().unwrap().0;
        process.hung_up = true;
        self.run(20);
    }

    /// `output` shows `wallpaper`, and nothing says otherwise. `rejected`: the
    /// choice its status reports as refused.
    fn came_to(&mut self, output: &str, wallpaper: &str, rejected: Option<&str>) {
        assert!(
            self.shows(output, wallpaper),
            "{:?}",
            self.world.shows(output)
        );
        assert_eq!(self.in_file(output).0, wallpaper);
        let status = self.world.server().wire_status(&mut Default::default());
        let said = status.outputs.iter().find(|said| said.name == output);
        let said = said.expect("the monitor is known");
        assert_eq!(said.stage, wlr_control::protocol::Stage::Active);
        assert_eq!(said.wallpaper.as_deref(), Some(wallpaper));
        let refused = said.last_rejected.as_ref();
        assert_eq!(refused.map(|last| &*last.project), rejected);
        if rejected.is_none() {
            assert_eq!(said.last_failure, None, "it is about another wallpaper");
        }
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

/// The service writes a choice that it could not write before. That is not the hand
/// of the person: the next choice, made meanwhile, stands.
#[test]
fn a_late_write_does_not_undo_the_next_choice() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
    story.world.start_up.set(60);
    story.change(choice(&["A"], &second));
    story.directory_mode(0o500);
    story.run(300);
    assert!(story.shows("A", &second));
    story.directory_mode(0o700);
    story.change(choice(&["A"], &first));
    story.run(600);
    assert!(story.shows("A", &first));
    assert_eq!(story.in_file("A").0, first);
}

/// A choice for two monitors and then a frame rate for one of them, before anything
/// is shown: the wallpaper fails, so it is not in the file, and the rate is.
#[test]
fn another_setting_does_not_make_a_choice_shown() {
    for shared in [true, false] {
        let mut story = Story::new(|world| {
            file(
                &place(&world.good[0]),
                &place(&world.good[usize::from(!shared)]),
            )
        });
        let before = story.in_file("B").0;
        story.world.start_up.set(60);
        let broken = place(&story.world.broken);
        story.change(choice(&["A", "B"], &broken));
        story.run(10);
        story.change(rate(&["B"], 44));
        story.run(900);
        assert!(!story.text().contains(&broken), "{}", story.text());
        assert_eq!(story.in_file("B"), (before.clone(), 44));
        assert_eq!(story.fps("B"), 44);
        assert!(story.shows("B", &before));
    }
}

/// The person wrote a wallpaper that does not come up. The file keeps it, the one of
/// before stays, and every other setting of the monitor acts on that one.
#[test]
fn a_setting_beside_a_bad_wallpaper_of_the_file_acts_on_the_one_shown() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
    story.save(&[wallpaper("A", &broken)]);
    story.run(500);
    story.change(rate(&["A"], 44));
    story.run(500);
    assert_eq!(story.in_file("A"), (broken.clone(), 44));
    assert!(story.shows("A", &good));
    assert_eq!(story.fps("A"), 44);
    story.change(rate(&["A", "B"], 50));
    story.run(500);
    assert_eq!((story.fps("A"), story.fps("B")), (50, 50));
    let bad = story.world.broken.project.clone();
    let tried = |story: &Story| story.world.fixture.server.desired["A"].project == bad;
    story.save(&[fps("A", 66)]);
    story.run(500);
    assert_eq!(story.in_file("A"), (broken, 66));
    assert_eq!(story.fps("A"), 66);
    assert!(!tried(&story) && story.shows("A", &good));
}

/// A choice that fails leaves what stood in before it.
#[test]
fn a_failed_choice_leaves_the_wallpaper_that_stands_in() {
    let mut world = World::new();
    let last = place(&world.good[0]);
    let registry = &mut world.server().seen_outputs;
    assert!(registry.set_last_shown("A", last.clone()));
    let mut story = Story::in_world(world, |world| {
        file(&place(&world.broken), &place(&world.good[1]))
    });
    story.run(400);
    let broken = place(&story.world.broken);
    story.change(choice(&["A"], &broken));
    story.run(500);
    assert!(story.shows("A", &last));
    story.change(rate(&["A"], 44));
    story.run(400);
    assert!(story.shows("A", &last));
    assert_eq!((story.fps("A"), story.in_file("A")), (44, (broken, 44)));
    let good = place(&story.world.good[1]);
    story.change(choice(&["A"], &good));
    story.run(500);
    assert!(story.shows("A", &good));
    assert_eq!(story.in_file("A").0, good);
}

/// What a monitor is to show and whether it runs are two wishes: a stop keeps the
/// choice, and the choice does not undo the stop.
#[test]
fn a_stop_before_the_picture_keeps_the_choice() {
    for steps in [0, 3, 12, 30] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        story.world.start_up.set(60);
        story.world.lingers = 12;
        let chosen = place(&story.world.good[1]);
        story.change(choice(&["A"], &chosen));
        story.run(steps);
        story.world.stop(&["A"]).unwrap();
        story.run(500);
        assert!(!story.runs("A"), "after {steps}");
        assert_eq!(story.in_file("A").0, chosen, "after {steps}");
        story.world.start().unwrap();
        story.run(500);
        assert!(story.shows("A", &chosen), "after {steps}");
    }
}

/// The same with one that does not come up: nobody knows it before the start, which
/// then leads back to what ran there last.
#[test]
fn a_bad_choice_stopped_before_its_picture_fails_at_the_start() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
    let registry = &mut story.world.server().seen_outputs;
    registry.set_last_shown("A", good.clone());
    story.world.start_up.set(60);
    story.change(choice(&["A"], &broken));
    story.run(10);
    story.world.stop(&["A"]).unwrap();
    story.run(500);
    assert!(!story.runs("A"));
    assert_eq!(story.in_file("A").0, broken);
    story.world.start().unwrap();
    story.run(900);
    assert!(story.shows("A", &good), "{:?}", story.world.shows("A"));
}

/// One of the two monitors of a choice is stopped: the other shows it, and it is in
/// the file as a whole.
#[test]
fn a_stop_of_one_monitor_leaves_the_choice_of_both() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[0])));
    story.world.start_up.set(60);
    let chosen = place(&story.world.good[1]);
    story.change(choice(&["A", "B"], &chosen));
    story.run(10);
    story.world.stop(&["B"]).unwrap();
    story.run(600);
    assert!(story.shows("A", &chosen) && !story.runs("B"));
    assert_eq!(story.in_file("A").0, chosen);
    assert_eq!(story.in_file("B").0, chosen);
}

/// A choice that is undone gives no monitor back that the user has stopped since.
#[test]
fn an_undone_choice_leaves_a_stopped_monitor_stopped() {
    for shared in [true, false] {
        let mut story = Story::new(|world| {
            file(
                &place(&world.good[0]),
                &place(&world.good[usize::from(!shared)]),
            )
        });
        let text = story.text();
        story.world.start_up.set(60);
        let broken = place(&story.world.broken);
        story.change(choice(&["A", "B"], &broken));
        story.run(10);
        story.world.stop(&["B"]).unwrap();
        story.run(900);
        assert!(!story.runs("B"), "shared {shared}");
        assert_eq!(story.text(), text, "shared {shared}");
        story.change(json!({"sound": {"mute_when_other_apps_play": false}}));
        story.run(300);
        assert!(!story.runs("B"), "shared {shared}");
    }
}

/// A last attempt is made when the service ends; what cannot be written even then
/// acts at the next start, but not against what the person has saved since.
#[test]
fn the_last_changes_survive_the_end_of_the_service() {
    let begin = || {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        story.world.start_up.set(60);
        story.change(rate(&["A"], 55));
        story.directory_mode(0o500);
        story.run(400);
        story
    };
    let far = || Instant::now() + Duration::from_secs(30);

    let mut story = begin();
    story.directory_mode(0o700);
    story.world.server().finish_settings(far());
    assert_eq!(story.in_file("A").1, 55, "the last attempt");

    for edited in [false, true] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        // The copy lies elsewhere, as it does for the user.
        story.world.server().finish_settings(far());
        let kept = story.world.fixture.root.join("kept");
        fs::create_dir(&kept).unwrap();
        story.copy = kept.join("last-good.toml");
        story.start();
        story.world.start_up.set(60);
        story.change(rate(&["A"], 55));
        story.directory_mode(0o500);
        story.run(400);
        let since = Instant::now();
        story.world.server().finish_settings(far());
        assert!(since.elapsed() < Duration::from_secs(4));
        assert_eq!(story.in_file("A").1, 30);
        story.directory_mode(0o700);
        if edited {
            story.save(&[fps("A", 66)]);
        }
        story.start();
        let expected = if edited { 66 } else { 55 };
        assert_eq!(story.in_file("A").1, expected);
        assert_eq!(story.fps("A"), expected);
        assert_eq!(fs::read_dir(&kept).unwrap().count(), 1, "only the copy");
    }
}

/// Somebody has made the file before the first start, with nothing in it: there are
/// no settings yet.
#[test]
fn an_empty_file_at_the_first_start_is_none() {
    let mut story = Story::new(|_| String::new());
    let earlier = |story: &Story| {
        let desk = story.world.fixture.server.settings.as_ref();
        desk.unwrap().status().earlier_text
    };
    assert_eq!(earlier(&story), None);
    fs::remove_file(&story.path).unwrap();
    story.run(200);
    assert_eq!(earlier(&story), None, "read again, and still none");
    story.end();
    story.start();
    assert_eq!(earlier(&story), None, "nor at the next start");
    let good = place(&story.world.good[0]);
    story.change(choice(&["A"], &good));
    story.run(400);
    assert!(story.shows("A", &good));
    assert_eq!(story.in_file("A").0, good);
}

/// Only a person chooses: with another wallpaper in the file while the service runs,
/// but not with the wallpapers the service finds there when it starts.
#[test]
fn the_start_of_the_service_is_no_choice() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let other = place(&story.world.good[1]);
    let far = || Instant::now() + Duration::from_secs(30);
    let offered = |story: &mut Story| {
        let desk = story.world.server().settings.clone().unwrap();
        let deadline = far();
        loop {
            // The first one can come before the monitors are known.
            if let Some(prepared) = desk.take_offer() {
                let before = desk.before();
                let plan = story.world.server().plan(before.as_ref(), &prepared);
                let plan = plan.unwrap();
                if !plan.started.is_empty() {
                    break plan;
                }
            }
            assert!(Instant::now() < deadline, "the file asks for something new");
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    story.save(&[wallpaper("A", &other)]);
    let plan = offered(&mut story);
    assert!(plan.started.contains("A") && plan.chosen.contains("A"));

    story.world.server().finish_settings(far());
    let desk = Desk::new(&story.path, Some(story.copy.clone()), None).unwrap();
    story
        .world
        .server()
        .follow_settings(std::sync::Arc::clone(&desk))
        .unwrap();
    desk.set_monitors(monitors(&["A", "B"]));
    let plan = offered(&mut story);
    assert!(plan.started.contains("A"), "{:?}", plan.started);
    assert!(plan.chosen.is_empty(), "{:?}", plan.chosen);
}

/// Both monitors have a bad wallpaper when the service starts, and it is tried still.
/// A good one is taken for one of them, whatever the service was about to do.
#[test]
fn a_good_choice_is_taken_whatever_the_file_names() {
    for passes in [0, 5, 30, 100] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[0])));
        let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
        story.world.start_up.set(30);
        story.change(choice(&["B"], &broken));
        story.run(7);
        story.change(choice(&["A"], &broken));
        story.run(passes);
        story.end();
        story.begin(40);
        story.change(choice(&["A"], &good));
        story.run(600);
        assert!(story.shows("A", &good), "after {passes}");
        assert_eq!(story.in_file("A").0, good, "after {passes}");
    }
}

/// A change kept for the next start comes once. The person has changed the same since:
/// it is gone, also if they go back to what the file said first.
#[test]
fn a_kept_change_does_not_come_back() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    story.keep_apart();
    story.save(&[fps("A", 30)]);
    story.run(200);
    story.change(rate(&["A"], 55));
    story.directory_mode(0o500);
    story.run(300);
    story.end();
    story.start();
    assert_eq!(story.fps("A"), 55);
    story.save(&[fps("A", 66)]);
    story.run(400);
    assert_eq!(story.fps("A"), 66);
    story.end();
    story.directory_mode(0o700);
    story.save(&[fps("A", 30)]);
    story.start();
    story.run(300);
    assert_eq!((story.fps("A"), story.in_file("A").1), (30, 30));
}

/// Three changes survive two starts that cannot write them.
#[test]
fn kept_changes_survive_until_they_can_be_written() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    story.keep_apart();
    let good = place(&story.world.good[1]);
    story.world.start_up.set(200);
    story.change(rate(&["A", "B"], 55));
    story.run(3);
    story.change(choice(&["A"], &good));
    story.run(3);
    story.change(rate(&["B"], 41));
    story.directory_mode(0o500);
    story.run(900);
    for _ in 0..2 {
        story.end();
        story.start();
        assert_eq!((story.fps("A"), story.fps("B")), (55, 41));
    }
    story.directory_mode(0o700);
    story.end();
    assert_eq!(story.in_file("A"), (good.clone(), 55));
    assert_eq!(story.in_file("B"), (good, 41));
}

/// The same with one monitor as with two: the wallpaper fails, the rate stays, in
/// either order.
#[test]
fn a_rate_beside_a_bad_choice_acts_on_the_wallpaper_shown() {
    for choice_first in [true, false] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
        story.world.start_up.set(60);
        let mut changes = [choice(&["A"], &broken), rate(&["A"], 44)];
        if !choice_first {
            changes.reverse();
        }
        for change in changes {
            story.change(change);
            story.run(10);
        }
        story.run(900);
        assert!(story.shows("A", &good), "choice first: {choice_first}");
        assert_eq!(story.fps("A"), 44, "choice first: {choice_first}");
        assert_eq!(
            story.in_file("A"),
            (good, 44),
            "choice first: {choice_first}"
        );
    }
}

/// A bad wallpaper of the person is stopped before it shows. The start leads back to
/// the one that ran in this session, however short.
#[test]
fn a_bad_wallpaper_of_the_file_stopped_before_its_picture_leads_back() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
    story.world.start_up.set(60);
    story.save(&[wallpaper("A", &broken)]);
    story.run(20);
    story.world.stop(&["A"]).unwrap();
    story.run(500);
    assert!(!story.runs("A"));
    story.change(rate(&["A"], 44));
    story.run(300);
    story.world.start().unwrap();
    story.run(900);
    assert!(story.shows("A", &good), "{:?}", story.world.shows("A"));
    assert_eq!(story.in_file("A"), (broken, 44));
}

/// The bad wallpaper is chosen again for one of its two monitors, with a rate between:
/// one process fails for both, and neither choice is in the file. What comes next is
/// taken as ever.
#[test]
fn a_bad_choice_made_twice_is_undone_twice() {
    for shared in [true, false] {
        for passes in [0, 3, 10, 25] {
            let mut story = Story::new(|world| {
                let second = &world.good[usize::from(!shared)];
                file(&place(&world.good[0]), &place(second))
            });
            let before = story.in_file("B").0;
            let broken = place(&story.world.broken);
            story.world.start_up.set(60);
            story.change(choice(&["A", "B"], &broken));
            story.run(passes);
            story.change(rate(&["B"], 52));
            story.run(passes);
            story.change(choice(&["B"], &broken));
            story.run(900);
            let what = format!("shared {shared}, {passes} passes");
            assert!(!story.text().contains(&broken), "{what}: {}", story.text());
            assert_eq!(story.in_file("B"), (before.clone(), 52), "{what}");
            assert_eq!(story.fps("B"), 52, "{what}");
            story.change(rate(&["B"], 41));
            story.run(400);
            assert_eq!(story.in_file("B"), (before, 41), "{what}");
            assert!(story.shows("B", &story.in_file("B").0), "{what}");
        }
    }
}

/// A wallpaper on A, and at once the same on A and B, where the process for both fails.
/// Only that second change is undone: A keeps what was chosen for it before, and so
/// does every later change of it.
#[test]
fn a_failed_change_leaves_the_choice_before_it() {
    for passes in [0, 1, 4, 20] {
        let mut story = Story::new(|_| "[monitor.A]\nwallpaper = \"none\"\n".into());
        let good = place(&story.world.good[0]);
        story.world.sick_groups = true;
        story.world.start_up.set(3);
        story.change(choice(&["A"], &good));
        story.run(passes);
        story.change(choice(&["A", "B"], &good));
        story.run(900);
        assert!(story.shows("A", &good), "{passes} passes: {}", story.text());
        assert_eq!(story.in_file("A").0, good, "{passes} passes");
        story.change(rate(&["A"], 44));
        story.run(400);
        assert!(story.shows("A", &good), "{passes} passes, then a rate");
        assert_eq!(story.in_file("A"), (good.clone(), 44), "{passes} passes");
    }
}

/// The old wallpaper is off the screen when the process of the chosen one is killed,
/// and its cleanup is not confirmed, so nothing tries it again. The old one comes
/// back, and nothing says that the chosen one shows: not the file, not the status.
#[test]
fn a_choice_killed_after_the_handoff_is_undone() {
    let mut story = one_monitor();
    let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
    story.change(choice(&["A"], &second));
    let pid = story.hangs_after_the_handoff();
    // It is given up, and its end is seen only later: until then one more try is due.
    story.hangs_up(pid);
    assert!(story.world.server().retry_armed("A"));
    story.world.end(pid, rustix::process::Signal::KILL);
    story.run(900);
    story.came_to("A", &first, Some(&second));
}

/// What a person wants instead of a wallpaper whose process hangs after the old one
/// left the screen.
#[derive(Clone, Copy, Debug)]
enum Instead {
    /// Chosen in the window or by `change`.
    Chosen,
    /// Written into the file.
    Written,
}

impl Instead {
    const BOTH: [Self; 2] = [Self::Chosen, Self::Written];

    fn want(self, story: &mut Story, output: &str, other: &str) {
        match self {
            Self::Chosen => story.change(choice(&[output], other)),
            Self::Written => {
                story.save(&[wallpaper(output, other)]);
                story.read_all();
            }
        }
    }
}

/// The chosen wallpaper hangs after the old one left. Another one, or the old one
/// again, is wanted before it is given up, or before its end is seen. How the hung
/// process ends says nothing about that one: it is shown and stays in the file.
#[test]
fn a_wallpaper_wanted_instead_of_a_hung_one_is_shown() {
    for instead in Instead::BOTH {
        for back in [false, true] {
            for given_up_before in [false, true] {
                let mut story = one_monitor();
                let third = video(&story.world, "third");
                let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
                let other = if back { first } else { third };
                story.change(choice(&["A"], &second));
                let pid = story.hangs_after_the_handoff();
                if given_up_before {
                    story.hangs_up(pid);
                }
                instead.want(&mut story, "A", &other);
                story.run(20);
                if !given_up_before {
                    story.hangs_up(pid);
                }
                let what = format!("{instead:?}, back {back}, given up {given_up_before}");
                story.world.end(pid, rustix::process::Signal::KILL);
                story.run(900);
                eprintln!("{what}");
                // The file names the old one until the change is over, so writing it
                // there asks for nothing: the choice is refused for its own fault.
                let refused = back && matches!(instead, Instead::Written);
                story.came_to("A", &other, refused.then_some(&*second));
            }
        }
    }
}

/// The wallpaper wanted instead fails by itself: it is the one taken back, with its
/// own reason.
#[test]
fn a_bad_choice_instead_of_a_hung_one_fails_for_its_own_reason() {
    let mut story = one_monitor();
    let (second, broken) = (place(&story.world.good[1]), place(&story.world.broken));
    story.change(choice(&["A"], &second));
    let pid = story.hangs_after_the_handoff();
    story.change(choice(&["A"], &broken));
    story.hangs_up(pid);
    story.world.end(pid, rustix::process::Signal::KILL);
    story.run(900);
    // What was chosen before it is tried again, and shows this time.
    story.came_to("A", &second, Some(&broken));
    let rejected = story.world.server().rejections.wire("A").unwrap();
    assert!(rejected.message.contains("cannot be read"), "{rejected:?}");
}

/// Another monitor gets another wallpaper meanwhile. Each has its own end.
#[test]
fn a_hung_choice_says_nothing_about_another_monitor() {
    for instead in Instead::BOTH {
        let mut story = one_monitor();
        let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
        let third = video(&story.world, "third");
        story.change(choice(&["A"], &second));
        let pid = story.hangs_after_the_handoff();
        instead.want(&mut story, "B", &third);
        story.hangs_up(pid);
        story.world.end(pid, rustix::process::Signal::KILL);
        story.run(900);
        eprintln!("{instead:?}");
        story.came_to("A", &first, Some(&second));
        story.came_to("B", &third, None);
    }
}

/// The person stops the monitor instead: the choice stays for the next start.
#[test]
fn a_hung_choice_that_is_stopped_stays() {
    let mut story = one_monitor();
    let second = place(&story.world.good[1]);
    story.change(choice(&["A"], &second));
    let pid = story.hangs_after_the_handoff();
    story.world.stop(&["A"]).unwrap();
    story.hangs_up(pid);
    story.world.end(pid, rustix::process::Signal::KILL);
    story.run(900);
    assert!(!story.runs("A") && story.world.shows("A").is_none());
    assert_eq!(story.in_file("A").0, second);
    assert!(story.world.server().rejections.wire("A").is_none());
    story.world.start().unwrap();
    story.run(900);
    story.came_to("A", &second, None);
}

/// Two monitors share the process that hangs while the old one leaves, and one of
/// them gets another wallpaper.
#[test]
fn a_wallpaper_wanted_instead_of_a_hung_shared_one_is_shown() {
    // The old process leaves before the new one is given up, or after.
    for (instead, lingers) in [
        (Instead::Chosen, 30),
        (Instead::Chosen, 300),
        (Instead::Written, 30),
        (Instead::Written, 300),
    ] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[0])));
        let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
        let third = video(&story.world, "third");
        story.world.lingers = lingers;
        story.change(choice(&["A", "B"], &second));
        let next = |story: &mut Story| {
            story.run(1);
            let mut groups = story.world.fixture.server.group_candidates.values();
            let next =
                groups.find(|group| group.candidate_phase == Some(CandidatePhase::RetiringOld))?;
            Some(next.worker.owned.id())
        };
        let pid = (0..400).find_map(|_| next(&mut story));
        let pid = pid.expect("the old process leaves for a shared one");
        story.hangs(pid);
        instead.want(&mut story, "A", &third);
        story.hangs_up(pid);
        story.world.end(pid, rustix::process::Signal::KILL);
        story.run(900);
        eprintln!("{instead:?}, the old one lingers {lingers}");
        story.came_to("A", &third, None);
        // B still wants what hung, and a process of its own shows that. An edit of the
        // file takes the whole change back: there B has the wallpaper of the file.
        let on_b = match instead {
            Instead::Chosen => &second,
            Instead::Written => &first,
        };
        assert!(story.shows("B", on_b), "{:?}", story.world.shows("B"));
        assert_eq!(story.in_file("B").0, *on_b);
        assert!(story.world.server().rejections.wire("B").is_none());
    }
}

/// Each monitor of an undone change says so, also where a rate has followed at once,
/// and until the next choice.
#[test]
fn every_monitor_of_an_undone_choice_says_why() {
    for (rate_follows, passes) in [(false, 5), (true, 0), (true, 5)] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        let (good, broken) = (place(&story.world.good[0]), place(&story.world.broken));
        story.world.start_up.set(30);
        story.change(choice(&["A", "B"], &broken));
        story.run(passes);
        if rate_follows {
            story.change(rate(&["B"], 44));
        }
        story.run(900);
        let rejected = |story: &Story| {
            let server = &story.world.fixture.server;
            ["A", "B"].map(|output| server.rejections.wire(output).map(|said| said.project))
        };
        let expected = Some(broken.clone());
        let what = format!("a rate {rate_follows}, {passes} passes");
        assert_eq!(
            rejected(&story),
            [expected.clone(), expected.clone()],
            "{what}"
        );
        story.change(rate(&["B"], 50));
        story.run(400);
        assert_eq!(rejected(&story)[1], expected, "{what}, and a rate");
        story.change(choice(&["B"], &good));
        story.run(400);
        assert_eq!(rejected(&story), [expected, None], "{what}, and a choice");
    }
}

/// A person tries one rate after the other. Each is a command of its own, however many
/// there are: by a client, and in the file.
#[test]
fn many_rates_in_a_row_all_act() {
    for by_client in [true, false] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        for value in 41..=55 {
            if by_client {
                story.change(rate(&["A"], value));
            } else {
                story.save(&[fps("A", value)]);
            }
            story.run(150);
            assert_eq!(story.fps("A"), value, "by a client: {by_client}");
            assert_eq!(story.in_file("A").1, value, "by a client: {by_client}");
            let status = story.state();
            assert_eq!(status, ConfigState::Saved {}, "{value}");
            let server = &story.world.fixture.server;
            assert!(server.launch_stop("A").is_none(), "{value}");
        }
    }
}

/// Quick choices, with a stop, a rate or a start of the service between: each one that
/// fails gives way to the one before it, and in the end to what was shown.
#[test]
fn quick_choices_give_way_one_by_one() {
    for passes in [0, 4, 15] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
        let broken = place(&story.world.broken);
        story.world.start_up.set(40);
        // Bad on both, a rate, bad on one: nothing of them stays but the rate.
        story.change(choice(&["A", "B"], &broken));
        story.run(passes);
        story.change(rate(&["B"], 44));
        story.run(passes);
        story.change(choice(&["B"], &broken));
        story.run(900);
        assert_eq!(story.in_file("A").0, first, "{passes} passes");
        assert_eq!(story.in_file("B"), (second.clone(), 44), "{passes} passes");
        assert!(story.shows("A", &first) && story.shows("B", &second));
        // Good, bad, bad: the good one comes.
        for name in [&second, &broken, &broken] {
            story.change(choice(&["A"], name));
            story.run(passes);
        }
        story.run(1200);
        assert!(story.shows("A", &second), "{passes} passes");
        assert_eq!(story.in_file("A").0, second, "{passes} passes");
        // A stop between two choices is not undone with the second.
        story.change(choice(&["A"], &first));
        story.run(passes);
        story.world.stop(&["A"]).unwrap();
        story.change(rate(&["A"], 51));
        story.run(900);
        assert!(!story.runs("A"), "{passes} passes");
        assert_eq!(story.in_file("A"), (first, 51), "{passes} passes");
    }
}

/// The service ends with several choices on their way. The next one tries them, and
/// what fails there leads back to what ran before.
#[test]
fn choices_on_their_way_survive_the_end_of_the_service() {
    let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
    let (first, second) = (place(&story.world.good[0]), place(&story.world.good[1]));
    story.world.start_up.set(60);
    story.change(choice(&["A"], &second));
    story.run(3);
    story.change(rate(&["A", "B"], 47));
    story.run(3);
    story.change(choice(&["B"], &first));
    story.end();
    story.start();
    story.run(600);
    assert_eq!(story.in_file("A"), (second.clone(), 47));
    assert_eq!(story.in_file("B"), (first.clone(), 47));
    assert!(story.shows("A", &second) && story.shows("B", &first));
}

/// The person writes a wallpaper while two choices for it are on their way.
#[test]
fn the_person_writes_a_wallpaper_over_two_choices() {
    for passes in [0, 10, 40] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        let first = place(&story.world.good[0]);
        let broken = place(&story.world.broken);
        story.world.start_up.set(60);
        story.change(choice(&["B"], &broken));
        story.run(passes);
        story.change(choice(&["B"], &broken));
        story.run(passes);
        story.save(&[wallpaper("B", &first)]);
        story.run(900);
        assert!(story.shows("B", &first), "{passes} passes");
        assert_eq!(story.in_file("B").0, first, "{passes} passes");
    }
}

/// A rate waits, then come a bad wallpaper for both monitors and a good one for its own.
/// The other monitor undoes the bad one, and nothing waits for ever.
#[test]
fn a_rate_before_an_undone_choice_is_written() {
    for passes in [0, 3, 10] {
        let mut story = Story::new(|world| file(&place(&world.good[0]), &place(&world.good[1])));
        let (good, broken) = (place(&story.world.good[1]), place(&story.world.broken));
        story.world.start_up.set(40);
        story.change(rate(&["A"], 44));
        story.run(passes);
        story.change(choice(&["A", "B"], &broken));
        story.run(passes);
        story.change(choice(&["A"], &good));
        story.run(1200);
        assert_eq!(story.state(), ConfigState::Saved {}, "{passes} passes");
        assert_eq!(story.in_file("A"), (good.clone(), 44), "{passes} passes");
        assert_eq!(story.in_file("B").0, good, "{passes} passes");
        assert!(story.shows("A", &good) && story.shows("B", &good));
    }
}
