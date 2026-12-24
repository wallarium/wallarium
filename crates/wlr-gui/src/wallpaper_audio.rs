//! The "Sound" section of the wallpaper details panel (decision
//! `gui/wallpaper-sound-in-details-panel`): sound is a property of the
//! wallpaper, one volume, mute and "React to sound" for every monitor that
//! shows it.
//!
//! [`Sender`] paces the edits of one wallpaper's sound into
//! `set-wallpaper-audio` requests: at most one in flight, drags throttled,
//! later edits folded into one, `expected_audio` the last value the manager
//! confirmed. It is generic over the sound value, so it holds the protocol's
//! value whole (with the fields the window does not show). [`card`] tells
//! what the section shows. Neither knows Slint; the caller owns the timer.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use wlr_control::protocol::{
    AnalysisState, AudioMuteReason, AudioState, Inspect, Status, WallpaperAudio, WallpaperStatus,
};

use crate::{
    errors::ErrorKey,
    problem,
    sound::{self, SoundCard, Tone},
    tr,
};

/// The shortest gap between two sends while the slider is dragged.
pub const PREVIEW_INTERVAL: Duration = Duration::from_millis(120);

/// How an edit was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// The slider is being dragged: sends are throttled.
    Preview,
    /// The slider was released, a switch flipped or a key pressed: sent at
    /// once unless a request is in flight.
    Commit,
}

/// One `set-wallpaper-audio` to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Send<A> {
    /// The new sound.
    pub audio: A,
    /// `expected_audio`: the sound the manager last confirmed (`None` while
    /// it reported none).
    pub expected: Option<A>,
}

/// What the caller does after a step of the [`Sender`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step<A> {
    /// Send this request now.
    Send(Send<A>),
    /// Call [`Sender::tick`] at this moment.
    Wait(Instant),
    /// Nothing to do.
    Idle,
}

/// The manager's answer to a sent request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome<A> {
    /// Accepted (`applied` live or first-frame; `stored` when no monitor of
    /// the wallpaper is on, so the sound plays only once one is).
    Applied {
        /// `applied: stored`.
        stored: bool,
    },
    /// `conflict`: the sound changed elsewhere; the current one when the
    /// manager sent it.
    Conflict {
        /// The manager's current sound.
        current: Option<A>,
    },
    /// Any other failure (shown by the caller as a command failure).
    Failed,
}

/// The line that explains the last result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Note {
    /// Nothing to say.
    #[default]
    None,
    /// Saved, plays once the wallpaper is shown again (`applied: stored`).
    Stored,
    /// The sound changed elsewhere; the section shows the current one.
    Conflict,
}

impl Note {
    /// Its text; empty for [`Note::None`].
    pub fn text(self) -> String {
        match self {
            Self::None => String::new(),
            Self::Stored => tr!("Saved. It plays when the wallpaper is shown again.").to_owned(),
            Self::Conflict => tr!("Changed elsewhere; showing the current value.").to_owned(),
        }
    }
}

/// Edits of one wallpaper's sound on their way to the manager.
#[derive(Debug, Clone)]
pub struct Sender<A> {
    /// The sound the manager last confirmed: `expected_audio` of the next send.
    base: Option<A>,
    /// Sent, no reply yet.
    in_flight: Option<A>,
    /// Edited after the last send; sent when allowed.
    queued: Option<A>,
    /// When the last request went out (for [`PREVIEW_INTERVAL`]).
    last_sent: Option<Instant>,
    note: Note,
}

impl<A> Default for Sender<A> {
    fn default() -> Self {
        Self {
            base: None,
            in_flight: None,
            queued: None,
            last_sent: None,
            note: Note::None,
        }
    }
}

impl<A: Clone + PartialEq> Sender<A> {
    /// A sender whose manager value is `base`.
    pub fn new(base: Option<A>) -> Self {
        Self {
            base,
            ..Self::default()
        }
    }

    /// The sound the section shows: the newest edit, else the one in
    /// flight, else the confirmed one.
    pub fn shown(&self) -> Option<&A> {
        self.queued
            .as_ref()
            .or(self.in_flight.as_ref())
            .or(self.base.as_ref())
    }

    /// The sound the manager last confirmed.
    pub fn base(&self) -> Option<&A> {
        self.base.as_ref()
    }

