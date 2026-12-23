//! "React to sound" in the wallpaper's «Sound» section: whether the switch is
//! enabled and the line that tells what sound analysis is doing now.
//!
//! Both come from the manager: `capabilities.audio_reactive` of `inspect`
//! (does the wallpaper read the sound spectrum at all) and
//! `audio.analysis_state` of each output in `status` (what its display
//! process does with the output monitor). The switch itself is
//! `audio.analysis` of the wallpaper's record (`status.wallpapers`), edited
//! through [`crate::wallpaper_audio`].

use wlr_control::protocol::{AnalysisState, AnalysisUnavailableCode, Inspect, Status, Support};

/// The analysis state of `output`; `None` while the manager has not reported it.
pub fn analysis_state<'a>(status: Option<&'a Status>, output: &str) -> Option<&'a AnalysisState> {
    status?
        .outputs
        .iter()
        .find(|o| o.name == output)
        .and_then(|o| o.audio.as_ref())
        .and_then(|audio| audio.analysis_state.as_ref())
}

/// How the state line is coloured (see `Backend.analysis-tone`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// Neutral: off, not needed.
    Muted,
    /// Analysis runs.
    Active,
    /// Wanted but the monitor cannot be read now (not an error of the
    /// wallpaper: the picture runs without the spectrum).
    Warning,
}

impl Tone {
    /// The code the UI keys its colour by.
    pub fn code(self) -> i32 {
        match self {
            Self::Muted => 0,
            Self::Active => 1,
            Self::Warning => 2,
        }
    }
}

/// The "Sound" card part about sound analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundCard {
    /// Allow changes to the "React to sound" switch.
    pub switch_enabled: bool,
    /// The engine says that the wallpaper follows sound, so silence can leave
    /// it empty.
    pub reactive: bool,
    /// The state line; empty when there is nothing to say yet.
    pub line: String,
    /// Its colour.
    pub tone: Tone,
}

/// The line for one analysis state.
pub fn state_line(state: &AnalysisState) -> (String, Tone) {
    match state {
        AnalysisState::Active => (crate::tr!("Reacts to sound").to_owned(), Tone::Active),
        AnalysisState::Off => (crate::tr!("Turned off").to_owned(), Tone::Muted),
        AnalysisState::NotNeeded => (not_reactive(), Tone::Muted),
        AnalysisState::Unavailable { code, .. } => (unavailable(*code), Tone::Warning),
    }
}

/// The line for unavailable analysis, selected by the reported cause.
fn unavailable(code: AnalysisUnavailableCode) -> String {
    match code {
        AnalysisUnavailableCode::NoDefaultSink => {
            crate::tr!("Unavailable: the sound server has no default output")
        }
        AnalysisUnavailableCode::MonitorOpenFailed => {
            crate::tr!("Unavailable: the computer's sound cannot be read")
        }
        AnalysisUnavailableCode::BackendUnavailable => {
            crate::tr!("Unavailable: no sound server")
        }
    }
    .to_owned()
}

fn not_reactive() -> String {
    crate::tr!("This wallpaper does not react to sound").to_owned()
}

