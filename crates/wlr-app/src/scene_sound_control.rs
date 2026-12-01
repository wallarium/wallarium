//! Seam between live SceneScript and scene sound playback (decision `audio/scene-sound-control-trait`).
//!
//! The script worker reports the cumulative `ISoundLayer` state of every
//! sound layer it touched; [`crate::scene_script_live::LiveScripts`] turns
//! each change into ordered [`SoundCommand`]s and hands them to one
//! [`SceneSoundControl`]. Scripts never wait for playback: `isPlaying()` reads
//! the worker's own state, and a playback that ends on its own comes back
//! through [`SceneSoundControl::take_ended`] as the next tick's input.
//!
//! During playback, [`ModelSoundControl`] accepts commands and queues warnings
//! until a playback actor is attached (decision `audio/not-implemented-warning-until-actor`).
//! Capture uses [`SilentSoundControl`] because it runs without audio output.
use std::collections::BTreeSet;

use wlr_content::SoundCommand;
use wlr_script::SoundState;

/// Receiver of script-driven sound commands. Implementations must not block:
/// they run on the scene's service path.
pub(crate) trait SceneSoundControl: std::fmt::Debug + Send {
    /// Commands for sound layer `layer` (`SoundLayer::id`), in order, and the
    /// script state they lead to. The first call for a layer starts from its
    /// authored state (`SoundLayer`: playing unless start-silent, authored
    /// volume), even when the control is attached after scripts ran.
    fn apply(&mut self, layer: u64, state: &SoundState, commands: &[SoundCommand]);

    /// Layers whose playback ended on its own (a single track finished) since
    /// the previous call, with the start number (`SoundState::starts`) that
    /// ended. Loops never end.
    fn take_ended(&mut self) -> Vec<(u64, u32)>;
}

/// Control without audio: the script model stays authoritative, nothing is
/// played, and every layer a script commands gets one warning. Warnings are
/// queued, not printed: an actor attached before the host prints them
/// discards them (decision `audio/not-implemented-warning-until-actor`).
#[derive(Debug, Default)]
pub(crate) struct ModelSoundControl {
    warned: BTreeSet<u64>,
    pending: Vec<String>,
}

impl SceneSoundControl for ModelSoundControl {
    fn apply(&mut self, layer: u64, _state: &SoundState, commands: &[SoundCommand]) {
        if !commands.is_empty() && self.warned.insert(layer) {
            self.pending.push(format!(
                "scene sound: layer {layer}: SceneScript play/pause/stop/volume is modelled but \
                 not played (no scene sound actor); audio stays as loaded"
            ));
        }
    }

    fn take_ended(&mut self) -> Vec<(u64, u32)> {
        Vec::new()
    }
}

/// Accepts commands without playback for capture, where silence is intentional
/// (decision `audio/silent-capture-no-sound-warnings`).
#[derive(Debug, Default)]
pub(crate) struct SilentSoundControl;

impl SceneSoundControl for SilentSoundControl {
    fn apply(&mut self, _layer: u64, _state: &SoundState, _commands: &[SoundCommand]) {}

    fn take_ended(&mut self) -> Vec<(u64, u32)> {
        Vec::new()
    }
}

#[derive(Debug)]
enum Control {
    Model(ModelSoundControl),
    Actor(Box<dyn SceneSoundControl>),
}

impl Control {
    fn get(&mut self) -> &mut dyn SceneSoundControl {
        match self {
            Self::Model(model) => model,
            Self::Actor(actor) => actor.as_mut(),
        }
    }
}

/// Warns about every deferred sound layer of a scene without scripts: such a
/// scene has no [`SoundSeam`] and no actor that plays its playlists, so they
/// stay silent (decision `audio/not-implemented-warning-until-actor`). Content warnings of this second, sounds-only
/// read (missing tracks) were already reported by the scene load and are
/// dropped. A sounds-only load that fails reports nothing: the scene loaded.
pub(crate) fn report_unplayed_without_scripts(
    resolved: &wlr_content::ResolvedProject,
    assets: Option<&std::path::Path>,
) {
    if resolved.project().kind() != wlr_content::ProjectKind::Scene {
        return;
    }
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let (layers, _) = wlr_content::collect_warnings(|| {
        wlr_content::load_scene_sound_layers_from_project(
            resolved.base_root(),
            assets,
            resolved.project(),
            &cancel,
        )
    });
    for layer in layers.into_iter().flatten() {
        if let Some(deferral) = layer.deferred {
            eprintln!("scene sound: layer {}: {}", layer.id, deferral.warning());
        }
    }
}

