//! Why an output is paused or capped. Reasons are independent; the strongest
//! effect wins: Pause > Cap(lowest fps) > Run.
use wlr_platform::desktop::Visibility;

use super::*;
use crate::config::power::{Action, ManagerPower, OutputPower};
use crate::config::{DESKTOP_POLICY_FILE, DESKTOP_POLICY_MAX_BYTES};
use wlr_host_env::clock::BootInstant;

/// An output must stay hidden this long before a hidden reason takes effect:
/// window animations, workspace switches and Alt-Tab never touch the rate.
/// Becoming visible again takes effect at once.
/// The only hide delay: layout sources report unfiltered visibility.
pub(crate) const HIDE_DELAY: Duration = Duration::from_secs(1);

/// One reading of the two clocks the policy keeps: `monotonic` for the hide
/// delay and the loop deadlines, `boot` (counts suspend) for how long a
/// machine-wide pause lasted (decision `platform/suspend-inclusive-clock`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Now {
    pub(crate) monotonic: Instant,
    pub(crate) boot: BootInstant,
}
impl Now {
    pub(crate) fn read() -> Self {
        Self {
            monotonic: Instant::now(),
            boot: BootInstant::now(),
        }
    }
}

/// `Default` is the inert state of a policy nobody configured (tests, a
/// manager before startup); `manager serve` starts in [`Mode::SERVICE_DEFAULT`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Runtime switch: no automatic reason (visibility, idle, lock, battery).
    #[default]
    Off,
    /// Automatic reasons follow the saved power policies.
    Auto,
}
impl Mode {
    /// Wire and file name.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
        }
    }
    /// Mode of a service without a saved `desktop-policy` (decision `power/auto-reasons-on-by-default`).
    pub(crate) const SERVICE_DEFAULT: Self = Self::Auto;
}

/// What a desktop signal source knows. `Unknown` (the source runs but has
/// no answer: connecting, lost) and `Unavailable` (no source: not needed by
/// the configuration, or nothing on this desktop provides it) both set no
/// reason; they differ only for the source's own bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signal<T> {
    Known(T),
    Unknown,
    Unavailable,
}
impl<T> Signal<T> {
    fn known(self) -> Option<T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unknown | Self::Unavailable => None,
        }
    }
}

/// The one input event of the policy: a desktop signal source reports a new
/// value. Sources forward only changes; a repeated value still changes
/// nothing here (no new policy revision).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SignalUpdate {
    /// Per-output layout classification. `(epoch, revision)` orders the
    /// snapshots of one running source (epoch per connection, revision per
    /// change); a stale pair is ignored. `Unavailable` ends the source, and
    /// the next source starts a new order.
    Visibility {
        epoch: u64,
        revision: u64,
        value: Signal<BTreeMap<String, Visibility>>,
    },
    /// A machine-wide signal (`true` = idle, locked, on battery, or other audio playing).
    Global { reason: Global, value: Signal<bool> },
}

/// Machine-wide signals; each has its own source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Global {
    Idle,
    Locked,
    Battery,
    OtherAudio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Reason {
    Manual,
    Fullscreen,
    Occluded,
    Idle,
    Locked,
    Battery,
}

impl Reason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Fullscreen => "fullscreen",
            Self::Occluded => "occluded",
            Self::Idle => "idle",
            Self::Locked => "locked",
            Self::Battery => "battery",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Run,
    /// Presented frames per second never exceed this; clocks and sound keep going.
    Cap(u32),
    Pause,
}

/// The effect on one output and the reasons that produce it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decision {
    pub(crate) effect: Effect,
    pub(crate) reasons: Vec<Reason>,
}

