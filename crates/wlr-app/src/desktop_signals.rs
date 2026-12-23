//! Independent sources for desktop policy: layout (visibility and fullscreen
//! per output), idle, session lock, battery and playback by other applications.
//!
//! Each source runs only while the configuration can act on its value
//! ([`Wants`]) and only where something provides it ([`Environment`]):
//! layout from a compositor adapter (`LayoutEndpoint`: niri, sway or
//! Hyprland IPC, a KWin script, the GNOME Shell extension, EWMH, whichever the environment names, or
//! wlr-foreign-toplevel on another wlroots compositor),
//! idle from `ext-idle-notify` through `wlr_platform` on a Wayland display,
//! from Mutter's idle monitor in GNOME or from the XSync `IDLETIME` counter in
//! an X11 session, the lock from logind over the system bus and, where the
//! desktop announces it itself, also from the X11 screensaver or the
//! compositor's lock protocol, the battery from sysfs and kernel uevents.
//! None depends on another: idle, lock and battery
//! work under any compositor. A source that is not running reports
//! `Unavailable`, one that runs without an answer `Unknown`; neither sets a
//! reason (open, full rate).
//!
//! Every source thread blocks on its own fd and wakes the manager through
//! the loop's shared waker only after its published value changed. The
//! manager reads all of them in [`Signals::poll`], which forwards a
//! [`SignalUpdate`] only for a source whose revision moved.
//!
//! The seam (decision `platform/desktop-signals-seam`): this module is the
//! OS-free consumer — what is wanted, what to forward. The factory
//! (`desktop/environment.rs`) chooses the adapter. A running layout source
//! is a [`LayoutSource`] (niri, snapshot adapters; `TestSource` in tests).
//! The manager runtime sees a set of sources and the policy sees updates.
use wlr_platform::desktop::{IdleWatch, LayoutEndpoint, LayoutSource, PlasmaDesktop, Size};
#[cfg(test)]
use wlr_platform::desktop::{Layout, Visibility};

use super::desktop_policy::{Global, Mode, Signal, SignalUpdate};
use super::*;
use crate::config::power::{Action, ManagerPower, OutputPower};
use wlr_audio::other_audio::{OtherAudioMonitor, Snapshot as OtherAudioSnapshot};

#[path = "desktop/screensaver.rs"]
pub(crate) mod screensaver;

/// Which adapter provides each source on this desktop: the factory side of
/// the seam (decision `platform/desktop-signals-seam`).
#[path = "desktop/environment.rs"]
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        dead_code,
        reason = "only Linux detects adapters; other OSes are `unsupported`"
    )
)]
mod environment;
pub(crate) use environment::{Compositor, Environment, IdleEndpoint, LockEndpoint};

/// Which sources the configuration can act on. Automatic reasons off
/// (`desktop-policy off`) want none; otherwise a source is wanted while its
/// policy is not `off` — for layout, while some assignment's `occluded` or
/// `fullscreen` policy is not `off`. Playback observation needs automute and
/// a generation with audible playback settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Wants {
    pub(crate) layout: bool,
    /// The idle timeout when idle is wanted.
    pub(crate) idle: Option<Duration>,
    pub(crate) locked: bool,
    pub(crate) battery: bool,
    pub(crate) other_audio: bool,
    /// Some output has a wallpaper, whose place next to the desktop's own
    /// window has to be held. No policy: independent of the mode.
    pub(crate) stacking: bool,
}

impl Wants {
    pub(crate) fn of<'a>(
        mode: Mode,
        manager: ManagerPower,
        assignments: impl IntoIterator<Item = &'a OutputPower>,
        audible_playback: bool,
    ) -> Self {
        let mut assignments = assignments.into_iter().peekable();
        let stacking = assignments.peek().is_some();
        if mode != Mode::Auto {
            return Self {
                stacking,
                ..Self::default()
            };
        }
        Self {
            stacking,
            layout: assignments
                .any(|power| power.occluded != Action::Off || power.fullscreen != Action::Off),
            idle: (manager.idle != Action::Off)
                .then(|| Duration::from_secs(u64::from(manager.idle_after_s))),
            locked: manager.locked != Action::Off,
            battery: manager.battery != Action::Off,
            other_audio: manager.automute && audible_playback,
        }
    }
}

/// A running machine-wide source, the revision last forwarded from it and
/// whether its end still has to be forwarded.
struct Tracked<M> {
    monitor: Option<M>,
    seen: Option<u64>,
    ended: bool,
}

