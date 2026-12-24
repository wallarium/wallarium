//! Keys in the window against a scripted manager: the requests they lead to.
//!
//! The controller reads the user's directories from the environment, so a test
//! runs itself again as a child with directories of its own.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::Command,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::json;
use slint::{
    ComponentHandle, LogicalSize, Model, PlatformError, SharedString,
    platform::{
        self, EventLoopProxy, Key, Platform, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use wlr_control::{
    framing::{FrameReader, write_frame},
    protocol::{
        Assignment, ClientFrame, ConfigProblem, ConfigState, ConfigStatus, EarlierText,
        EarlierTextCause, Event, Inspect, Offer, OutputInfo, OutputStatus, PropertyValue, Reply,
        Request, ServerFrame, ServerHello, SettingsChange, Stage, Status,
    },
};
use wlr_gui::{
    instance::{Launch, Page},
    link::REQUIRED_CAPABILITIES,
};

use crate::{AppWindow, Backend, ServiceBackend, app};

const CHILD: &str = "WLR_GUI_KEYBOARD_TEST_DIR";
const LIMIT: Duration = Duration::from_secs(20);

// ----- The manager -------------------------------------------------------------

#[derive(Default)]
struct Manager {
    status: Option<Status>,
    requests: Vec<Request>,
    subscribers: Vec<UnixStream>,
}

impl Manager {
    fn status(&self) -> Status {
        self.status.clone().expect("a status")
    }

    /// Changes the assignments and tells the subscribers.
    fn change(&mut self, edit: impl Fn(&mut Assignment)) {
        let status = self.status.as_mut().expect("a status");
        status.revision += 1;
        for output in &mut status.outputs {
            output.desired.iter_mut().for_each(&edit);
        }
        self.publish();
    }

    /// Says what the service thinks of the settings file.
    fn config(&mut self, config: ConfigStatus) {
        let status = self.status.as_mut().expect("a status");
        status.revision += 1;
        status.config = Some(config);
        self.publish();
    }

    fn publish(&mut self) {
        let status = self.status.as_ref().expect("a status");
        let frame = ServerFrame::Event(Event::StatusChanged {
            seq: status.revision,
            status: status.clone(),
        });
        self.subscribers
            .retain_mut(|stream| write_frame(stream, &frame).is_ok());
    }
}

fn schema(name: &str, kind: &str, value: serde_json::Value) -> serde_json::Value {
    json!({
        "name": name, "kind": kind, "text": name, "default": value, "raw_default": null,
        "min": 0.0, "max": 100.0, "step": 1.0, "precision": 0, "fraction": false,
        "editable": true, "file_type": null, "mode": null, "options": [],
        "condition": null, "order": null, "value": value,
    })
}

fn inspect() -> Inspect {
    serde_json::from_value(json!({
        "kind": "web",
        "title": "Page",
        "verdict": {"type": "supported"},
        "preset": null,
        "properties": [
            schema("speed", "slider", json!({"type": "number", "value": 5.0})),
            schema("caption", "textinput", json!({"type": "text", "value": "old"})),
        ],
        "capabilities": {
            "playback_rate": {"type": "unsupported", "code": "web", "reason": "web"},
            "audio": {"type": "supported"},
            "audio_reactive": {"type": "supported"},
            "pointer": {"type": "supported"},
            "shared": {"type": "supported"},
            "fit": {"type": "unsupported", "code": "web", "reason": "web"},
        },
    }))
    .expect("an inspection")
}

fn typed(value: &serde_json::Value) -> PropertyValue {
    match value.as_f64() {
        Some(number) => PropertyValue::Number(number),
        None => text(value.as_str().expect("a text")),
    }
}

fn output(name: &str, x: i32) -> OutputInfo {
    serde_json::from_value(json!({
        "name": name, "scale": 1.0, "transform": "normal",
        "logical": {"x": x, "y": 0, "width": 1920, "height": 1080},
    }))
    .expect("an output")
}

fn serve(stream: UnixStream, manager: &Mutex<Manager>) -> Option<()> {
    let mut writer = stream.try_clone().ok()?;
    let mut reader = FrameReader::new(stream);
    reader.read::<ClientFrame>().ok()??;
    let hello = ServerHello {
        contract: wlr_control::protocol::Contract::PROTOCOL,
        server: "scripted/1".into(),
        capabilities: REQUIRED_CAPABILITIES.to_vec(),
    };
    write_frame(&mut writer, &ServerFrame::Hello(hello)).ok()?;
    let ClientFrame::Request { id, request } = reader.read::<ClientFrame>().ok()?? else {
        return None;
    };
    if matches!(request, Request::Change(_)) {
        let offer = Offer {
            token: 1,
            meaning: "scripted".into(),
        };
        write_frame(&mut writer, &ServerFrame::Offer { id, offer }).ok()?;
        reader.read::<ClientFrame>().ok()??;
    }
    let mut manager = manager.lock().expect("the manager");
    let reply = match &request {
        Request::Subscribe { .. } => {
            let snapshot = Event::Snapshot {
                seq: 1,
                status: manager.status(),
            };
            write_frame(&mut writer, &ServerFrame::Event(snapshot)).ok()?;
            manager.subscribers.push(writer);
            return Some(());
        }
        Request::ListOutputs {} => Reply::Outputs {
            outputs: vec![output("DP-1", 0), output("DP-2", 1920)],
        },
        Request::Inspect { .. } => Reply::Inspect(inspect()),
        Request::Change(change) => {
            let own = |assignment: &mut Assignment| {
                for monitors in &change.monitors {
                    let fps = monitors.set.get("fps").and_then(|fps| fps.as_u64());
                    if monitors.outputs.contains(&assignment.output) && fps.is_some() {
                        assignment.fps = fps.and_then(|fps| fps.try_into().ok());
                    }
                }
                for wallpaper in &change.wallpapers {
                    let outputs = wallpaper.outputs.as_ref();
                    if outputs.is_none_or(|outputs| outputs.contains(&assignment.output)) {
                        let values = wallpaper.properties.iter();
                        let values = values.map(|(name, value)| (name.clone(), typed(value)));
                        assignment.properties.extend(values);
                    }
                }
            };
            manager.change(own);
            let status = manager.status();
            Reply::Changed {
                revision: status.revision,
                outputs: change.wallpaper_chosen_for().map(str::to_owned).collect(),
                without_effect: Vec::new(),
                status,
            }
        }
        _ => Reply::Status(manager.status()),
    };
    manager.requests.push(request);
    write_frame(&mut writer, &ServerFrame::Result { id, reply }).ok()
}

// ----- The window ----------------------------------------------------------------

type Task = Box<dyn FnOnce() + Send>;

#[derive(Clone, Default)]
struct Tasks(Arc<Mutex<VecDeque<Task>>>);

impl EventLoopProxy for Tasks {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, task: Task) -> Result<(), slint::EventLoopError> {
        self.0.lock().expect("the tasks").push_back(task);
        Ok(())
    }
}

/// The time of the window: real, until a test stops it.
struct Clock {
    start: Instant,
    stopped: Cell<Option<Duration>>,
}

impl Clock {
    fn now(&self) -> Duration {
        self.stopped.get().unwrap_or_else(|| self.start.elapsed())
    }

    /// From now on time passes only by this call.
    fn pass(&self, time: Duration) {
        self.stopped.set(Some(self.now() + time));
    }
}

struct Headless {
    window: Rc<MinimalSoftwareWindow>,
    tasks: Tasks,
    clock: Rc<Clock>,
}

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.clock.now()
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(self.tasks.clone()))
    }
}

