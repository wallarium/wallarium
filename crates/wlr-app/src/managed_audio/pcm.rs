//! Sample ownership and the exact normal-replacement cut; no native calls here.
use std::{collections::VecDeque, num::NonZeroU64, sync::mpsc::SyncSender};

use anyhow::{Result, ensure};
use wlr_audio::{
    SubmitStatus,
    tempo::{MAX_RATE, RATE_ONE, RateSwitch, Stretcher, Timeline},
};
use wlr_video::ScenePcmBlock;

use super::mixer::{LayerCarry, LayerId, LayerSetup, Mixer};
use super::{
    BLOCK, CutReceipt, Gain, PREFIX_FRAMES, SourceKey,
    rate::{Change, Mapping},
    reserve_cap_frames, reserve_frames,
};

/// Script layer states kept until the source's layers are known: the latest
/// per layer, at most this many layers (the authored stream bound).
#[cfg(test)]
use super::{RESERVE_CAP_FRAMES, RESERVE_FRAMES};
const PENDING_LAYERS: usize = super::mixer::MAX_LAYERS;

/// Sound layers of one source (decision `audio/two-scene-playback-paths`).
pub(super) enum Layers {
    /// Not known yet; the latest script state per layer waits here.
    Unknown(Vec<(LayerId, wlr_script::SoundState)>),
    /// Mixed path: one voice, the reserve itself; commands are ignored.
    None,
    Mixer(Box<Mixer>),
}

pub(super) enum Admission {
    Accepted,
    Full(ScenePcmBlock),
    Stale,
}

pub(super) struct Reserve {
    key: SourceKey,
    gain: Gain,
    admitting: bool,
    eof: bool,
    next_ordinal: u64,
    next_media_frame: u64,
    frames: usize,
    cap: usize,
    blocks: VecDeque<ScenePcmBlock>,
    layers: Layers,
    /// Layers of the replaced producer of this source, resumed when the layers attach.
    carried: Vec<LayerCarry>,
    /// Media frame the layers' positions belong to: mixed up to, or sought to.
    mixed_to: Option<u64>,
    /// Media frame the carried positions belong to, until the restarted
    /// stream opens and the playing layers seek to its first frame.
    carried_at: Option<u64>,
    /// Consumed timeline buffers go back to the layers' producer.
    recycle: Option<SyncSender<Vec<f32>>>,
}

/// The sound layers of a source between two producers of it.
#[derive(Debug, Clone, Default)]
pub(crate) struct CarriedLayers {
    layers: Vec<LayerCarry>,
    /// Script states that came before the layers attached.
    states: Vec<(LayerId, wlr_script::SoundState)>,
    /// Media frame the layers' positions belong to.
    at: u64,
}

/// CPU test input and view only, for the parking tests.
#[cfg(all(test, target_os = "linux"))]
impl CarriedLayers {
    /// A layer that a script started `starts` times before the layers attached.
    pub(crate) fn test_started(layer: u64, starts: u32) -> Self {
        let state = wlr_script::SoundState {
            state: wlr_script::SoundPlayState::Playing,
            volume: 1.,
            starts,
        };
        Self {
            states: vec![(LayerId(layer), state)],
            ..Self::default()
        }
    }
    /// The media frame it belongs to and the started layers.
    pub(crate) fn test_view(&self) -> (u64, Vec<(u64, u32)>) {
        let started = self.states.iter().map(|(id, state)| (id.0, state.starts));
        (self.at, started.collect())
    }
}

impl Reserve {
    pub(super) fn new(key: SourceKey, gain: Gain, cap: usize) -> Result<Self> {
        ensure!(
            (BLOCK..=reserve_cap_frames(MAX_RATE)).contains(&cap),
            "invalid PCM reserve cap"
        );
        Ok(Self {
            key,
            gain,
            admitting: true,
            eof: false,
            next_ordinal: 0,
            next_media_frame: key.media_origin_frame,
            frames: 0,
            cap,
            blocks: VecDeque::new(),
            layers: Layers::Unknown(Vec::with_capacity(PENDING_LAYERS)),
            carried: Vec::new(),
            mixed_to: None,
            carried_at: None,
            recycle: None,
        })
    }

    /// Layers mode: install the mixer and replay commands that arrived first.
    pub(super) fn attach_layers(&mut self, setup: LayerSetup) {
        self.recycle = Some(setup.recycle.clone());
        let mut mixer = Box::new(Mixer::new(setup));
        let seek_later = self.carried_at.is_some();
        for carried in self.carried.drain(..) {
            mixer.resume(&carried, seek_later);
        }
        if let Layers::Unknown(pending) = &mut self.layers {
            for (id, state) in pending.drain(..) {
                mixer.apply_state(id, &state);
            }
        }
        self.layers = Layers::Mixer(mixer);
    }