impl<M> Default for Tracked<M> {
    fn default() -> Self {
        Self {
            monitor: None,
            seen: None,
            ended: false,
        }
    }
}

impl<M> Tracked<M> {
    fn stop(&mut self) {
        if self.monitor.take().is_some() {
            self.ended = true;
        }
        self.seen = None;
    }
    fn run(&mut self, monitor: M) {
        self.monitor = Some(monitor);
        self.seen = None;
        self.ended = false;
    }
    /// Forwards the end of a stopped source once, then the latest value of a
    /// running one if its revision moved.
    fn forward(
        &mut self,
        reason: Global,
        read: impl Fn(&M) -> (u64, Signal<bool>),
        apply: &mut impl FnMut(SignalUpdate) -> Result<()>,
    ) -> Result<()> {
        if std::mem::take(&mut self.ended) {
            apply(SignalUpdate::Global {
                reason,
                value: Signal::Unavailable,
            })?;
        }
        if let Some(monitor) = &self.monitor {
            let (revision, value) = read(monitor);
            if self.seen != Some(revision) {
                self.seen = Some(revision);
                apply(SignalUpdate::Global { reason, value })?;
            }
        }
        Ok(())
    }
}

/// A running idle source.
enum Idle {
    Wayland(wlr_platform::IdleMonitor),
    Desktop(IdleWatch),
}

impl Idle {
    fn start(
        endpoint: IdleEndpoint,
        timeout: Duration,
        waker: &crate::wake::Waker,
    ) -> Result<Self> {
        Ok(match endpoint {
            IdleEndpoint::Wayland => Self::Wayland(
                wlr_platform::IdleMonitor::start(timeout, Some(waker.task()))
                    .context("starting idle watcher")?,
            ),
            IdleEndpoint::Desktop(source) => Self::Desktop(
                IdleWatch::start(source, timeout, Some(waker.task()))
                    .context("starting desktop idle watcher")?,
            ),
        })
    }

    fn snapshot(&self) -> wlr_platform::IdleSnapshot {
        match self {
            Self::Wayland(monitor) => monitor.snapshot(),
            Self::Desktop(monitor) => monitor.snapshot(),
        }
    }
}

impl Tracked<Idle> {
    /// Stops the source and, where idle is wanted and provided, starts
    /// another one.
    fn restart(
        &mut self,
        endpoint: Option<&IdleEndpoint>,
        timeout: Option<Duration>,
        waker: &crate::wake::Waker,
    ) -> Result<()> {
        self.stop();
        if let (Some(endpoint), Some(timeout)) = (endpoint, timeout) {
            self.run(Idle::start(endpoint.clone(), timeout, waker)?);
        }
        Ok(())
    }
}

impl LockEndpoint {
    /// Status name of the source.
    fn name(&self) -> &'static str {
        match self {
            Self::Screensaver(_) => "screensaver",
            Self::Compositor => "compositor",
        }
    }

    fn start(self, waker: std::task::Waker) -> Result<session_lock::Monitor> {
        let name = self.name();
        session_lock::Monitor::watch(
            name,
            session_lock::RETRY,
            Some(waker),
            move |stop, publish| match &self {
                Self::Screensaver(bus) => screensaver::connect_and_watch(bus, stop, publish),
                Self::Compositor => watch_compositor_lock(stop, publish),
            },
        )
    }
}

/// One connection to the compositor's lock protocol.
fn watch_compositor_lock(
    stop: &UnixStream,
    publish: session_lock::Publish<'_>,
) -> session_lock::End {
    use wlr_platform::SessionLockError::{Io, NoDisplay, Unavailable, Unsupported};
    match wlr_platform::watch_session_lock(stop, |locked| publish(Some(locked), "connected")) {
        Ok(()) => session_lock::End::Stop,
        Err(NoDisplay | Io(_)) => session_lock::End::Retry("disconnected"),
        Err(Unavailable | Unsupported) => session_lock::End::Retry("unavailable"),
    }
}

