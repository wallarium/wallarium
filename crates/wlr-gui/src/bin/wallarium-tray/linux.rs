//! StatusNotifierItem tray on Linux.

use std::{
    path::PathBuf,
    process::{Command, ExitCode},
    sync::mpsc::{self, Sender},
    time::{Duration, Instant},
};

use anyhow::Context;
use ksni::{Icon, MenuItem, Status, ToolTip, blocking::TrayMethods, menu::StandardItem};
use wlr_gui::{
    activation, instance,
    link::{LinkEvent, ManagerLink, Offline},
    service::{self, Action, Outcome, Service, ServiceCapability, ServiceError, ServiceView},
    tray::{
        Action as TrayAction, Mood, Summary, Text,
        leave::{self, Left, Way},
        menu::{self, Click, Effect, Line, Menu},
        repeat::Repeats,
    },
    tray_host::{self, MAX_WAIT, NO_HOST_EXIT, Registration},
};

/// How long the first answer of the manager may hold the icon back.
const FIRST_STATE_WAIT: Duration = Duration::from_secs(2);

/// How long a new tray waits for one that is just leaving.
const LEAVING: Duration = Duration::from_secs(5);

/// Menu openings closer than this reuse the last `is-active` answer.
const QUERY_INTERVAL: Duration = Duration::from_secs(2);

/// Icon sizes embedded in the binary (rendered from `data/wallarium.svg`).
const ICONS: [&[u8]; 4] = [
    include_bytes!("../../../data/icons/wallarium-22.png"),
    include_bytes!("../../../data/icons/wallarium-32.png"),
    include_bytes!("../../../data/icons/wallarium-48.png"),
    include_bytes!("../../../data/icons/wallarium-64.png"),
];

/// Icons of the menu, 64×64 (rendered from `data/menu/*.svg`). Sent as pictures: a
/// name would give the drawing of the user's icon theme, or none.
mod menu_icon {
    macro_rules! icons {
        ($($name:ident = $file:literal),+ $(,)?) => {
            $(pub const $name: &[u8] = include_bytes!(concat!("../../../data/menu/", $file, ".png"));)+
            #[cfg(test)]
            pub const ALL: &[(&str, &[u8])] = &[$(($file, $name)),+];
        };
    }
    icons! {
        CHOOSE = "choose",
        SETTINGS = "settings",
        PAUSE = "pause",
        RESUME = "resume",
        TURN_OFF = "off",
        TURN_ON = "on",
        SERVICE = "service",
        QUIT = "quit",
        NOTE = "note",
        TROUBLE = "alert",
    }
}

const USAGE: &str = "\
usage: wallarium-tray [--socket PATH] [--wait-for-host SECONDS]

