use std::sync::{Arc, Mutex};

use wlr_content::{SoundCommand, SoundDeferral};
use wlr_script::{SoundPlayState, SoundState};

use super::*;

/// One `apply` call: layer id, target state, commands.
type Call = (u64, SoundState, Vec<SoundCommand>);

/// Records every call; reports queued ends.
#[derive(Debug, Default, Clone)]
struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    ended: Arc<Mutex<Vec<(u64, u32)>>>,
}
impl SceneSoundControl for Recorder {
    fn apply(&mut self, layer: u64, state: &SoundState, commands: &[SoundCommand]) {
        self.calls
            .lock()
            .expect("test recorder is never poisoned")
            .push((layer, *state, commands.to_vec()));
    }
    fn take_ended(&mut self) -> Vec<(u64, u32)> {
        std::mem::take(&mut *self.ended.lock().expect("test recorder is never poisoned"))
    }
}

fn state(state: SoundPlayState, volume: f64, starts: u32) -> SoundState {
    SoundState {
        state,
        volume,
        starts,
    }
}

/// Script layers: 0 image, 1 looping sound (id 41), 2 start-silent sound (id 178).
fn seam(deferred: Vec<(u64, SoundDeferral)>) -> SoundSeam {
    SoundSeam::new(
        &[None, Some(41), Some(178)],
        [
            None,
            Some(SoundState::authored(1.0, false)),
            Some(SoundState::authored(1.0, true)),
        ],
        deferred,
    )
}

/// A seam with an attached recorder whose catch-up calls are cleared.
fn with_actor() -> (SoundSeam, Recorder) {
    let recorder = Recorder::default();
    let mut seam = seam(vec![(41, SoundDeferral::ScriptControlled)]);
    seam.attach(Box::new(recorder.clone()));
    recorder.calls.lock().unwrap().clear();
    (seam, recorder)
}

#[test]
fn script_transitions_reach_the_control_once_in_order() {
    let (mut seam, recorder) = with_actor();
    // Track selection: a script stops a looping layer it does not select.
    seam.update(1, &state(SoundPlayState::Stopped, 1.0, 0));
    // The same state again is not a command.
    seam.update(1, &state(SoundPlayState::Stopped, 1.0, 0));
    // 2866203962: the player starts a start-silent track at its volume.
    seam.update(2, &state(SoundPlayState::Playing, 0.5, 1));
    // An image layer never reaches the control.
    seam.update(0, &state(SoundPlayState::Playing, 1.0, 1));
    let calls = recorder.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            (
                41,
                state(SoundPlayState::Stopped, 1.0, 0),
                vec![SoundCommand::Stop]
            ),
            (
                178,
                state(SoundPlayState::Playing, 0.5, 1),
                vec![SoundCommand::SetVolume(0.5), SoundCommand::Play]
            ),
        ]
    );
    // With an actor nothing is reported as unplayed (decision `audio/not-implemented-warning-until-actor`).
    assert!(seam.unplayed_warnings().is_empty());
}

#[test]
fn an_attached_actor_catches_up_from_the_authored_state() {
    let mut seam = seam(Vec::new());
    seam.update(1, &state(SoundPlayState::Paused, 1.0, 0));
    let actor = Recorder::default();
    seam.attach(Box::new(actor.clone()));
    let calls = actor.calls.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            (
                41,
                state(SoundPlayState::Paused, 1.0, 0),
                vec![SoundCommand::Pause]
            ),
            (178, SoundState::authored(1.0, true), vec![]),
        ]
    );
}

#[test]
fn natural_ends_map_to_script_layers() {
    let (mut seam, recorder) = with_actor();
    recorder.ended.lock().unwrap().extend([(178, 1), (999, 1)]);
    let expected = [wlr_script::SoundEnded {
        layer: 2,
        starts: 1,
    }];
    assert_eq!(seam.ended(), expected);
    // Kept until a tick carrying it is sent, then delivered once.
    assert_eq!(seam.ended(), expected);
    seam.ended_delivered();
    assert!(seam.ended().is_empty());
}

#[test]
fn without_an_actor_deferred_layers_and_commands_are_reported_once() {
    let mut seam = seam(vec![
        (41, SoundDeferral::ScriptControlled),
        (5, SoundDeferral::Playlist),
    ]);
    seam.update(2, &state(SoundPlayState::Playing, 1.0, 1));
    seam.update(2, &state(SoundPlayState::Stopped, 1.0, 1));
    let lines = seam.unplayed_warnings();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("layer 41") && lines[0].contains("not implemented"));
    assert!(lines[1].contains("layer 5") && lines[1].contains("playlist"));
    assert!(lines[2].contains("layer 178") && lines[2].contains("modelled"));
    assert!(seam.unplayed_warnings().is_empty());
    assert!(seam.ended().is_empty());
}

#[test]
fn silent_control_reports_neither_unplayed_warnings_nor_natural_ends() {
    let mut seam = seam(vec![
        (41, SoundDeferral::ScriptControlled),
        (5, SoundDeferral::Playlist),
    ]);
    seam.attach(Box::new(SilentSoundControl));
    seam.update(1, &state(SoundPlayState::Stopped, 1.0, 0));
    assert!(seam.unplayed_warnings().is_empty());
    assert!(seam.ended().is_empty());
}

#[test]
fn attaching_an_actor_discards_queued_model_warnings() {
    let mut seam = seam(vec![(41, SoundDeferral::ScriptControlled)]);
    // `init` commands reach the model before the host attaches the actor.
    seam.update(1, &state(SoundPlayState::Stopped, 1.0, 0));
    seam.attach(Box::new(Recorder::default()));
    assert!(seam.unplayed_warnings().is_empty());
}