/// The running lock sources: logind's `LockedHint` and what the desktop
/// itself announces; at least one runs.
struct Lock {
    logind: Option<session_lock::Monitor>,
    /// The source with its status name.
    desktop: Option<(&'static str, session_lock::Monitor)>,
}

impl Lock {
    /// The combined revision (a sum of growing revisions moves whenever
    /// either moves) and value.
    fn read(&self) -> (u64, Signal<bool>) {
        let logind = self.logind.as_ref().map(session_lock::Monitor::snapshot);
        let desktop = self.desktop.as_ref().map(|(_, source)| source.snapshot());
        let revision = |snapshot: Option<session_lock::Snapshot>| {
            snapshot.map_or(0, |snapshot| snapshot.revision)
        };
        (
            revision(logind).wrapping_add(revision(desktop)),
            lock_signal(logind, desktop),
        )
    }
}

enum OtherAudio {
    Native(OtherAudioMonitor),
    #[cfg(test)]
    Test(OtherAudioSnapshot),
}

impl OtherAudio {
    fn snapshot(&self) -> OtherAudioSnapshot {
        match self {
            Self::Native(monitor) => monitor.snapshot(),
            #[cfg(test)]
            Self::Test(snapshot) => snapshot.clone(),
        }
    }
}

/// The policy value of the lock sources: locked when either says so,
/// unlocked when one answered and none is locked; otherwise unknown while
/// one may still answer, unavailable when neither can.
pub(crate) fn lock_signal(
    logind: Option<session_lock::Snapshot>,
    desktop: Option<session_lock::Snapshot>,
) -> Signal<bool> {
    let signal = |snapshot: session_lock::Snapshot, absent: &[&str]| match snapshot.locked {
        Some(locked) => Signal::Known(locked),
        None if absent.contains(&snapshot.watch) => Signal::Unavailable,
        None => Signal::Unknown,
    };
    let values = [
        logind.map(|snapshot| signal(snapshot, &["no-bus", "no-session"])),
        desktop.map(|snapshot| signal(snapshot, &["no-bus", "no-screensaver", "unavailable"])),
    ];
    let values = values.iter().flatten();
    if values.clone().any(|value| *value == Signal::Known(true)) {
        Signal::Known(true)
    } else if values.clone().any(|value| *value == Signal::Known(false)) {
        Signal::Known(false)
    } else if values.clone().any(|value| *value == Signal::Unknown) {
        Signal::Unknown
    } else {
        Signal::Unavailable
    }
}

/// The set of desktop signal sources of one manager.
pub(crate) struct Signals {
    environment: Environment,
    /// What the last [`Signals::sync`] was asked for.
    wants: Wants,
    layout: Option<Box<dyn LayoutSource>>,
    layout_seen: Option<(u64, u64)>,
    layout_ended: bool,
    plasma: Option<PlasmaDesktop>,
    idle: Tracked<Idle>,
    locked: Tracked<Lock>,
    battery: Tracked<power_supply::Monitor>,
    other_audio: Tracked<OtherAudio>,
}

impl Signals {
    pub(crate) fn new(environment: Environment) -> Self {
        Self {
            environment,
            wants: Wants::default(),
            layout: None,
            layout_seen: None,
            layout_ended: false,
            plasma: None,
            idle: Tracked::default(),
            locked: Tracked::default(),
            battery: Tracked::default(),
            other_audio: Tracked::default(),
        }
    }

    /// Requests stop for all desktop monitors and hands their joins to the manager.
    pub(crate) fn request_close(&mut self) -> [Option<crate::thread_stop::ObserverThread>; 7] {
        use crate::thread_stop::drop_observer;

        let mut locked = self.locked.monitor.take();
        let logind = locked
            .as_mut()
            .and_then(|lock| lock.logind.as_mut())
            .and_then(session_lock::Monitor::request_close);
        let desktop_lock = locked
            .as_mut()
            .and_then(|lock| lock.desktop.as_mut())
            .and_then(|(name, source)| Some((*name, Ok(source.request_close()?))));
        let battery = self
            .battery
            .monitor
            .take()
            .and_then(|mut monitor| monitor.request_close());
        // Dependency destructors join their workers. IPC/Wayland setup and
        // native audio calls can run outside the respective stop polls.
        [
            logind.map(|join| ("logind", Ok(join))),
            desktop_lock,
            battery.map(|join| ("power supply", Ok(join))),
            self.layout
                .take()
                .map(|source| ("layout", drop_observer(source))),
            self.plasma
                .take()
                .map(|source| ("plasma desktop", drop_observer(source))),
            self.idle
                .monitor
                .take()
                .map(|source| ("idle", drop_observer(source))),
            self.other_audio
                .monitor
                .take()
                .map(|source| ("other audio", drop_observer(source))),
        ]
    }