    /// An edit is sent or waits to be sent.
    pub fn busy(&self) -> bool {
        self.in_flight.is_some() || self.queued.is_some()
    }

    /// The line about the last result.
    pub fn note(&self) -> Note {
        self.note
    }

    /// The user changed the sound to `value`.
    pub fn edit(&mut self, value: A, edit: Edit, now: Instant) -> Step<A> {
        if self.shown() == Some(&value) {
            return Step::Idle;
        }
        self.note = Note::None;
        self.queued = Some(value);
        if self.in_flight.is_some() {
            // Folded into one send after the reply.
            return Step::Idle;
        }
        match edit {
            Edit::Commit => self.send_queued(now),
            Edit::Preview => self.tick(now),
        }
    }

    /// The timer of a [`Step::Wait`] fired (or any time: it is idempotent).
    pub fn tick(&mut self, now: Instant) -> Step<A> {
        if self.in_flight.is_some() || self.queued.is_none() {
            return Step::Idle;
        }
        match self.last_sent.map(|last| last + PREVIEW_INTERVAL) {
            Some(due) if now < due => Step::Wait(due),
            _ => self.send_queued(now),
        }
    }

    /// The manager answered the request in flight.
    pub fn reply(&mut self, outcome: Outcome<A>, now: Instant) -> Step<A> {
        let Some(sent) = self.in_flight.take() else {
            return Step::Idle;
        };
        match outcome {
            Outcome::Applied { stored } => {
                self.base = Some(sent);
                if stored && self.queued.is_none() {
                    self.note = Note::Stored;
                }
                if self.queued.is_some() {
                    return self.send_queued(now);
                }
            }
            Outcome::Conflict { current } => {
                if current.is_some() {
                    self.base = current;
                }
                self.queued = None;
                self.note = Note::Conflict;
            }
            Outcome::Failed => {
                self.queued = None;
            }
        }
        Step::Idle
    }

    /// A status reported `current` as the wallpaper's sound. It moves the
    /// section only while nothing is in flight or waiting, so the slider
    /// does not jump under the hand.
    pub fn status(&mut self, current: Option<A>) {
        if !self.busy() {
            self.base = current;
        }
    }

    /// The connection is gone: nothing in flight will be answered.
    pub fn disconnected(&mut self) {
        self.in_flight = None;
        self.queued = None;
    }

    fn send_queued(&mut self, now: Instant) -> Step<A> {
        let Some(audio) = self.queued.take() else {
            return Step::Idle;
        };
        self.in_flight = Some(audio.clone());
        self.last_sent = Some(now);
        Step::Send(Send {
            audio,
            expected: self.base.clone(),
        })
    }
}

/// Where the edits of the section go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode<'a> {
    /// The wallpaper is assigned or has saved sound. Edits go to the manager
    /// at once.
    Live {
        /// Assigned monitors in name order, empty for an unassigned wallpaper.
        outputs: &'a [String],
    },
    /// The wallpaper is unassigned and has no saved sound. "Apply" sends
    /// the draft with the wallpaper.
    Draft,
    /// No manager: view only.
    Offline,
}

/// Playback health of the wallpaper's sound (`status.wallpapers[].sound`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Health {
    /// Plays, struggles or is off after failures; absent while not hosted.
    pub state: Option<AudioState>,
    /// Why desktop policy mutes it now.
    pub mute_reason: Option<AudioMuteReason>,
}

/// What the "Sound" section shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// The volume, mute and analysis controls take input.
    pub editable: bool,
    /// Where this sound plays and when changes apply.
    pub subtitle: String,
    /// Playback health; empty when there is nothing to say.
    pub health: String,
    /// Its colour.
    pub health_tone: Tone,
    /// "React to sound": the switch and the analysis line.
    pub analysis: SoundCard,
    /// The line about the last result.
    pub note: String,
}

/// The section for a wallpaper in `mode` with its sound `health`, the
/// analysis state of each monitor that shows it (`None` while unknown), its
/// `inspect` (when known), whether analysis is saved on and the last `note`.
pub fn card(
    mode: Mode<'_>,
    health: Option<&Health>,
    analysis: &[(&str, Option<&AnalysisState>)],
    inspect: Option<&Inspect>,
    analysis_on: bool,
    note: Note,
) -> Card {
    let (health, health_tone) = health.map_or((String::new(), Tone::Muted), health_line);
    Card {
        editable: !matches!(mode, Mode::Offline),
        subtitle: subtitle(mode),
        health,
        health_tone,
        analysis: analysis_card(analysis, inspect, !analysis_on),
        note: note.text(),
    }
}

