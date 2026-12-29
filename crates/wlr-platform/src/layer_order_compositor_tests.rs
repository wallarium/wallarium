//! The whole loop against compositors that put a new background of another
//! program above the wallpaper, as sway, Hyprland and niri do.
use super::*;
use crate::desktop::{Adapter, LayoutEndpoint};
use crate::fake_compositor::{Compositor, Display, WAIT, string};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Mutex,
};

/// Set in the process that is the client: whose IPC it is given.
const CLIENT: &str = "WLR_TEST_LAYER_ORDER_CLIENT";
const IPC: &str = "WLR_TEST_LAYER_ORDER_IPC";
/// Set to the [`Leaves`] of a wallpaper that gives way to another.
const LEAVES: &str = "WLR_TEST_LAYER_ORDER_LEAVES";
/// Set for a wallpaper that does not move: one frame per surface.
const STILL: &str = "WLR_TEST_LAYER_ORDER_STILL";
const TESTS: &str = "platform::wayland::layer_order_compositor_tests::";
const OUTPUT: &str = "DP-1";
const SIZE: (u32, u32) = (640, 360);
const GLOBALS: [(&str, u32); 3] = [
    ("wl_compositor", 6),
    ("zwlr_layer_shell_v1", 4),
    ("wl_output", 4),
];
/// Longer than the first raises may take.
const QUIET: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// Configures every surface of the output again when a layer changes.
    Sway,
    /// Announces layer surfaces, tells their order.
    Hyprland,
    /// Tells the order when asked; a surface keeps its place for life.
    Niri,
}

/// When the wallpaper gives way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaves {
    /// After its first frame.
    Shown,
    /// While a raise is put off ([`LEAVES_AFTER`]).
    Later,
    /// As soon as it has gone over to a new surface.
    Replaced,
}
/// Before the raise that answers a change of layers on sway.
const LEAVES_AFTER: Duration = Duration::from_millis(150);