    /// The producer is ready without layers: the mixed path.
    pub(super) fn settle_layers(&mut self) {
        if matches!(self.layers, Layers::Unknown(_)) {
            self.layers = Layers::None;
        }
    }

    /// A cumulative script state of one layer; `false` when this source
    /// cannot play it (mixed path, or too many layers before setup).
    pub(super) fn layer_state(&mut self, id: LayerId, state: &wlr_script::SoundState) -> bool {
        match &mut self.layers {
            Layers::Mixer(mixer) => {
                mixer.apply_state(id, state);
                true
            }
            Layers::Unknown(pending) => {
                if let Some(slot) = pending.iter_mut().find(|(layer, _)| *layer == id) {
                    slot.1 = *state;
                    true
                } else if pending.len() < PENDING_LAYERS {
                    pending.push((id, *state));
                    true
                } else {
                    false
                }
            }
            Layers::None => false,
        }
    }

    pub(super) fn mixer(&self) -> Option<&Mixer> {
        match &self.layers {
            Layers::Mixer(mixer) => Some(mixer),
            _ => None,
        }
    }

    pub(super) fn mixer_mut(&mut self) -> Option<&mut Mixer> {
        match &mut self.layers {
            Layers::Mixer(mixer) => Some(mixer),
            _ => None,
        }
    }

    pub(super) fn frames(&self) -> usize {
        self.frames
    }
    pub(super) fn gain(&self) -> Gain {
        self.gain
    }
    pub(super) fn set_gain(&mut self, gain: Gain) {
        self.gain = gain;
    }
    /// The layers of this source as another producer of it resumes them;
    /// `None` for a source mixed without layers.
    pub(super) fn carried_layers(&self) -> Option<CarriedLayers> {
        let (layers, states) = match &self.layers {
            Layers::Mixer(mixer) => (mixer.carry().collect(), Vec::new()),
            // Its layers never attached: what it was given itself.
            Layers::Unknown(pending) => (self.carried.clone(), pending.clone()),
            Layers::None => return None,
        };
        Some(CarriedLayers {
            layers,
            states,
            at: self
                .carried_at
                .or(self.mixed_to)
                .unwrap_or(self.key.media_origin_frame),
        })
    }

    /// This producer resumes the layers an earlier one of the same source
    /// left (decision `audio/stall-degradation-wallclock`); playing layers
    /// seek once the stream's first frame is known (`seek_layers`).
    pub(super) fn resume_layers(&mut self, carried: CarriedLayers) {
        let CarriedLayers { layers, states, at } = carried;
        self.carried = layers;
        for (id, state) in &states {
            self.layer_state(*id, state);
        }
        self.carried_at = Some(at);
    }

    /// The resumed stream starts at media frame `first`: playing layers go on
    /// from there, the picture's position, not from where they were heard.
    pub(super) fn seek_layers(&mut self, first: u64) {
        let Some(heard) = self.carried_at.take() else {
            return;
        };
        let gap = first
            .checked_signed_diff(heard)
            .unwrap_or(if first > heard { i64::MAX } else { i64::MIN });
        self.mixed_to = Some(first);
        match &mut self.layers {
            Layers::Mixer(mixer) => mixer.seek_playing(gap),
            Layers::Unknown(_) | Layers::None => {
                for carried in &mut self.carried {
                    carried.seek(gap);
                }
            }
        }
    }
    /// Next admitted `(ordinal, media frame)`: the producer's cursor.
    #[cfg(test)]
    pub(super) fn cursor(&self) -> (u64, u64) {
        (self.next_ordinal, self.next_media_frame)
    }
    /// Resynchronisation after a restart (decision `audio/stall-degradation-wallclock`): drop PCM that is
    /// already behind the clock — every block ending at or before `target`,
    /// and any block starting before `floor` — and report the media frame the
    /// front block now starts at.
    pub(super) fn skip_to(&mut self, target: u64, floor: u64) -> Option<u64> {
        while let Some(block) = self.blocks.front() {
            let end = block.first_media_frame + (block.samples.len() / 2) as u64;
            if end > target && block.first_media_frame >= floor {
                return Some(block.first_media_frame);
            }
            self.accepted_front();
        }
        None
    }
    pub(super) fn has_credit(&self) -> bool {
        self.cap.saturating_sub(self.frames) >= BLOCK
    }
    /// A new admission cap (playback rate changed, decision `audio/rate-scaled-reserve`). A lower
    /// cap than the frames held only stops admission until they play out.
    pub(super) fn set_cap(&mut self, cap: usize) {
        self.cap = cap.clamp(BLOCK, reserve_cap_frames(MAX_RATE));
    }
    pub(super) fn revoke(&mut self) {
        self.admitting = false;
    }
    pub(super) fn mark_eof(&mut self) {
        self.eof = true;
    }
    pub(super) fn ended(&self) -> bool {
        self.eof && self.frames == 0
    }
    /// The source ended before its first PCM: it has nothing to play from
    /// where it starts.
    pub(super) fn ended_at_origin(&self) -> bool {
        self.eof && self.next_media_frame == self.key.media_origin_frame
    }
    pub(super) fn eof(&self) -> bool {
        self.eof
    }
    pub(super) fn prefix_ready(&self) -> bool {
        self.frames >= PREFIX_FRAMES || (self.eof && self.frames != 0)
    }