/// The section shows the "no sound" icon.
pub fn silent(volume: u8, mute: bool) -> bool {
    mute || volume == 0
}

fn subtitle(mode: Mode<'_>) -> String {
    match mode {
        Mode::Live { outputs: [] } => {
            tr!("Saved for this wallpaper: it will play once the wallpaper is on a monitor.")
                .to_owned()
        }
        Mode::Live { outputs: [one] } => tr!("Plays on {}. Changes apply at once.", one),
        Mode::Live { outputs } => tr!(
            "One sound for every monitor with this wallpaper: {}. Changes apply at once.",
            outputs.join(", ")
        ),
        Mode::Draft => tr!("Applied together with the wallpaper.").to_owned(),
        Mode::Offline => tr!("View only: the wallpaper service is not running.").to_owned(),
    }
}

fn health_line(health: &Health) -> (String, Tone) {
    match (health.state, health.mute_reason) {
        (Some(AudioState::Disabled), _) => (
            problem::what(ErrorKey::AudioDisabled).to_owned(),
            Tone::Warning,
        ),
        (_, Some(AudioMuteReason::MutedByOtherApp)) => (
            tr!("Muted while another app plays sound").to_owned(),
            Tone::Muted,
        ),
        (Some(AudioState::Degraded), None) => {
            (tr!("Sound is recovering…").to_owned(), Tone::Warning)
        }
        (Some(AudioState::Ok) | None, None) => (String::new(), Tone::Muted),
    }
}

/// How alarming a tone is, for the line over several monitors.
fn rank(tone: Tone) -> u8 {
    match tone {
        Tone::Muted => 0,
        Tone::Active => 1,
        Tone::Warning => 2,
    }
}

fn analysis_card(
    analysis: &[(&str, Option<&AnalysisState>)],
    inspect: Option<&Inspect>,
    saved_off: bool,
) -> SoundCard {
    let known: Vec<(&str, &AnalysisState)> = analysis
        .iter()
        .filter_map(|(name, state)| state.map(|state| (*name, state)))
        .collect();
    let same = known.windows(2).all(|pair| pair[0].1 == pair[1].1);
    if same {
        return sound::card(inspect, known.first().map(|(_, state)| *state), saved_off);
    }
    // Different states: the switch as for an unknown state, the line per
    // monitor, unless the wallpaper reads no spectrum at all.
    let base = sound::card(inspect, None, saved_off);
    if !base.line.is_empty() {
        return base;
    }
    let lines: Vec<(String, Tone)> = known
        .iter()
        .map(|(name, state)| {
            let (line, tone) = sound::state_line(state);
            (format!("{name}: {line}"), tone)
        })
        .collect();
    let tone = lines
        .iter()
        .map(|(_, tone)| *tone)
        .max_by_key(|tone| rank(*tone))
        .unwrap_or(Tone::Muted);
    SoundCard {
        switch_enabled: base.switch_enabled,
        reactive: base.reactive,
        line: lines
            .into_iter()
            .map(|(line, _)| line)
            .collect::<Vec<_>>()
            .join(" · "),
        tone,
    }
}

/// The key of the wallpaper whose base project is `dir`
/// (`status.wallpapers[].key`): its canonical path, or `dir` itself when it
/// cannot be resolved (the manager then refuses it).
pub fn key_of(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned())
}

/// The record of the wallpaper `key` in `status`.
pub fn record<'a>(status: Option<&'a Status>, key: &Path) -> Option<&'a WallpaperStatus> {
    status?.wallpapers.iter().find(|w| w.key == key)
}

/// The monitors whose desired assignment shows the wallpaper `key`, on or
/// off, in name order (a preset's assignment names its base project).
pub fn outputs_of(status: Option<&Status>, key: &Path) -> Vec<String> {
    let Some(status) = status else {
        return Vec::new();
    };
    let mut outputs: Vec<String> = status
        .outputs
        .iter()
        .filter(|o| {
            o.desired
                .as_ref()
                .is_some_and(|a| a.project == key || key_of(&a.project) == key)
        })
        .map(|o| o.name.clone())
        .collect();
    outputs.sort();
    outputs
}

