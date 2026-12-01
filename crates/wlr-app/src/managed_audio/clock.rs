//! Shared Linux monotonic domain; no serialized std::Instant or wall clock.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::time::Duration;

use super::{CutReceipt, RATE, SERVICE_BOUND};
use wlr_audio::frames::{frame_time, saturating_frames};

/// Freshness follows the publisher's contract instead of a frame cadence. The
/// output actor publishes at most every `SERVICE_BOUND` (plus one 5 ms actor
/// tick) and only evidence that is itself at most `SERVICE_BOUND` old; the
/// renderer reader wakes every 5 ms. Paused presentation, frame caps and
/// reduce never enter this bound: the reader and publisher run on their own
/// threads.
const FRESH_NS: u64 = 2 * SERVICE_BOUND.as_nanos() as u64 + FRESH_SLACK_NS;
/// Actor tick + reader wake + one ordinary scheduler delay.
const FRESH_SLACK_NS: u64 = 20_000_000;
/// A live endpoint that has published nothing for this long is lost, not late.
/// Until then a late observation holds the visual clock instead of failing it.
const LOST_NS: u64 = 2_000_000_000;
/// One late-clock warning per this interval per renderer clock.
const WARN_INTERVAL_NS: u64 = 10_000_000_000;

/// A fixed conversion between two monotonic representations. Reusing the
/// anchor means retransmitting the same native Instant keeps the same timestamp.
pub(crate) struct Domain {
    instant: std::time::Instant,
    ns: u64,
}
impl Domain {
    pub(crate) fn new() -> Result<Self> {
        for _ in 0..4 {
            let before = std::time::Instant::now();
            let ns = monotonic_ns()?;
            let after = std::time::Instant::now();
            if let Ok(domain) = Self::from_bracket(before, ns, after) {
                return Ok(domain);
            }
        }
        anyhow::bail!("cannot establish native clock anchor within 1ms skew")
    }
    pub(super) fn from_bracket(
        before: std::time::Instant,
        ns: u64,
        after: std::time::Instant,
    ) -> Result<Self> {
        ensure!(
            ns != 0
                && after
                    .checked_duration_since(before)
                    .is_some_and(|gap| gap <= Duration::from_millis(1)),
            "native clock anchor skew exceeds 1ms"
        );
        // The monotonic read precedes `after`: this never deliberately maps a
        // current native Instant into the future. Its bias is bounded by 1ms.
        Ok(Self { instant: after, ns })
    }
    pub(crate) fn at(&self, instant: std::time::Instant) -> Result<u64> {
        let mapped = if let Some(delta) = instant.checked_duration_since(self.instant) {
            self.ns.checked_add(u64::try_from(delta.as_nanos())?)
        } else {
            self.ns.checked_sub(u64::try_from(
                self.instant.duration_since(instant).as_nanos(),
            )?)
        };
        mapped.ok_or_else(|| anyhow::anyhow!("native monotonic timestamp overflow"))
    }
}

pub(crate) fn monotonic_ns() -> Result<u64> {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let seconds = u64::try_from(time.tv_sec)?;
    let nanos = u64::try_from(time.tv_nsec)?;
    ensure!(nanos < 1_000_000_000, "invalid monotonic nanoseconds");
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(nanos))
        .ok_or_else(|| anyhow::anyhow!("monotonic clock overflow"))
}