Shows a tray icon for the live wallpapers. Needs a panel with a
StatusNotifierItem host (KDE, waybar, Dux Modular Shell, GNOME with the
\"AppIndicator and KStatusNotifierItem Support\" extension, …).

  --socket PATH            manager control socket (default: $WLR_CONTROL_SOCKET,
                           then $XDG_RUNTIME_DIR/wallarium/manager.sock)
  --wait-for-host SECONDS  wait up to SECONDS (1..=300) for the panel's
                           StatusNotifierWatcher instead of exiting at once;
                           for autostart, where the panel may start later
  WLR_GUI_BIN               path of wallarium-picker (default: next to this binary)

Exit codes: 0 “Quit” in the menu or the session ended, 3 no StatusNotifierWatcher in the session
(nowhere to show the icon; not a crash, do not restart), 1 any other error.
";

enum Message {
    Link(Box<LinkEvent>),
    Menu(TrayAction, Option<String>),
    /// The menu is about to show: refresh the service state (user action, no timer).
    MenuOpened,
    Service(Action),
    ServiceDone(Action, Result<Outcome, ServiceError>),
    /// The way out has ended: well, or with what is still running.
    Left(Result<Left, String>),
    /// A panel has just become able to show items.
    HostRegistered,
    /// The session's display closed: the user logged out.
    SessionEnded,
}

struct Tray {
    summary: Summary,
    /// Spinner frame of the "reconfiguring" badge.
    spin: u8,
    /// How often an unchanged state was announced again ([`Repeats`]).
    repeats: usize,
    /// Present only when the service capability is available.
    service: Option<ServiceView>,
    way: Way,
    icons: Icons,
    tx: Sender<Message>,
}

impl Tray {
    /// `icons` as the panel gets them. ksni signals a property only when its
    /// value changes, so a repeated announcement lists the same sizes from
    /// another one on: the order of an icon's sizes means nothing to a panel.
    fn announced(&self, icons: &[Icon]) -> Vec<Icon> {
        let mut icons = icons.to_vec();
        if !icons.is_empty() {
            let first = self.repeats % icons.len();
            icons.rotate_left(first);
        }
        icons
    }

    /// What the icon tells: a way out that failed is a failure too.
    fn mood(&self) -> Mood {
        if self.way == Way::Failed {
            Mood::Error
        } else {
            self.summary.mood
        }
    }

    fn icon(&self) -> &[Icon] {
        if self.mood() != Mood::Error && self.summary.is_restarting() {
            return &self.icons.busy[usize::from(self.spin % SPINNER_FRAMES)];
        }
        self.icons.for_mood(self.mood())
    }

    fn send(&self, message: Message) {
        let _ = self.tx.send(message);
    }

    fn click(&self, click: Click) {
        self.send(match click {
            Click::Tray(action) => Message::Menu(action, panel_activation_token()),
            Click::Service(action) => Message::Service(action),
        });
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "wallarium".into()
    }

    fn title(&self) -> String {
        Text::Title.get().into()
    }

    fn status(&self) -> Status {
        match self.mood() {
            Mood::Error => Status::NeedsAttention,
            _ => Status::Active,
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.announced(self.icon())
    }

    fn attention_icon_pixmap(&self) -> Vec<Icon> {
        self.announced(self.icons.for_mood(Mood::Error))
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: Text::Title.get().into(),
            description: menu::description(&self.summary, self.way),
            icon_name: String::new(),
            // Without the spinner: every frame of it would be a new tooltip.
            icon_pixmap: self.announced(self.icons.for_mood(self.mood())),
        }
    }

    // Left click opens the picker.
    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Message::Menu(TrayAction::Choose, panel_activation_token()));
    }

    fn menu_about_to_show(&mut self) {
        if self.service.is_some() {
            self.send(Message::MenuOpened);
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        Menu::of(&self.summary, self.service.as_ref(), self.way)
            .lines
            .into_iter()
            .map(|line| match line {
                Line::Separator => MenuItem::Separator,
                Line::Note(text) => StandardItem {
                    label: text.get().into(),
                    icon_data: note_icon(text).to_vec(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                Line::Item {
                    label,
                    enabled,
                    click,
                } => StandardItem {
                    label: label.into(),
                    icon_data: click_icon(click).to_vec(),
                    enabled,
                    activate: Box::new(move |tray: &mut Self| tray.click(click)),
                    ..Default::default()
                }
                .into(),
            })
            .collect()
    }
}

fn panel_activation_token() -> Option<String> {
    let token = ksni::current_xdg_activation_token();
    let status = if token.is_some() { "present" } else { "absent" };
    eprintln!("wallarium-tray: activation token from panel: {status}");
    token
}

fn click_icon(click: Click) -> &'static [u8] {
    match click {
        Click::Tray(TrayAction::Choose) => menu_icon::CHOOSE,
        Click::Tray(TrayAction::OpenSettings) => menu_icon::SETTINGS,
        Click::Tray(TrayAction::Pause) => menu_icon::PAUSE,
        Click::Tray(TrayAction::Resume) => menu_icon::RESUME,
        Click::Tray(TrayAction::Start | TrayAction::StartStopped) => menu_icon::TURN_ON,
        Click::Tray(TrayAction::Stop) => menu_icon::TURN_OFF,
        Click::Tray(TrayAction::Quit) => menu_icon::QUIT,
        Click::Service(_) => menu_icon::SERVICE,
    }
}

fn note_icon(text: Text) -> &'static [u8] {
    if text.is_trouble() {
        menu_icon::TROUBLE
    } else {
        menu_icon::NOTE
    }
}

