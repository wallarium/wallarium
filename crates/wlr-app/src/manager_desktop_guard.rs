//! Keeps wallpapers that bring the desktop down from locking a person in a
//! circle of login and crash (decision `manager/desktop-guard`).
//!
//! The circle belongs to the desktop, not to a monitor or a wallpaper: the
//! cause may as well be a video driver. So a login has one trial. The first
//! launch opens it and a minute of a living desktop closes it. A desktop that
//! ends during the trial adds to the score by how sure its crash is. From
//! [`LIMIT`] on the wallpapers are held: none starts without a command of a
//! person, and a monitor is let go by the minute its wallpaper then lasts, not
//! by the command.
//!
//! `desktop.json` lies next to `outputs.json`. An open trial is on the disk
//! before anything can go wrong: after a freeze there is nobody to write.

use std::collections::BTreeSet;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use wlr_control::protocol::valid_output_name;
use wlr_platform::DesktopEnd;

use crate::desktop_id::{DesktopId, Sameness};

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
    /// minute since.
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

    /// The desktop has lasted a minute with everything launched on it.
    /// `asked` are the monitors that show their wallpaper because a person
    /// asked for it, `wanted` all that are to show one.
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

    /// The desktop ended, or the service leaves it. `fresh`: a wallpaper was
    /// launched within the last minute, though the trial of the login is over.
    pub(crate) fn ended(&mut self, end: DesktopEnd, fresh: bool) -> bool {
        let tried = self.trial.take().is_some();
        let weight = match end {
            _ if !tried && !fresh => 0,
            DesktopEnd::Whole => 0,
            DesktopEnd::Crashed => CRASHED,
            DesktopEnd::Unknown => UNEXPLAINED,
        };
        self.add(weight);
        tried || weight > 0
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

#[cfg(test)]
#[path = "../tests/manager/desktop_guard.rs"]
mod tests;
