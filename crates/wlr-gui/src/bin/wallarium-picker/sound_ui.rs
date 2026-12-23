//! «Sound» of the selected wallpaper in the details panel (`ui/sound.slint`,
//! decision `gui/wallpaper-sound-in-details-panel`).
//!
//! A wallpaper the manager knows (assigned, or remembered without a monitor)
//! sends each edit with `set-wallpaper-audio`, paced by
//! [`wlr_gui::wallpaper_audio::Sender`]; the manager stores the sound of a
//! wallpaper on no monitor (`applied: stored`). A wallpaper the manager has no
//! record of keeps the edit as a draft that "Apply" sends in
//! `set-assignment.wallpapers`.
//! Failures of the per-monitor `transaction` events reach the user through
//! the common feedback; `applied: stored` and `conflict` show a note here.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Instant,
};

use slint::{SharedString, Timer};
use wlr_control::protocol::{
    ErrorCode, Reply, Request, WallpaperAudio, WallpaperAudioApplied, WallpaperSettings,
};
use wlr_gui::{
    catalog::{project::ProjectType, scan},
    link::Failure,
    sound,
    wallpaper_audio::{self, Edit, Mode, Note, Outcome, Sender, Step},
};

use super::{App, Pending, with_app};

/// State of the section kept by the controller.
#[derive(Default)]
pub struct SoundUi {
    /// Edits on their way, per wallpaper key.
    senders: HashMap<PathBuf, Sender<WallpaperAudio>>,
    /// Sound set for a wallpaper without an assignment or saved sound, per
    /// key; "Apply" sends it.
    drafts: HashMap<PathBuf, WallpaperAudio>,
    /// Fires [`Sender::tick`] of a throttled drag.
    timer: Timer,
}

/// Where the selected wallpaper's sound lives now.
enum Target {
    /// The manager's sound settings for an assigned or remembered wallpaper.
    Live { key: PathBuf, outputs: Vec<String> },
    /// A draft for a wallpaper without an assignment or saved sound.
    Draft { key: PathBuf },
}

impl App {
    /// The base project of the selected wallpaper (a preset's base).
    fn sound_base_dir(&self) -> Option<PathBuf> {
        let entry = self.selected.and_then(|i| self.entries.get(i))?;
        let base = (entry.meta.kind == ProjectType::Preset)
            .then_some(entry.meta.dependency.as_deref())
            .flatten()
            .and_then(|id| scan::find_dependency(&self.entries, id));
        Some(base.map_or_else(|| entry.dir.clone(), |base| base.dir.clone()))
    }

    fn sound_target(&self) -> Option<Target> {
        let key = wallpaper_audio::key_of(&self.sound_base_dir()?);
        Some(
            if wallpaper_audio::record(self.status.as_ref(), &key).is_some() {
                let outputs = wallpaper_audio::outputs_of(self.status.as_ref(), &key);
                Target::Live { key, outputs }
            } else {
                Target::Draft { key }
            },
        )
    }

    /// The sound the section shows for `target`.
    fn sound_shown(&self, target: &Target) -> WallpaperAudio {
        match target {
            Target::Live { key, .. } => self
                .sound
                .senders
                .get(key)
                .and_then(Sender::shown)
                .cloned()
                .or_else(|| {
                    wallpaper_audio::record(self.status.as_ref(), key).map(|r| r.audio.clone())
                })
                .unwrap_or_default(),
            Target::Draft { key } => self.sound.drafts.get(key).cloned().unwrap_or_default(),
        }
    }

    /// Fills the section for the selected wallpaper.
    pub(super) fn refresh_sound(&self) {
        let Some(target) = self.sound_target() else {
            return;
        };
        let audio = self.sound_shown(&target);
        let (mode, key) = match &target {
            Target::Live { key, outputs } if self.online => (Mode::Live { outputs }, key),
            Target::Draft { key } if self.online => (Mode::Draft, key),
            Target::Live { key, .. } | Target::Draft { key } => (Mode::Offline, key),
        };
        let record = wallpaper_audio::record(self.status.as_ref(), key);
        let health = record.and_then(wallpaper_audio::health_of);
        let names: Vec<String> = match &target {
            Target::Live { outputs, .. } => outputs.clone(),
            Target::Draft { .. } => Vec::new(),
        };
        let analysis: Vec<(&str, _)> = names
            .iter()
            .map(|name| {
                (
                    name.as_str(),
                    sound::analysis_state(self.status.as_ref(), name),
                )
            })
            .collect();
        let note = self.sound.senders.get(key).map_or(Note::None, Sender::note);
        let inspect = self
            .selected
            .and_then(|i| self.entries.get(i))
            .and_then(|entry| self.selected_inspection(&entry.dir));
        let card = wallpaper_audio::card(
            mode,
            health.as_ref(),
            &analysis,
            inspect,
            audio.analysis_or_default(),
            note,
        );
        self.backend(|b| {
            b.set_sound_subtitle(card.subtitle.into());
            b.set_sound_editable(card.editable);
            b.set_sound_volume(f32::from(audio.volume.unwrap_or(0)));
            b.set_sound_mute(audio.mute.unwrap_or(false));
            b.set_sound_health(card.health.into());
            b.set_sound_health_tone(card.health_tone.code());
            b.set_sound_note(SharedString::from(card.note));
            b.set_edit_analysis(audio.analysis_or_default());
            b.set_analysis_switch_enabled(card.analysis.switch_enabled);
            b.set_analysis_reactive(card.analysis.reactive);
            b.set_analysis_line(card.analysis.line.into());
            b.set_analysis_tone(card.analysis.tone.code());
        });
    }