    /// Starts the sources `wants` asks for and the environment provides, and
    /// stops the rest; a stopped source's end reaches the policy on the next
    /// [`Signals::poll`]. Cheap when nothing changed, so the manager calls it
    /// on every pass. A start failure (thread or socket creation) is
    /// returned once; that source stays stopped until the wants change.
    pub(crate) fn sync(&mut self, wants: Wants, waker: &crate::wake::Waker) -> Result<()> {
        if wants == self.wants {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.wants, wants);
        let environment = &self.environment;
        let mut result = Ok(());
        let mut failed = |error: anyhow::Error| {
            result = crate::web::finish(std::mem::replace(&mut result, Ok(())), Err(error));
        };
        // A source that is not wanted forwards its end (clearing any reason
        // it set); one that already runs is kept (tests wire some by hand).
        if !wants.layout {
            self.layout_ended |= self.layout.take().is_some();
            self.layout_seen = None;
        } else if !previous.layout
            && self.layout.is_none()
            && let Some(endpoint) = &environment.layout
        {
            match endpoint
                .start(waker.task())
                .with_context(|| match endpoint {
                    LayoutEndpoint::Niri(_) => "starting niri layout watcher",
                    LayoutEndpoint::Snapshot(_) => "starting layout watcher",
                }) {
                Ok(source) => self.layout = Some(source),
                Err(error) => failed(error),
            }
        }
        if !wants.stacking {
            self.plasma = None;
        } else if !previous.stacking
            && self.plasma.is_none()
            && let Some(endpoint) = &environment.plasma
        {
            match PlasmaDesktop::start(endpoint.clone(), waker.task())
                .context("starting Plasma desktop watcher")
            {
                Ok(plasma) => self.plasma = Some(plasma),
                Err(error) => failed(error),
            }
        }
        // A new idle timeout needs a new notification: restart.
        if wants.idle != previous.idle
            && let Err(error) = self
                .idle
                .restart(environment.idle.as_ref(), wants.idle, waker)
        {
            failed(error);
        }
        if !wants.locked {
            self.locked.stop();
        } else if !previous.locked && self.locked.monitor.is_none() {
            let logind = environment.system_bus.as_ref().and_then(|(bus, session)| {
                session_lock::Monitor::start(bus.clone(), session.clone(), waker.task())
                    .map_err(|error| failed(error.context("starting session-lock watcher")))
                    .ok()
            });
            let desktop = environment.desktop_lock.clone().and_then(|endpoint| {
                let name = endpoint.name();
                endpoint
                    .start(waker.task())
                    .map_err(|error| failed(error.context(format!("starting {name} lock watcher"))))
                    .ok()
                    .map(|source| (name, source))
            });
            if logind.is_some() || desktop.is_some() {
                self.locked.run(Lock { logind, desktop });
            }
        }
        if !wants.battery {
            self.battery.stop();
        } else if !previous.battery
            && self.battery.monitor.is_none()
            && let Some(power_supply) = &environment.power_supply
        {
            match power_supply::Monitor::start(
                power_supply.clone(),
                environment.uevents,
                waker.task(),
            ) {
                Ok(monitor) => self.battery.run(monitor),
                Err(error) => failed(error.context("starting power-supply watcher")),
            }
        }
        if !wants.other_audio {
            self.other_audio.stop();
        } else if !previous.other_audio
            && self.other_audio.monitor.is_none()
            && environment.other_audio
        {
            match OtherAudioMonitor::start(waker.task()) {
                Ok(monitor) => self.other_audio.run(OtherAudio::Native(monitor)),
                Err(error) => {
                    failed(anyhow::Error::from(error).context("starting other-audio watcher"))
                }
            }
        }
        result
    }

    /// Starts the wanted idle source anew: the display it followed is gone
    /// for good and another answers under the same name.
    pub(crate) fn restart_idle(&mut self, waker: &crate::wake::Waker) -> Result<()> {
        self.idle
            .restart(self.environment.idle.as_ref(), self.wants.idle, waker)
    }

