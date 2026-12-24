//! Keeps wallpapers that bring the desktop down from locking a person in a
//! circle of login and crash (decision `manager/desktop-guard`).
//!
//! The circle belongs to the desktop, not to a monitor or a wallpaper: the
//! cause may as well be a video driver. So the desktop has one trial. A launch
//! opens it, and a minute from the first picture on any monitor closes it. A
//! desktop that ends during the trial adds to the score by how sure its crash
//! is. From
//! [`LIMIT`] on the wallpapers are held: none starts without a command of a
//! person, and a monitor is let go by the minute its wallpaper then lasts, not
//! by the command.
//!
//! `desktop.json` lies next to `outputs.json`. An open trial is on the disk
//! before anything can go wrong: after a freeze there is nobody to write.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use wlr_control::protocol::{Problem, ProblemCode, valid_output_name};
use wlr_platform::DesktopEnd;

use super::{Server, attempt::Attempts, topology::RefusalKey};
use crate::desktop_id::{DesktopId, Sameness};
use crate::restart_policy::STABLE_RUN;

/// Current schema of `desktop.json`.
pub(crate) const SCHEMA: u64 = 1;

/// Two crashes, or four ends that nothing explains.
const LIMIT: u8 = 4;
const CRASHED: u8 = 2;
const UNEXPLAINED: u8 = 1;

/// What `desktop.json` holds. Every change says whether to write it.
#[derive(Clone, Debug, Default)]
pub(crate) struct DesktopGuard {
    /// The desktop that wallpapers were launched on and that has not lasted a
    /// minute with one of them since.
    trial: Option<DesktopId>,
    score: u8,
    /// The monitors let go since the wallpapers were held; None when they are not.
    held: Option<BTreeSet<String>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trial: Option<DesktopId>,
    score: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    held_except: Option<BTreeSet<String>>,
}

impl DesktopGuard {
    /// # Errors
    /// The document is malformed. It protects nobody then: the caller starts
    /// with an empty guard.
    pub(crate) fn decode(value: serde_json::Value) -> Result<Self> {
        let file: File = serde_json::from_value(value).context("desktop.json is malformed")?;
        ensure!(
            file.held_except
                .iter()
                .flatten()
                .all(|name| valid_output_name(name)),
            "desktop.json has an invalid output name"
        );
        Ok(Self {
            trial: file.trial,
            score: file.score,
            held: file.held_except,
        })
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec_pretty(&File {
            version: SCHEMA,
            trial: self.trial.clone(),
            score: self.score,
            held_except: self.held.clone(),
        })?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    /// The service starts on `desktop`. A trial that is still open was left by
    /// a service that could not judge its end.
    pub(crate) fn arrive(&mut self, desktop: &DesktopId) -> bool {
        let Some(left) = &self.trial else {
            return false;
        };
        let weight = match left.compare(desktop) {
            // Only the service was started again.
            Sameness::Same => return false,
            // The power went, or the machine froze.
            Sameness::AnotherBoot => CRASHED,
            Sameness::Another | Sameness::Unknown => UNEXPLAINED,
        };
        self.trial = None;
        self.add(weight);
        true
    }

    /// A wallpaper is about to be launched on `desktop`.
    pub(crate) fn launch(&mut self, desktop: &DesktopId) -> bool {
        if self.trial.is_some() {
            return false;
        }
        self.trial = Some(desktop.clone());
        true
    }

    /// Nothing was shown and nothing is known of a crash.
    pub(crate) fn drop_trial(&mut self) -> bool {
        self.trial.take().is_some()
    }

    /// The desktop has lasted a minute with a wallpaper on it. `asked` are the
    /// monitors that show their wallpaper now because a person asked for it,
    /// `wanted` all that are to show one.
    pub(crate) fn lasted(&mut self, asked: &BTreeSet<String>, wanted: &BTreeSet<String>) -> bool {
        let mut changed = self.trial.take().is_some() || self.score != 0;
        self.score = 0;
        if let Some(released) = &mut self.held {
            let before = released.len();
            released.extend(asked.iter().cloned());
            changed |= released.len() != before;
            if wanted.is_subset(released) {
                self.held = None;
                changed = true;
            }
        }
        changed
    }

    /// The desktop ended, or the service leaves it.
    pub(crate) fn ended(&mut self, end: DesktopEnd) -> bool {
        if self.trial.take().is_none() {
            return false;
        }
        self.add(match end {
            DesktopEnd::Whole => 0,
            DesktopEnd::Crashed => CRASHED,
            DesktopEnd::Unknown => UNEXPLAINED,
        });
        true
    }

    /// Whether `output` waits for a person.
    pub(crate) fn holds(&self, output: &str) -> bool {
        self.held
            .as_ref()
            .is_some_and(|released| !released.contains(output))
    }

    fn add(&mut self, weight: u8) {
        self.score = self.score.saturating_add(weight);
        if self.score >= LIMIT {
            // Also those let go before: one of them may be the cause after all.
            self.held = Some(BTreeSet::new());
        }
    }
}

/// The guard at work in one service. It holds launches back and nothing else:
/// what is wanted, on or off, stays as the person has left it.
pub(super) struct DesktopKeeper {
    guard: DesktopGuard,
    here: DesktopId,
    #[cfg(target_os = "linux")]
    witness: Option<std::sync::Arc<wlr_platform::DisplayWitness>>,
    /// The wallpapers a person has started although they are held, by monitor.
    /// Another wallpaper there, such as the one before a refused choice, is not
    /// what was asked for.
    asked: BTreeMap<String, RefusalKey>,
    trial: Trial,
    /// The trial was open when this service started: wallpapers may have been
    /// shown by the one before.
    inherited: bool,
    /// The display went away and has not come back.
    lost: bool,
    held: Problem,
}

/// The minute that the desktop has to last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trial {
    Over,
    /// Something was launched then and nothing shows yet.
    Launched(Instant),
    /// The first wallpaper shows since then, on whatever monitor.
    Shows(Instant),
}