impl CutReceipt {
    pub(crate) fn value(self) -> Value {
        json!({"request":self.request.get(),"generation":self.output_generation.get(),
            "output_frame":self.output_frame,"epoch":self.producer_epoch.get(),
            "origin":self.media_origin_frame,"ordinal":self.accepted_ordinal})
    }
    pub(crate) fn parse(value: &Value, request: u64) -> Result<Self> {
        let number = |name: &str| {
            value[name]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("invalid cut {name}"))
        };
        let nonzero = |name: &str| -> Result<std::num::NonZeroU64> {
            std::num::NonZeroU64::new(number(name)?)
                .ok_or_else(|| anyhow::anyhow!("zero cut {name}"))
        };
        ensure!(number("request")? == request, "cut request mismatch");
        let receipt = Self {
            request: nonzero("request")?,
            output_generation: nonzero("generation")?,
            output_frame: number("output_frame")?,
            producer_epoch: nonzero("epoch")?,
            media_origin_frame: number("origin")?,
            accepted_ordinal: number("ordinal")?,
        };
        ensure!(
            receipt.accepted_ordinal != 0
                && (receipt.output_frame != 0 || receipt.media_origin_frame == 0),
            "invalid media cut"
        );
        Ok(receipt)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Observation {
    generation: u64,
    frame: u64,
    at: u64,
    running: bool,
    accepted: u64,
    /// Wall-clock position of a degraded audio path (decision `audio/stall-degradation-wallclock`).
    detached: bool,
    /// Output->media map while it is not the cut's identity (playback rate).
    mapping: Option<super::rate::Mapping>,
}

impl Observation {
    /// Media frame shown at output frame `frame`; `None` before the cut.
    fn media_frame(self, cut: CutReceipt, frame: u64) -> Result<Option<u64>> {
        let Some(mapping) = self.mapping else {
            return cut.local_frame(frame);
        };
        if frame < cut.output_frame {
            return Ok(None);
        }
        // The actor's map starts at the cut: an observation of the previous
        // source's audio still playing counts from there.
        Ok(Some(
            mapping.media_at(self.frame.max(cut.output_frame), frame),
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Finished {
    position: Duration,
    at: u64,
    /// Slope of the freewheel after the end: the last audible rate.
    rate: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MediaClock {
    cut: Option<CutReceipt>,
    observation: Option<Observation>,
    last: Duration,
    draining_end: Option<u64>,
    finished: Option<Finished>,
    snapshot: Option<super::ipc::Snapshot>,
    late: Late,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MediaTime {
    pub(crate) position: Duration,
    /// Visual prediction through the queued rate map, without advancing the observed clock.
    pub(crate) projected_position: Duration,
    /// The native clock has started and can still advance through accepted PCM.
    #[cfg(test)]
    pub(crate) advancing: bool,
    /// Wall time to play the accepted output PCM still ahead of this sample.
    #[cfg(test)]
    pub(crate) queued_duration: Duration,
}

impl MediaTime {
    fn without_pcm(position: Duration) -> Self {
        Self {
            position,
            projected_position: position,
            #[cfg(test)]
            advancing: false,
            #[cfg(test)]
            queued_duration: Duration::ZERO,
        }
    }
}

/// Late-observation accounting for rate-limited diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Late {
    episodes: u64,
    in_episode: bool,
    max_age: u64,
    warned_at: Option<u64>,
}

impl MediaClock {
    /// Validate a complete publication on a scalar copy before changing the
    /// renderer's clock. Endpoint identity is checked by the owned reader.
    pub(crate) fn apply(&mut self, snapshot: super::ipc::Snapshot) -> Result<()> {
        if let Some(old) = self.snapshot {
            ensure!(old.identity == snapshot.identity, "clock endpoint changed");
            if snapshot.ordinal < old.ordinal {
                return Ok(());
            }
            if snapshot.ordinal == old.ordinal {
                ensure!(snapshot == old, "different clock snapshot reused ordinal");
                return Ok(());
            }
        }
        let mut next = *self;
        if let Some(cut) = snapshot.cut {
            next.cut(&cut.value(), snapshot.identity.request.get())?;
        } else if next.cut.is_some() {
            // A reliable controller cut can overtake pre-cut datagrams
            // already queued on the independent endpoint. Ignore only that
            // prefix; an endpoint that published a cut may never retract it.
            ensure!(
                self.snapshot.is_none_or(|old| old.cut.is_none()),
                "renderer cut disappeared"
            );
            next.snapshot = Some(snapshot);
            *self = next;
            return Ok(());
        }
        // Ordered controller fallback can overtake a queued direct publication.
        // Such a publication cannot undo an already confirmed terminal state.
        if next.finished.is_none()
            && let Some(clock) = snapshot.clock
        {
            next.observe(&clock.value())?;
        }
        if let Some(boundary) = snapshot.draining {
            next.draining(&boundary.value(), snapshot.identity.request.get())?;
        }
        if let Some(end) = snapshot.ended {
            next.finish(&end.value(), snapshot.identity.request.get())?;
        }
        next.snapshot = Some(snapshot);
        *self = next;
        Ok(())
    }
    pub(crate) fn cut(&mut self, value: &Value, request: u64) -> Result<()> {
        let cut = CutReceipt::parse(value, request)?;
        ensure!(
            self.cut.is_none_or(|old| old == cut),
            "native media cut changed for same renderer"
        );
        self.cut = Some(cut);
        // A continuation renderer starts at the media position of its cut.
        self.last = self.last.max(frame_time(cut.media_origin_frame));
        Ok(())
    }
    pub(crate) fn observe(&mut self, value: &Value) -> Result<()> {
        let number = |name: &str| {
            value[name]
                .as_u64()
                .ok_or_else(|| anyhow::anyhow!("invalid media clock {name}"))
        };
        let frame = number("frame")?;
        let observation = Observation {
            generation: number("generation")?,
            frame,
            at: number("at")?,
            running: value["running"]
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("missing clock running state"))?,
            accepted: number("accepted")?,
            detached: super::ipc::detached_flag(value)?,
            mapping: super::ipc::mapping(value, frame)?,
        };
        ensure!(
            self.finished.is_none() && observation.frame <= observation.accepted,
            "clock after EOS or beyond accepted PCM"
        );
        ensure!(
            observation.generation != 0 && observation.at != 0,
            "zero native media clock identity"
        );
        if let Some(old) = self.observation {
            // Returning from a detached (wall-clock) episode, the resynchronised
            // native position may sit just behind the wall clock: the renderer
            // then holds its visual time (`sample` never goes back) until the
            // sound catches up. Only that transition may regress.
            ensure!(
                old.generation == observation.generation
                    && (old.detached
                        || (observation.frame >= old.frame
                            && observation.at >= old.at
                            && observation.accepted >= old.accepted)),
                "native media clock generation/regression"
            );
        }
        self.observation = Some(observation);
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn sample(&mut self, now: u64) -> Result<Duration> {
        Ok(self.sample_with_state(now)?.position)
    }

    #[cfg(test)]
    pub(crate) fn sample_with_state(&mut self, now: u64) -> Result<MediaTime> {
        self.sample_with_lead(now, Duration::ZERO)
    }

    pub(crate) fn sample_with_lead(&mut self, now: u64, lead: Duration) -> Result<MediaTime> {
        if let Some(finished) = self.finished {
            let elapsed = now
                .checked_sub(finished.at)
                .ok_or_else(|| anyhow::anyhow!("future EOS clock"))?;
            let elapsed = super::rate::scale_nanos(elapsed, finished.rate)?;
            self.last = finished
                .position
                .checked_add(Duration::from_nanos(elapsed))
                .ok_or_else(|| anyhow::anyhow!("EOS freewheel overflow"))?;
            return Ok(MediaTime::without_pcm(self.last));
        }
        let Some(cut) = self.cut else {
            return Ok(MediaTime::without_pcm(Duration::ZERO));
        };
        let Some(observation) = self.observation else {
            return Ok(MediaTime::without_pcm(self.last));
        };
        ensure!(
            observation.generation == cut.output_generation.get(),
            "media clock/cut generation mismatch"
        );
        let age = now
            .checked_sub(observation.at)
            .ok_or_else(|| anyhow::anyhow!("future native media observation"))?;
        if observation.detached && age <= LOST_NS {
            // Degraded audio (decision `audio/stall-degradation-wallclock`): the publisher's frame is wall-clock
            // time, so extrapolating it is exact. It neither holds at a late
            // observation nor stops at accepted PCM: the picture keeps running.
            // A publisher silent for `LOST_NS` is still lost below.
            self.late.in_episode = false;
            let delta = if observation.running {
                u64::try_from(u128::from(age) * u128::from(RATE) / 1_000_000_000)?
            } else {
                0
            };
            let mut frame = observation
                .frame
                .checked_add(delta)
                .ok_or_else(|| anyhow::anyhow!("media clock frame overflow"))?;
            if let Some(end) = self.draining_end {
                frame = frame.min(end);
            }
            let position = observation
                .media_frame(cut, frame)?
                .map(frame_time)
                .unwrap_or_default();
            self.last = self.last.max(position);
            return Ok(MediaTime::without_pcm(self.last));
        }
        if age > LOST_NS {
            ensure!(
                self.draining_end.is_some(),
                "native media observation stale: none for {} ms",
                age / 1_000_000
            );
            // A known final sealed tail may await drain/disconnect. Retain the
            // last observed position; accepted-end is not an audible clock.
            return Ok(MediaTime::without_pcm(self.last));
        }
        if age > FRESH_NS && observation.running {
            // Late evidence never advances visuals: hold the last accepted
            // position until a fresh observation arrives (no freewheel).
            self.note_late(age, now);
            return Ok(MediaTime::without_pcm(self.last));
        }
        self.late.in_episode = false;
        let delta = if observation.running {
            age * RATE / 1_000_000_000
        } else {
            0
        };
        let mut frame = observation
            .frame
            .checked_add(delta)
            .ok_or_else(|| anyhow::anyhow!("media clock frame overflow"))?;
        let queued_end = observation
            .accepted
            .min(self.draining_end.unwrap_or(u64::MAX));
        frame = frame.min(queued_end);
        let position = observation.media_frame(cut, frame)?.map(frame_time);
        let advancing = observation.running
            && frame > cut.output_frame
            && frame < queued_end
            && position.is_some_and(|position| !position.is_zero() && position >= self.last);
        let position = position.unwrap_or_default();
        self.last = self.last.max(position);
        let projected_position = if advancing && !lead.is_zero() {
            // Clamp in output frames first. The audible rate can change
            // between the current frame and the accepted tail.
            let projected_frame = observation
                .frame
                .saturating_add(saturating_frames(
                    Duration::from_nanos(age).saturating_add(lead),
                ))
                .min(queued_end);
            observation
                .media_frame(cut, projected_frame)?
                .map_or(self.last, |frame| self.last.max(frame_time(frame)))
        } else {
            self.last
        };
        Ok(MediaTime {
            position: self.last,
            projected_position,
            #[cfg(test)]
            advancing,
            #[cfg(test)]
            queued_duration: frame_time(queued_end - frame),
        })
    }

    fn note_late(&mut self, age: u64, now: u64) {
        if !self.late.in_episode {
            self.late.in_episode = true;
            self.late.episodes += 1;
        }
        self.late.max_age = self.late.max_age.max(age);
        if self
            .late
            .warned_at
            .is_none_or(|at| now.saturating_sub(at) >= WARN_INTERVAL_NS)
        {
            self.late.warned_at = Some(now);
            eprintln!(
                "hosted media clock late: observation age {} ms (fresh bound {} ms, lost at {} ms); holding visual time; episodes={} max_age_ms={}",
                age / 1_000_000,
                FRESH_NS / 1_000_000,
                LOST_NS / 1_000_000,
                self.late.episodes,
                self.late.max_age / 1_000_000
            );
        }
    }

    pub(crate) fn draining(&mut self, value: &Value, request: u64) -> Result<()> {
        let cut = self
            .cut
            .ok_or_else(|| anyhow::anyhow!("EOS before accepted media cut"))?;
        ensure!(
            cut.request.get() == request && value["generation"] == cut.output_generation.get(),
            "EOS request/generation mismatch"
        );
        let frame = value["output_frame"]
            .as_u64()
            .ok_or_else(|| anyhow::anyhow!("missing EOS frame"))?;
        ensure!(
            frame >= cut.output_frame && self.draining_end.is_none_or(|old| old == frame),
            "EOS frame changed/regressed"
        );
        self.draining_end = Some(frame);
        Ok(())
    }
    pub(crate) fn finish(&mut self, value: &Value, request: u64) -> Result<()> {
        self.draining(value, request)?;
        ensure!(
            value["server_tail_drained"] == true,
            "missing clean server drain report"
        );
        let at = value["at"]
            .as_u64()
            .filter(|at| *at != 0)
            .ok_or_else(|| anyhow::anyhow!("invalid EOS timestamp"))?;
        let frame = self.draining_end.expect("validated EOS frame");
        if let Some(old) = self.finished {
            ensure!(old.at == at, "native EOS timestamp changed");
            return Ok(());
        }
        let cut = self.cut.expect("validated media cut");
        let media = match self.observation {
            Some(observation) => observation.media_frame(cut, frame)?,
            None => cut.local_frame(frame)?,
        };
        let position = frame_time(media.expect("EOS after cut"));
        let rate = self
            .observation
            .and_then(|observation| observation.mapping)
            .map_or(wlr_audio::tempo::RATE_ONE, |mapping| {
                mapping
                    .next
                    .filter(|next| next.frame <= frame)
                    .map_or(mapping.rate, |next| next.rate)
            });
        self.finished = Some(Finished {
            position: self.last.max(position),
            at,
            rate,
        });
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/managed_audio/clock.rs"]
mod tests;