    /// Forwards every changed source to `apply`, in a fixed order. `outputs`
    /// (the watched outputs and their logical sizes) is built only while a
    /// layout source runs.
    pub(crate) fn poll(
        &mut self,
        outputs: impl FnOnce() -> BTreeMap<String, Option<Size>>,
        mut apply: impl FnMut(SignalUpdate) -> Result<()>,
    ) -> Result<()> {
        if std::mem::take(&mut self.layout_ended) {
            apply(SignalUpdate::Visibility {
                epoch: 0,
                revision: 0,
                value: Signal::Unavailable,
            })?;
        }
        if let Some(layout) = &self.layout {
            layout.set_outputs(&outputs());
            if let Some(next) = layout.changed_since(self.layout_seen) {
                self.layout_seen = Some((next.epoch, next.revision));
                apply(SignalUpdate::Visibility {
                    epoch: next.epoch,
                    revision: next.revision,
                    value: next.visibility.map_or(Signal::Unknown, Signal::Known),
                })?;
            }
        }
        self.idle.forward(
            Global::Idle,
            |monitor| {
                let snapshot = monitor.snapshot();
                (snapshot.revision, idle_signal(&snapshot))
            },
            &mut apply,
        )?;
        self.locked
            .forward(Global::Locked, Lock::read, &mut apply)?;
        self.battery.forward(
            Global::Battery,
            |monitor| {
                let snapshot = monitor.snapshot();
                let value = snapshot.on_battery().map_or(Signal::Unknown, Signal::Known);
                (snapshot.revision, value)
            },
            &mut apply,
        )?;
        self.other_audio.forward(
            Global::OtherAudio,
            |monitor| {
                let snapshot = monitor.snapshot();
                (
                    snapshot.revision,
                    snapshot.playing.map_or(Signal::Unknown, Signal::Known),
                )
            },
            &mut apply,
        )
    }

    /// Makes the next [`Signals::poll`] forward the current value of every
    /// running source, changed or not (the policy was reset).
    pub(crate) fn resend(&mut self) {
        self.layout_seen = None;
        self.idle.seen = None;
        self.locked.seen = None;
        self.battery.seen = None;
        self.other_audio.seen = None;
    }

    /// Where the wallpaper of `output` stands next to Plasma's desktop
    /// window; `None` outside KWin and while it has no surface there.
    pub(crate) fn stacking(&self, output: &str) -> Option<wlr_control::protocol::DesktopStacking> {
        let stacking = self.plasma.as_ref()?.stacking(output)?;
        Some(crate::manager::desktop_stacking_status(stacking))
    }

    /// Whether a layout source runs (its reasons may change on their own).
    pub(crate) fn has_layout(&self) -> bool {
        self.layout.is_some()
    }

    /// Layout diagnostic for status: the source's own while it runs,
    /// `unavailable` while wanted but nothing provides it, else `null`.
    pub(crate) fn layout_status(&self) -> Value {
        match &self.layout {
            Some(layout) => layout.status(),
            None if self.wants.layout => json!({"stream":"unavailable",
                "fallback":"unknown layout counts as open (full rate); manual pause preserved"}),
            None => Value::Null,
        }
    }

    /// Power source for status, as its watcher last read it; `off` without the
    /// watcher (battery policy `off` or automatic reasons off). Status is built
    /// on the manager loop before every reply, and a battery driver takes tens
    /// of milliseconds to answer, so sysfs is never read for it (decision
    /// `power/supply-source-only-when-watched`).
    pub(crate) fn power_supply_status(&self) -> Value {
        let (power, watch) = match &self.battery.monitor {
            Some(source) => {
                let snapshot = source.snapshot();
                (snapshot.power, snapshot.watch)
            }
            None if self.environment.power_supply.is_some() => (None, "off"),
            // No battery source on this OS.
            None => (None, "unavailable"),
        };
        json!({"power":power.map(power_supply::Power::name),"watch":watch})
    }

    /// Idle watcher state for status; `null` while not watched. Tells a
    /// compositor without `ext-idle-notify` (`unavailable`) from one that has
    /// not answered yet (`starting`) or went away (`disconnected`), which the
    /// policy's `global.idle` shows alike as `unknown`.
    pub(crate) fn idle_status(&self) -> Value {
        idle_status(self.idle.monitor.as_ref().map(Idle::snapshot))
    }

    /// Whether this desktop can show a background now; without a compositor
    /// nothing refuses here.
    pub(crate) fn check_background(&self) -> Result<(), wlr_platform::PlatformError> {
        self.environment
            .compositor
            .as_ref()
            .map_or(Ok(()), Compositor::check_background)
    }

    /// Compositor profile for status; `null` without a Wayland or X display.
    pub(crate) fn compositor_status(&self) -> Value {
        self.environment
            .compositor
            .as_ref()
            .map_or(Value::Null, Compositor::status)
    }