/// Says on the desktop that Wallarium is still running: the menu is closed by now.
fn notify_not_left(detail: String) {
    let spawned = std::thread::Builder::new()
        .name("notification".into())
        .spawn(move || {
            let shown = zbus::blocking::Connection::session().and_then(|bus| {
                let hints = std::collections::HashMap::<&str, zbus::zvariant::Value<'_>>::new();
                bus.call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "Notify",
                    &(
                        Text::Title.get(),
                        0_u32,
                        wlr_gui::APP_ID,
                        Text::NotLeft.get(),
                        detail.as_str(),
                        [""; 0].as_slice(),
                        hints,
                        -1_i32,
                    ),
                )
            });
            if let Err(error) = shown {
                eprintln!("wallarium-tray: no notification: {error}");
            }
        });
    if let Err(error) = spawned {
        eprintln!("wallarium-tray: no notification: {error}");
    }
}

/// Runs `action` off the main loop; the result comes back as a message.
fn run_service(service: &Service, action: Action, tx: &Sender<Message>) -> bool {
    let tx = tx.clone();
    match service.spawn(action, move |result| {
        let _ = tx.send(Message::ServiceDone(action, result));
    }) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("wallarium-tray: {error}");
            false
        }
    }
}

/// Why `ksni` could not put the icon up.
#[derive(Debug, PartialEq, Eq)]
enum SpawnFailure {
    /// No StatusNotifierWatcher (or no host behind it): exit with [`NO_HOST_EXIT`].
    NoHost,
    /// Anything else (D-Bus itself, a watcher refusing): exit 1 with the error.
    Other,
}

/// Sorts a `spawn` error: only "nobody owns the watcher name" and "no host"
/// mean the session has no tray; other D-Bus errors stay failures.
fn classify(error: &ksni::Error) -> SpawnFailure {
    use zbus::fdo::Error as Fdo;
    match error {
        // dbus-daemon answers ServiceUnknown for a name with no owner and no
        // activatable service; dbus-broker may answer NameHasNoOwner.
        ksni::Error::Watcher(Fdo::ServiceUnknown(_) | Fdo::NameHasNoOwner(_))
        | ksni::Error::WontShow => SpawnFailure::NoHost,
        _ => SpawnFailure::Other,
    }
}

/// `--wait-for-host SECONDS`: a whole number of seconds in `1..=MAX_WAIT`.
fn wait_limit(value: &str) -> anyhow::Result<Duration> {
    let seconds: u64 = value
        .parse()
        .ok()
        .filter(|seconds| (1..=MAX_WAIT.as_secs()).contains(seconds))
        .with_context(|| {
            format!(
                "--wait-for-host needs whole seconds 1..={}, got {value:?}",
                MAX_WAIT.as_secs()
            )
        })?;
    Ok(Duration::from_secs(seconds))
}