/// The card for a monitor showing a wallpaper with `inspect` (when known),
/// the analysis `state` the manager reports (when known) and whether the
/// wallpaper's saved sound has analysis switched off (`saved_off`).
///
/// The switch is enabled for an audio-reactive wallpaper and whenever
/// analysis is saved off, so the user can always switch it back on.
/// Unsupported wallpapers report that limitation regardless of status.
/// While inspection is pending, the state line follows the manager's status.
pub fn card(
    inspect: Option<&Inspect>,
    state: Option<&AnalysisState>,
    saved_off: bool,
) -> SoundCard {
    match inspect.map(|inspect| &inspect.capabilities.audio_reactive) {
        Some(Support::Unsupported { .. }) => SoundCard {
            switch_enabled: saved_off,
            reactive: false,
            line: not_reactive(),
            tone: Tone::Muted,
        },
        support @ (Some(Support::Supported {}) | None) => {
            let (line, tone) = state.map_or_else(|| (String::new(), Tone::Muted), state_line);
            SoundCard {
                switch_enabled: saved_off || support.is_some(),
                reactive: support.is_some(),
                line,
                tone,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::i18n::{Language, translate_in};

    fn inspect(audio_reactive: Support) -> Inspect {
        // Exercise the same wallpaper inspection shape the manager sends.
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

    fn non_reactive() -> Support {
        Support::Unsupported {
            reason: "the scene reads no sound spectrum".into(),
        }
    }

    #[test]
    fn the_switch_enables_after_inspection_confirms_an_audio_reactive_wallpaper() {
        let active = AnalysisState::Active;
        let yes = card(Some(&inspect(Support::Supported {})), Some(&active), false);
        assert!(yes.switch_enabled && yes.reactive);
        assert_eq!(yes.line, "Reacts to sound");
        assert_eq!(yes.tone, Tone::Active);

        let no = card(Some(&inspect(non_reactive())), Some(&active), false);
        assert!(
            !no.switch_enabled,
            "disabled for a wallpaper that reads no spectrum"
        );
        assert_eq!(no.line, "This wallpaper does not react to sound");
        assert_eq!(no.tone, Tone::Muted);

        // The manager can report active analysis before inspection enables the switch.
        let unknown = card(None, Some(&AnalysisState::Active), false);
        assert!(!unknown.switch_enabled && !unknown.reactive);
        assert_eq!(unknown.line, "Reacts to sound");
        let nothing = card(None, None, false);
        assert_eq!((nothing.switch_enabled, nothing.line.as_str()), (false, ""));
    }

    #[test]
    fn analysis_saved_off_always_offers_the_switch_back() {
        let off = Some(&AnalysisState::Off);
        for inspect in [
            None,
            Some(inspect(non_reactive())),
            Some(inspect(Support::Supported {})),
        ] {
            let card = card(inspect.as_ref(), off, true);
            assert!(
                card.switch_enabled,
                "{inspect:?}: the user can switch it on again"
            );
        }
        // Not reactive: the switch, and the line that says why it does nothing.
        let not_reactive = card(Some(&inspect(non_reactive())), off, true);
        assert_eq!(not_reactive.line, "This wallpaper does not react to sound");
        assert!(
            !not_reactive.reactive,
            "the switch back says nothing of silence"
        );
        // Saved on: no exception.
        assert!(!card(Some(&inspect(non_reactive())), None, false).switch_enabled);
    }

    #[test]
    fn an_unavailable_sound_server_leaves_the_switch_operable_after_inspection() {
        let unavailable = AnalysisState::Unavailable {
            code: AnalysisUnavailableCode::BackendUnavailable,
            reason: String::new(),
        };
        let before = card(None, Some(&unavailable), false);
        let after = card(
            Some(&inspect(Support::Supported {})),
            Some(&unavailable),
            false,
        );
        assert!(!before.switch_enabled);
        assert!(after.switch_enabled);
        assert_eq!(before.line, after.line);
        assert_eq!(after.tone, Tone::Warning);
    }

    #[test]
    fn every_analysis_state_has_its_line() {
        let cases = [
            (AnalysisState::Active, "Reacts to sound", Tone::Active),
            (AnalysisState::Off, "Turned off", Tone::Muted),
            (
                AnalysisState::NotNeeded,
                "This wallpaper does not react to sound",
                Tone::Muted,
            ),
            (
                AnalysisState::Unavailable {
                    code: AnalysisUnavailableCode::BackendUnavailable,
                    reason: "no PulseAudio server".into(),
                },
                "Unavailable: no sound server",
                Tone::Warning,
            ),
        ];
        let reactive = inspect(Support::Supported {});
        for (state, line, tone) in cases {
            assert_eq!(state_line(&state), (line.to_owned(), tone), "{state:?}");
            let card = card(Some(&reactive), Some(&state), false);
            assert_eq!((card.line.as_str(), card.tone), (line, tone), "{state:?}");
            assert!(card.switch_enabled);
        }
    }

    #[test]
    fn the_russian_lines_are_the_agreed_ones() {
        for (english, russian) in [
            ("React to sound", "Реакция на звук"),
            ("Reacts to sound", "Реагирует на звук"),
            ("Turned off", "Выключено"),
            (
                "This wallpaper does not react to sound",
                "Эти обои не реагируют на звук",
            ),
            (
                "Unavailable: no sound server",
                "Недоступно: нет звукового сервера",
            ),
            (
                "Listens to the computer's sound, not the microphone. Nothing is recorded.",
                "Слушает звук компьютера, не микрофон. Ничего не записывается.",
            ),
            (
                "In silence such a wallpaper can be empty or black.",
                "В тишине такие обои могут быть пустыми или чёрными.",
            ),
            ("More", "Подробнее"),
        ] {
            assert_eq!(translate_in(Language::Russian, english), russian);
        }
    }

    /// The analysis state stays per output (`outputs[].audio`; playback is
    /// in `wallpapers[].sound`): each output gets its own line.
    #[test]
    fn a_status_without_audio_state_parses_and_gives_the_lines() {
        let output = |name: &str, audio: serde_json::Value| {
            json!({
                "name": name,
                "stage": "active",
                "connected": true,
                "enabled": true,
                "paused": {"manual": false, "automatic": false},
                "confirmed": null,
                "desired": null,
                "last_failure": null,
                "recovery": null,
                "generation": 1,
                "audio": audio,
            })
        };
        let status: Status = serde_json::from_value(json!({
            "revision": 3,
            "durability_unknown": false,
            "previous_owner_unconfirmed": false,
            "last_error": null,
            "desktop_policy": {"mode": "auto"},
            "outputs": [
                output("eDP-1", json!({"analysis_state": {"type": "off"}})),
                output("DP-1", json!({"analysis_state": {"type": "active"}})),
                output("DP-2", json!({"analysis_state": {"type": "unavailable", "code": "backend-unavailable", "reason": "no PulseAudio server"}})),
                output("HDMI-A-1", serde_json::Value::Null),
            ],
            "wallpapers": [],
            "settings": {},
            "installation": wlr_control::protocol::InstallationStatus::default(),
        }))
        .expect("a status with per-output analysis parses");
        assert_eq!(
            analysis_state(Some(&status), "eDP-1"),
            Some(&AnalysisState::Off)
        );
        assert_eq!(
            analysis_state(Some(&status), "DP-1"),
            Some(&AnalysisState::Active)
        );
        assert_eq!(
            analysis_state(Some(&status), "DP-2"),
            Some(&AnalysisState::Unavailable {
                code: AnalysisUnavailableCode::BackendUnavailable,
                reason: "no PulseAudio server".into()
            })
        );
        assert_eq!(analysis_state(Some(&status), "HDMI-A-1"), None);
        assert_eq!(analysis_state(None, "eDP-1"), None);
        let reactive = inspect(Support::Supported {});
        let line = |name| card(Some(&reactive), analysis_state(Some(&status), name), false).line;
        assert_eq!(line("eDP-1"), "Turned off");
        assert_eq!(line("DP-1"), "Reacts to sound");
        assert_eq!(line("DP-2"), "Unavailable: no sound server");
        assert_eq!(line("HDMI-A-1"), "");
    }

    /// `analysis_state.code` (manager decision `audio/analysis-unavailable-code`):
    /// a localized text per code.
    #[test]
    fn the_unavailable_code_has_its_text() {
        let line = |code| {
            state_line(&AnalysisState::Unavailable {
                code,
                reason: "pa_context_connect: Connection refused".into(),
            })
        };
        assert_eq!(
            line(AnalysisUnavailableCode::NoDefaultSink),
            (
                "Unavailable: the sound server has no default output".to_owned(),
                Tone::Warning
            )
        );
        assert_eq!(
            line(AnalysisUnavailableCode::MonitorOpenFailed).0,
            "Unavailable: the computer's sound cannot be read"
        );
        assert_eq!(
            line(AnalysisUnavailableCode::BackendUnavailable).0,
            "Unavailable: no sound server"
        );
        let wire: AnalysisState = serde_json::from_value(json!({"type": "unavailable",
            "code": "no-default-sink", "reason": "x"}))
        .expect("wire");
        assert_eq!(
            state_line(&wire).0,
            "Unavailable: the sound server has no default output"
        );
    }
}
