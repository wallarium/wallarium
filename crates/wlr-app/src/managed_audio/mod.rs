//! One managed group output; CPU producer ownership is independent of surfaces.
pub(crate) mod clock;
mod feeder;
pub(crate) mod ipc;
pub(crate) mod mixer;
mod output;
mod pcm;
mod producer;
mod rate;
pub(crate) mod sound_ipc;

pub(crate) use output::{AudioHealth, Command, DegradeReason, Event, Output, Preparation, Start};
pub(crate) use pcm::CarriedLayers;
pub(crate) use producer::Recipe;

use std::{num::NonZeroU64, time::Duration};

use anyhow::{Result, ensure};

const RATE: u64 = wlr_audio::SAMPLE_RATE as u64;
const BLOCK: usize = wlr_audio::BLOCK_FRAMES;
// Video: at most one already-started restart1s, then aggregate cleanup1s.
const RESTART_BOUND: Duration = Duration::from_secs(1);
const CLEANUP_BOUND: Duration = Duration::from_secs(1);
const SERVICE_BOUND: Duration = Duration::from_millis(50);
/// A live clock with evidence older than this fails and the renderer detaches
/// from managed audio. Until then a late observation can hold the visual clock.
const LOST: Duration = Duration::from_secs(2);
const WITHDRAW_BOUND: Duration = Duration::from_millis(200);
const FRESH_SUBMIT_BOUND: Duration = Duration::from_millis(100);
const RESERVE_FRAMES: usize = ((RESTART_BOUND.as_millis()
    + CLEANUP_BOUND.as_millis()
    + 2 * SERVICE_BOUND.as_millis()
    + WITHDRAW_BOUND.as_millis()
    + FRESH_SUBMIT_BOUND.as_millis())
    * 48) as usize
    + BLOCK;
// The mixed path plays a lagging source as silence after its stall bound;
// a full reserve must outlast that wait, or the output underruns first
// (decision `audio/lagging-source-silence-catch-up`).
const _: () = assert!(
    wlr_video::SCENE_SOURCE_STALL_BOUND.as_millis()
        < (RESERVE_FRAMES as u128) * 1000 / RATE as u128
);
/// The 1x cap; production sizes the cap by rate (`reserve_cap_frames`).
#[cfg(test)]
const RESERVE_CAP_FRAMES: usize = RESERVE_FRAMES + 2 * BLOCK;

/// The reserve budget is wall-clock time (a source replacement or restart),
/// while the reserve holds media frames: above 1x the same time consumes
/// `rate` times as many (decision `audio/rate-scaled-reserve`).
/// Below 1x the depth stays as at 1x: shrinking it would save little memory
/// and leave no margin for a rate raised on the fly.
fn rate_scaled(frames: usize, rate: u16) -> usize {
    let scale = usize::from(rate.max(wlr_audio::tempo::RATE_ONE));
    frames * scale / usize::from(wlr_audio::tempo::RATE_ONE)
}

/// Reserve depth a replacement or restart needs at `rate` hundredths.
fn reserve_frames(rate: u16) -> usize {
    rate_scaled(RESERVE_FRAMES, rate)
}

/// The manager's bound on a destructive replacement from its producer
/// retirement to the commit at an unchanged rate (`Stage::AudioHandoff`).
const AUDIO_HANDOFF_BUDGET: Duration = Duration::from_secs(3);

/// The manager's bound on a destructive replacement that also changes the
/// rate from `from` to `to` hundredths (decision `audio/independent-rate-at-retirement`).
/// The rate reaches the actor with the producer retirement, and the actor
/// retires the old producer only once the reserve holds the depth of the
/// faster rate (`Handoff::reserve_ready`). A raised rate first fills the
/// missing depth: the bound grows by that depth as wall-clock time, which a
/// producer outrunning the new rate by 1x fills.
pub(crate) fn handoff_budget(from: u16, to: u16) -> Duration {
    let missing = reserve_frames(from.max(to)) - reserve_frames(from);
    AUDIO_HANDOFF_BUDGET + Duration::from_nanos(missing as u64 * 1_000_000_000 / RATE)
}

/// Reserve admission cap at `rate` hundredths.
fn reserve_cap_frames(rate: u16) -> usize {
    rate_scaled(RESERVE_FRAMES, rate) + 2 * BLOCK
}

