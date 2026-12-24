//! Manager status and desktop outputs merged into one view per monitor.

use wlr_control::protocol::{
    Assignment, FpsMode, OutputInfo, OutputStatus, PowerState, Problem, RestartState, Stage, Status,
};

use crate::{
    errors::ErrorKey,
    problem::{self, Shown},
};

/// How a monitor's state should look at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// No wallpaper, nothing happening.
    Idle,
    /// Preparing, activating or stopping.
    Busy,
    /// Showing a wallpaper.
    Active,
    /// Paused (manually or by the desktop policy).
    Paused,
    /// Waiting for the output or disconnected.
    Warning,
    /// Failed or needs recovery.
    Error,
}

/// Whether a display process presents (or is about to present) on an output
/// in this stage. Only then does the manager report a `power` effect: its
/// absence means there is nothing to show, not "running at full rate".
pub fn presents(stage: Stage) -> bool {
    matches!(stage, Stage::Prepared | Stage::Activating | Stage::Active)
}

/// Whether the manager starts the failed wallpaper of this output again by
/// itself: its process still ends, the pause before the next attempt runs, or
/// the attempt has begun and shows nothing yet. There is nothing for the user
/// to do; once the manager gives up, the restart is `blocked` or `exhausted`.
pub fn restarts_itself(output: &OutputStatus) -> bool {
    let Some(restart) = output.process.as_ref().and_then(|p| p.restart.as_ref()) else {
        return false;
    };
    match restart.state {
        RestartState::Retiring | RestartState::Waiting => output.stage == Stage::Failed,
        RestartState::Restarted => starts(output.stage),
        RestartState::Exhausted | RestartState::Blocked => false,
    }
}

/// Whether the wallpaper of this output failed and only a person can start it
/// again. The manager stops one that would only fail again: its process is
/// ended, so the stage is `stopped`, but nobody asked for that. Stopped by a
/// person it is not `enabled`; an unplugged monitor has nothing to show.
pub fn failed(output: &OutputStatus) -> bool {
    match output.stage {
        Stage::Failed => !restarts_itself(output),
        Stage::RecoveryRequired => true,
        Stage::Stopped => {
            let restart = output.process.as_ref().and_then(|p| p.restart.as_ref());
            let given_up = restart.is_some_and(|r| r.state == RestartState::Blocked);
            output.connected
                && output.enabled
                && output.desired.is_some()
                && (given_up || output.last_failure.is_some())
        }
        _ => false,
    }
}

/// The stages from the start of a wallpaper to its first frame.
fn starts(stage: Stage) -> bool {
    matches!(
        stage,
        Stage::PreparingContent | Stage::Preparing | Stage::Prepared | Stage::Activating
    )
}

/// What the assigned outputs do now — the "showing N of M" of the tray and the
/// monitors page. A monitor that is not connected (`waiting-for-output`) is
/// neither showing nor counted against the showing ones: it waits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// Outputs with an assignment.
    pub assigned: usize,
    /// Outputs showing their wallpaper (stage `active`).
    pub showing: usize,
    /// Outputs starting up (`preparing-content` … `activating`).
    pub starting: usize,
    /// Assigned outputs whose monitor is absent (`waiting-for-output`).
    pub waiting: Vec<String>,
    /// Assigned outputs without a display process (`stopped`).
    pub stopped: usize,
    /// Every assigned output that could show is paused manually.
    pub all_paused: bool,
    /// Assigned outputs whose display process is stopping for good
    /// (`retiring` without a `transition`: a rebuild counts as starting).
    pub stopping: usize,
    /// Assigned outputs whose wallpaper failed and does not start again by
    /// itself ([`failed`]), those in `recovery` apart.
    pub failed: usize,
    /// The ones among them whose process is gone (`stopped`): they are started,
    /// the others recovered.
    pub failed_stopped: Vec<String>,
    /// Assigned outputs whose wallpaper failed and is about to start again
    /// ([`restarts_itself`]).
    pub restarting: usize,
    /// Assigned outputs that wait for an explicit `recover` (`recovery-required`).
    pub recovery: usize,
}

/// The state line under the "Monitors" title: what the assigned monitors
/// that are present do, the most pressing first. "Starting" only while some
/// output prepares or activates (or is rebuilt), never for a failed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Headline {
    /// No assignment, or every assigned monitor is unplugged.
    None,
    /// Some output waits for `recover` (with a "Recover" button).
    NeedsRecovery,
    /// Some output failed (with a "Recover" button).
    Failed,
    /// Some output shows its wallpaper: "running N of M".
    Running,
    /// Outputs prepare or activate, none shows yet.
    Starting,
    /// Failed wallpapers are about to start again by themselves, none shows.
    Restarting,
    /// Outputs stop, none shows.
    Stopping,
    /// Every present assigned output is stopped.
    Stopped,
}