/// A wallpaper that tells the test what the platform tells it.
struct Wallpaper {
    leaves: Option<Leaves>,
    still: bool,
    /// The current surface has a frame.
    shown: Option<Instant>,
    binding: Option<VisualBinding>,
    request: Option<VisualWithdrawalRequest>,
}
impl Wallpaper {
    fn attached() -> Self {
        println!("told attached");
        let is = |name: &str, value: &str| std::env::var(name).is_ok_and(|set| set == value);
        Self {
            leaves: [Leaves::Shown, Leaves::Later, Leaves::Replaced]
                .into_iter()
                .find(|leaves| is(LEAVES, &format!("{leaves:?}"))),
            still: is(STILL, "true"),
            shown: None,
            binding: None,
            request: None,
        }
    }
    fn leave(&mut self, at: Leaves) {
        if self.leaves == Some(at) {
            self.leaves = None;
            self.request = self.binding.map(|expected| VisualWithdrawalRequest {
                sequence: 1,
                expected,
            });
        }
    }
}
impl Presenter for Wallpaper {
    type Error = std::io::Error;
    fn resize(&mut self, _: SurfaceSize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn replace_surface(&mut self, _: Arc<NativeTarget>) -> Result<bool, Self::Error> {
        println!("told replaced");
        self.shown = None;
        self.leave(Leaves::Replaced);
        Ok(true)
    }
    fn present(&mut self, _: Duration) -> Result<PresentOutcome, Self::Error> {
        self.shown.get_or_insert_with(Instant::now);
        self.leave(Leaves::Shown);
        Ok(PresentOutcome::Presented)
    }
    fn frame_pending(&self) -> bool {
        !self.still || self.shown.is_none()
    }
    fn source_service_deadline(&self) -> Option<Instant> {
        self.shown
            .filter(|_| self.leaves == Some(Leaves::Later))
            .map(|shown| shown + LEAVES_AFTER)
    }
    fn visual_state(&mut self, expected: VisualBinding) -> Result<(), Self::Error> {
        println!("told visual");
        self.binding = Some(expected);
        Ok(())
    }
    fn take_visual_withdrawal_request(&mut self) -> Option<VisualWithdrawalRequest> {
        self.request.take()
    }
    fn fence_visual(&mut self, _: VisualWithdrawalRequest) -> Result<VisualFence, Self::Error> {
        Ok(VisualFence::Fenced)
    }
    fn visual_withdrawn(&mut self, _: VisualWithdrawalReceipt) -> Result<(), Self::Error> {
        println!("told withdrawn");
        Ok(())
    }
    fn desktop_stacking_changed(&mut self, stacking: crate::DesktopStacking) {
        println!("told held={} {:?}", stacking.held, stacking.warnings());
    }
    fn update(&mut self, _: Duration) -> Result<(), Self::Error> {
        if self
            .source_service_deadline()
            .is_some_and(|at| at <= Instant::now())
        {
            self.leave(Leaves::Later);
        }
        Ok(())
    }
    fn shutdown(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Runs until the test kills it.
fn client(kind: &str) {
    let path = PathBuf::from(std::env::var_os(IPC).expect("the compositor's IPC"));
    let options = RunOptions {
        pointer_policy: PointerPolicy::default(),
        mode: OutputMode::Background {
            output: OUTPUT.into(),
        },
        duration: None,
        max_fps: 30,
        fps_mode: FpsMode::default(),
        stop: StopToken::default(),
        hold: SurfaceHold::default(),
        compositor_ipc: match kind {
            "Hyprland" => Some(LayoutEndpoint::Snapshot(Adapter::Hyprland(path))),
            "Niri" => Some(LayoutEndpoint::Niri(path)),
            _ => None,
        },
    };
    let end = run_inner(
        options,
        |_, _| Ok::<_, FactoryError<std::io::Error>>(Wallpaper::attached()),
        None,
    );
    panic!("the wallpaper ended: {end:?}");
}

/// A surface in the background layer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// The wallpaper's `wl_surface`.
    Own(u32),
    /// Another program's, with its namespace and size.
    Other(&'static str, (u32, u32)),
}

/// The background layer, bottom to top; the IPC reads it.
type Layer = Arc<Mutex<Vec<Entry>>>;

/// One layer surface of the client.
#[derive(Default)]
struct Own {
    surface: u32,
    role: u32,
    configured: bool,
    /// Its next commit takes the picture away.
    empty: bool,
    /// The picture is gone: every configure sent so far is void.
    withdrawn: bool,
    /// It was told that its frame is on the screen.
    drawn: bool,
    /// The layer it is in and the one it asked for.
    layer: u32,
    asked: u32,
}

struct Desk {
    kind: Kind,
    client: Child,
    wire: Compositor,
    layer: Layer,
    /// Who listens to the compositor's events.
    events: Arc<Mutex<Vec<UnixStream>>>,
    compositor: u32,
    shell: u32,
    own: Vec<Own>,
    /// Times the wallpaper came on top of its layer after its creation.
    raises: usize,
    /// Acknowledged configures that were void.
    void_acks: usize,
    /// Times a drawn wallpaper went while no other was drawn.
    gaps: usize,
    /// Another program that puts itself back above after every raise.
    rival: Option<Entry>,
    serial: u32,
    _display: Display,
}

impl Desk {
    /// Starts the wallpaper and serves it until it has shown a frame.
    fn start(test: &str, kind: Kind) -> Self {
        Self::start_with(test, kind, &[])
    }

    fn start_with(test: &str, kind: Kind, wallpaper: &[(&str, &str)]) -> Self {
        let mut desk = Self::start_until(test, kind, wallpaper, |desk| {
            desk.own.last().is_some_and(|own| own.configured)
        });
        desk.settle();
        desk.raises = 0;
        desk
    }

    /// Starts the wallpaper and serves it until `ready`.
    fn start_until(
        test: &str,
        kind: Kind,
        wallpaper: &[(&str, &str)],
        ready: impl FnMut(&Self) -> bool,
    ) -> Self {
        let display = Display::new(test);
        let directory = display.path().with_file_name("ipc");
        std::fs::create_dir(&directory).expect("IPC directory");
        let layer = Layer::default();
        let events: Arc<Mutex<Vec<UnixStream>>> = Arc::default();
        let ipc = match kind {
            Kind::Sway => directory,
            Kind::Hyprland => {
                let socket = UnixListener::bind(directory.join(".socket2.sock")).expect("events");
                let listeners = Arc::clone(&events);
                std::thread::spawn(move || {
                    while let Ok((client, _)) = socket.accept() {
                        listeners.lock().unwrap().push(client);
                    }
                });
                answer(
                    &directory.join(".socket.sock"),
                    &layer,
                    hyprland_layers,
                    &events,
                );
                directory
            }
            Kind::Niri => {
                let socket = directory.join("niri.sock");
                answer(&socket, &layer, niri_layers, &events);
                socket
            }
        };
        let client = Command::new(std::env::current_exe().expect("this test"))
            .args(["--exact", &format!("{TESTS}{test}"), "--nocapture"])
            .env(CLIENT, format!("{kind:?}"))
            .env(IPC, ipc)
            .envs(wallpaper.iter().copied())
            .env("WAYLAND_DISPLAY", display.path())
            .env_remove("WAYLAND_SOCKET")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the client");
        let mut wire = display.accept();
        wire.advertise(&GLOBALS);
        let mut desk = Self {
            kind,
            client,
            wire,
            layer,
            events,
            compositor: 0,
            shell: 0,
            own: Vec::new(),
            raises: 0,
            void_acks: 0,
            gaps: 0,
            rival: None,
            serial: 0,
            _display: display,
        };
        desk.serve_until("a frame", ready);
        desk
    }

    fn top(&self) -> Option<Entry> {
        self.layer.lock().unwrap().last().cloned()
    }

    fn own_on_top(&self) -> bool {
        matches!(self.top(), Some(Entry::Own(_)))
    }

    /// Another program opens a background surface.
    fn open(&mut self, entry: Entry) {
        let Entry::Other(namespace, _) = entry else {
            panic!("only other programs");
        };
        self.layer.lock().unwrap().push(entry);
        self.layers_changed(&format!("openlayer>>{namespace}\n"));
    }

    /// Tells the client what this compositor tells about a layer change.
    fn layers_changed(&mut self, event: &str) {
        if self.kind == Kind::Sway {
            for index in 0..self.own.len() {
                self.configure(index);
            }
        }
        if self.kind == Kind::Hyprland {
            self.announce(event);
        }
    }

    fn announce(&self, event: &str) {
        for client in self.events.lock().unwrap().iter_mut() {
            // One that is gone hears nothing.
            let _ = client.write_all(event.as_bytes());
        }
    }

    /// CPU time the wallpaper has used, in clock ticks.
    fn cpu(&self) -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", self.client.id()))
            .expect("the client runs");
        let fields = stat.rsplit_once(')').expect("a name").1;
        // utime and stime are fields 14 and 15; the state after the name is 3.
        fields
            .split_whitespace()
            .skip(11)
            .take(2)
            .map(|ticks| ticks.parse::<u64>().expect("ticks"))
            .sum()
    }

    fn configure(&mut self, index: usize) {
        self.serial += 1;
        let mut arguments = Vec::new();
        for word in [self.serial, SIZE.0, SIZE.1] {
            arguments.extend(word.to_ne_bytes());
        }
        self.own[index].configured = true;
        self.wire.event(self.own[index].role, 0, &arguments);
    }

    /// Whether the client sends something within `time`.
    fn speaks(&self, time: Duration) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let time = Timespec::try_from(time).expect("a short time");
        poll(&mut [PollFd::new(&self.wire.0, PollFlags::IN)], Some(&time)).expect("poll") > 0
    }

    fn serve_until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + WAIT;
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            if self.speaks(Duration::from_millis(20)) {
                self.serve();
            }
        }
    }

    /// Serves everything the client does within [`QUIET`].
    fn settle(&mut self) {
        let end = Instant::now() + QUIET;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if self.speaks(left) {
                self.serve();
            }
        }
    }

    fn serve(&mut self) {
        let (object, opcode, arguments) = self.wire.request();
        let word = |index: usize| {
            arguments
                .get(index * 4..index * 4 + 4)
                .map_or(0, |bytes| u32::from_ne_bytes(bytes.try_into().unwrap()))
        };
        let last = arguments
            .last_chunk()
            .map_or(0, |bytes| u32::from_ne_bytes(*bytes));
        if object == 1 && opcode == 0 {
            self.wire.done(last);
        } else if let Some((interface, _)) = GLOBALS.iter().find(|(interface, _)| {
            // wl_registry.bind names the interface.
            arguments.len() > 12 && arguments[4..].starts_with(&string(interface))
        }) {
            match *interface {
                "wl_compositor" => self.compositor = last,
                "zwlr_layer_shell_v1" => self.shell = last,
                _ => self.describe_output(last),
            }
        } else if object == self.shell && opcode == 0 {
            // get_layer_surface: the place is taken now, whatever comes later.
            self.own.push(Own {
                surface: word(1),
                role: word(0),
                ..Own::default()
            });
            self.layer.lock().unwrap().push(Entry::Own(word(1)));
        } else if let Some(index) = self.own.iter().position(|own| own.role == object) {
            match opcode {
                7 => {
                    self.gaps += usize::from(self.own.iter().filter(|own| own.drawn).count() == 1);
                    let gone = Entry::Own(self.own.remove(index).surface);
                    self.layer.lock().unwrap().retain(|entry| *entry != gone);
                }
                6 => self.void_acks += usize::from(self.own[index].withdrawn),
                8 => self.own[index].asked = word(0),
                _ => {}
            }
        } else if let Some(index) = self.own.iter().position(|own| own.surface == object) {
            match opcode {
                1 => self.own[index].empty = word(0) == 0,
                3 => {
                    self.own[index].drawn = true;
                    self.wire.done(last);
                }
                6 => self.commit(index),
                _ => {}
            }
        }
    }

    fn commit(&mut self, index: usize) {
        if self.own[index].empty {
            // This one was on its way when the picture went.
            self.configure(index);
            self.own[index].withdrawn = true;
            return;
        }
        let own = &mut self.own[index];
        let surface = own.surface;
        let moved = std::mem::replace(&mut own.layer, own.asked) != own.asked;
        let back = moved && own.layer == 0;
        if !own.configured {
            self.configure(index);
        }
        // niri orders a layer by age: a surface that comes back is where it was.
        if back && self.kind != Kind::Niri {
            self.raises += 1;
            {
                let mut layer = self.layer.lock().unwrap();
                layer.retain(|entry| *entry != Entry::Own(surface));
                layer.push(Entry::Own(surface));
            }
            if let Some(rival) = self.rival.clone() {
                self.layer.lock().unwrap().retain(|entry| *entry != rival);
                self.open(rival);
            }
        }
        if moved && self.kind == Kind::Sway {
            self.configure(index);
        }
    }

    fn describe_output(&mut self, output: u32) {
        let words = |words: &[u32]| {
            words
                .iter()
                .flat_map(|word| word.to_ne_bytes())
                .collect::<Vec<u8>>()
        };
        let mut geometry = words(&[0, 0, 600, 340, 0]);
        geometry.extend(string("make"));
        geometry.extend(string("model"));
        geometry.extend(words(&[0]));
        self.wire.event(output, 0, &geometry);
        self.wire
            .event(output, 1, &words(&[1, SIZE.0, SIZE.1, 60_000]));
        self.wire.event(output, 3, &words(&[1]));
        self.wire.event(output, 4, &string(OUTPUT));
        self.wire.event(output, 2, &[]);
    }

    /// Ends the wallpaper; returns what its presenter was told.
    fn end(mut self) -> Vec<String> {
        assert!(
            self.client.try_wait().expect("the client").is_none(),
            "the wallpaper ended by itself"
        );
        self.client.kill().expect("our own child");
        self.client.wait().expect("the client");
        BufReader::new(self.client.stdout.take().expect("piped"))
            .lines()
            .map_while(Result::ok)
            .filter_map(|line| Some(line.split_once("told ")?.1.to_owned()))
            .collect()
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        // A failed test must not leave the wallpaper running.
        let _ = self.client.kill();
        let _ = self.client.wait();
    }
}