struct Desk {
    window: AppWindow,
    adapter: Rc<MinimalSoftwareWindow>,
    tasks: Tasks,
    manager: Arc<Mutex<Manager>>,
    clock: Rc<Clock>,
    pixels: RefCell<Vec<slint::Rgb8Pixel>>,
}

const WIDTH: usize = 1280;
const HEIGHT: usize = 1600;

impl Desk {
    /// The window on the catalog with the page selected; it stands on both
    /// monitors, of which DP-1 is checked.
    fn open(dir: &Path) -> Self {
        let project = dir.join("library/page");
        std::fs::create_dir_all(&project).expect("the project");
        std::fs::write(
            project.join("project.json"),
            json!({"title": "Page", "type": "web", "file": "index.html"}).to_string(),
        )
        .expect("its description");
        let config = dir.join("config/wallarium");
        std::fs::create_dir_all(&config).expect("the configuration");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[library]\nfolders = [{:?}]\n[window]\nlanguage = \"en\"\n",
                dir.join("library")
            ),
        )
        .expect("the preferences");

        let output = |name: &str| OutputStatus {
            name: name.into(),
            connected: true,
            enabled: true,
            stage: Stage::Active,
            desired: Some(
                serde_json::from_value(json!({"output": name, "project": project, "fps": 30}))
                    .expect("an assignment"),
            ),
            ..OutputStatus::default()
        };
        let status = Status {
            outputs: vec![output("DP-1"), output("DP-2")],
            ..serde_json::from_value(json!({
                "revision": 1,
                "durability_unknown": false,
                "previous_owner_unconfirmed": false,
                "last_error": null,
                "desktop_policy": {"mode": "off"},
                "outputs": [],
                "wallpapers": [],
                "settings": {},
                "installation": wlr_control::protocol::InstallationStatus::default(),
            }))
            .expect("a status")
        };
        let manager = Arc::new(Mutex::new(Manager {
            status: Some(status),
            ..Manager::default()
        }));
        let socket = dir.join("manager.sock");
        let listener = UnixListener::bind(&socket).expect("the socket");
        let shared = Arc::clone(&manager);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = Arc::clone(&shared);
                thread::spawn(move || serve(stream, &shared));
            }
        });

        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        let tasks = Tasks::default();
        let clock = Rc::new(Clock {
            start: Instant::now(),
            stopped: Cell::new(None),
        });
        platform::set_platform(Box::new(Headless {
            window: adapter.clone(),
            tasks: tasks.clone(),
            clock: Rc::clone(&clock),
        }))
        .expect("the platform");
        let window = AppWindow::new().expect("the window");
        adapter.set_size(LogicalSize::new(WIDTH as f32, HEIGHT as f32));
        let launch = Launch {
            page: Page::Catalog,
            select: Some("Page".into()),
            ..Launch::default()
        };
        app::App::install(
            &window,
            app::Options {
                socket: Some(socket),
                launch,
                demo: None,
            },
        )
        .expect("the controller");
        // As `main` does for the catalog.
        window.invoke_focus_search();
        window.show().expect("shown");
        adapter.dispatch_event(WindowEvent::WindowActiveChanged(true));
        let desk = Self {
            window,
            adapter,
            tasks,
            manager,
            clock,
            pixels: RefCell::new(vec![slint::Rgb8Pixel::default(); WIDTH * HEIGHT]),
        };
        desk.wait("the properties can be edited", |desk| {
            let backend = desk.backend();
            backend.get_props().row_count() == 2
                && backend.get_props_mode() == 0
                && backend.get_apply_block() == 0
        });
        desk.settle();
        desk
    }

    fn backend(&self) -> Backend<'_> {
        self.window.global::<Backend>()
    }

    /// One turn of the event loop.
    fn turn(&self) {
        loop {
            let task = self.tasks.0.lock().expect("the tasks").pop_front();
            let Some(task) = task else { break };
            task();
        }
        platform::update_timers_and_animations();
        self.adapter.request_redraw();
        self.adapter.draw_if_needed(|renderer| {
            renderer.render(&mut self.pixels.borrow_mut(), WIDTH);
        });
        thread::sleep(Duration::from_millis(5));
    }

    fn wait(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let start = Instant::now();
        while !done(self) {
            assert!(start.elapsed() < LIMIT, "{what}");
            self.turn();
        }
    }

    /// Lets a request that should not come, come.
    fn settle(&self) {
        for _ in 0..60 {
            self.turn();
        }
    }

    fn press(&self, key: impl Into<SharedString>) {
        let text = key.into();
        self.adapter
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.adapter
            .dispatch_event(WindowEvent::KeyReleased { text });
        self.turn();
    }

    fn type_text(&self, text: &str) {
        for c in text.chars() {
            self.press(c);
        }
    }

    /// Ctrl+Enter, held for `repeats` more key events.
    fn ctrl_enter(&self, repeats: usize) {
        let (ctrl, enter) = (Key::Control.into(), SharedString::from(Key::Return));
        self.adapter
            .dispatch_event(WindowEvent::KeyPressed { text: ctrl });
        self.hold(&enter, repeats);
        self.adapter.dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
        self.turn();
    }

    fn hold(&self, key: &SharedString, repeats: usize) {
        self.adapter
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        self.turn();
        for _ in 0..repeats {
            self.adapter
                .dispatch_event(WindowEvent::KeyPressRepeated { text: key.clone() });
            // The manager answers in between, so the button is free again.
            self.settle();
        }
        self.adapter
            .dispatch_event(WindowEvent::KeyReleased { text: key.clone() });
        self.turn();
    }

    /// Tabs to the field of the property `name` and selects what is in it.
    fn focus_field(&self, name: &str) {
        for _ in 0..80 {
            self.press(Key::Tab);
            if app::typing_in().as_deref() == Some(name) {
                self.adapter.dispatch_event(WindowEvent::KeyPressed {
                    text: Key::Control.into(),
                });
                self.press('a');
                self.adapter.dispatch_event(WindowEvent::KeyReleased {
                    text: Key::Control.into(),
                });
                return;
            }
        }
        panic!("Tab does not reach the field of {name}");
    }

    fn changes(&self) -> Vec<SettingsChange> {
        let manager = self.manager.lock().expect("the manager");
        let changes = manager.requests.iter().filter_map(|request| match request {
            Request::Change(change) => Some(change.clone()),
            _ => None,
        });
        changes.collect()
    }

    /// The changes that choose a wallpaper.
    fn applied(&self) -> Vec<SettingsChange> {
        let mut changes = self.changes();
        changes.retain(|change| change.wallpaper_chosen_for().next().is_some());
        changes
    }

    /// The values of the property `name` that were set without a choice.
    fn changed(&self, name: &str) -> Vec<serde_json::Value> {
        let mut changes = self.changes();
        changes.retain(|change| change.wallpaper_chosen_for().next().is_none());
        let own = changes.iter().flat_map(|change| &change.wallpapers);
        own.filter_map(|wallpaper| wallpaper.properties.get(name).cloned())
            .collect()
    }
}