impl Activity {
    /// The activity of the outputs in a status snapshot.
    pub fn of(outputs: &[OutputStatus]) -> Self {
        let assigned: Vec<&OutputStatus> = outputs.iter().filter(|o| o.desired.is_some()).collect();
        let count = |stages: &[Stage]| {
            assigned
                .iter()
                .filter(|o| stages.contains(&o.stage))
                .count()
        };
        let pausable: Vec<&&OutputStatus> = assigned
            .iter()
            .filter(|o| !matches!(o.stage, Stage::Stopped | Stage::WaitingForOutput))
            .collect();
        let restarting = assigned.iter().filter(|o| restarts_itself(o)).count();
        let rebuilt = |o: &&&OutputStatus| o.transition.is_some() && o.stage == Stage::Retiring;
        Self {
            assigned: assigned.len(),
            showing: count(&[Stage::Active]),
            starting: assigned
                .iter()
                .filter(|o| starts(o.stage) && !restarts_itself(o))
                .count()
                + assigned.iter().filter(rebuilt).count(),
            stopping: count(&[Stage::Retiring]) - assigned.iter().filter(rebuilt).count(),
            failed: assigned
                .iter()
                .filter(|o| o.stage != Stage::RecoveryRequired && failed(o))
                .count(),
            failed_stopped: assigned
                .iter()
                .filter(|o| o.stage == Stage::Stopped && failed(o))
                .map(|o| o.name.clone())
                .collect(),
            restarting,
            recovery: count(&[Stage::RecoveryRequired]),
            waiting: assigned
                .iter()
                .filter(|o| o.stage == Stage::WaitingForOutput)
                .map(|o| o.name.clone())
                .collect(),
            stopped: count(&[Stage::Stopped]),
            all_paused: !pausable.is_empty() && pausable.iter().all(|o| o.paused.manual),
        }
    }

    /// Assigned outputs whose monitor is present: the "M" of "showing N of M".
    pub fn present(&self) -> usize {
        self.assigned - self.waiting.len()
    }

    /// The state line under the "Monitors" title.
    pub fn headline(&self) -> Headline {
        if self.present() == 0 {
            Headline::None
        } else if self.recovery > 0 {
            Headline::NeedsRecovery
        } else if self.failed > 0 {
            Headline::Failed
        } else if self.showing > 0 {
            Headline::Running
        } else if self.starting > 0 {
            Headline::Starting
        } else if self.restarting > 0 {
            Headline::Restarting
        } else if self.stopping > 0 {
            Headline::Stopping
        } else {
            Headline::Stopped
        }
    }

    /// Whether `recover` has a failed output to act on.
    pub fn can_recover(&self) -> bool {
        self.recovery > 0 || self.failed > self.failed_stopped.len()
    }

    /// Assigned outputs not stopped (waiting ones included): what `stop` ends.
    pub fn live(&self) -> usize {
        self.assigned - self.stopped
    }

    /// Whether `pause` / `resume` has anything to act on: a live output whose
    /// monitor is present.
    pub fn can_pause(&self) -> bool {
        self.live() > self.waiting.len()
    }
}

/// One monitor: what the desktop reports and what the manager does with it.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputView {
    /// Output name (`DP-1`).
    pub name: String,
    /// Desktop information while the output is connected.
    pub info: Option<OutputInfo>,
    /// Manager state, if it knows the output.
    pub status: Option<OutputStatus>,
}

impl OutputView {
    /// Whether the desktop currently has this output.
    pub fn is_connected(&self) -> bool {
        self.status
            .as_ref()
            .map_or(self.info.is_some(), |status| status.connected)
    }

    /// The geometry for the map, using the status mode until list-outputs
    /// supplies the position of a newly connected monitor.
    pub fn map_info(&self) -> Option<OutputInfo> {
        if !self.is_connected() {
            return None;
        }
        self.info.clone().or_else(|| {
            let status = self.status.as_ref()?;
            Some(OutputInfo {
                name: self.name.clone(),
                description: status.description.clone(),
                make: status.make.clone(),
                model: status.model.clone(),
                logical: None,
                physical: status.physical,
                scale: 1.0,
                refresh_mhz: status.refresh_mhz,
                transform: wlr_control::protocol::Transform::Normal,
            })
        })
    }

    /// The desired assignment, if any.
    pub fn desired(&self) -> Option<&Assignment> {
        self.status
            .as_ref()
            .and_then(|status| status.desired.as_ref())
    }

    /// Lifecycle stage; `Stopped` when the manager does not know the output.
    pub fn stage(&self) -> Stage {
        self.status
            .as_ref()
            .map_or(Stage::Stopped, |status| status.stage)
    }