/// Script layers that are sound layers and the state their control last saw.
#[derive(Debug)]
pub(crate) struct SoundSeam {
    /// `(script layer index, SoundLayer id, authored state, last applied state)`.
    layers: Vec<(usize, u64, SoundState, SoundState)>,
    control: Control,
    /// Sounding layers the scene sound player does not play from load.
    deferred: Vec<(u64, wlr_content::SoundDeferral)>,
    /// Natural ends collected but not yet delivered in a sent tick.
    pending_ended: Vec<wlr_script::SoundEnded>,
}

impl SoundSeam {
    /// `ids[i]` is the sound layer id of script layer `i`; `authored[i]` its
    /// authored state from the script setup; `deferred` the layers the scene
    /// sound player leaves to an actor. Starts with [`ModelSoundControl`].
    pub(crate) fn new(
        ids: &[Option<u64>],
        authored: impl IntoIterator<Item = Option<SoundState>>,
        deferred: Vec<(u64, wlr_content::SoundDeferral)>,
    ) -> Self {
        let layers = ids
            .iter()
            .zip(authored)
            .enumerate()
            .filter_map(|(index, (id, state))| Some((index, (*id)?, state?, state?)))
            .collect();
        Self {
            layers,
            control: Control::Model(ModelSoundControl::default()),
            deferred,
            pending_ended: Vec::new(),
        }
    }

    /// Replaces the control. The new one first receives, per layer, the
    /// commands from the authored state to the current script state.
    pub(crate) fn attach(&mut self, control: Box<dyn SceneSoundControl>) {
        self.deferred.clear();
        let mut control = control;
        for (_, id, authored, current) in &self.layers {
            let commands = wlr_content::sound_commands(authored, current);
            control.apply(*id, current, &commands);
        }
        // Replacing the model drops its queued warnings.
        self.control = Control::Actor(control);
    }

    /// Returns deferred layer and command warnings once while the model is active.
    pub(crate) fn unplayed_warnings(&mut self) -> Vec<String> {
        let Control::Model(model) = &mut self.control else {
            return Vec::new();
        };
        let mut lines: Vec<String> = std::mem::take(&mut self.deferred)
            .into_iter()
            .map(|(id, deferral)| format!("scene sound: layer {id}: {}", deferral.warning()))
            .collect();
        lines.append(&mut model.pending);
        lines
    }

    /// Forwards the transition of script layer `index` to `next`, if it is a
    /// sound layer and its state changed.
    pub(crate) fn update(&mut self, index: usize, next: &SoundState) {
        let Some((_, id, _, last)) = self.layers.iter_mut().find(|(i, ..)| *i == index) else {
            return;
        };
        let commands = wlr_content::sound_commands(last, next);
        if commands.is_empty() {
            return;
        }
        *last = *next;
        self.control.get().apply(*id, next, &commands);
    }

    /// Natural ends not yet delivered to the worker, as script layer
    /// indices: newly reported ones are added to those of an unsent tick.
    pub(crate) fn ended(&mut self) -> &[wlr_script::SoundEnded] {
        let ended = self.control.get().take_ended();
        let layers = &self.layers;
        self.pending_ended
            .extend(ended.into_iter().filter_map(|(id, starts)| {
                let (index, ..) = layers.iter().find(|(_, layer, ..)| *layer == id)?;
                Some(wlr_script::SoundEnded {
                    layer: u32::try_from(*index).ok()?,
                    starts,
                })
            }));
        &self.pending_ended
    }

    /// The tick carrying [`Self::ended`] was sent.
    pub(crate) fn ended_delivered(&mut self) {
        self.pending_ended.clear();
    }
}

#[cfg(test)]
#[path = "scene_sound_control_tests.rs"]
mod tests;