/// Runs `test` in a child with directories of its own.
fn alone(name: &str, test: impl FnOnce(&Desk)) {
    if let Some(dir) = std::env::var_os(CHILD) {
        return test(&Desk::open(Path::new(&dir)));
    }
    // Short: the manager's socket is in it, and the path of a socket has 107 bytes at most.
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("wlr-keys-{}-{number}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory");
    let at = |path: &str| -> PathBuf { dir.join(path) };
    let output = Command::new(std::env::current_exe().expect("this test"))
        .args([&format!("keyboard_tests::{name}"), "--exact", "--nocapture"])
        .env(CHILD, &dir)
        .env("HOME", at("home"))
        .env("XDG_CONFIG_HOME", at("config"))
        .env("XDG_STATE_HOME", at("state"))
        .env("XDG_CACHE_HOME", at("cache"))
        .env("XDG_DATA_HOME", at("data"))
        .env("XDG_RUNTIME_DIR", at("run"))
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("LC_ALL", "C")
        .output()
        .expect("the child");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn text(value: &str) -> PropertyValue {
    PropertyValue::Text(value.into())
}

#[test]
fn ctrl_enter_applies_the_number_being_typed() {
    alone("ctrl_enter_applies_the_number_being_typed", |desk| {
        desk.focus_field("speed");
        desk.type_text("42");
        desk.ctrl_enter(0);
        desk.wait("the wallpaper is applied", |desk| {
            !desk.applied().is_empty()
        });
        desk.settle();
        let applied = desk.applied();
        assert_eq!(applied.len(), 1);
        let chosen: Vec<_> = applied[0].wallpaper_chosen_for().collect();
        assert_eq!(chosen, ["DP-1"], "only the checked monitor");
        // The value goes with it, for the wallpaper: the other monitor that shows
        // it follows, as after Enter.
        let [own] = &applied[0].wallpapers[..] else {
            panic!("one wallpaper: {applied:?}");
        };
        assert_eq!(own.properties["speed"], json!(42.0));
        assert_eq!(own.outputs, None);
        assert!(desk.changed("speed").is_empty());
    });
}

#[test]
fn ctrl_enter_applies_the_text_being_typed() {
    alone("ctrl_enter_applies_the_text_being_typed", |desk| {
        desk.focus_field("caption");
        desk.type_text("new");
        // A status that comes meanwhile does not wipe it.
        desk.manager
            .lock()
            .expect("the manager")
            .change(|assignment| assignment.fps = Some(31));
        desk.settle();
        desk.ctrl_enter(0);
        desk.wait("the wallpaper is applied", |desk| {
            !desk.applied().is_empty()
        });
        let applied = desk.applied();
        assert_eq!(applied[0].wallpapers[0].properties["caption"], json!("new"));
        // The keys go on working: the grid has the focus now.
        desk.settle();
        desk.ctrl_enter(0);
        desk.wait("applied again", |desk| desk.applied().len() == 2);
    });
}

#[test]
fn a_field_left_without_enter_changes_nothing() {
    alone("a_field_left_without_enter_changes_nothing", |desk| {
        for (field, typed) in [("speed", "42"), ("caption", "new")] {
            desk.focus_field(field);
            desk.type_text(typed);
            desk.press(Key::Tab);
            desk.settle();
        }
        desk.ctrl_enter(0);
        desk.wait("the wallpaper is applied", |desk| {
            !desk.applied().is_empty()
        });
        assert!(desk.applied()[0].wallpapers.is_empty());
        assert!(desk.changed("speed").is_empty() && desk.changed("caption").is_empty());
    });
}

#[test]
fn enter_accepts_the_value_and_ctrl_enter_works_after_it() {
    alone(
        "enter_accepts_the_value_and_ctrl_enter_works_after_it",
        |desk| {
            desk.focus_field("speed");
            desk.type_text("7");
            desk.press(Key::Return);
            desk.wait("the value is set", |desk| desk.changed("speed").len() == 1);
            desk.settle();
            assert!(desk.applied().is_empty(), "Enter alone applies nothing");
            desk.ctrl_enter(0);
            desk.wait("applied", |desk| desk.applied().len() == 1);
            assert_eq!(desk.changed("speed"), [json!(7.0)]);
            let applied = desk.applied();
            assert!(applied[0].wallpapers.is_empty(), "it is there already");
        },
    );
}

#[test]
fn a_held_key_applies_once() {
    alone("a_held_key_applies_once", |desk| {
        desk.ctrl_enter(5);
        desk.settle();
        assert_eq!(desk.applied().len(), 1, "Ctrl+Enter");
        // From the search field into the grid, on the selected card.
        desk.press(Key::Return);
        desk.settle();
        assert_eq!(desk.applied().len(), 1);
        desk.hold(&Key::Return.into(), 5);
        desk.settle();
        assert_eq!(desk.applied().len(), 2, "Enter in the grid");
    });
}

#[test]
fn ctrl_enter_works_after_another_page() {
    alone("ctrl_enter_works_after_another_page", |desk| {
        for page in [1, 0] {
            desk.backend().set_page(page);
            desk.backend().invoke_page_changed(page);
            desk.settle();
        }
        desk.ctrl_enter(0);
        desk.wait("applied", |desk| desk.applied().len() == 1);
    });
}

/// The service has not answered «Apply» yet, and the user goes on.
#[test]
fn an_edit_made_before_the_answer_stays() {
    const PAUSE: i32 = 2;
    alone("an_edit_made_before_the_answer_stays", |desk| {
        let backend = desk.backend();
        backend.set_page(1);
        backend.invoke_page_changed(1);
        desk.settle();
        backend.set_edit_fps(48.0);
        backend.invoke_settings_edited();
        assert!(backend.get_settings_dirty());
        backend.invoke_settings_apply();
        assert!(backend.get_settings_busy());
        backend.set_edit_occ_mode(PAUSE);
        backend.invoke_settings_edited();
        desk.wait("the answer", |desk| !desk.backend().get_settings_busy());
        desk.settle();
        assert_eq!(desk.changes().len(), 1);
        assert_eq!(backend.get_edit_fps().round() as i32, 48);
        assert_eq!(backend.get_edit_occ_mode(), PAUSE);
        assert!(
            backend.get_settings_dirty(),
            "it waits for the next «Apply»"
        );
    });
}

#[test]
fn a_settings_file_that_does_not_act_is_said_until_it_is_corrected() {
    alone(
        "a_settings_file_that_does_not_act_is_said_until_it_is_corrected",
        |desk| {
            let path = wlr_gui::paths::settings_file().expect("its path");
            let valid = std::fs::read_to_string(&path).expect("the settings");
            let say = |because: Option<EarlierTextCause>, problems: Vec<ConfigProblem>| {
                let revision = {
                    let mut manager = desk.manager.lock().expect("the manager");
                    manager.config(ConfigStatus {
                        path: path.clone(),
                        state: ConfigState::Saved {},
                        problems,
                        earlier_text: because.map(|because| EarlierText {
                            because,
                            saved_at: Some(1),
                            reason: None,
                        }),
                    });
                    manager.status().revision
                };
                desk.wait("the status has come", |_| {
                    let seen = Rc::new(Cell::new(None));
                    let out = Rc::clone(&seen);
                    app::with_app(move |app| out.set(app.seen_revision()));
                    seen.get() >= Some(revision)
                });
            };
            let pass = |millis| {
                desk.clock.pass(Duration::from_millis(millis));
                desk.turn();
            };
            let backend = desk.backend();
            pass(0);

            // An editor that empties the file for a moment is not worth a word.
            say(Some(EarlierTextCause::Empty), Vec::new());
            pass(900);
            assert!(!backend.get_file_does_not_act(), "too early");
            say(None, Vec::new());
            pass(5000);
            assert!(!backend.get_file_does_not_act(), "it is over");

            let line = valid.lines().count() + 2;
            std::fs::write(&path, format!("{valid}[monitor.any]\nfsp = 30\n")).expect("a mistake");
            let mistake = || {
                vec![ConfigProblem {
                    line,
                    column: 1,
                    key: Some("monitor.any.fsp".into()),
                    code: "unknown-key".into(),
                }]
            };
            say(Some(EarlierTextCause::Mistakes), mistake());
            desk.wait("the mistake is explained", |desk| {
                desk.clock.pass(Duration::from_millis(50));
                let backend = desk.backend();
                backend.get_file_does_not_act() && backend.get_file_trouble_text().contains("fps")
            });
            assert!(
                backend
                    .get_file_trouble_title()
                    .ends_with(&format!("line {line}"))
            );
            assert!(backend.get_settings_locked());

            // Another save goes through no file at all: the words do not flicker.
            let title = backend.get_file_trouble_title();
            let text = backend.get_file_trouble_text();
            let unchanged = || {
                assert_eq!(backend.get_file_trouble_title(), title);
                assert_eq!(backend.get_file_trouble_text(), text);
            };
            say(Some(EarlierTextCause::Missing), Vec::new());
            pass(900);
            unchanged();
            say(Some(EarlierTextCause::Mistakes), mistake());
            pass(5000);
            unchanged();
            // The service has read the corrected file, the window has not yet.
            say(None, Vec::new());
            pass(900);
            unchanged();

            // Another trouble that lasts takes its place.
            say(Some(EarlierTextCause::Missing), Vec::new());
            pass(900);
            unchanged();
            pass(200);
            assert_eq!(
                backend.get_file_trouble_title(),
                "The settings file is gone"
            );

            std::fs::write(&path, &valid).expect("the settings");
            say(None, Vec::new());
            desk.wait("all is well", |desk| {
                let backend = desk.backend();
                !backend.get_file_does_not_act()
                    && backend.get_file_trouble_title().is_empty()
                    && !backend.get_settings_locked()
            });
        },
    );
}

/// The window starts a service that is off only when it opens. Told that the link had
/// a manager before, it leaves alone a service that was turned off since.
#[test]
fn a_service_that_goes_while_the_window_is_open_is_not_one_that_was_off() {
    alone(
        "a_service_that_goes_while_the_window_is_open_is_not_one_that_was_off",
        |desk| {
            let told = Rc::new(Cell::new(None));
            let hears = Rc::clone(&told);
            let service = desk.window.global::<ServiceBackend>();
            service.on_offline(move |was_online| hears.set(Some(was_online)));
            let socket = PathBuf::from(std::env::var_os(CHILD).expect("the directory"));
            std::fs::remove_file(socket.join("manager.sock")).expect("the socket");
            for stream in desk
                .manager
                .lock()
                .expect("the manager")
                .subscribers
                .drain(..)
            {
                stream
                    .shutdown(std::net::Shutdown::Both)
                    .expect("the connection");
            }
            desk.wait("the window is offline", |_| told.get().is_some());
            assert_eq!(told.get(), Some(true));
        },
    );
}