impl Decision {
    fn from_actions(actions: &[(Reason, Action)]) -> Self {
        if actions.iter().any(|(_, action)| *action == Action::Pause) {
            return Self {
                effect: Effect::Pause,
                reasons: actions
                    .iter()
                    .filter(|(_, action)| *action == Action::Pause)
                    .map(|(reason, _)| *reason)
                    .collect(),
            };
        }
        let caps = actions.iter().filter_map(|(reason, action)| match action {
            Action::Reduce(fps) => Some((*reason, *fps)),
            _ => None,
        });
        match caps.clone().map(|(_, fps)| fps).min() {
            Some(fps) => Self {
                effect: Effect::Cap(fps),
                reasons: caps.map(|(reason, _)| reason).collect(),
            },
            None => Self {
                effect: Effect::Run,
                reasons: Vec::new(),
            },
        }
    }
    pub(crate) fn paused(&self) -> bool {
        self.effect == Effect::Pause
    }
    /// Caps presented frames at `fps` too (a running Shared group whose
    /// saved fps went down); a pause stays a pause.
    pub(crate) fn limit_fps(&mut self, fps: u32) {
        self.effect = match self.effect {
            Effect::Pause => Effect::Pause,
            Effect::Cap(cap) => Effect::Cap(cap.min(fps)),
            Effect::Run => Effect::Cap(fps),
        };
    }
    pub(crate) fn cap(&self) -> Option<u32> {
        match self.effect {
            Effect::Cap(fps) => Some(fps),
            _ => None,
        }
    }
    /// `"paused: manual"`, `"reduced: occluded"` or `"running"`.
    pub(crate) fn summary(&self) -> String {
        let names = || {
            self.reasons
                .iter()
                .map(|reason| reason.name())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self.effect {
            Effect::Run => "running".into(),
            Effect::Cap(_) => format!("reduced: {}", names()),
            Effect::Pause => format!("paused: {}", names()),
        }
    }
    /// The bounded wire form a worker receives for one output.
    pub(crate) fn wire(&self) -> Value {
        json!({"paused":self.paused(),"cap":self.cap()})
    }
}

#[derive(Debug, Clone, Copy)]
struct Seen {
    raw: Visibility,
    /// When `raw` last turned hidden (or open).
    since: Instant,
    effective: Visibility,
}

#[derive(Default)]
pub(crate) struct Policy {
    pub(crate) mode: Mode,
    manual: BTreeSet<String>,
    visibility: BTreeMap<String, Seen>,
    globals: BTreeMap<Global, bool>,
    manager: ManagerPower,
    source_epoch: u64,
    source_revision: u64,
    revision: u64,
    /// Start of each machine-wide pause (idle, lock) in effect.
    machine_paused: BTreeMap<Global, BootInstant>,
    /// Journal lines of machine-wide pause edges, drained by the manager loop.
    journal: Vec<String>,
}
impl Policy {
    /// The mode in a version-2 desktop policy document.
    pub(crate) fn parse_mode(value: &Value) -> Result<Mode> {
        let fields = value
            .as_object()
            .context("desktop policy must be an object")?;
        ensure!(
            fields.len() == 2 && value["version"].as_u64() == Some(2),
            "desktop policy requires version 2 and mode"
        );
        match value["mode"].as_str() {
            Some("off") => Ok(Mode::Off),
            Some("auto") => Ok(Mode::Auto),
            _ => bail!("unsupported desktop policy mode"),
        }
    }
    /// Loads the saved policy. Missing or set-aside policies use the service default.
    pub(crate) fn load_saved(store: &crate::config::Store) -> Result<Option<Mode>> {
        store.read_current_state(
            DESKTOP_POLICY_FILE,
            DESKTOP_POLICY_MAX_BYTES,
            "version",
            2,
            |document| Self::parse_mode(&document),
        )
    }
    /// The saved document of a mode (schema version 2).
    pub(crate) fn saved_value(mode: Mode) -> Value {
        json!({"version":2,"mode":mode.name()})
    }
    pub(crate) fn configure(&mut self, mode: Mode) -> Result<()> {
        self.bump()?;
        self.mode = mode;
        self.source_epoch = 0;
        self.source_revision = 0;
        self.visibility.clear();
        self.note_machine_pauses(BootInstant::now());
        Ok(())
    }
    fn bump(&mut self) -> Result<()> {
        self.revision = self
            .revision
            .checked_add(1)
            .context("desktop policy revision exhausted")?;
        Ok(())
    }
    fn valid_output(output: &str) -> bool {
        !output.is_empty() && output.len() <= 255 && !output.chars().any(char::is_control)
    }
    fn validate<'a>(mut outputs: impl ExactSizeIterator<Item = &'a String>) -> Result<()> {
        ensure!(outputs.len() <= 32, "too many desktop outputs");
        ensure!(
            outputs.all(|output| Self::valid_output(output)),
            "invalid desktop output"
        );
        Ok(())
    }
    /// Prune reasons when assignments are replaced; removed names never linger.
    pub(crate) fn retain(&mut self, admitted: &BTreeSet<String>) -> Result<()> {
        Self::validate(admitted.iter())?;
        if self
            .manual
            .iter()
            .chain(self.visibility.keys())
            .any(|name| !admitted.contains(name))
        {
            self.bump()?;
            self.manual.retain(|name| admitted.contains(name));
            self.visibility.retain(|name, _| admitted.contains(name));
        }
        Ok(())
    }
    pub(crate) fn manual(&mut self, outputs: &[String], paused: bool) -> Result<()> {
        ensure!(outputs.len() <= 32, "too many desktop outputs");
        let mut next = self.manual.clone(); // Bounded transactional command snapshot.
        for output in outputs {
            ensure!(Self::valid_output(output), "invalid desktop output");
            if paused {
                next.insert(output.clone());
            } else {
                next.remove(output);
            }
        }
        Self::validate(next.iter())?;
        self.bump()?;
        self.manual = next;
        Ok(())
    }
    /// Tests that fix only the monotonic time: the boot clock is read now.
    #[cfg(test)]
    pub(crate) fn update(&mut self, update: SignalUpdate, now: Instant) -> Result<()> {
        self.update_at(
            update,
            Now {
                monotonic: now,
                boot: BootInstant::now(),
            },
        )
    }
    /// Applies one signal update at `now` (also applies the hide delay).
    pub(crate) fn update_at(&mut self, update: SignalUpdate, now: Now) -> Result<()> {
        let Now {
            monotonic: now,
            boot,
        } = now;
        match update {
            SignalUpdate::Visibility {
                value: Signal::Unavailable,
                ..
            } => {
                self.source_epoch = 0;
                self.source_revision = 0;
                if !self.visibility.is_empty() {
                    self.bump()?;
                    self.visibility.clear();
                }
                self.advance(now)
            }
            SignalUpdate::Visibility {
                epoch,
                revision,
                value,
            } => self.source(epoch, revision, value.known(), now),
            SignalUpdate::Global { reason, value } => {
                self.global(reason, value.known())?;
                self.note_machine_pauses(boot);
                self.advance(now)
            }
        }
    }
    /// Takes one visibility snapshot. A stale (epoch, revision) is ignored; a
    /// source without knowledge (`None`) removes its own reasons alone.
    fn source(
        &mut self,
        epoch: u64,
        revision: u64,
        visibility: Option<BTreeMap<String, Visibility>>,
        now: Instant,
    ) -> Result<()> {
        if epoch < self.source_epoch
            || (epoch == self.source_epoch && revision <= self.source_revision)
        {
            return self.advance(now);
        }
        let next = visibility.unwrap_or_default();
        Self::validate(next.keys())?;
        self.source_epoch = epoch;
        self.source_revision = revision;
        let mut seen = BTreeMap::new();
        if self.mode == Mode::Auto {
            for (output, raw) in next {
                let entry = match self.visibility.get(&output) {
                    // The hidden delay counts from hidden onset, not from a
                    // change between occluded and fullscreen.
                    Some(old) if old.raw.is_hidden() == raw.is_hidden() => Seen { raw, ..*old },
                    Some(old) => Seen {
                        raw,
                        since: now,
                        effective: old.effective,
                    },
                    None => Seen {
                        raw,
                        since: now,
                        effective: Visibility::Unknown,
                    },
                };
                seen.insert(output, entry);
            }
        }
        let changed = seen.keys().ne(self.visibility.keys())
            || seen
                .iter()
                .zip(self.visibility.values())
                .any(|((_, new), old)| new.effective != old.effective);
        self.visibility = seen;
        if changed {
            self.bump()?;
        }
        self.advance(now)
    }
    /// Applies the hidden delay; the manager loop calls it on every iteration.
    pub(crate) fn advance(&mut self, now: Instant) -> Result<()> {
        let mut changed = false;
        for seen in self.visibility.values_mut() {
            let effective = if !seen.raw.is_hidden()
                || seen.effective.is_hidden()
                || now.saturating_duration_since(seen.since) >= HIDE_DELAY
            {
                seen.raw
            } else {
                // Still within the delay: visible until it elapses.
                Visibility::Open
            };
            changed |= std::mem::replace(&mut seen.effective, effective) != effective;
        }
        if changed {
            self.bump()?;
        }
        Ok(())
    }
    /// When [`Policy::advance`] next changes something on its own: the end of
    /// the earliest pending hide delay. `None` when nothing is pending.
    pub(crate) fn next_change(&self) -> Option<Instant> {
        self.visibility
            .values()
            .filter(|seen| seen.raw.is_hidden() && !seen.effective.is_hidden())
            .map(|seen| seen.since + HIDE_DELAY)
            .min()
    }
    /// Sets a machine-wide reason; `None` is an unknown/lost source.
    fn global(&mut self, reason: Global, active: Option<bool>) -> Result<()> {
        let previous = self.globals.get(&reason).copied();
        if previous == active {
            return Ok(());
        }
        self.bump()?;
        match active {
            Some(active) => self.globals.insert(reason, active),
            None => self.globals.remove(&reason),
        };
        Ok(())
    }
    pub(crate) fn manager(&self) -> ManagerPower {
        self.manager
    }
    pub(crate) fn set_manager(&mut self, manager: ManagerPower) -> Result<()> {
        if self.manager != manager {
            self.bump()?;
            self.manager = manager;
            self.note_machine_pauses(BootInstant::now());
        }
        Ok(())
    }
    /// Whether a machine-wide reason pauses every output now.
    fn machine_pause(&self, reason: Global) -> bool {
        let action = match reason {
            Global::Idle => self.manager.idle,
            Global::Locked => self.manager.locked,
            Global::Battery => self.manager.battery,
            Global::OtherAudio => return false,
        };
        self.mode == Mode::Auto
            && action == Action::Pause
            && self.globals.get(&reason).copied().unwrap_or(false)
    }
    /// Records one journal line per idle or lock pause edge: the start, and
    /// the end with how long the pause lasted (the record of a wake-up that
    /// the journal otherwise lacks).
    fn note_machine_pauses(&mut self, now: BootInstant) {
        for reason in [Global::Idle, Global::Locked] {
            let name = match reason {
                Global::Idle => Reason::Idle,
                _ => Reason::Locked,
            }
            .name();
            match (
                self.machine_pause(reason),
                self.machine_paused.get(&reason).copied(),
            ) {
                (true, None) => {
                    self.machine_paused.insert(reason, now);
                    self.journal.push(format!("manager: {name} pause started"));
                }
                (false, Some(since)) => {
                    self.machine_paused.remove(&reason);
                    let lasted = now.saturating_duration_since(since).as_secs_f64();
                    self.journal
                        .push(format!("manager: {name} pause ended after {lasted:.1} s"));
                }
                _ => {}
            }
        }
    }
    /// Takes the pause-edge lines recorded since the last call.
    pub(crate) fn take_journal(&mut self) -> Vec<String> {
        std::mem::take(&mut self.journal)
    }
    pub(crate) fn has_reasons(&self) -> bool {
        !self.manual.is_empty()
            || !self.visibility.is_empty()
            || self
                .globals
                .iter()
                .any(|(&signal, &active)| signal != Global::OtherAudio && active)
    }
    /// Whether to silence wallpaper playback without changing its activity.
    pub(crate) fn muted(&self) -> bool {
        self.mode == Mode::Auto
            && self.manager.automute
            && self.globals.get(&Global::OtherAudio) == Some(&true)
    }
    fn visibility(&self, output: &str) -> Visibility {
        self.visibility
            .get(output)
            .map_or(Visibility::Unknown, |seen| seen.effective)
    }
    /// The effect for `output` under its assignment's policies.
    pub(crate) fn decide(&self, output: &str, power: &OutputPower) -> Decision {
        let mut actions = Vec::new();
        if self.manual.contains(output) {
            actions.push((Reason::Manual, Action::Pause));
        }
        if self.mode == Mode::Auto {
            // A fullscreen window also occludes the output.
            match self.visibility(output) {
                Visibility::Fullscreen => {
                    actions.push((Reason::Fullscreen, power.fullscreen));
                    actions.push((Reason::Occluded, power.occluded));
                }
                Visibility::Occluded => actions.push((Reason::Occluded, power.occluded)),
                Visibility::Open | Visibility::Unknown => {}
            }
            for (global, active) in &self.globals {
                if *active {
                    actions.push(match global {
                        Global::Idle => (Reason::Idle, self.manager.idle),
                        Global::Locked => (Reason::Locked, self.manager.locked),
                        Global::Battery => (Reason::Battery, self.manager.battery),
                        Global::OtherAudio => continue,
                    });
                }
            }
        }
        Decision::from_actions(&actions)
    }
    #[cfg(test)]
    pub(crate) fn paused(&self, output: &str, power: &OutputPower) -> bool {
        self.decide(output, power).paused()
    }
    /// Per-output status: effect, current limit, reasons and a pending hide.
    pub(crate) fn output_status(&self, output: &str, power: &OutputPower, now: Instant) -> Value {
        let decision = self.decide(output, power);
        let seen = self.visibility.get(output);
        let pending = seen
            .filter(|seen| seen.raw.is_hidden() && !seen.effective.is_hidden())
            .map(|seen| {
                json!({"visibility":seen.raw.as_str(),
                    "in_ms":(seen.since + HIDE_DELAY).saturating_duration_since(now).as_millis() as u64})
            });
        json!({"effect":match decision.effect {Effect::Run=>"run",Effect::Cap(_)=>"cap",Effect::Pause=>"pause"},
            "cap":decision.cap(),"reasons":decision.reasons.iter().map(|reason| reason.name()).collect::<Vec<_>>(),
            "summary":decision.summary(),"visibility":seen.map_or("unknown",|seen| seen.effective.as_str()),"pending":pending})
    }
    /// Whether `pause` holds this output.
    pub(crate) fn manual_paused(&self, output: &str) -> bool {
        self.manual.contains(output)
    }
    /// Whether an automatic reason (visibility, idle, lock, battery) pauses
    /// this output under its assignment's policies.
    pub(crate) fn automatic_paused(&self, output: &str, power: &OutputPower) -> bool {
        let decision = self.decide(output, power);
        decision.paused()
            && decision
                .reasons
                .iter()
                .any(|reason| *reason != Reason::Manual)
    }
    pub(crate) fn status(&self) -> Value {
        let global = |reason| match self.globals.get(&reason) {
            None => "unknown",
            Some(true) => "active",
            Some(false) => "inactive",
        };
        json!({"mode":self.mode.name(),"manual":self.manual,
            "revision":self.revision,"hide_delay_ms":HIDE_DELAY.as_millis() as u64,
            "manager":self.manager.value(),
            "global":{"idle":global(Global::Idle),"locked":global(Global::Locked),
                "battery":global(Global::Battery),"other_audio":global(Global::OtherAudio)},
            "unknown_fallback":"open-full-rate"})
    }
}

/// Group members' wire policies and whether the shared producer pauses:
/// only when every live member pauses. A capped member keeps the producer
/// running; it follows the fastest active member's observed cadence.
/// Items: (output, live, active, decision).
pub(crate) fn group_targets<'a>(
    members: impl Iterator<Item = (&'a str, bool, bool, Decision)>,
) -> (Value, bool) {
    let mut values = serde_json::Map::new();
    let mut live_unpaused = false;
    for (output, live, active, decision) in members {
        // Initial native admission remains unpaused so preparing cannot deadlock.
        let decision = if active {
            decision
        } else {
            Decision::from_actions(&[])
        };
        live_unpaused |= live && !decision.paused();
        values.insert(output.to_owned(), decision.wire());
    }
    (Value::Object(values), !live_unpaused)
}

#[cfg(test)]
#[path = "../tests/manager/desktop_policy.rs"]
mod tests;