    /// Session-lock watcher state for status; `null` while not watched:
    /// logind's hint and how it is watched, and what the desktop itself
    /// announces (`null` where logind is the only source).
    pub(crate) fn lock_status(&self) -> Value {
        self.locked.monitor.as_ref().map_or(Value::Null, |lock| {
            let logind = lock.logind.as_ref().map(session_lock::Monitor::snapshot);
            let desktop = lock.desktop.as_ref().map(|(name, source)| {
                let snapshot = source.snapshot();
                json!({"source":name,"locked":snapshot.locked,"watch":snapshot.watch})
            });
            json!({"locked":logind.and_then(|snapshot| snapshot.locked),
                "watch":logind.map(|snapshot| snapshot.watch),"desktop":desktop})
        })
    }

    /// Other-audio diagnostics, or `null` while the detector is stopped.
    pub(crate) fn other_audio_status(&self) -> Value {
        self.other_audio
            .monitor
            .as_ref()
            .map_or(Value::Null, |source| {
                let snapshot = source.snapshot();
                let streams: Vec<_> = snapshot
                    .streams
                    .into_iter()
                    .map(|stream| json!({"name":stream.name,"pid":stream.pid}))
                    .collect();
                json!({"watch":snapshot.watch,"streams":streams})
            })
    }

    #[cfg(test)]
    pub(crate) fn publish_other_audio(&mut self, snapshot: OtherAudioSnapshot) {
        if let Some(OtherAudio::Test(previous)) = self.other_audio.monitor.as_mut() {
            *previous = snapshot;
        } else {
            self.other_audio.run(OtherAudio::Test(snapshot));
        }
    }

    /// Replaces the layout source (tests wire a settable source or a niri
    /// monitor on a private socket). It runs until the wants drop layout.
    #[cfg(test)]
    pub(crate) fn set_layout(&mut self, source: Option<Box<dyn LayoutSource>>) {
        if self.layout.is_some() {
            self.layout_ended = true;
        }
        self.layout = source;
        self.layout_seen = None;
    }

    /// Which sources run: (layout, idle, locked, battery, other audio).
    #[cfg(test)]
    pub(crate) fn running(&self) -> (bool, bool, bool, bool, bool) {
        (
            self.layout.is_some(),
            self.idle.monitor.is_some(),
            self.locked.monitor.is_some(),
            self.battery.monitor.is_some(),
            self.other_audio.monitor.is_some(),
        )
    }

    /// The environment, for tests that make one source reachable.
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn environment_mut(&mut self) -> &mut Environment {
        &mut self.environment
    }
}

/// The policy value of one idle observation.
fn idle_signal(snapshot: &wlr_platform::IdleSnapshot) -> Signal<bool> {
    match (snapshot.idle, snapshot.state) {
        (Some(idle), _) => Signal::Known(idle),
        // The compositor has no ext-idle-notify (or no display).
        (None, "unavailable") => Signal::Unavailable,
        (None, _) => Signal::Unknown,
    }
}

/// Status of the idle watcher from its latest observation, `null` without one.
fn idle_status(snapshot: Option<wlr_platform::IdleSnapshot>) -> Value {
    snapshot.map_or(
        Value::Null,
        |snapshot| json!({"idle":snapshot.idle,"state":snapshot.state}),
    )
}

/// Settable layout source for tests.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestSource(pub(crate) std::sync::Arc<std::sync::Mutex<Layout>>);

#[cfg(test)]
impl TestSource {
    pub(crate) fn publish(&self, epoch: u64, visibility: Option<BTreeMap<String, Visibility>>) {
        let mut layout = self.0.lock().expect("test source poisoned");
        layout.revision += 1;
        layout.epoch = epoch;
        layout.visibility = visibility;
    }
}

#[cfg(test)]
impl LayoutSource for TestSource {
    fn changed_since(&self, seen: Option<(u64, u64)>) -> Option<Layout> {
        let layout = self.0.lock().expect("test source poisoned");
        (seen != Some((layout.epoch, layout.revision))).then(|| layout.clone())
    }
    fn status(&self) -> Value {
        json!({"stream":"test"})
    }
    fn set_outputs(&self, _outputs: &BTreeMap<String, Option<Size>>) {}
}

#[cfg(test)]
#[path = "../tests/manager/desktop_signals.rs"]
mod tests;