/// Answers every connection to the socket at `path` with the layer, or keeps it
/// for `events` if it asks for them.
fn answer(
    path: &Path,
    layer: &Layer,
    reply: fn(&[Entry]) -> String,
    events: &Arc<Mutex<Vec<UnixStream>>>,
) {
    let listener = UnixListener::bind(path).expect("IPC socket");
    let (layer, events) = (Arc::clone(layer), Arc::clone(events));
    std::thread::spawn(move || {
        while let Ok((mut client, _)) = listener.accept() {
            let mut request = [0; 64];
            let count = client.read(&mut request).unwrap_or(0);
            if request[..count].starts_with(b"\"EventStream\"") {
                let _ = client.write_all(b"{\"Ok\":\"Handled\"}\n");
                events.lock().unwrap().push(client);
                continue;
            }
            let text = reply(&layer.lock().unwrap());
            let _ = client.write_all(text.as_bytes());
        }
    });
}

fn hyprland_layers(layer: &[Entry]) -> String {
    let surfaces: Vec<_> = layer
        .iter()
        .map(|entry| {
            let (namespace, (w, h)) = match entry {
                Entry::Own(_) => ("wallarium", SIZE),
                Entry::Other(namespace, size) => (*namespace, *size),
            };
            serde_json::json!({"address": "0x1", "x": 0, "y": 0, "w": w, "h": h,
                "alpha": 1.0, "namespace": namespace, "pid": 1})
        })
        .collect();
    serde_json::json!({OUTPUT: {"levels": {"0": surfaces, "1": [], "2": [], "3": []}}}).to_string()
}