impl DesktopKeeper {
    /// `true`: the guard has changed.
    fn new(mut guard: DesktopGuard, here: DesktopId, now: Instant) -> (Self, bool) {
        let changed = guard.arrive(&here);
        let inherited = guard.trial.is_some();
        let keeper = Self {
            guard,
            here,
            #[cfg(target_os = "linux")]
            witness: None,
            asked: BTreeMap::new(),
            trial: if inherited {
                Trial::Launched(now)
            } else {
                Trial::Over
            },
            inherited,
            lost: false,
            held: crate::manager::problem(
                ProblemCode::DesktopEnded,
                "the desktop ended several times soon after wallpapers were started, so none starts by itself; `manager start` tries again",
            ),
        };
        (keeper, changed)
    }

    /// When [`Server::observe_the_desktop`] has something to do without an event.
    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.trial {
            Trial::Launched(since) | Trial::Shows(since) => Some(since + STABLE_RUN),
            Trial::Over => None,
        }
    }

    /// The trial is over by the end of the desktop. A crash counts whether or
    /// not a picture was confirmed: the first buffer may have caused it, and
    /// then nobody confirms it. An end that nothing explains counts only after
    /// a picture.
    fn judge(&mut self, end: impl FnOnce() -> DesktopEnd) -> bool {
        let shown = matches!(self.trial, Trial::Shows(_)) || self.inherited;
        self.inherited = false;
        if std::mem::replace(&mut self.trial, Trial::Over) == Trial::Over {
            return false;
        }
        let end = end();
        eprintln!(
            "manager: the desktop ended within a minute of the start of wallpapers: {end:?}, shown: {shown}"
        );
        match end {
            DesktopEnd::Unknown if !shown => self.guard.drop_trial(),
            end => self.guard.ended(end),
        }
    }
}

impl Server {
    /// Reads how the desktops before this one ended.
    pub(super) fn guard_the_desktop(&mut self) {
        // Elsewhere nothing tells how a desktop ended.
        #[cfg(target_os = "linux")]
        if let Some(memory) = &mut self.memory {
            let (mut keeper, changed) =
                DesktopKeeper::new(memory.take_desktop(), DesktopId::current(), Instant::now());
            keeper.witness = wlr_platform::DisplayWitness::of_session().map(Into::into);
            self.desktop_keeper = Some(keeper);
            if changed {
                self.save_desktop_guard();
            }
        }
    }

    /// Why the wallpaper of `name` waits for a person, although nothing is the
    /// matter with it.
    pub(super) fn held_by_the_desktop(&self, name: &str) -> Option<&Problem> {
        let keeper = self.desktop_keeper.as_ref()?;
        (keeper.guard.holds(name) && !self.started_by_a_person(name)).then_some(&keeper.held)
    }

    /// A person has started the wallpaper that `name` has now.
    pub(super) fn started_by_a_person(&self, name: &str) -> bool {
        let asked = self
            .desktop_keeper
            .as_ref()
            .and_then(|keeper| keeper.asked.get(name));
        asked.is_some() && asked == self.attempts.get(name).map(Attempts::wanted_key)
    }

    /// A person started the wallpapers that `names` have now.
    pub(super) fn ask_the_keeper(&mut self, names: Vec<String>) {
        let Some(keeper) = &mut self.desktop_keeper else {
            return;
        };
        for name in names {
            if let Some(attempts) = self.attempts.get(&name) {
                keeper.asked.insert(name, attempts.wanted_key().clone());
            }
        }
    }

    /// A process for a wallpaper is started now.
    pub(super) fn desktop_is_tried(&mut self) {
        let Some(keeper) = &mut self.desktop_keeper else {
            return;
        };
        keeper.trial = match keeper.trial {
            // One minute for all that starts in it. Held wallpapers are let go
            // by a minute of their own.
            shows @ Trial::Shows(_) if keeper.guard.held.is_none() => shows,
            _ => Trial::Launched(Instant::now()),
        };
        if keeper.guard.launch(&keeper.here) {
            self.save_desktop_guard();
        }
    }