pub fn run() -> anyhow::Result<ExitCode> {
    let mut socket: Option<PathBuf> = None;
    let mut wait: Option<Duration> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = Some(args.next().context("--socket needs a path")?.into()),
            "--wait-for-host" => {
                wait = Some(wait_limit(
                    &args.next().context("--wait-for-host needs seconds")?,
                )?);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(ExitCode::SUCCESS);
            }
            "--version" => {
                println!("wallarium-tray {}", env!("CARGO_PKG_VERSION"));
                return Ok(ExitCode::SUCCESS);
            }
            other => anyhow::bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }

    // The language the picker saved; the tray reads it once, at start.
    let prefs = wlr_gui::settings_keeper::read_prefs();
    wlr_gui::i18n::set_language(prefs.language.resolve());

    let runtime_dir = instance::dir();
    let named = service::manager_is_named(socket.as_deref());
    // Before the wait for the panel: a window that opens now finds a tray.
    let _only = match runtime_dir.as_deref() {
        // A tray for a manager of its own stands beside the user's.
        Some(dir) if !named => match leave::only(dir, LEAVING) {
            Ok(Some(only)) => Some(only),
            Ok(None) => {
                eprintln!("wallarium-tray: the icon is there already");
                return Ok(ExitCode::SUCCESS);
            }
            Err(error) => {
                eprintln!("wallarium-tray: another icon would go unnoticed: {error}");
                None
            }
        },
        _ => None,
    };

    if let Some(limit) = wait {
        match tray_host::wait_for_watcher(limit) {
            Ok(true) => {}
            Ok(false) => {
                eprintln!("{}", tray_host::no_host_message());
                eprintln!(
                    "wallarium-tray: waited {} s for the StatusNotifierWatcher",
                    limit.as_secs()
                );
                return Ok(ExitCode::from(NO_HOST_EXIT));
            }
            Err(error) => {
                return Err(anyhow::Error::new(error).context("connecting to the session bus"));
            }
        }
    }

    let service = match service::capability() {
        ServiceCapability::Available(_) if named => {
            eprintln!("wallarium-tray: the manager was named: its service is not touched");
            None
        }
        ServiceCapability::Available(service) => Some(service),
        ServiceCapability::Unavailable { reason, .. } => {
            eprintln!("wallarium-tray: service control unavailable: {reason}");
            None
        }
    };
    let mut view = service.as_ref().map(|_| ServiceView::default());
    let mut way = Way::default();
    let mut last_query: Option<Instant> = None;

    let (tx, rx) = mpsc::channel::<Message>();
    let link_tx = tx.clone();
    let link = ManagerLink::start(
        socket,
        concat!("wallarium-tray/", env!("CARGO_PKG_VERSION")),
        move |event| {
            let _ = link_tx.send(Message::Link(Box::new(event)));
        },
    )?;
    // The panel reads a new item once and can miss a change right after that.
    let mut summary = first_summary(&rx, FIRST_STATE_WAIT);
    if let Some(view) = &mut view {
        view.connection(!summary.mood.is_offline());
    }
    let tray = Tray {
        summary: summary.clone(),
        spin: 0,
        repeats: 0,
        service: view.clone(),
        way,
        icons: Icons::load(),
        tx: tx.clone(),
    };
    // The name ksni gives the only item of this process.
    let item = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let host_tx = tx.clone();
    let registration = Registration::watch(item, move || {
        let _ = host_tx.send(Message::HostRegistered);
    })
    .inspect_err(|error| eprintln!("wallarium-tray: watching for panels: {error}"))
    .ok();
    let register_again = || {
        if let Some(Err(error)) = registration.as_ref().map(Registration::again) {
            eprintln!("wallarium-tray: registering the icon again: {error}");
        }
    };
    // A tray told to wait has just seen the watcher's name appear: the panel's host may
    // register a moment later and is not "no host". The panel may also restart right now.
    let handle = match tray.assume_sni_available(wait.is_some()).spawn() {
        Ok(handle) => handle,
        Err(error) if classify(&error) == SpawnFailure::NoHost => {
            eprintln!("{}", tray_host::no_host_message());
            eprintln!("wallarium-tray: {error}");
            return Ok(ExitCode::from(NO_HOST_EXIT));
        }
        Err(error) => {
            return Err(anyhow::Error::new(error).context("registering the tray icon"));
        }
    };

    // The session bus and a tray on it outlive a logout from compositors without
    // graphical-session.target; the next login starts a tray of its own.
    let session_tx = tx.clone();
    std::thread::Builder::new()
        .name("session-display".into())
        .spawn(move || match wlr_platform::hold_display() {
            Ok(()) => {
                let _ = session_tx.send(Message::SessionEnded);
            }
            Err(error) => eprintln!(
                "wallarium-tray: the end of the session will go unnoticed: {:#}",
                anyhow::Error::new(error)
            ),
        })
        .context("starting the session watcher")?;

    let mut repeats = Repeats::default();
    loop {
        // While the manager restarts a wallpaper, the badge spins; a change the panel may
        // have missed is repeated; otherwise wait for news.
        let spins = summary.is_restarting();
        let now = Instant::now();
        let wake = spins
            .then(|| now + SPINNER_STEP)
            .into_iter()
            .chain(repeats.due())
            .min();
        let message = match wake {
            Some(wake) => match rx.recv_timeout(wake.saturating_duration_since(now)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let again = repeats.take(Instant::now());
                    handle.update(|tray| {
                        tray.spin = tray.spin.wrapping_add(u8::from(spins));
                        tray.repeats = tray.repeats.wrapping_add(usize::from(again));
                    });
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(message) => message,
                Err(_) => break,
            },
        };
        match message {
            Message::Link(event) => {
                let Some(current) = summary_of(&event) else {
                    if let LinkEvent::Done {
                        result: Err(failure),
                        ..
                    } = *event
                    {
                        eprintln!("wallarium-tray: {}", failure.message);
                    }
                    continue;
                };
                if let Some(view) = &mut view {
                    view.connection(!current.mood.is_offline());
                }
                if summary.mood.is_offline() && !current.mood.is_offline() {
                    way.goes_on();
                }
                if current != summary {
                    summary = current;
                    repeats.changed(Instant::now());
                }
            }
            Message::Menu(action, token) => match menu::effect(action) {
                Effect::OpenPicker(page) => {
                    open_gui(page, token.as_deref());
                    way.goes_on();
                }
                Effect::Manager(request) => {
                    link.send(request);
                    way.goes_on();
                }
                Effect::Quit => {
                    if way == Way::Leaving {
                        continue;
                    }
                    let left_tx = tx.clone();
                    match leave::leave(service.clone(), runtime_dir.clone(), move |left| {
                        let _ = left_tx.send(Message::Left(left));
                    }) {
                        Ok(()) => way = Way::Leaving,
                        Err(error) => eprintln!("wallarium-tray: {error}"),
                    }
                }
            },
            Message::Left(left) => match left {
                Ok(Left::Gone) => break,
                Ok(Left::Back) => way = Way::Stays,
                Err(why) => {
                    eprintln!("wallarium-tray: {why}");
                    way = Way::Failed;
                    repeats.changed(Instant::now());
                    notify_not_left(why);
                }
            },
            Message::HostRegistered => {
                register_again();
                continue;
            }
            Message::SessionEnded => break,
            Message::MenuOpened => {
                let (Some(service), Some(state)) = (&service, &mut view) else {
                    continue;
                };
                let fresh = last_query.is_some_and(|at| at.elapsed() < QUERY_INTERVAL);
                if fresh || !state.may_query() {
                    continue;
                }
                last_query = Some(Instant::now());
                // Not marked busy: a click on start/stop right after opening the menu must work.
                run_service(service, Action::Query, &tx);
            }
            Message::Service(action) => {
                let (Some(service), Some(state)) = (&service, &mut view) else {
                    continue;
                };
                if state.busy.is_some() || !run_service(service, action, &tx) {
                    continue;
                }
                state.begin(action);
                way.goes_on();
            }
            Message::ServiceDone(action, result) => {
                let Some(state) = &mut view else { continue };
                if let Some(error) = state.finish(action, result) {
                    eprintln!("wallarium-tray: {error}");
                }
            }
        }
        let current = summary.clone();
        let current_view = view.clone();
        handle.update(move |tray| {
            tray.summary = current;
            tray.service = current_view;
            tray.way = way;
        });
    }
    drop(link);
    handle.shutdown().wait();
    Ok(ExitCode::SUCCESS)
}