fn niri_layers(layer: &[Entry]) -> String {
    let mut surfaces = vec![serde_json::json!({"namespace": "waybar", "output": OUTPUT,
        "layer": "Bottom", "keyboard_interactivity": "None"})];
    surfaces.extend(layer.iter().map(|entry| {
        let namespace = match entry {
            Entry::Own(_) => "wallarium",
            Entry::Other(namespace, _) => namespace,
        };
        serde_json::json!({"namespace": namespace, "output": OUTPUT,
            "layer": "Background", "keyboard_interactivity": "None"})
    }));
    serde_json::json!({"Ok": {"Layers": surfaces}}).to_string()
}

const SHELL: Entry = Entry::Other("omarchy-background", SIZE);

/// The background of a shell that starts later goes below the wallpaper, and
/// nothing more happens after that.
fn stays_above_a_shell(test: &str, kind: Kind) {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start(test, kind);
    let before = desk.top();
    assert!(desk.own_on_top());
    desk.settle();
    assert_eq!(
        (desk.top(), desk.raises),
        (before.clone(), 0),
        "nothing to do without another background"
    );
    desk.open(SHELL);
    assert!(!desk.own_on_top());
    desk.serve_until("the wallpaper on top again", Desk::own_on_top);
    desk.settle();
    assert!(desk.own_on_top());
    assert_eq!(desk.own.len(), 1);
    if kind == Kind::Niri {
        assert_ne!(desk.top(), before, "niri needs a new surface");
        assert_eq!(desk.gaps, 0, "the old one stays until the new one is drawn");
    } else {
        assert_eq!(
            (desk.top(), desk.raises),
            (before, 1),
            "one raise of the same surface"
        );
    }
    // The host sees no surface go or come: a new one is the same visual.
    let mut told = vec!["attached", "visual"];
    told.extend((kind == Kind::Niri).then_some("replaced"));
    assert_eq!(desk.end(), told);
}