    /// Follows the minute that the desktop has to last with a wallpaper, and a
    /// display server that a wrapper started again after a crash.
    pub(super) fn observe_the_desktop(&mut self, now: Instant) {
        let away = self.launches_wait_for_display();
        let Some(keeper) = &self.desktop_keeper else {
            return;
        };
        if away {
            if let Some(keeper) = &mut self.desktop_keeper {
                keeper.lost = true;
            }
            return;
        }
        if keeper.trial == Trial::Over && !keeper.lost {
            return;
        }
        let shown: BTreeSet<String> = self
            .enabled
            .iter()
            .filter(|name| {
                self.output_running(name)
                    && self.attempts.get(*name).is_some_and(Attempts::has_shown)
            })
            .cloned()
            .collect();
        let asked: BTreeSet<String> = shown
            .iter()
            .filter(|name| self.started_by_a_person(name))
            .cloned()
            .collect();
        let Some(keeper) = &mut self.desktop_keeper else {
            return;
        };
        let changed = if std::mem::take(&mut keeper.lost) {
            // The session goes on without the server that wallpapers were
            // shown on: only a crash is answered with another one.
            keeper.asked.clear();
            #[cfg(target_os = "linux")]
            {
                keeper.here = DesktopId::current();
                keeper.witness = wlr_platform::DisplayWitness::of_session().map(Into::into);
            }
            keeper.judge(|| DesktopEnd::Crashed)
        } else {
            let over = |since: Instant| now.saturating_duration_since(since) >= STABLE_RUN;
            match keeper.trial {
                Trial::Launched(_) if !shown.is_empty() => {
                    keeper.trial = Trial::Shows(now);
                    false
                }
                Trial::Launched(since) if over(since) => {
                    keeper.trial = Trial::Over;
                    keeper.inherited = false;
                    keeper.guard.drop_trial()
                }
                Trial::Shows(since) if over(since) => {
                    keeper.trial = Trial::Over;
                    keeper.inherited = false;
                    keeper.guard.lasted(&asked, &self.enabled)
                }
                _ => false,
            }
        };
        if changed {
            self.save_desktop_guard();
        }
    }

    fn save_desktop_guard(&self) {
        let (Some(keeper), Some(memory)) = (&self.desktop_keeper, &self.memory) else {
            return;
        };
        match keeper.guard.encode() {
            Ok(bytes) => memory.save_desktop(bytes),
            Err(error) => eprintln!("manager: saving the record of the desktop: {error:#}"),
        }
    }
}

#[cfg(target_os = "linux")]
impl Server {
    /// The answer is read by [`Self::judge_the_desktop`]: the service stops
    /// meanwhile, and a desktop that crashes does so without waiting for it.
    pub(super) fn ask_the_desktop(&self) -> Option<wlr_platform::DisplayQuestion> {
        Some(self.desktop_keeper.as_ref()?.witness.as_ref()?.ask())
    }

    /// The service leaves the desktop. Without an answer by `deadline` nothing
    /// is known about it.
    pub(super) fn judge_the_desktop(
        &mut self,
        question: Option<wlr_platform::DisplayQuestion>,
        deadline: Instant,
    ) {
        let Some(keeper) = &mut self.desktop_keeper else {
            return;
        };
        let changed = keeper.judge(|| {
            question.map_or(DesktopEnd::Unknown, |question| {
                question.answer(deadline.min(Instant::now() + LAST_WORD))
            })
        });
        if changed {
            self.save_desktop_guard();
        }
    }
}

#[cfg(test)]
impl DesktopKeeper {
    pub(super) fn for_test(held: bool) -> Self {
        let mut guard = DesktopGuard::default();
        if held {
            guard.add(LIMIT);
        }
        Self::new(guard, DesktopId::for_test(9), Instant::now()).0
    }

    pub(super) fn trial_is_over(&self) -> bool {
        self.guard.trial.is_none() && self.trial == Trial::Over
    }
}

/// Nothing opens a [`DesktopKeeper`] elsewhere.
#[cfg(not(target_os = "linux"))]
impl Server {
    pub(super) fn ask_the_desktop(&self) -> Option<std::convert::Infallible> {
        None
    }

    pub(super) fn judge_the_desktop(
        &mut self,
        _question: Option<std::convert::Infallible>,
        _deadline: Instant,
    ) {
    }
}

/// How long the end of the service waits, after everything has stopped, for a
/// display server that gave no sign of life: one that ends closes its socket
/// first and can take a second more. The next session waits for it as well.
#[cfg(target_os = "linux")]
const LAST_WORD: Duration = Duration::from_secs(3);

#[cfg(test)]
#[path = "../tests/manager/desktop_guard.rs"]
mod tests;