    /// Whether the output is paused manually.
    pub fn is_paused_manually(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.paused.manual)
    }

    /// Whether the output is paused by the desktop policy.
    pub fn is_paused_automatically(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.paused.automatic)
    }

    /// What the power policies do to the output now; `None` while nothing is
    /// presented. A power effect reported for a stage without a presenting
    /// process is ignored.
    pub fn power(&self) -> Option<&PowerState> {
        self.status
            .as_ref()
            .filter(|status| presents(status.stage))
            .and_then(|status| status.power.as_ref())
    }

    /// Whether the manager is restarting what shows on this output (its
    /// `transition`). Its controls wait meanwhile.
    pub fn reconfiguring(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.transition.is_some())
    }

    /// Whether the failed wallpaper starts again by itself ([`restarts_itself`]).
    /// Unlike [`Self::reconfiguring`], the controls stay: the pause before an
    /// attempt can be long, and another wallpaper may be chosen meanwhile.
    pub fn restarts_itself(&self) -> bool {
        self.status.as_ref().is_some_and(restarts_itself)
    }

    /// Whether the wallpaper failed and waits for a person ([`failed`]).
    pub fn failed(&self) -> bool {
        self.status.as_ref().is_some_and(failed)
    }

    /// The overall tone for status chips.
    pub fn tone(&self) -> Tone {
        if self.failed() {
            return Tone::Error;
        }
        match self.stage() {
            // It starts again by itself.
            Stage::Failed | Stage::RecoveryRequired => Tone::Busy,
            _ if self.reconfiguring() => Tone::Busy,
            _ if self.desired().is_some() && !self.is_connected() => Tone::Warning,
            Stage::WaitingForOutput => Tone::Warning,
            Stage::PreparingContent
            | Stage::Preparing
            | Stage::Prepared
            | Stage::Activating
            | Stage::Retiring => Tone::Busy,
            Stage::Active if self.is_paused_manually() || self.is_paused_automatically() => {
                Tone::Paused
            }
            Stage::Active => Tone::Active,
            Stage::Stopped => Tone::Idle,
        }
    }

    /// The problem requiring recovery, if present, or the last failure.
    pub fn problem(&self) -> Option<&Problem> {
        let status = self.status.as_ref()?;
        status.recovery.as_ref().or(status.last_failure.as_ref())
    }

    /// Which localized text explains [`Self::problem`] ([`ErrorKey::None`] without one).
    pub fn error_key(&self) -> ErrorKey {
        self.problem()
            .map_or(ErrorKey::None, |problem| problem::key(&problem.code))
    }

    /// The localized text key and diagnostic for the monitor problem callout.
    pub fn problem_shown(&self) -> Option<Shown> {
        self.problem().map(problem::shown)
    }

    /// Refresh rate in hertz, if reported.
    pub fn refresh_hz(&self) -> Option<f64> {
        self.refresh_mhz().map(hz)
    }

    /// Refresh rate in millihertz, if reported; for a disconnected monitor
    /// the last one the manager saw.
    pub fn refresh_mhz(&self) -> Option<u32> {
        self.info
            .as_ref()
            .and_then(|info| info.refresh_mhz)
            .or_else(|| self.status.as_ref().and_then(|s| s.refresh_mhz))
    }

    /// Frames per second the display process presents now (`applied_hz`);
    /// `None` until it reports (not running, waiting).
    pub fn applied_hz(&self) -> Option<f64> {
        self.status.as_ref().and_then(|status| status.applied_hz)
    }

    /// Human-readable monitor name: description, else make and model.
    pub fn title(&self) -> String {
        // A disconnected monitor: what the manager last saw of it.
        let (description, make, model) = match (&self.info, &self.status) {
            (Some(info), _) => (&info.description, &info.make, &info.model),
            (None, Some(status)) => (&status.description, &status.make, &status.model),
            (None, None) => return String::new(),
        };
        if let Some(description) = description
            .as_deref()
            .map(|d| monitor_description(d, &self.name))
            .filter(|d| !d.is_empty())
        {
            return description;
        }
        [make.as_deref(), model.as_deref()]
            .into_iter()
            .flatten()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A compositor's output description without the connector name it repeats
/// (`Samsung Display Corp. ATNA40HQ05-0  - eDP-1` → `Samsung Display Corp.
/// ATNA40HQ05-0`, `BOE 0x0BCA (eDP-1)` → `BOE 0x0BCA`) and with single spaces.
fn monitor_description(description: &str, name: &str) -> String {
    let collapsed = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed
        .strip_suffix(&format!("({name})"))
        .or_else(|| collapsed.strip_suffix(name))
        .map_or(collapsed.as_str(), |rest| {
            rest.trim_end()
                .trim_end_matches(['-', '–', '—', ','])
                .trim_end()
        });
    trimmed.to_owned()
}

/// One view per output: desktop outputs in compositor order, then outputs only
/// the manager knows (assigned but disconnected).
pub fn merge(outputs: &[OutputInfo], status: Option<&Status>) -> Vec<OutputView> {
    let statuses: &[OutputStatus] = status.map_or(&[], |s| &s.outputs);
    let mut views: Vec<OutputView> = outputs
        .iter()
        .map(|info| OutputView {
            name: info.name.clone(),
            info: Some(info.clone()),
            status: statuses.iter().find(|s| s.name == info.name).cloned(),
        })
        .collect();
    for status in statuses {
        if !views.iter().any(|view| view.name == status.name) {
            views.push(OutputView {
                name: status.name.clone(),
                info: None,
                status: Some(status.clone()),
            });
        }
    }
    views
}

/// Whether the connected set changed between status snapshots.
pub fn connections_changed(previous: Option<&Status>, current: &Status) -> bool {
    let Some(previous) = previous else {
        return false;
    };
    let connected =
        |status: &Status, name: &str| status.outputs.iter().any(|o| o.name == name && o.connected);
    [(previous, current), (current, previous)]
        .into_iter()
        .any(|(before, after)| {
            before
                .outputs
                .iter()
                .any(|o| o.connected && !connected(after, &o.name))
        })
}

/// Hertz of a refresh rate in millihertz.
fn hz(refresh_mhz: u32) -> f64 {
    f64::from(refresh_mhz) / 1000.0
}

/// The refresh assumed while a monitor reports none (the engine spaces
/// divisor frames n / 60 s then).
const FALLBACK_REFRESH_MHZ: u32 = 60_000;

/// The divisor whose rate `refresh / n` is closest to `fps`, used when switching
/// on «In step with the monitor» (decision `gui/protocol-2-monitors-page`).
pub fn divisor_for(fps: u32, refresh_mhz: Option<u32>) -> u32 {
    let refresh = hz(refresh_mhz
        .filter(|mhz| *mhz > 0)
        .unwrap_or(FALLBACK_REFRESH_MHZ));
    let fps = f64::from(crate::limits::clamp_fps(fps));
    (1..=wlr_control::fps::RefreshDivisor::MAX)
        .min_by(|a, b| {
            let off = |n: &u32| (refresh / f64::from(*n) - fps).abs();
            off(a).total_cmp(&off(b))
        })
        .unwrap_or(1)
}

/// The cap used when switching off «In step with the monitor»:
/// `refresh / n`, rounded, in the fps range.
pub fn fps_for(divisor: u32, refresh_mhz: Option<u32>) -> u32 {
    let refresh = hz(refresh_mhz
        .filter(|mhz| *mhz > 0)
        .unwrap_or(FALLBACK_REFRESH_MHZ));
    let divisor = divisor.clamp(1, wlr_control::fps::RefreshDivisor::MAX);
    // A few hundred at most.
    crate::limits::clamp_fps((refresh / f64::from(divisor)).round() as u32)
}

/// The frame-rate slider shows «as fast as the monitor» for `÷1` and for a cap
/// at or above the refresh rate; otherwise it shows frames per second (`÷n` while a
/// divisor's refresh is unknown).
pub fn fps_label(mode: &FpsMode, fps: u32, divisor: u32, refresh_mhz: Option<u32>) -> String {
    let refresh = refresh_mhz.filter(|mhz| *mhz > 0);
    match mode {
        FpsMode::RefreshDivisor if divisor <= 1 => crate::tr!("as fast as the monitor").to_owned(),
        FpsMode::RefreshDivisor => match refresh {
            Some(mhz) => crate::tr!("{} fps", (hz(mhz) / f64::from(divisor)).round()),
            None => format!("÷{divisor}"),
        },
        FpsMode::Cap if cap_at_refresh(fps, refresh) => {
            crate::tr!("as fast as the monitor").to_owned()
        }
        FpsMode::Cap => crate::tr!("{} fps", fps),
    }
}

/// Frames per second the engine will present with these settings on a
/// monitor refreshing at `refresh_mhz` — the prognosis shown before the
/// display process reports `applied_hz`. The arithmetic is the engine's
/// (`wlr_control::fps::cap_rate`): a cap is the exact average rate, never above
/// the refresh (cap 60 on 144 Hz gives 60, cap 200 on 144 Hz gives 144); a
/// refresh within 0.5 % above the cap counts as the cap.
pub fn expected_fps(mode: FpsMode, fps: u32, divisor: u32, refresh_mhz: Option<u32>) -> f64 {
    let fps = crate::limits::clamp_fps(fps);
    let divisor = divisor.clamp(1, wlr_control::fps::RefreshDivisor::MAX);
    match (mode, refresh_mhz.filter(|mhz| *mhz > 0)) {
        (FpsMode::Cap, Some(mhz)) => wlr_control::fps::cap_rate(mhz, fps),
        (FpsMode::RefreshDivisor, Some(mhz)) => hz(mhz) / f64::from(divisor),
        // The engine spaces divisor frames n / 60 s while the refresh is unknown.
        (FpsMode::RefreshDivisor, None) => 60.0 / f64::from(divisor),
        // Use the configured cap while the refresh is unknown.
        (FpsMode::Cap, None) => f64::from(fps),
    }
}

/// Whether a cap of `fps` on a monitor at `refresh_mhz` paces unevenly: it is
/// not a whole number of refreshes, so a frame is held now one, now another
/// number of refreshes (`wlr_control::fps::cap_divisor` is `None`). Unknown
/// refresh: not said.
pub fn uneven_cap(fps: u32, refresh_mhz: Option<u32>) -> bool {
    refresh_mhz.filter(|mhz| *mhz > 0).is_some_and(|mhz| {
        wlr_control::fps::cap_divisor(mhz, crate::limits::clamp_fps(fps)).is_none()
    })
}

/// Whether a cap of `fps` reaches the monitor's refresh (`fps` ≥ refresh):
/// the cap then shows every refresh — «as fast as the monitor».
pub fn cap_at_refresh(fps: u32, refresh_mhz: Option<u32>) -> bool {
    refresh_mhz.filter(|mhz| *mhz > 0).is_some_and(|mhz| {
        wlr_control::fps::cap_divisor(mhz, crate::limits::clamp_fps(fps)) == Some(1)
    })
}

#[cfg(test)]
mod tests {
    use wlr_control::protocol::{LogicalGeometry, PauseState, PowerEffect, ProblemCode, Transform};

    use super::*;

    fn info(name: &str) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            description: None,
            make: Some("Dell".into()),
            model: Some("U2720Q".into()),
            logical: Some(LogicalGeometry {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }),
            physical: None,
            scale: 1.0,
            refresh_mhz: Some(143_998),
            transform: Transform::Normal,
        }
    }

    fn output_status(name: &str, stage: Stage) -> OutputStatus {
        OutputStatus {
            last_rejected: None,
            audio: None,
            name: name.into(),
            connected: stage != Stage::WaitingForOutput,
            stage,
            enabled: true,
            paused: PauseState::default(),
            confirmed: None,
            desired: Some(Assignment::new(name, "/w/a")),
            last_failure: None,
            recovery: None,
            generation: None,
            power: None,
            applied_interval_ms: None,
            applied_hz: None,
            transition: None,
            ..Default::default()
        }
    }

    fn status(outputs: Vec<OutputStatus>) -> Status {
        Status {
            outputs,
            ..crate::test_support::empty_status()
        }
    }

    #[test]
    fn merges_desktop_and_manager_outputs() {
        let mut paused = output_status("DP-1", Stage::Active);
        paused.paused.automatic = true;
        let mut failed = output_status("HDMI-A-1", Stage::Failed);
        failed.last_failure = Some(Problem::new(ProblemCode::ProcessExited, "boom"));
        let gone = output_status("DP-9", Stage::WaitingForOutput);
        let st = status(vec![paused, failed, gone]);
        let views = merge(&[info("DP-1"), info("HDMI-A-1"), info("eDP-1")], Some(&st));
        let names: Vec<&str> = views.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["DP-1", "HDMI-A-1", "eDP-1", "DP-9"]);
        assert_eq!(views[0].tone(), Tone::Paused);
        assert_eq!(views[1].tone(), Tone::Error);
        assert_eq!(
            views[1].problem(),
            Some(&Problem::new(ProblemCode::ProcessExited, "boom"))
        );
        assert_eq!(views[2].tone(), Tone::Idle);
        assert_eq!(views[3].tone(), Tone::Warning);
        assert!(!views[3].is_connected());
        assert_eq!(views[0].title(), "Dell U2720Q");
        assert_eq!(views[0].refresh_hz(), Some(143.998));
    }

    #[test]
    fn hotplug_updates_the_map_and_forget_confirmation_with_a_stale_output_list() {
        use crate::{layout, multi_edit::ForgetConfirm};

        let cached = [info("DP-1")];
        let connected = status(vec![output_status("DP-1", Stage::Active)]);
        let disconnected = status(vec![output_status("DP-1", Stage::WaitingForOutput)]);
        assert!(connections_changed(Some(&connected), &disconnected));
        let unplugged = merge(&cached, Some(&disconnected));
        assert!(!unplugged[0].is_connected());
        assert!(unplugged[0].desired().is_some());
        let map = layout::connected_map(&[unplugged[0].map_info()], 100.0, 100.0, 0.0);
        assert_eq!(map[0].width, 0.0);
        let mut forget = ForgetConfirm::default();
        let asked = [(unplugged[0].name.clone(), unplugged[0].is_connected())];
        assert!(forget.ask(&asked).unwrap().is_some());

        assert!(connections_changed(Some(&disconnected), &connected));
        let plugged = merge(&[], Some(&connected));
        assert!(plugged[0].is_connected());
        let map = layout::connected_map(&[plugged[0].map_info()], 100.0, 100.0, 0.0);
        assert!(map[0].width > 0.0);
        let result = forget.confirm(|name| {
            plugged
                .iter()
                .any(|view| view.name == name && view.is_connected())
        });
        assert_eq!(result, Err(vec!["DP-1".to_owned()]));
    }

    #[test]
    fn status_rejects_an_unknown_fps_mode() {
        let st = status(vec![output_status("DP-1", Stage::Active)]);
        let mut wire = serde_json::to_value(st).unwrap();
        assert!(serde_json::from_value::<Status>(wire.clone()).is_ok());
        wire["outputs"][0]["desired"]["fps_mode"] = serde_json::json!("future-mode");
        assert!(serde_json::from_value::<Status>(wire).is_err());
    }

    fn power(effect: PowerEffect, cap: Option<u32>, reason: &str) -> PowerState {
        PowerState {
            effect,
            cap,
            reasons: vec![reason.into()],
            summary: reason.to_owned(),
        }
    }

    #[test]
    fn activity_counts_active_outputs_and_waits_for_absent_monitors() {
        // Live report: eDP-1 active, HDMI-A-1 unplugged (`waiting-for-output`)
        // was shown as "running 1 / 2".
        let edp = output_status("eDP-1", Stage::Active);
        let hdmi = output_status("HDMI-A-1", Stage::WaitingForOutput);
        let activity = Activity::of(&[edp.clone(), hdmi]);
        assert_eq!(activity.showing, 1);
        assert_eq!(activity.present(), 1, "the absent monitor is not counted");
        assert_eq!(activity.waiting, ["HDMI-A-1"]);
        assert!(activity.can_pause());
        assert_eq!(activity.live(), 2, "stop also ends the waiting assignment");

        let mut starting = output_status("DP-1", Stage::Preparing);
        starting.paused.manual = true;
        let idle = output_status("DP-2", Stage::Stopped);
        let unassigned = OutputStatus {
            last_rejected: None,
            desired: None,
            ..output_status("DP-3", Stage::Stopped)
        };
        let activity = Activity::of(&[starting, idle, unassigned]);
        assert_eq!(activity.assigned, 2);
        assert_eq!(activity.starting, 1);
        assert_eq!(activity.stopped, 1);
        assert_eq!(activity.showing, 0);
        assert!(
            activity.all_paused,
            "a stopped output is not asked to pause"
        );

        let all_stopped = Activity::of(&[output_status("A", Stage::Stopped)]);
        assert_eq!(all_stopped.live(), 0);
        assert!(!all_stopped.can_pause());
        assert!(!all_stopped.all_paused);

        let only_waiting = Activity::of(&[output_status("A", Stage::WaitingForOutput)]);
        assert!(!only_waiting.can_pause(), "nothing on screen to pause");
        assert!(!only_waiting.all_paused);
    }

    /// Every stage; the `match` keeps the list complete.
    fn all_stages() -> [Stage; 10] {
        let stages = [
            Stage::Stopped,
            Stage::WaitingForOutput,
            Stage::PreparingContent,
            Stage::Preparing,
            Stage::Prepared,
            Stage::Activating,
            Stage::Active,
            Stage::Retiring,
            Stage::Failed,
            Stage::RecoveryRequired,
        ];
        for stage in stages {
            match stage {
                Stage::Stopped
                | Stage::WaitingForOutput
                | Stage::PreparingContent
                | Stage::Preparing
                | Stage::Prepared
                | Stage::Activating
                | Stage::Active
                | Stage::Retiring
                | Stage::Failed
                | Stage::RecoveryRequired => {}
            }
        }
        stages
    }

    #[test]
    fn the_headline_of_one_monitor_follows_its_stage() {
        for stage in all_stages() {
            let expected = match stage {
                Stage::Stopped => Headline::Stopped,
                Stage::WaitingForOutput => Headline::None,
                Stage::PreparingContent
                | Stage::Preparing
                | Stage::Prepared
                | Stage::Activating => Headline::Starting,
                Stage::Active => Headline::Running,
                Stage::Retiring => Headline::Stopping,
                Stage::Failed => Headline::Failed,
                Stage::RecoveryRequired => Headline::NeedsRecovery,
            };
            let activity = Activity::of(&[output_status("eDP-1", stage)]);
            assert_eq!(activity.headline(), expected, "{stage:?}");
        }
        let unassigned = OutputStatus {
            last_rejected: None,
            desired: None,
            ..output_status("eDP-1", Stage::Stopped)
        };
        assert_eq!(Activity::of(&[unassigned]).headline(), Headline::None);
        // A rebuild retires the old process on the way to a new one.
        let mut rebuilt = output_status("eDP-1", Stage::Retiring);
        rebuilt.transition = Some(wlr_control::protocol::Transition::Reconfiguring);
        assert_eq!(Activity::of(&[rebuilt]).headline(), Headline::Starting);
    }

    fn restarting(name: &str, stage: Stage, state: RestartState) -> OutputStatus {
        OutputStatus {
            process: Some(crate::test_support::restarting(state)),
            ..output_status(name, stage)
        }
    }

    #[test]
    fn a_wallpaper_that_starts_again_by_itself_is_not_a_failure() {
        for state in [RestartState::Retiring, RestartState::Waiting] {
            let output = restarting("DP-1", Stage::Failed, state);
            assert!(restarts_itself(&output), "{state:?}");
            assert_eq!(
                Activity::of(std::slice::from_ref(&output)).headline(),
                Headline::Restarting
            );
            let view = OutputView {
                name: "DP-1".into(),
                info: None,
                status: Some(output.clone()),
            };
            assert_eq!(view.tone(), Tone::Busy);
            assert!(!view.reconfiguring(), "the controls stay");
            // Others: a shown one keeps the count, a real failure comes first.
            let with = |other| Activity::of(&[output.clone(), other]).headline();
            assert_eq!(
                with(output_status("DP-2", Stage::Active)),
                Headline::Running
            );
            assert_eq!(with(output_status("DP-2", Stage::Failed)), Headline::Failed);
        }
        // The user has to decide, or the process already runs.
        for (stage, state) in [
            (Stage::RecoveryRequired, RestartState::Exhausted),
            (Stage::RecoveryRequired, RestartState::Blocked),
            (Stage::Failed, RestartState::Exhausted),
            (Stage::Failed, RestartState::Blocked),
            (Stage::Failed, RestartState::Restarted),
            (Stage::Preparing, RestartState::Exhausted),
            (Stage::Active, RestartState::Restarted),
        ] {
            assert!(
                !restarts_itself(&restarting("DP-1", stage, state)),
                "{stage:?} {state:?}"
            );
        }
        assert!(!restarts_itself(&output_status("DP-1", Stage::Failed)));
    }

    /// The label does not jump between the pause, the attempt and the next pause.
    #[test]
    fn an_attempt_that_has_begun_is_still_the_restart() {
        for stage in all_stages().into_iter().filter(|stage| starts(*stage)) {
            let output = restarting("DP-1", stage, RestartState::Restarted);
            assert!(restarts_itself(&output), "{stage:?}");
            let activity = Activity::of(&[output]);
            assert_eq!((activity.starting, activity.restarting), (0, 1));
            assert_eq!(activity.headline(), Headline::Restarting, "{stage:?}");
        }
        let first = Activity::of(&[output_status("DP-1", Stage::Preparing)]);
        assert_eq!(first.headline(), Headline::Starting);
    }

    /// A process that does not end in time: the manager doubts it, and says so.
    #[test]
    fn a_restart_that_the_manager_gives_up_becomes_a_failure() {
        for stage in [Stage::Failed, Stage::RecoveryRequired] {
            let view = |stage, state| OutputView {
                name: "DP-1".into(),
                info: None,
                status: Some(restarting("DP-1", stage, state)),
            };
            assert_eq!(
                view(Stage::Failed, RestartState::Retiring).tone(),
                Tone::Busy
            );
            let blocked = view(stage, RestartState::Blocked);
            assert_eq!(blocked.tone(), Tone::Error);
            assert!(!blocked.restarts_itself(), "the card has its button");
            let activity = Activity::of(&[blocked.status.clone().expect("status")]);
            assert!(matches!(
                activity.headline(),
                Headline::Failed | Headline::NeedsRecovery
            ));
        }
    }

    /// The manager stopped it: another start would only fail again.
    #[test]
    fn a_wallpaper_the_manager_stopped_is_a_failure_to_start_by_hand() {
        let card = |output: &OutputStatus| {
            let status = Some(output.clone());
            OutputView {
                name: "DP-1".into(),
                info: None,
                status,
            }
        };
        let given_up = restarting("DP-1", Stage::Stopped, RestartState::Blocked);
        assert!(card(&given_up).failed());
        assert_eq!(card(&given_up).tone(), Tone::Error);
        let running = output_status("DP-2", Stage::Active);
        let both = Activity::of(&[given_up.clone(), running]);
        assert_eq!(both.headline(), Headline::Failed);
        assert_eq!(both.failed_stopped, ["DP-1"]);
        assert!(!both.can_recover(), "there is nothing to recover");
        let and_another = Activity::of(&[given_up.clone(), output_status("DP-2", Stage::Failed)]);
        assert!(and_another.can_recover());

        let by_the_person = OutputStatus {
            enabled: false,
            ..given_up.clone()
        };
        let unplugged = OutputStatus {
            connected: false,
            ..given_up
        };
        for quiet in [by_the_person, unplugged] {
            assert!(!card(&quiet).failed());
            assert_ne!(card(&quiet).tone(), Tone::Error);
            assert_eq!(Activity::of(&[quiet]).headline(), Headline::Stopped);
        }
    }

    #[test]
    fn a_failure_outranks_what_the_other_monitors_do() {
        for other in all_stages() {
            let activity = Activity::of(&[
                output_status("eDP-1", Stage::RecoveryRequired),
                output_status("HDMI-A-1", other),
            ]);
            assert_eq!(activity.headline(), Headline::NeedsRecovery, "{other:?}");
            let activity = Activity::of(&[
                output_status("eDP-1", Stage::Failed),
                output_status("HDMI-A-1", other),
            ]);
            let expected = if other == Stage::RecoveryRequired {
                Headline::NeedsRecovery
            } else {
                Headline::Failed
            };
            assert_eq!(activity.headline(), expected, "{other:?}");
        }
        let mixed = Activity::of(&[
            output_status("eDP-1", Stage::Active),
            output_status("HDMI-A-1", Stage::Preparing),
            output_status("DP-1", Stage::WaitingForOutput),
        ]);
        assert_eq!(mixed.headline(), Headline::Running);
        let stopped_and_waiting = Activity::of(&[
            output_status("eDP-1", Stage::Stopped),
            output_status("DP-1", Stage::WaitingForOutput),
        ]);
        assert_eq!(stopped_and_waiting.headline(), Headline::Stopped);
    }

    #[test]
    fn the_recovery_problem_takes_precedence_over_the_last_failure() {
        let mut failed = output_status("eDP-1", Stage::Failed);
        failed.last_failure = Some(Problem::bare(ProblemCode::ProcessExited));
        let mut recovery = output_status("HDMI-A-1", Stage::RecoveryRequired);
        recovery.last_failure = Some(Problem::bare(ProblemCode::ScriptWorkerMissing));
        recovery.recovery = Some(Problem::bare(ProblemCode::CleanupUnconfirmed));
        let fine = output_status("DP-1", Stage::Active);
        let st = status(vec![failed, recovery, fine]);
        let views = merge(&[], Some(&st));
        assert_eq!(views[0].error_key(), ErrorKey::ProcessExited);
        assert_eq!(views[1].error_key(), ErrorKey::CleanupUnconfirmed);
        assert_eq!(views[2].error_key(), ErrorKey::None);
    }

    #[test]
    fn a_known_monitor_problem_keeps_its_key_in_both_failure_stages() {
        for stage in [Stage::Failed, Stage::RecoveryRequired] {
            let mut output = output_status("DP-1", stage);
            output.last_failure = Some(Problem::bare(ProblemCode::ScriptWorkerMissing));
            let view = OutputView {
                name: "DP-1".into(),
                info: None,
                status: Some(output),
            };
            assert_eq!(view.error_key(), ErrorKey::ScriptWorkerMissing, "{stage:?}");
        }
    }

    #[test]
    fn power_is_absent_without_a_presenting_process() {
        let mut active = output_status("eDP-1", Stage::Active);
        active.power = Some(power(PowerEffect::Cap, Some(30), "occluded"));
        let mut waiting = output_status("HDMI-A-1", Stage::WaitingForOutput);
        waiting.power = Some(power(PowerEffect::Cap, Some(30), "occluded"));
        let st = status(vec![active, waiting]);
        let views = merge(&[info("eDP-1")], Some(&st));
        assert_eq!(views[0].power().and_then(|p| p.cap), Some(30));
        assert_eq!(views[1].power(), None);
        assert!(presents(Stage::Prepared) && presents(Stage::Activating));
        for stage in [
            Stage::Stopped,
            Stage::WaitingForOutput,
            Stage::PreparingContent,
            Stage::Preparing,
            Stage::Retiring,
            Stage::Failed,
            Stage::RecoveryRequired,
        ] {
            assert!(!presents(stage), "{stage:?}");
        }
    }

    #[test]
    fn monitor_titles_drop_the_repeated_connector() {
        assert_eq!(
            monitor_description("Samsung Display Corp. - ATNA40HQ05-0  - eDP-1", "eDP-1"),
            "Samsung Display Corp. - ATNA40HQ05-0"
        );
        assert_eq!(
            monitor_description("BOE 0x0BCA (eDP-1)", "eDP-1"),
            "BOE 0x0BCA"
        );
        assert_eq!(
            monitor_description("BOE 0x0BCA (laptop)", "eDP-1"),
            "BOE 0x0BCA (laptop)"
        );
        assert_eq!(monitor_description("eDP-1", "eDP-1"), "");
        let mut monitor = info("DP-1");
        monitor.description = Some("DP-1".into());
        let views = merge(&[monitor], None);
        assert_eq!(
            views[0].title(),
            "Dell U2720Q",
            "falls back to make and model"
        );
    }

    /// A monitor the manager knows but the desktop does not have now: in
    /// the list (not connected) with what the manager last saw of it, and a
    /// wallpaper applied to it goes into the one `set-assignment`.
    #[test]
    fn a_disconnected_monitor_is_listed_and_takes_an_assignment() {
        let mut gone = output_status("DP-2", Stage::WaitingForOutput);
        gone.connected = false;
        gone.description = Some("Samsung C27F390".into());
        gone.refresh_mhz = Some(60_000);
        let st = status(vec![output_status("eDP-1", Stage::Active), gone]);
        let views = merge(&[info("eDP-1")], Some(&st));
        let dp2 = views.iter().find(|v| v.name == "DP-2").expect("listed");
        assert!(!dp2.is_connected());
        assert_eq!(dp2.title(), "Samsung C27F390");
        assert_eq!(dp2.refresh_mhz(), Some(60_000));
        assert!(dp2.desired().is_some(), "its last wallpaper");
        let choice = crate::assign::ApplyChoice {
            project: "/w/new".into(),
            preset: None,
            dependencies: Vec::new(),
            assets: None,
            outputs: vec!["eDP-1".into(), "DP-2".into()],
            content: None,
        };
        let request = crate::assign::apply_request(Some(&st), &choice).expect("request");
        assert_eq!(
            crate::test_support::of(&request, "DP-2").project,
            std::path::PathBuf::from("/w/new")
        );
    }

    #[test]
    fn offline_shows_desktop_only() {
        let views = merge(&[info("eDP-1")], None);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].tone(), Tone::Idle);
    }

    #[test]
    fn expected_rates_use_the_engine_arithmetic() {
        // A cap is the exact average: 60 on 144 Hz is 60, not 48.
        assert_eq!(expected_fps(FpsMode::Cap, 60, 1, Some(144_000)), 60.0);
        assert_eq!(expected_fps(FpsMode::Cap, 100, 1, Some(144_000)), 100.0);
        assert_eq!(expected_fps(FpsMode::Cap, 200, 1, Some(144_000)), 144.0);
        // Live report: 144.001 Hz under a 144 cap is every refresh, not ÷2.
        assert_eq!(expected_fps(FpsMode::Cap, 144, 1, Some(144_001)), 144.001);
        assert_eq!(
            expected_fps(FpsMode::RefreshDivisor, 30, 2, Some(144_000)),
            72.0
        );
        assert_eq!(expected_fps(FpsMode::RefreshDivisor, 30, 3, None), 20.0);
        assert_eq!(
            expected_fps(FpsMode::Cap, 500, 1, None),
            f64::from(wlr_control::protocol::MAX_FPS)
        );
    }

    /// «In step with the monitor» on: the slider goes by `refresh / n`;
    /// off: any cap. ÷1 and a cap at or above the refresh read «as fast as the
    /// monitor»; a cap that is not a whole number of refreshes paces unevenly.
    #[test]
    fn the_frame_rate_slider_words_follow_the_monitor_rate() {
        const R144: Option<u32> = Some(144_000);
        // On: the divisor nearest to the cap; off: refresh / n.
        assert_eq!(divisor_for(72, R144), 2);
        assert_eq!(divisor_for(60, R144), 2, "72 is nearer to 60 than 48");
        assert_eq!(divisor_for(240, R144), 1);
        assert_eq!(fps_for(3, R144), 48);
        assert_eq!(fps_for(1, Some(59_951)), 60);
        assert_eq!(fps_for(2, None), 30, "unknown refresh: n / 60 s");
        // Words beside the slider.
        assert_eq!(
            fps_label(&FpsMode::RefreshDivisor, 30, 1, R144),
            "as fast as the monitor"
        );
        assert_eq!(fps_label(&FpsMode::RefreshDivisor, 30, 2, R144), "72 fps");
        assert_eq!(fps_label(&FpsMode::RefreshDivisor, 30, 3, None), "÷3");
        assert_eq!(
            fps_label(&FpsMode::Cap, 144, 1, R144),
            "as fast as the monitor"
        );
        assert_eq!(
            fps_label(&FpsMode::Cap, 200, 1, R144),
            "as fast as the monitor"
        );
        assert_eq!(fps_label(&FpsMode::Cap, 100, 1, R144), "100 fps");
        // Uneven pace: cap 100 on 144 Hz yes, 72 no, unknown refresh not said.
        assert!(uneven_cap(100, R144));
        assert!(!uneven_cap(72, R144));
        assert!(!uneven_cap(144, R144));
        assert!(!uneven_cap(100, None));
        assert_eq!(wlr_control::fps::cap_rate(144_000, 100), 100.0);
    }
}