#[test]
fn on_sway_the_wallpaper_stays_above_a_restarted_shell() {
    stays_above_a_shell(
        "on_sway_the_wallpaper_stays_above_a_restarted_shell",
        Kind::Sway,
    );
}

#[test]
fn on_hyprland_the_wallpaper_stays_above_a_restarted_shell() {
    stays_above_a_shell(
        "on_hyprland_the_wallpaper_stays_above_a_restarted_shell",
        Kind::Hyprland,
    );
}

#[test]
fn on_niri_the_wallpaper_stays_above_a_restarted_shell() {
    stays_above_a_shell(
        "on_niri_the_wallpaper_stays_above_a_restarted_shell",
        Kind::Niri,
    );
}

/// A widget that takes a part of the screen may stay above the wallpaper.
#[test]
fn a_small_surface_of_another_program_is_left_alone() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start(
        "a_small_surface_of_another_program_is_left_alone",
        Kind::Hyprland,
    );
    let clock = Entry::Other("clock", (100, 50));
    desk.open(clock.clone());
    desk.settle();
    assert_eq!((desk.top(), desk.raises), (Some(clock), 0));
    desk.end();
}

/// A successor's surface makes sway configure the wallpaper that is leaving.
#[test]
fn a_configure_that_crosses_the_withdrawal_is_not_acknowledged() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let desk = Desk::start_with(
        "a_configure_that_crosses_the_withdrawal_is_not_acknowledged",
        Kind::Sway,
        &[(LEAVES, "Shown")],
    );
    assert!(desk.own[0].withdrawn);
    assert_eq!(desk.void_acks, 0);
    assert_eq!(desk.end(), ["attached", "visual", "withdrawn"]);
}