/// Lead of the next loop cycle's decoder at `rate` (decision `audio/loop-boundary-last-block-swap`): the lead
/// covers a cold start in wall-clock time, so above 1x it grows in media frames.
fn loop_standby_lead(rate: u16) -> u64 {
    let scale = u64::from(rate.max(wlr_audio::tempo::RATE_ONE));
    wlr_video::LOOP_STANDBY_LEAD_FRAMES * scale / u64::from(wlr_audio::tempo::RATE_ONE)
}
const PREFIX_FRAMES: usize = 4_800;
// CPU reserve length is independent of accepted native playback lead.
//
// The lead is counted from the audible position, so it also pays for the
// device latency (18-31 ms measured on PipeWire) and the server's reads of one
// or two graph quanta at a time. 150 ms leaves the server about 95 ms of PCM:
// a stall of the actor or producer up to ~90 ms is inaudible (100 ms left
// ~50 ms). Decision `audio/startup-underrun-low-headroom`.
const MAX_OUTPUT_LEAD: Duration = Duration::from_millis(150);
/// The native stream starts once one whole lead is accepted (start by fill),
/// not after the 100 ms source prefix.
const START_FRAMES: u64 = MAX_OUTPUT_LEAD.as_millis() as u64 * RATE / 1_000;
/// Conservative PipeWire graph quantum: the default `clock.max-quantum`.
/// The pulse protocol does not expose the actual quantum (decision `audio/buffer-request-prebuf-tlength`).
const SERVER_QUANTUM_FRAMES: u32 = 2_048;
/// Native request of the managed output: the server starts (and restarts after
/// an underrun) only with two quanta buffered, and its target holds them plus
/// one request. PipeWire splits an adjusted target into node latency and
/// buffer: buffer = (target + 2 x minreq) / 2 = 4576 frames >= prebuf + minreq.
const NATIVE_BUFFER: wlr_audio::BufferRequest = wlr_audio::BufferRequest {
    target_frames: 4 * SERVER_QUANTUM_FRAMES,
    prebuf_frames: 2 * SERVER_QUANTUM_FRAMES,
    min_request_frames: BLOCK as u32,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceKey {
    request: NonZeroU64,
    epoch: NonZeroU64,
    media_origin_frame: u64,
}

/// Where a shown source left off: its sound goes on from there instead of
/// from the start (decision `manager/output-change-parked-processes`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Resume {
    /// The picture's media time, which the sound's clock counts from.
    pub(crate) position: Duration,
    /// The scene's sound layers as its last actor left them; `None` when the
    /// source is mixed from its start, or its sound ended elsewhere.
    pub(crate) layers: Option<CarriedLayers>,
}

impl SourceKey {
    /// The source that starts at the picture's media time `position`.
    pub(crate) fn starting_at(mut self, position: Duration) -> Self {
        // Up to the next whole frame: the picture never steps back to its sound.
        let frames = (position.as_nanos() * u128::from(RATE)).div_ceil(1_000_000_000);
        self.media_origin_frame = u64::try_from(frames).unwrap_or(u64::MAX);
        self
    }

    pub(crate) fn request(self) -> u64 {
        self.request.get()
    }

    pub(crate) fn new(request: u64, epoch: u64) -> Result<Self> {
        Ok(Self {
            request: NonZeroU64::new(request)
                .ok_or_else(|| anyhow::anyhow!("zero source request"))?,
            epoch: NonZeroU64::new(epoch).ok_or_else(|| anyhow::anyhow!("zero producer epoch"))?,
            media_origin_frame: 0,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Gain {
    volume: f32,
    muted: bool,
}

impl Gain {
    pub(crate) fn new(volume: f32, muted: bool) -> Result<Self> {
        ensure!(
            volume.is_finite() && (0. ..=1.).contains(&volume),
            "invalid managed audio gain"
        );
        Ok(Self { volume, muted })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutReceipt {
    request: NonZeroU64,
    output_generation: NonZeroU64,
    output_frame: u64,
    producer_epoch: NonZeroU64,
    media_origin_frame: u64,
    accepted_ordinal: u64,
}

impl CutReceipt {
    /// The first PCM of an actor's own source `key`: nothing precedes it.
    fn initial(key: SourceKey, output_generation: NonZeroU64) -> Self {
        Self {
            request: key.request,
            output_generation,
            output_frame: 0,
            producer_epoch: key.epoch,
            media_origin_frame: key.media_origin_frame,
            accepted_ordinal: 1,
        }
    }
    pub(crate) fn request(self) -> u64 {
        self.request.get()
    }
    fn local_frame(self, output_frame: u64) -> Result<Option<u64>> {
        if output_frame < self.output_frame {
            return Ok(None);
        }
        self.media_origin_frame
            .checked_add(output_frame - self.output_frame)
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("managed media frame overflow"))
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/clock_runtime.rs"]
mod clock_runtime;

#[cfg(test)]
#[path = "../../tests/managed_audio/layers_live.rs"]
mod layers_live;