/// What a link event says about the wallpapers, if anything.
fn summary_of(event: &LinkEvent) -> Option<Summary> {
    match event {
        LinkEvent::Status(status) => Some(Summary::of(status)),
        LinkEvent::Offline(failure) => Some(Summary::offline_of(Offline::of(failure))),
        _ => None,
    }
}

/// The state the icon appears with: the link's first answer, or «not running»
/// when there is none within `limit`. That nobody runs yet is no answer: at
/// login the service may start after the tray. Only the link sends messages
/// this early.
fn first_summary(rx: &mpsc::Receiver<Message>, limit: Duration) -> Summary {
    let deadline = Instant::now() + limit;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Message::Link(event)) => {
                if let Some(summary) = summary_of(&event)
                    && summary.mood != Mood::Offline(Offline::NotRunning)
                {
                    return summary;
                }
            }
            Ok(_) => {}
            Err(_) => return Summary::offline(),
        }
    }
}

/// Opens the picker on `page` and passes the panel's activation token to it.
fn open_gui(page: &str, token: Option<&str>) {
    let program = std::env::var_os("WLR_GUI_BIN")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|exe| exe.with_file_name("wallarium-picker"))
        });
    let Some(program) = program else {
        eprintln!("wallarium-tray: cannot locate wallarium-picker");
        return;
    };
    let mut command = Command::new(&program);
    command.arg("--page").arg(page);
    activation::pass_token(&mut command, token);
    match command.spawn() {
        // Reap the picker when it exits so it does not stay a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(error) => eprintln!("wallarium-tray: starting {}: {error}", program.display()),
    }
}