    /// The volume slider moved (`done`: released or a key).
    pub fn sound_volume_changed(&mut self, value: f32, done: bool) {
        let volume = value.round().clamp(0.0, 100.0) as u8;
        let edit = if done { Edit::Commit } else { Edit::Preview };
        self.sound_edit(edit, |audio| {
            wallpaper_audio::edited(
                audio,
                volume,
                audio.mute.unwrap_or(false),
                audio.analysis_or_default(),
            )
        });
    }

    pub fn sound_mute_changed(&mut self, mute: bool) {
        self.sound_edit(Edit::Commit, |audio| {
            wallpaper_audio::edited(
                audio,
                audio.volume.unwrap_or(0),
                mute,
                audio.analysis_or_default(),
            )
        });
    }

    pub fn sound_analysis_changed(&mut self, on: bool) {
        self.sound_edit(Edit::Commit, |audio| {
            wallpaper_audio::edited(
                audio,
                audio.volume.unwrap_or(0),
                audio.mute.unwrap_or(false),
                on,
            )
        });
    }

    fn sound_edit(&mut self, edit: Edit, change: impl FnOnce(&WallpaperAudio) -> WallpaperAudio) {
        if !self.online {
            return;
        }
        let Some(target) = self.sound_target() else {
            return;
        };
        let audio = change(&self.sound_shown(&target));
        match target {
            Target::Draft { key } => {
                self.sound.drafts.insert(key, audio);
            }
            Target::Live { key, .. } => {
                let base =
                    wallpaper_audio::record(self.status.as_ref(), &key).map(|r| r.audio.clone());
                let step = self
                    .sound
                    .senders
                    .entry(key.clone())
                    .or_insert_with(|| Sender::new(base))
                    .edit(audio, edit, Instant::now());
                self.sound_step(&key, step);
            }
        }
        self.refresh_sound();
    }

    fn sound_step(&mut self, key: &Path, step: Step<WallpaperAudio>) {
        match step {
            Step::Send(send) => {
                let request = Request::SetWallpaperAudio {
                    wallpaper: key.to_owned(),
                    audio: send.audio,
                    // A wallpaper on a monitor always has a record; `{}` is
                    // the defaults.
                    expected_audio: Some(send.expected.unwrap_or_default()),
                };
                let sent = self.send(
                    request,
                    Pending::WallpaperAudio {
                        key: key.to_owned(),
                    },
                );
                if sent.is_none()
                    && let Some(sender) = self.sound.senders.get_mut(key)
                {
                    sender.disconnected();
                }
            }
            Step::Wait(due) => {
                let key = key.to_owned();
                self.sound.timer.start(
                    slint::TimerMode::SingleShot,
                    due.saturating_duration_since(Instant::now()),
                    move || {
                        let key = key.clone();
                        with_app(move |app| app.sound_tick(&key));
                    },
                );
            }
            Step::Idle => {}
        }
    }

    fn sound_tick(&mut self, key: &Path) {
        let Some(sender) = self.sound.senders.get_mut(key) else {
            return;
        };
        let step = sender.tick(Instant::now());
        self.sound_step(key, step);
    }

    /// The reply to a `set-wallpaper-audio` of `key`.
    pub(super) fn sound_done(&mut self, key: &Path, result: &Result<Reply, Failure>) {
        let outcome = match result {
            Ok(Reply::WallpaperAudio { applied, .. }) => Outcome::Applied {
                stored: *applied == WallpaperAudioApplied::Stored,
            },
            Err(failure) if failure.code == Some(ErrorCode::Conflict) => Outcome::Conflict {
                current: failure.audio.clone(),
            },
            _ => Outcome::Failed,
        };
        if let Some(sender) = self.sound.senders.get_mut(key) {
            let step = sender.reply(outcome, Instant::now());
            self.sound_step(key, step);
        }
        self.refresh_sound();
    }

    /// A new status: idle senders follow it, drafts of wallpapers that now
    /// have a record (applied) are done.
    pub(super) fn sound_status(&mut self) {
        let status = self.status.as_ref();
        self.sound.senders.retain(|key, sender| {
            let record = wallpaper_audio::record(status, key).map(|r| r.audio.clone());
            let keep = record.is_some() || sender.busy();
            sender.status(record);
            keep
        });
        self.sound
            .drafts
            .retain(|key, _| wallpaper_audio::record(status, key).is_none());
    }

    /// The connection is gone: nothing on its way will be answered.
    pub(super) fn sound_offline(&mut self) {
        for sender in self.sound.senders.values_mut() {
            sender.disconnected();
        }
        self.sound.timer.stop();
    }

    /// The draft of the wallpaper "Apply" sends, as `set-assignment.wallpapers`
    /// wants it; only for a wallpaper without a record (on no monitor yet).
    pub(super) fn sound_draft_for_apply(
        &self,
        base: &Path,
    ) -> Option<(PathBuf, WallpaperSettings)> {
        let key = wallpaper_audio::key_of(base);
        if wallpaper_audio::record(self.status.as_ref(), &key).is_some() {
            return None;
        }
        let audio = self.sound.drafts.get(&key)?.clone();
        Some((key, WallpaperSettings { audio }))
    }
}

/// Keeps the conflict toast out: the section explains it itself.
pub(super) fn quiet_failure(pending: &Pending, failure: &Failure) -> bool {
    matches!(pending, Pending::WallpaperAudio { .. }) && failure.code == Some(ErrorCode::Conflict)
}