/// The playback health of a wallpaper record.
pub fn health_of(record: &WallpaperStatus) -> Option<Health> {
    record.sound.as_ref().map(|sound| Health {
        state: Some(sound.state),
        mute_reason: sound.mute_reason,
    })
}

/// `audio` with the volume, mute and analysis the section edits replaced;
/// the fields it does not show (sink, source) stay. Canonical, as the
/// manager compares it.
pub fn edited(audio: &WallpaperAudio, volume: u8, mute: bool, analysis: bool) -> WallpaperAudio {
    WallpaperAudio {
        volume: Some(volume.min(100)),
        mute: Some(mute),
        analysis: Some(analysis),
        ..audio.clone()
    }
    .canonical()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wlr_control::protocol::{AnalysisUnavailableCode, Support};

    use super::*;
    use crate::i18n::{Language, translate_in};

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    fn send(audio: u8, expected: Option<u8>) -> Step<u8> {
        Step::Send(Send { audio, expected })
    }

    #[test]
    fn a_commit_goes_at_once_with_the_confirmed_value_expected() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        assert_eq!(s.edit(40, Edit::Commit, t), send(40, Some(26)));
        assert_eq!(s.shown(), Some(&40));
        assert!(s.busy());
        assert_eq!(s.reply(Outcome::Applied { stored: false }, t), Step::Idle);
        assert_eq!(s.base(), Some(&40));
        assert!(!s.busy());
        assert_eq!(s.edit(50, Edit::Commit, at(t, 1)), send(50, Some(40)));
    }

    #[test]
    fn edits_during_a_request_fold_into_one_send_after_the_reply() {
        let t = Instant::now();
        let mut s = Sender::new(Some(0));
        assert_eq!(s.edit(10, Edit::Commit, t), send(10, Some(0)));
        assert_eq!(s.edit(20, Edit::Preview, at(t, 10)), Step::Idle);
        assert_eq!(s.edit(30, Edit::Commit, at(t, 20)), Step::Idle);
        assert_eq!(s.shown(), Some(&30), "the newest edit shows");
        // The reply confirms 10; the folded edit expects it.
        assert_eq!(
            s.reply(Outcome::Applied { stored: false }, at(t, 30)),
            send(30, Some(10))
        );
        assert_eq!(
            s.reply(Outcome::Applied { stored: false }, at(t, 40)),
            Step::Idle
        );
        assert_eq!(s.base(), Some(&30));
    }

    #[test]
    fn a_drag_is_throttled_and_the_timer_sends_the_last_value() {
        let t = Instant::now();
        let mut s = Sender::new(Some(0));
        assert_eq!(s.edit(5, Edit::Preview, t), send(5, Some(0)));
        s.reply(Outcome::Applied { stored: false }, at(t, 20));
        let due = t + PREVIEW_INTERVAL;
        assert_eq!(s.edit(8, Edit::Preview, at(t, 30)), Step::Wait(due));
        assert_eq!(s.edit(9, Edit::Preview, at(t, 60)), Step::Wait(due));
        assert_eq!(s.tick(at(t, 100)), Step::Wait(due), "too early");
        assert_eq!(s.tick(due), send(9, Some(5)));
        assert_eq!(s.tick(due), Step::Idle, "nothing left");
    }

    #[test]
    fn a_release_sends_at_once_even_inside_the_drag_interval() {
        let t = Instant::now();
        let mut s = Sender::new(Some(0));
        assert_eq!(s.edit(5, Edit::Preview, t), send(5, Some(0)));
        s.reply(Outcome::Applied { stored: false }, at(t, 10));
        assert_eq!(s.edit(7, Edit::Commit, at(t, 20)), send(7, Some(5)));
    }

    #[test]
    fn a_conflict_takes_the_current_value_and_drops_the_waiting_edit() {
        let audio = |volume| WallpaperAudio {
            volume: Some(volume),
            ..WallpaperAudio::default()
        };
        for current in [audio(77), WallpaperAudio::default()] {
            let t = Instant::now();
            let mut s = Sender::new(Some(audio(26)));
            assert!(matches!(s.edit(audio(40), Edit::Commit, t), Step::Send(_)));
            assert_eq!(s.edit(audio(60), Edit::Commit, at(t, 5)), Step::Idle);
            assert_eq!(
                s.reply(
                    Outcome::Conflict {
                        current: Some(current.clone()),
                    },
                    at(t, 10),
                ),
                Step::Idle
            );
            assert_eq!(s.shown(), Some(&current));
            assert_eq!(s.base(), Some(&current));
            assert_eq!(s.note(), Note::Conflict);
            assert!(!s.busy());
            assert_eq!(
                s.edit(audio(50), Edit::Commit, at(t, 20)),
                Step::Send(Send {
                    audio: audio(50),
                    expected: Some(current),
                })
            );
            assert_eq!(s.note(), Note::None);
        }
    }

    #[test]
    fn a_conflict_without_the_current_value_keeps_the_base() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        s.edit(40, Edit::Commit, t);
        s.reply(Outcome::Conflict { current: None }, t);
        assert_eq!(s.shown(), Some(&26));
    }

    #[test]
    fn a_failure_returns_the_section_to_the_confirmed_value() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        s.edit(40, Edit::Commit, t);
        s.edit(60, Edit::Commit, at(t, 5));
        assert_eq!(s.reply(Outcome::Failed, at(t, 10)), Step::Idle);
        assert_eq!(s.shown(), Some(&26));
        assert_eq!(s.note(), Note::None);
        assert!(!s.busy());
    }

    #[test]
    fn a_status_moves_the_section_only_at_rest() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        s.status(Some(30));
        assert_eq!(s.shown(), Some(&30), "at rest the status shows");
        s.edit(40, Edit::Commit, t);
        s.status(Some(77));
        assert_eq!(s.shown(), Some(&40), "the slider does not jump");
        assert_eq!(s.reply(Outcome::Applied { stored: false }, t), Step::Idle);
        assert_eq!(s.base(), Some(&40));
        s.status(Some(77));
        assert_eq!(s.shown(), Some(&77));
    }

    #[test]
    fn a_disconnect_drops_what_was_on_its_way() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        s.edit(40, Edit::Commit, t);
        s.edit(60, Edit::Commit, t);
        s.disconnected();
        assert!(!s.busy());
        assert_eq!(s.shown(), Some(&26));
        assert_eq!(s.reply(Outcome::Applied { stored: false }, t), Step::Idle);
        assert_eq!(s.base(), Some(&26), "a late reply changes nothing");
    }

    #[test]
    fn the_shown_value_is_not_sent_again() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        assert_eq!(s.edit(26, Edit::Commit, t), Step::Idle);
        s.edit(40, Edit::Commit, t);
        assert_eq!(s.edit(40, Edit::Commit, t), Step::Idle);
    }

    #[test]
    fn stored_is_noted_until_the_next_edit() {
        let t = Instant::now();
        let mut s = Sender::new(Some(26));
        s.edit(40, Edit::Commit, t);
        s.reply(Outcome::Applied { stored: true }, t);
        assert_eq!(s.note(), Note::Stored);
        assert_eq!(
            s.note().text(),
            "Saved. It plays when the wallpaper is shown again."
        );
        s.edit(50, Edit::Commit, at(t, 1));
        assert_eq!(s.note(), Note::None);
        assert_eq!(Note::None.text(), "");
        assert_eq!(
            Note::Conflict.text(),
            "Changed elsewhere; showing the current value."
        );
    }

    fn inspect(audio_reactive: Support) -> Inspect {
        let mut inspect: Inspect = serde_json::from_value(json!({
            "kind": "scene",
            "title": null,
            "verdict": {"type": "supported"},
            "properties": [],
            "preset": null,
            "capabilities": {
                "playback_rate": {"type": "unsupported", "code": "unsupported-wallpaper", "reason": ""},
                "audio": {"type": "supported"},
                "audio_reactive": {"type": "supported"},
                "pointer": {"type": "supported"},
                "shared": {"type": "supported"},
                "fit": {"type": "supported", "modes": ["cover", "contain", "stretch"]},
            },
        }))
        .expect("an inspect result");
        inspect.capabilities.audio_reactive = audio_reactive;
        inspect
    }

    fn plain(mode: Mode<'_>) -> Card {
        card(mode, None, &[], None, true, Note::None)
    }

    #[test]
    fn the_subtitle_tells_where_the_sound_plays_and_when_it_applies() {
        let one = ["eDP-1".to_owned()];
        let two = ["eDP-1".to_owned(), "HDMI-A-1".to_owned()];
        let live_one = plain(Mode::Live { outputs: &one });
        assert_eq!(live_one.subtitle, "Plays on eDP-1. Changes apply at once.");
        assert!(live_one.editable);
        assert_eq!(
            plain(Mode::Live { outputs: &two }).subtitle,
            "One sound for every monitor with this wallpaper: eDP-1, HDMI-A-1. Changes apply at once."
        );
        let draft = plain(Mode::Draft);
        assert_eq!(draft.subtitle, "Applied together with the wallpaper.");
        assert!(draft.editable);
        let offline = plain(Mode::Offline);
        assert_eq!(
            offline.subtitle,
            "View only: the wallpaper service is not running."
        );
        assert!(!offline.editable);
    }

    #[test]
    fn remembered_sound_without_monitors_is_editable() {
        let remembered = plain(Mode::Live { outputs: &[] });
        assert_eq!(
            remembered.subtitle,
            "Saved for this wallpaper: it will play once the wallpaper is on a monitor."
        );
        assert!(remembered.editable);
    }

    #[test]
    fn the_health_line_names_each_state_and_disabled_wins() {
        let line = |state, mute_reason| {
            let c = card(
                Mode::Draft,
                Some(&Health { state, mute_reason }),
                &[],
                None,
                true,
                Note::None,
            );
            (c.health, c.health_tone)
        };
        let muted = Some(AudioMuteReason::MutedByOtherApp);
        assert_eq!(
            line(Some(AudioState::Ok), muted),
            (
                "Muted while another app plays sound".to_owned(),
                Tone::Muted
            )
        );
        assert_eq!(
            line(Some(AudioState::Degraded), None),
            ("Sound is recovering…".to_owned(), Tone::Warning)
        );
        let disabled = (
            "Sound kept failing, so the wallpaper plays without sound.".to_owned(),
            Tone::Warning,
        );
        assert_eq!(line(Some(AudioState::Disabled), None), disabled);
        assert_eq!(line(Some(AudioState::Disabled), muted), disabled);
        assert_eq!(
            line(Some(AudioState::Ok), None),
            (String::new(), Tone::Muted)
        );
        assert_eq!(line(None, None), (String::new(), Tone::Muted));
        assert_eq!(plain(Mode::Draft).health, "");
    }

    #[test]
    fn equal_analysis_states_give_one_line() {
        let reactive = inspect(Support::Supported {});
        let active = AnalysisState::Active;
        let c = card(
            Mode::Draft,
            None,
            &[
                ("eDP-1", Some(&active)),
                ("HDMI-A-1", Some(&active)),
                ("DP-1", None),
            ],
            Some(&reactive),
            true,
            Note::None,
        );
        assert_eq!(c.analysis.line, "Reacts to sound");
        assert_eq!(c.analysis.tone, Tone::Active);
        assert!(c.analysis.switch_enabled);
        let none = card(
            Mode::Draft,
            None,
            &[("eDP-1", None)],
            Some(&reactive),
            true,
            Note::None,
        );
        assert_eq!(none.analysis.line, "");
    }

    #[test]
    fn different_analysis_states_are_listed_per_monitor_with_the_worst_tone() {
        let reactive = inspect(Support::Supported {});
        let active = AnalysisState::Active;
        let unavailable = AnalysisState::Unavailable {
            code: AnalysisUnavailableCode::BackendUnavailable,
            reason: String::new(),
        };
        let c = card(
            Mode::Draft,
            None,
            &[("eDP-1", Some(&active)), ("HDMI-A-1", Some(&unavailable))],
            Some(&reactive),
            true,
            Note::None,
        );
        assert_eq!(
            c.analysis.line,
            "eDP-1: Reacts to sound · HDMI-A-1: Unavailable: no sound server"
        );
        assert_eq!(c.analysis.tone, Tone::Warning);
        assert!(c.analysis.switch_enabled);
        // A wallpaper that reads no spectrum says so once.
        let not_reactive = inspect(Support::Unsupported {
            reason: "no spectrum".into(),
        });
        let c = card(
            Mode::Draft,
            None,
            &[("eDP-1", Some(&active)), ("HDMI-A-1", Some(&unavailable))],
            Some(&not_reactive),
            true,
            Note::None,
        );
        assert_eq!(c.analysis.line, "This wallpaper does not react to sound");
        assert!(!c.analysis.switch_enabled);
        // Saved off: the switch is offered back.
        let off = card(
            Mode::Draft,
            None,
            &[],
            Some(&not_reactive),
            false,
            Note::None,
        );
        assert!(off.analysis.switch_enabled);
    }

    #[test]
    fn the_note_reaches_the_card_and_the_silent_icon_follows_volume_and_mute() {
        assert_eq!(
            card(Mode::Draft, None, &[], None, true, Note::Stored).note,
            "Saved. It plays when the wallpaper is shown again."
        );
        assert!(silent(0, false));
        assert!(silent(40, true));
        assert!(!silent(1, false));
    }

    #[test]
    fn the_russian_lines_are_the_agreed_ones() {
        for (english, russian) in [
            (
                "Plays on {}. Changes apply at once.",
                "Звучит на {}. Меняется сразу.",
            ),
            (
                "One sound for every monitor with this wallpaper: {}. Changes apply at once.",
                "Один звук на все мониторы с этими обоями: {}. Меняется сразу.",
            ),
            (
                "Applied together with the wallpaper.",
                "Применится вместе с обоями.",
            ),
            (
                "Muted while another app plays sound",
                "Приглушено: звук играет другое приложение",
            ),
            ("Sound is recovering…", "Звук восстанавливается…"),
            (
                "Saved. It plays when the wallpaper is shown again.",
                "Сохранено: зазвучит, когда обои снова покажутся.",
            ),
            (
                "Changed elsewhere; showing the current value.",
                "Изменено в другом месте — показано текущее значение.",
            ),
        ] {
            assert_eq!(translate_in(Language::Russian, english), russian);
        }
    }

    #[test]
    fn an_edit_keeps_the_hidden_fields_and_leaves_defaults_out() {
        let saved = WallpaperAudio {
            volume: Some(26),
            sink: Some("hdmi".into()),
            source: Some("monitor".into()),
            ..WallpaperAudio::default()
        };
        let e = edited(&saved, 40, false, true);
        assert_eq!(e.volume, Some(40));
        assert_eq!(e.mute, None, "unmuted is the default");
        assert_eq!(e.analysis, None, "analysis on is the default");
        assert_eq!(e.sink.as_deref(), Some("hdmi"));
        assert_eq!(e.source.as_deref(), Some("monitor"));
        let off = edited(&WallpaperAudio::default(), 0, true, false);
        assert_eq!(
            (off.volume, off.mute, off.analysis),
            (None, Some(true), Some(false))
        );
    }

    #[test]
    fn the_monitors_of_a_wallpaper_come_from_their_desired_assignments() {
        use wlr_control::protocol::{Assignment, OutputStatus};
        let output = |name: &str, project: Option<&str>| OutputStatus {
            name: name.into(),
            desired: project.map(|p| Assignment::new(name, p)),
            ..OutputStatus::default()
        };
        let status = Status {
            outputs: vec![
                output("eDP-1", Some("/nowhere/doom")),
                output("DP-1", Some("/nowhere/other")),
                output("HDMI-A-1", Some("/nowhere/doom")),
                output("DP-2", None),
            ],
            wallpapers: vec![WallpaperStatus {
                name: None,
                key: "/nowhere/doom".into(),
                audio: WallpaperAudio {
                    volume: Some(26),
                    ..WallpaperAudio::default()
                },
                sound: None,
            }],
            ..crate::test_support::empty_status()
        };
        let key = key_of(Path::new("/nowhere/doom"));
        assert_eq!(key, PathBuf::from("/nowhere/doom"), "unresolved stays");
        assert_eq!(outputs_of(Some(&status), &key), ["HDMI-A-1", "eDP-1"]);
        assert_eq!(
            record(Some(&status), &key).and_then(|r| r.audio.volume),
            Some(26)
        );
        assert!(record(Some(&status), Path::new("/nowhere/other")).is_none());
        assert!(outputs_of(None, &key).is_empty());
    }
}