/// Tray pixmaps for each mood: the app icon with a small status badge.
struct Icons {
    base: Vec<Icon>,
    paused: Vec<Icon>,
    error: Vec<Icon>,
    offline: Vec<Icon>,
    /// Spinner frames while the manager restarts a wallpaper.
    busy: Vec<Vec<Icon>>,
}

impl Icons {
    fn load() -> Self {
        let base: Vec<Icon> = ICONS.iter().filter_map(|png| decode(png)).collect();
        let with = |badge: Badge| base.iter().map(|icon| badged(icon, badge)).collect();
        Self {
            paused: with(Badge::Paused),
            error: with(Badge::Error),
            offline: with(Badge::Offline),
            busy: (0..SPINNER_FRAMES).map(|n| with(Badge::Busy(n))).collect(),
            base,
        }
    }

    fn for_mood(&self, mood: Mood) -> &[Icon] {
        match mood {
            Mood::Running | Mood::Idle => &self.base,
            Mood::Paused => &self.paused,
            Mood::Error => &self.error,
            Mood::Offline(_) => &self.offline,
        }
    }
}

/// PNG → ARGB32 in network byte order, as StatusNotifierItem wants it.
fn decode(png: &[u8]) -> Option<Icon> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (width, height) = image.dimensions();
    let data = image
        .pixels()
        .flat_map(|p| [p[3], p[0], p[1], p[2]])
        .collect();
    Some(Icon {
        width: i32::try_from(width).ok()?,
        height: i32::try_from(height).ok()?,
        data,
    })
}

#[derive(Clone, Copy)]
enum Badge {
    Paused,
    Error,
    Offline,
    /// A spinner frame (0..SPINNER_FRAMES): a ring with a gap in quarter `n`.
    Busy(u8),
}

/// Frames of the "reconfiguring" spinner badge and their period.
const SPINNER_FRAMES: u8 = 4;
const SPINNER_STEP: Duration = Duration::from_millis(250);

/// Draws a round badge in the bottom-right corner (or greys the icon when offline).
fn badged(icon: &Icon, badge: Badge) -> Icon {
    let mut data = icon.data.clone();
    let (w, h) = (icon.width.max(1) as usize, icon.height.max(1) as usize);
    if let Badge::Offline = badge {
        for px in data.as_chunks_mut::<4>().0 {
            let grey = ((u16::from(px[1]) + u16::from(px[2]) + u16::from(px[3])) / 3) as u8;
            px[0] = (u16::from(px[0]) * 3 / 5) as u8;
            px[1] = grey;
            px[2] = grey;
            px[3] = grey;
        }
        return Icon {
            width: icon.width,
            height: icon.height,
            data,
        };
    }
    let radius = (w as f32 * 0.24).max(4.0);
    let cx = w as f32 - radius - 0.5;
    let cy = h as f32 - radius - 0.5;
    let (r, g, b) = match badge {
        Badge::Paused => (0xfb, 0xbf, 0x24),
        Badge::Busy(_) => (0x3b, 0x82, 0xf6),
        _ => (0xef, 0x44, 0x44),
    };
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let distance = (dx * dx + dy * dy).sqrt();
            let index = (y * w + x) * 4;
            if distance <= radius + 1.0 {
                // Dark ring separates the badge from the icon.
                let (pr, pg, pb) = if distance > radius {
                    (0x10, 0x12, 0x1a)
                } else {
                    (r, g, b)
                };
                let mark = match badge {
                    // Two vertical pause bars.
                    Badge::Paused => {
                        dy.abs() < radius * 0.5 && (dx.abs() - radius * 0.28).abs() < radius * 0.14
                    }
                    // A ring with a gap that moves frame by frame.
                    Badge::Busy(frame) => {
                        let turn = (dy.atan2(dx) + std::f32::consts::PI) / std::f32::consts::TAU;
                        let quarter = (turn * f32::from(SPINNER_FRAMES)) as u8 % SPINNER_FRAMES;
                        (distance - radius * 0.5).abs() < radius * 0.18 && quarter != frame
                    }
                    // Exclamation mark.
                    _ => {
                        dx.abs() < radius * 0.14
                            && (dy < radius * 0.2 && dy > -radius * 0.55
                                || (dy - radius * 0.45).abs() < radius * 0.13)
                    }
                };
                let (pr, pg, pb) = if mark && distance <= radius {
                    (0xff, 0xff, 0xff)
                } else {
                    (pr, pg, pb)
                };
                data[index] = 0xff;
                data[index + 1] = pr;
                data[index + 2] = pg;
                data[index + 3] = pb;
            }
        }
    }
    Icon {
        width: icon.width,
        height: icon.height,
        data,
    }
}