/// A wallpaper that gave way has nothing to raise, and does nothing.
#[test]
fn a_withdrawn_wallpaper_forgets_the_raise_it_was_waiting_for() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start_until(
        "a_withdrawn_wallpaper_forgets_the_raise_it_was_waiting_for",
        Kind::Sway,
        &[(LEAVES, "Later"), (STILL, "true")],
        |desk| desk.raises > 0,
    );
    // The answer to the raise of the first frame comes first.
    while desk.speaks(Duration::from_millis(50)) {
        desk.serve();
    }
    desk.open(SHELL);
    desk.serve_until("the withdrawal", |desk| desk.own[0].withdrawn);
    let before = desk.cpu();
    desk.settle();
    let used = desk.cpu() - before;
    assert!(
        used <= 5,
        "{used} ticks of CPU in {QUIET:?} without a picture"
    );
    assert_eq!(desk.end(), ["attached", "visual", "withdrawn"]);
}

/// The wallpaper gives way while the compositor still has both its surfaces.
#[test]
fn a_wallpaper_on_a_new_surface_gives_way_as_any_other() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start_with(
        "a_wallpaper_on_a_new_surface_gives_way_as_any_other",
        Kind::Niri,
        &[(LEAVES, "Replaced")],
    );
    desk.open(SHELL);
    desk.serve_until("the withdrawal", |desk| {
        desk.own.last().is_some_and(|own| own.withdrawn)
    });
    desk.settle();
    assert_eq!(desk.own.len(), 1, "the old surface is gone");
    assert_eq!(desk.end(), ["attached", "visual", "replaced", "withdrawn"]);
}

/// niri announces no layers, but a shell's panel moves the windows.
#[test]
fn on_niri_a_still_wallpaper_rises_after_an_event_about_windows() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start_with(
        "on_niri_a_still_wallpaper_rises_after_an_event_about_windows",
        Kind::Niri,
        &[(STILL, "true")],
    );
    desk.open(SHELL);
    desk.settle();
    desk.settle();
    assert_eq!(desk.top(), Some(SHELL), "nothing told the wallpaper");
    desk.announce("{\"WindowLayoutsChanged\":{\"changes\":[]}}\n");
    desk.serve_until("the wallpaper on top again", Desk::own_on_top);
    desk.settle();
    assert_eq!(desk.end(), ["attached", "visual", "replaced"]);
}

/// Two programs that both insist on being on top: the quarrel dies down and is
/// reported, and the wallpaper gets its place once the other gives in.
#[test]
fn a_rival_that_always_comes_back_is_answered_ever_later() {
    if let Ok(kind) = std::env::var(CLIENT) {
        return client(&kind);
    }
    let mut desk = Desk::start(
        "a_rival_that_always_comes_back_is_answered_ever_later",
        Kind::Hyprland,
    );
    desk.rival = Some(SHELL);
    desk.open(SHELL);
    // 0, 0.25, 0.75, 1.75, 3.75 and 7.75 s; the next is eight seconds later.
    for _ in 0..6 {
        desk.settle();
    }
    assert_eq!((desk.top(), desk.raises), (Some(SHELL), 6));
    // It leaves: the wallpaper is seen again and the warning ends.
    desk.rival = None;
    desk.layer.lock().unwrap().retain(|entry| *entry != SHELL);
    desk.layers_changed("closelayer>>omarchy-background\n");
    // Being on top counts once it has lasted three seconds.
    for _ in 0..3 {
        desk.settle();
    }
    assert_eq!(desk.raises, 6);
    assert_eq!(
        desk.end(),
        [
            "attached",
            "visual",
            "held=false [StackingNotHeld]",
            "held=true []"
        ]
    );
}