    pub(super) fn admit(&mut self, mut block: ScenePcmBlock) -> Result<Admission> {
        if !self.admitting || block.epoch != self.key.epoch.get() {
            return Ok(Admission::Stale);
        }
        ensure!(
            !block.samples.is_empty()
                && block.samples.len().is_multiple_of(2)
                && block.samples.len() <= BLOCK * 2
                && block.samples.iter().all(|sample| sample.is_finite()),
            "invalid producer PCM"
        );
        ensure!(
            block.ordinal == self.next_ordinal && block.first_media_frame == self.next_media_frame,
            "producer PCM ordinal/origin discontinuity"
        );
        let frames = block.samples.len() / 2;
        if frames > self.cap.saturating_sub(self.frames) {
            return Ok(Admission::Full(block));
        }
        let next_ordinal = self
            .next_ordinal
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("producer admission ordinal overflow"))?;
        let next_frame = self
            .next_media_frame
            .checked_add(frames as u64)
            .ok_or_else(|| anyhow::anyhow!("producer media origin overflow"))?;
        if self.gain.muted {
            block.samples.fill(0.);
        } else {
            for sample in &mut block.samples {
                *sample = sample.clamp(-1., 1.) * self.gain.volume;
            }
        }
        self.blocks.push_back(block);
        self.frames += frames;
        self.next_ordinal = next_ordinal;
        self.next_media_frame = next_frame;
        Ok(Admission::Accepted)
    }

    fn front(&self) -> Option<&ScenePcmBlock> {
        self.blocks.front()
    }

    fn accepted_front(&mut self) {
        let block = self.blocks.pop_front().expect("submitted front PCM exists");
        self.frames -= block.samples.len() / 2;
        if let Some(recycle) = &self.recycle {
            let _ = recycle.try_send(block.samples);
        }
    }

    /// Mix the front block with this source's layers into `out` once.
    fn render_front(&mut self, out: &mut Vec<f32>) -> Option<(u64, usize, u64)> {
        let block = self.blocks.front()?;
        out.clear();
        out.extend_from_slice(&block.samples);
        if let Layers::Mixer(mixer) = &mut self.layers {
            let master = if self.gain.muted {
                0.
            } else {
                self.gain.volume
            };
            mixer.render(out, master);
            self.mixed_to = Some(block.first_media_frame + (block.samples.len() / 2) as u64);
        }
        Some((
            block.ordinal,
            block.samples.len() / 2,
            block.first_media_frame,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CutStage {
    Preparing,
    RetiringProducer,
    AwaitingVisualWithdrawal,
    AwaitingFreshSubmit,
    Eligible,
}

struct Candidate {
    /// Continuations keep this empty. It carries only their request and gain.
    reserve: Reserve,
    stage: CutStage,
    continuation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Pump {
    Empty,
    Paused,
    Full,
    Accepted { frames: usize },
    Cut(CutReceipt),
}

/// Sole output writer. Producer cleanup, native withdrawal and presentation
/// notifications arrive from their owning adapters; none is inferred from time.
pub(super) struct Handoff {
    /// The renderer-facing (logical) generation: the first native stream's,
    /// kept across restarts of the audio path so cut receipts stay valid.
    output_generation: NonZeroU64,
    next_output_frame: u64,
    /// Logical frame the current native stream started at (0 until a restart).
    native_base: u64,
    /// Generation of the current native stream.
    native_generation: u64,
    accepted_ordinal: u64,
    /// Renderer generation, independent of the retained producer's PCM identity.
    active_key: SourceKey,
    active: Reserve,
    candidate: Option<Candidate>,
    paused: bool,
    stopped: bool,
    /// The mixed front block, rendered once per block.
    mix: Vec<f32>,
    /// The stretched output of the fragment `staged` names; produced once,
    /// resubmitted after `Full` so the stretcher never advances twice.
    out: Vec<f32>,
    staged: Option<Staged>,
    /// Tempo change after the mixer.
    stretcher: Stretcher,
    /// Epoch of the source whose PCM the stretcher holds; another source
    /// (a cut) starts it afresh.
    fed: Option<NonZeroU64>,
    /// The stretcher's tail was appended at the active source's end.
    flushed: bool,
    /// Output frame -> media frame of the active source.
    timeline: Timeline,
    /// The latest requested rate not yet applied (the last one wins).
    requested: Option<u16>,
    /// Latest audible output frame the actor published.
    heard: u64,
    /// Media origin of a fresh stretcher whose first blocks were only
    /// buffered: it belongs to the first fragment it outputs.
    pending_origin: Option<u64>,
    /// (output frame, media frame) where the stretcher's stream starts:
    /// its `produced_frames`/`consumed_frames` and every `RateSwitch` count
    /// from here (set at each reset: first block, cut, restart).
    stream: (u64, u64),
    /// A rate set on the stretcher whose switch point is not reported yet.
    awaiting_switch: bool,
    /// The stretcher's switch already placed on the map.
    placed: Option<RateSwitch>,
}

/// What `out` holds and where its source started for a cut receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Staged {
    fragment: Fragment,
    /// Media frame of the first block fed after a stretcher reset: the
    /// media origin of a cut at this fragment's output frame.
    origin: Option<u64>,
    /// Frames of `out` already accepted: a stretched fragment can exceed
    /// the native submit bound (`BLOCK`), so it is written in pieces.
    sent: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fragment {
    /// Output of the front block (epoch, ordinal); the block is consumed
    /// once this output is accepted.
    Block(NonZeroU64, u64),
    /// The stretcher's tail at the active source's end.
    Tail,
}

impl Handoff {
    pub(super) fn new(output_generation: NonZeroU64, active: Reserve) -> Self {
        Self {
            output_generation,
            next_output_frame: 0,
            native_base: 0,
            native_generation: output_generation.get(),
            accepted_ordinal: 0,
            active_key: active.key,
            timeline: Timeline::new(0, active.key.media_origin_frame, RATE_ONE),
            active,
            candidate: None,
            paused: false,
            stopped: false,
            mix: Vec::with_capacity(BLOCK * 2),
            out: Vec::with_capacity(BLOCK * 2),
            staged: None,
            stretcher: Stretcher::new(2),
            fed: None,
            flushed: false,
            requested: None,
            heard: 0,
            pending_origin: None,
            stream: (0, 0),
            awaiting_switch: false,
            placed: None,
        }
    }

    /// Request playback at `rate` hundredths (validated by the caller). It
    /// takes effect at the next fragment the stretcher produces, once no
    /// earlier change is still ahead of the audible frame: at most one
    /// change is in flight, and requests in between merge (the last wins).
    pub(super) fn request_rate(&mut self, rate: u16) {
        self.requested = Some(rate);
        let cap = reserve_cap_frames(self.reserve_rate());
        self.active.set_cap(cap);
        if let Some(reserve) = self.candidate_mut() {
            reserve.set_cap(cap);
        }
    }

    /// The rate the reserve is sized for: the faster of the current and the
    /// requested one, so a raised rate finds its depth already filling.
    fn reserve_rate(&self) -> u16 {
        self.stretcher.rate().max(self.requested.unwrap_or(0))
    }

    /// The active reserve holds the depth a replacement or restart needs at
    /// the current rate (decisions `audio/looped-source-spare-decoder`, `audio/rate-scaled-reserve`).
    pub(super) fn reserve_ready(&self) -> bool {
        self.active.frames() >= reserve_frames(self.reserve_rate())
    }

    /// Slope at the audible frame: the rate the listener hears now.
    pub(super) fn audible_rate(&self) -> u16 {
        self.timeline.rate_at(self.heard)
    }

    /// The audible output frame published by the actor. History before it
    /// is dropped; a change at or before it is no longer in flight.
    pub(super) fn hear(&mut self, frame: u64) {
        self.heard = self.heard.max(frame);
        self.timeline.forget_before(self.heard);
    }

    fn in_flight(&self) -> bool {
        let start = self.timeline.segments()[0].output;
        self.awaiting_switch || self.timeline.next_after(self.heard.max(start)).is_some()
    }

    /// Hand the requested rate to the stretcher if no change is in flight.
    /// The map gets its segment from the stretcher's own switch point
    /// (`place_switch`), not from where the actor believes the output is.
    fn apply_rate(&mut self) {
        let Some(rate) = self.requested else {
            return;
        };
        if self.in_flight() {
            return;
        }
        self.requested = None;
        if rate == self.stretcher.rate() {
            return;
        }
        self.stretcher.set_rate(rate);
        self.awaiting_switch = true;
        self.shrink_reserve();
    }

    /// Put the stretcher's reported switch on the map: its output frame and
    /// media frame count from the stream start, so the segment is exactly
    /// where the stretched audio changes slope.
    fn place_switch(&mut self) {
        let switch = self.stretcher.rate_switch();
        if switch.is_none() || switch == self.placed {
            // `None` after a process: the set rate was already in effect.
            self.awaiting_switch = false;
            return;
        }
        let switch = switch.expect("checked above");
        self.placed = Some(switch);
        self.awaiting_switch = false;
        let output = self.stream.0 + switch.output_frame;
        let media = self.stream.1 + switch.input_frame;
        if self.timeline.media_at(output) == media {
            self.timeline.set_rate_at(output, switch.rate);
        } else {
            // Never expected: a switch is continuous with the stream. The
            // stretcher is the truth; the renderer never goes back.
            eprintln!(
                "managed audio warning: rate switch {switch:?} at output {output} is media \
                 {media}, the map says {}; the map restarts there",
                self.timeline.media_at(output)
            );
            self.timeline.restart(output, media, switch.rate);
        }
    }

    /// A lowered rate shrinks the reserve only once it plays.
    fn shrink_reserve(&mut self) {
        let cap = reserve_cap_frames(self.reserve_rate());
        self.active.set_cap(cap);
        if let Some(reserve) = self.candidate_mut() {
            reserve.set_cap(cap);
        }
    }

    /// While no native stream writes (degraded, decision `audio/stall-degradation-wallclock`): the change
    /// starts at `frame`, ahead of the wall clock by the native lead. The
    /// stretcher takes it too; the restarted stream begins at the map's
    /// rate (`rebase` resets the stretcher, which keeps its rate).
    pub(super) fn apply_rate_detached(&mut self, frame: u64) {
        let Some(rate) = self.requested else {
            return;
        };
        if self.in_flight() {
            return;
        }
        self.requested = None;
        let frame = frame.max(self.next_output_frame);
        if rate == self.timeline.rate_at(frame) {
            return;
        }
        self.stretcher.set_rate(rate);
        self.timeline.set_rate_at(frame, rate);
        self.shrink_reserve();
    }

    /// The map at `frame` for a clock observation; `None` while it is the
    /// identity of the cut (every 1x publication stays byte-identical).
    pub(super) fn mapping(&self, cut: Option<CutReceipt>, frame: u64) -> Option<Mapping> {
        let segments = self.timeline.segments();
        let identity = cut.is_none_or(|cut| {
            segments.iter().all(|segment| {
                segment.rate == RATE_ONE
                    && segment.output.checked_sub(cut.output_frame)
                        == segment.media.checked_sub(cut.media_origin_frame)
            })
        });
        if identity {
            return None;
        }
        // Native evidence can still point into the queue before a renderer cut.
        // Its new clock extrapolates from the cut frame until that audio is heard.
        let from = frame
            .max(segments[0].output)
            .max(cut.map_or(0, |cut| cut.output_frame));
        Some(Mapping {
            media: self.timeline.media_at(from),
            rate: self.timeline.rate_at(from),
            next: self.timeline.next_after(from).map(|segment| Change {
                frame: segment.output,
                media: segment.media,
                rate: segment.rate,
            }),
        })
    }

    /// Media frame at output frame `frame` of the active source.
    pub(super) fn media_at(&self, frame: u64) -> u64 {
        self.timeline.media_at(frame)
    }

    /// First output frame that reaches media frame `media`.
    pub(super) fn output_at(&self, media: u64) -> Result<u64> {
        super::rate::output_at(&self.timeline, media)
    }

    /// The active source ended and everything it produced was accepted,
    /// including the stretcher's tail: the first call at the end stages that
    /// tail for the next `pump` (nothing at 1x, so the end is as before).
    pub(super) fn ended(&mut self) -> bool {
        if !self.active.ended() {
            return false;
        }
        if !self.flushed {
            self.flushed = true;
            if self.fed == Some(self.active.key.epoch) {
                self.out.clear();
                self.stretcher.flush(&mut self.out);
                self.place_switch();
                if !self.out.is_empty() {
                    self.staged = Some(Staged {
                        fragment: Fragment::Tail,
                        origin: None,
                        sent: 0,
                    });
                }
            }
        }
        self.staged.is_none()
    }

    #[cfg(test)]
    pub(super) fn timeline(&self) -> &Timeline {
        &self.timeline
    }
    #[cfg(test)]
    pub(super) fn heard(&self) -> u64 {
        self.heard
    }
    #[cfg(test)]
    pub(super) fn stretcher(&self) -> &Stretcher {
        &self.stretcher
    }

    /// Drop the stretcher's buffered audio (cut, restart): a hard cut.
    fn reset_stretcher(&mut self) {
        self.stretcher.reset();
        self.staged = None;
        self.fed = None;
        self.flushed = false;
        self.pending_origin = None;
        self.awaiting_switch = false;
        self.placed = None;
    }

    /// The output took no PCM yet, of any source.
    pub(super) fn never_played(&self) -> bool {
        self.accepted_ordinal == 0
    }
    pub(super) fn stage(&self) -> Option<CutStage> {
        self.candidate.as_ref().map(|candidate| candidate.stage)
    }
    pub(super) fn active(&self) -> &Reserve {
        &self.active
    }
    pub(super) fn active_mut(&mut self) -> &mut Reserve {
        &mut self.active
    }
    /// The wallpaper's volume or mute changed live: PCM admitted from now on,
    /// and the layers mixed from now on, take `gain`, for the playing source
    /// and for a prepared one alike (decision `audio/sound-belongs-to-wallpaper`).
    /// Admitted PCM keeps its old gain, so the change is heard within one
    /// reserve depth, as at a cut.
    pub(super) fn set_gain(&mut self, gain: Gain) {
        self.active.set_gain(gain);
        if let Some(candidate) = &mut self.candidate {
            candidate.reserve.set_gain(gain);
        }
    }
    pub(super) fn candidate_mut(&mut self) -> Option<&mut Reserve> {
        self.candidate
            .as_mut()
            .filter(|candidate| !candidate.continuation)
            .map(|candidate| &mut candidate.reserve)
    }
    pub(super) fn candidate_request(&self) -> Option<NonZeroU64> {
        self.candidate
            .as_ref()
            .map(|candidate| candidate.reserve.key.request)
    }
    pub(super) fn active_epoch(&self) -> NonZeroU64 {
        self.active_key.epoch
    }
    pub(super) fn next_output_frame(&self) -> u64 {
        self.next_output_frame
    }
    pub(super) fn output_generation(&self) -> NonZeroU64 {
        self.output_generation
    }
    pub(super) fn native_base(&self) -> u64 {
        self.native_base
    }
    pub(super) fn native_generation(&self) -> u64 {
        self.native_generation
    }

    /// A restarted producer of the active source replaces its reserve
    /// (decision `audio/stall-degradation-wallclock`). Only outside a destructive replacement: a candidate
    /// may still be preparing, nothing of it has been retired yet.
    pub(super) fn replace_active(&mut self, reserve: Reserve) -> Result<()> {
        ensure!(
            !self.stopped
                && self
                    .candidate
                    .as_ref()
                    .is_none_or(|candidate| candidate.stage == CutStage::Preparing)
                && reserve.key.request == self.active.key.request
                && reserve.key.epoch == self.active.key.epoch,
            "active reserve replaced during a destructive handoff or by another source"
        );
        self.active = reserve;
        self.active.set_cap(reserve_cap_frames(self.reserve_rate()));
        // Ordinals restart in the new reserve; a staged mix of the old one
        // must never be submitted for it, nor its buffered tail played.
        self.reset_stretcher();
        Ok(())
    }

    /// A new native stream starts at logical frame `frame`: the frames in
    /// between were never written (the degraded gap). Never goes back.
    pub(super) fn rebase(&mut self, frame: u64, native_generation: u64) -> Result<()> {
        ensure!(
            frame >= self.next_output_frame,
            "native restart would rewind the output timeline"
        );
        self.next_output_frame = frame;
        self.native_base = frame;
        self.native_generation = native_generation;
        // The timeline is kept: it already maps `frame` to the media the
        // restarted reserve starts at (`output_at`), within one frame.
        self.reset_stretcher();
        Ok(())
    }

    pub(super) fn cancel_preparation(&mut self, request: NonZeroU64) -> Result<()> {
        let candidate = self
            .candidate
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing audio candidate"))?;
        ensure!(
            candidate.reserve.key.request == request && candidate.stage == CutStage::Preparing,
            "cannot restore old CPU producer after retirement boundary"
        );
        self.candidate = None;
        Ok(())
    }

    pub(super) fn prepare(&mut self, reserve: Reserve) -> Result<()> {
        let mut reserve = reserve;
        reserve.set_cap(reserve_cap_frames(self.reserve_rate()));
        self.prepare_source(reserve, false)
    }

    pub(super) fn prepare_continuation(&mut self, key: SourceKey, gain: Gain) -> Result<()> {
        self.prepare_source(Reserve::new(key, gain, BLOCK)?, true)
    }

    fn prepare_source(&mut self, reserve: Reserve, continuation: bool) -> Result<()> {
        ensure!(
            !self.stopped && self.candidate.is_none(),
            "audio replacement already pending or stopped"
        );
        ensure!(
            reserve.key.epoch != self.active.key.epoch
                && reserve.key.epoch != self.active_key.epoch
                && reserve.key.request != self.active.key.request
                && reserve.key.request != self.active_key.request,
            "replacement identity reused"
        );
        self.candidate = Some(Candidate {
            reserve,
            stage: CutStage::Preparing,
            continuation,
        });
        Ok(())
    }

    /// Revocation precedes the owning worker's cancellation, so a racing queued
    /// old block cannot acquire output credit after a replacement starts.
    pub(super) fn begin_producer_retirement(&mut self, request: NonZeroU64) -> Result<NonZeroU64> {
        let reserve_ready = self.reserve_ready();
        let candidate = self
            .candidate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing audio candidate"))?;
        ensure!(
            !self.paused
                && !self.stopped
                && candidate.reserve.key.request == request
                && candidate.stage == CutStage::Preparing,
            "stale audio retirement request"
        );
        if candidate.continuation {
            // The visual fence still applies, and the retained producer keeps its credit.
            candidate.stage = CutStage::AwaitingVisualWithdrawal;
        } else {
            ensure!(
                reserve_ready && candidate.reserve.prefix_ready(),
                "real PCM reserve/prefix not ready for producer retirement"
            );
            self.active.revoke();
            candidate.stage = CutStage::RetiringProducer;
        }
        Ok(self.active.key.epoch)
    }

    /// Caller must have observed actual successful worker join and clean producer
    /// retirement. The pure state machine tests only this receipt's identity/order.
    pub(super) fn producer_joined_clean(
        &mut self,
        request: NonZeroU64,
        epoch: NonZeroU64,
    ) -> Result<()> {
        let candidate = self
            .candidate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing audio candidate"))?;
        ensure!(
            candidate.reserve.key.request == request
                && epoch == self.active.key.epoch
                && candidate.stage == CutStage::RetiringProducer,
            "stale/early producer retirement receipt"
        );
        candidate.stage = CutStage::AwaitingVisualWithdrawal;
        Ok(())
    }

    pub(super) fn visual_withdrawn(&mut self, request: NonZeroU64) -> Result<()> {
        let candidate = self
            .candidate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing audio candidate"))?;
        ensure!(
            candidate.reserve.key.request == request
                && candidate.stage == CutStage::AwaitingVisualWithdrawal,
            "stale/early native withdrawal receipt"
        );
        candidate.stage = CutStage::AwaitingFreshSubmit;
        Ok(())
    }

    pub(super) fn fresh_submit(&mut self, request: NonZeroU64) -> Result<()> {
        let candidate = self
            .candidate
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("missing audio candidate"))?;
        ensure!(
            !self.stopped
                && candidate.reserve.key.request == request
                && candidate.stage == CutStage::AwaitingFreshSubmit,
            "stale/early B submission receipt"
        );
        candidate.stage = CutStage::Eligible;
        Ok(())
    }

    pub(super) fn pause(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub(super) fn stop(&mut self) {
        self.stopped = true;
        self.active.revoke();
        if let Some(reserve) = self.candidate_mut() {
            reserve.revoke();
        }
    }

    /// Backend loss invalidates all cut receipts. The owner performs actual native
    /// retirement/recovery; this never creates a new generation or repeats PCM.
    pub(super) fn invalidate(&mut self) {
        self.stop();
    }

    /// Write the next fragment: the front block, mixed with its layers and
    /// stretched to the current rate, or the stretcher's tail at the end.
    /// A block the stretcher only buffered is consumed without output; a
    /// fragment refused with `Full` is resubmitted as is next time, so the
    /// stretcher never advances twice for one fragment.
    pub(super) fn pump(
        &mut self,
        mut submit: impl FnMut(&[f32], std::time::Duration) -> Result<SubmitStatus>,
    ) -> Result<Pump> {
        ensure!(!self.stopped, "managed output is stopped/quarantined");
        if self.paused {
            return Ok(Pump::Paused);
        }
        let eligible = self
            .candidate
            .as_ref()
            .filter(|candidate| candidate.stage == CutStage::Eligible);
        let cut = eligible.is_some();
        let replacement = eligible.is_some_and(|candidate| !candidate.continuation);
        let staged = loop {
            let reserve = if replacement {
                &self.candidate.as_ref().expect("eligible candidate").reserve
            } else {
                &self.active
            };
            let epoch = reserve.key.epoch;
            let front = reserve
                .front()
                .map(|block| (block.ordinal, block.first_media_frame));
            if let Some(staged) = self.staged {
                let current = match staged.fragment {
                    Fragment::Block(staged_epoch, ordinal) => {
                        staged_epoch == epoch && front.is_some_and(|(front, _)| front == ordinal)
                    }
                    Fragment::Tail => !replacement && front.is_none(),
                };
                if current {
                    break staged;
                }
                self.staged = None;
            }
            let Some((ordinal, first_media_frame)) = front else {
                ensure!(
                    self.active.admitting && !replacement,
                    "real reserve depleted during handoff"
                );
                // The stretcher's tail is staged by `ended`.
                return Ok(Pump::Empty);
            };
            // Another source's PCM never continues in the stretcher.
            let fresh = self.fed != Some(epoch);
            if fresh {
                self.reset_stretcher();
                self.fed = Some(epoch);
                self.pending_origin = Some(first_media_frame);
                self.stream = (self.next_output_frame, first_media_frame);
                if !replacement {
                    // A restarted stream (first block, decision
                    // `audio/stall-degradation-wallclock`) starts where its
                    // first block is, not where the old map extrapolates.
                    self.timeline.restart(
                        self.next_output_frame,
                        first_media_frame,
                        self.stretcher.rate(),
                    );
                }
            }
            self.apply_rate();
            let reserve = if replacement {
                &mut self.candidate.as_mut().expect("eligible candidate").reserve
            } else {
                &mut self.active
            };
            reserve
                .render_front(&mut self.mix)
                .expect("front PCM exists");
            self.out.clear();
            self.stretcher.process(&self.mix, &mut self.out);
            self.place_switch();
            let reserve = if replacement {
                &mut self.candidate.as_mut().expect("eligible candidate").reserve
            } else {
                &mut self.active
            };
            if self.out.is_empty() {
                // Buffered only: the block is consumed; a fresh source's
                // origin waits for its first output.
                reserve.accepted_front();
                continue;
            }
            break *self.staged.insert(Staged {
                fragment: Fragment::Block(epoch, ordinal),
                origin: self.pending_origin.take(),
                sent: 0,
            });
        };
        let total = self.out.len() / 2;
        let frames = (total - staged.sent).min(BLOCK);
        let piece = &self.out[staged.sent * 2..(staged.sent + frames) * 2];
        let next_frame = self
            .next_output_frame
            .checked_add(frames as u64)
            .ok_or_else(|| anyhow::anyhow!("output frame cursor overflow"))?;
        let ordinal = self
            .accepted_ordinal
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("output ordinal overflow"))?;
        let pts = wlr_audio::frames::frame_time(self.next_output_frame);
        if submit(piece, pts)? == SubmitStatus::Full {
            return Ok(Pump::Full);
        }
        let sent = staged.sent + frames;
        self.staged = (sent < total).then_some(Staged { sent, ..staged });
        let receipt = if cut {
            let media_origin_frame = if replacement {
                staged
                    .origin
                    .ok_or_else(|| anyhow::anyhow!("cut fragment without its media origin"))?
            } else {
                self.media_at(self.next_output_frame)
            };
            let candidate = self.candidate.take().expect("accepted cut candidate");
            self.active_key = candidate.reserve.key;
            if replacement {
                self.active = candidate.reserve;
                self.timeline.restart(
                    self.next_output_frame,
                    media_origin_frame,
                    self.stretcher.rate(),
                );
            } else {
                // Admitted PCM keeps its old gain, so the new gain is heard within one reserve depth (decision `audio/manager-sound-handover`).
                self.active.set_gain(candidate.reserve.gain);
            }
            Some(CutReceipt {
                request: self.active_key.request,
                output_generation: self.output_generation,
                output_frame: self.next_output_frame,
                producer_epoch: self.active.key.epoch,
                media_origin_frame,
                accepted_ordinal: ordinal,
            })
        } else {
            None
        };
        if sent == total && matches!(staged.fragment, Fragment::Block(..)) {
            self.active.accepted_front();
        }
        self.next_output_frame = next_frame;
        self.accepted_ordinal = ordinal;
        Ok(receipt.map_or(Pump::Accepted { frames }, Pump::Cut))
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/pcm.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/managed_audio/integrity.rs"]
mod integrity;