#[cfg(test)]
mod tests {
    use zbus::fdo::Error as Fdo;

    use super::*;

    #[test]
    fn missing_watcher_or_host_is_the_no_host_exit() {
        let unknown = ksni::Error::Watcher(Fdo::ServiceUnknown(
            "The name org.kde.StatusNotifierWatcher was not provided by any .service files".into(),
        ));
        assert_eq!(classify(&unknown), SpawnFailure::NoHost);
        let no_owner = ksni::Error::Watcher(Fdo::NameHasNoOwner("no owner".into()));
        assert_eq!(classify(&no_owner), SpawnFailure::NoHost);
        assert_eq!(classify(&ksni::Error::WontShow), SpawnFailure::NoHost);
        assert_eq!(NO_HOST_EXIT, 3);
    }

    #[test]
    fn other_dbus_errors_stay_failures() {
        let denied = ksni::Error::Watcher(Fdo::AccessDenied("policy".into()));
        assert_eq!(classify(&denied), SpawnFailure::Other);
        let failed = ksni::Error::Watcher(Fdo::Failed("watcher refused".into()));
        assert_eq!(classify(&failed), SpawnFailure::Other);
        let bus = ksni::Error::Dbus(zbus::Error::Failure("no session bus".into()));
        assert_eq!(classify(&bus), SpawnFailure::Other);
    }

    #[test]
    fn a_repeated_announcement_changes_the_order_of_the_sizes_only() {
        use ksni::Tray as _;

        let (tx, _rx) = mpsc::channel();
        let mut tray = Tray {
            summary: Summary::offline(),
            spin: 0,
            repeats: 0,
            service: None,
            way: Way::Stays,
            icons: Icons::load(),
            tx,
        };
        let shown = |tray: &Tray| {
            [
                tray.icon_pixmap(),
                tray.attention_icon_pixmap(),
                tray.tool_tip().icon_pixmap,
            ]
            .map(|icons| {
                let sizes = icons.into_iter().map(|icon| (icon.width, icon.data));
                sizes.collect::<Vec<_>>()
            })
        };
        let mut before = shown(&tray);
        for _ in 0..2 * ICONS.len() {
            tray.repeats += 1;
            let after = shown(&tray);
            for (before, after) in before.iter().zip(&after) {
                assert_eq!(after.len(), ICONS.len());
                assert_ne!(before, after, "ksni would not signal it");
                assert!(before.iter().all(|size| after.contains(size)));
            }
            before = after;
        }
    }

    #[test]
    fn the_spinner_turns_in_the_icon_but_not_in_the_tooltip() {
        use ksni::Tray as _;

        let (tx, _rx) = mpsc::channel();
        let mut tray = Tray {
            summary: Summary {
                mood: Mood::Running,
                reconfiguring: vec!["DP-1".into()],
                restarts_itself: Vec::new(),
                ..Summary::offline()
            },
            spin: 0,
            repeats: 0,
            service: None,
            way: Way::Stays,
            icons: Icons::load(),
            tx,
        };
        let data = |icons: Vec<Icon>| icons.into_iter().map(|icon| icon.data).collect::<Vec<_>>();
        let (icon, tooltip) = (data(tray.icon_pixmap()), data(tray.tool_tip().icon_pixmap));
        assert_ne!(icon, tooltip);
        tray.spin += 1;
        assert_ne!(data(tray.icon_pixmap()), icon);
        assert_eq!(data(tray.tool_tip().icon_pixmap), tooltip);
    }

    #[test]
    fn the_icon_waits_for_the_first_answer_of_the_link() {
        let (tx, rx) = mpsc::channel();
        let link = |event| Message::Link(Box::new(event));
        tx.send(link(LinkEvent::Connecting)).unwrap();
        let status = wlr_control::protocol::Status {
            revision: 1,
            durability_unknown: false,
            previous_owner_unconfirmed: false,
            last_error: None,
            desktop_policy: wlr_control::protocol::DesktopPolicyStatus {
                mode: wlr_control::protocol::DesktopMode::Off,
            },
            outputs: Vec::new(),
            wallpapers: Vec::new(),
            settings: Default::default(),
            config: None,
            installation: Default::default(),
            diagnostics: None,
        };
        tx.send(link(LinkEvent::Status(status))).unwrap();
        let first = first_summary(&rx, Duration::from_secs(10));
        assert_eq!(first.mood, Mood::Idle);
        tx.send(link(LinkEvent::Connecting)).unwrap();
        let silent = first_summary(&rx, Duration::from_millis(20));
        assert!(silent.mood.is_offline());
    }

    /// At login the service may start after the tray: until the wait is over
    /// the icon does not say that it is not running. What waiting cannot
    /// change is shown at once.
    #[test]
    fn the_icon_gives_a_starting_service_time_before_calling_it_absent() {
        use wlr_control::{client::ClientError, discovery::DiscoveryError};

        let offline =
            |error: ClientError| Message::Link(Box::new(LinkEvent::Offline(error.into())));
        let absent = || {
            offline(ClientError::NotRunning {
                path: PathBuf::from("manager.sock"),
                source: std::io::ErrorKind::NotFound.into(),
            })
        };
        let (tx, rx) = mpsc::channel();
        tx.send(absent()).unwrap();
        tx.send(offline(ClientError::UnsupportedProtocol {
            supported: None,
        }))
        .unwrap();
        let first = first_summary(&rx, Duration::from_secs(10));
        assert_eq!(first.mood, Mood::Offline(Offline::OtherVersion));

        tx.send(offline(DiscoveryError::NotConfigured.into()))
            .unwrap();
        let first = first_summary(&rx, Duration::from_secs(10));
        assert_eq!(first.mood, Mood::Offline(Offline::NoAddress));

        tx.send(absent()).unwrap();
        let first = first_summary(&rx, Duration::from_millis(20));
        assert_eq!(first.mood, Mood::Offline(Offline::NotRunning));
    }

    #[test]
    fn wait_limit_is_bounded_whole_seconds() {
        assert_eq!(wait_limit("1").unwrap(), Duration::from_secs(1));
        assert_eq!(wait_limit("300").unwrap(), MAX_WAIT);
        for bad in ["0", "301", "-1", "1.5", "", "ten"] {
            assert!(wait_limit(bad).is_err(), "{bad:?} accepted");
        }
    }

    /// A panel draws them at 16–24 points, twice as many pixels on a dense screen.
    #[test]
    fn every_menu_icon_is_a_picture_of_its_own() {
        let mut seen = std::collections::BTreeSet::new();
        for (name, png) in menu_icon::ALL {
            let icon = decode(png).unwrap_or_else(|| panic!("{name}"));
            assert_eq!((icon.width, icon.height), (64, 64), "{name}");
            assert!(seen.insert(png), "{name} is drawn twice");
        }
    }

    #[test]
    fn a_failed_way_out_marks_the_icon() {
        let (tx, _rx) = mpsc::channel();
        let mut tray = Tray {
            summary: Summary::offline(),
            spin: 0,
            repeats: 0,
            service: Some(ServiceView::default()),
            way: Way::Stays,
            icons: Icons::load(),
            tx,
        };
        assert_eq!(tray.mood(), Mood::Offline(Offline::NotRunning));
        tray.way = Way::Failed;
        assert_eq!(tray.mood(), Mood::Error);
        let said = ksni::Tray::tool_tip(&tray).description;
        assert!(said.contains(Text::NotLeft.get()), "{said}");
    }
}
