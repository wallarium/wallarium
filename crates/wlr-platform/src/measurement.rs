//! Optional bounded native submission observations, without display or lifecycle authority.
//!
//! The caller supplies actual Linux CLOCK_MONOTONIC readings and externally bound
//! kernel clock identity. This module does not derive clock provenance from Instant.
//! Poll only at an existing control boundary, never during an acquired GPU frame.

use std::{error::Error, fmt, num::NonZeroU64, time::Duration};
#[cfg(unix)]
use std::{io, os::unix::net::UnixDatagram};

use crate::VisualBinding;

#[cfg(test)]
#[path = "measurement_tests.rs"]
mod tests;

const SECOND_NS: u128 = 1_000_000_000;
const MIN_SPAN_NS: u64 = 120_000_000_000;
/// At most256KiB of raw timestamps; JSON digits require at most688129 bytes.
pub const MAX_SUBMISSION_STAMPS: usize = 32_768;
/// Exact binary request length. Oversized datagrams are rejected, never truncated.
pub const REQUEST_BYTES: usize = 32;
/// Exact binary ACK length; ACK delivery never grants native retirement.
pub const ACK_BYTES: usize = 48;
const REQUEST_MAGIC: &[u8; 8] = b"WLPROBE1";
const ACK_MAGIC: &[u8; 8] = b"WLACK001";

/// Actual boot/time-namespace identity supplied and bound by the outer caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockDomain {
    /// Parsed kernel boot UUID, not a caller-chosen run label.
    pub boot_id: [u8; 16],
    /// Device of the followed /proc/self/ns/time handle.
    pub namespace_dev: u64,
    /// Inode of that same time-namespace handle.
    pub namespace_ino: u64,
    /// Exact kernel monotonic time-namespace offset, in nanoseconds.
    pub monotonic_offset_ns: i128,
    /// Exact kernel boottime time-namespace offset, in nanoseconds.
    pub boottime_offset_ns: i128,
}

/// A caller-supplied CLOCK_MONOTONIC reading, never an Instant-derived epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonotonicStamp {
    domain: ClockDomain,
    ns: u64,
}

impl MonotonicStamp {
    /// Wraps a real kernel reading; the caller retains provenance responsibility.
    pub fn from_clock_monotonic_ns(domain: ClockDomain, ns: u64) -> Self {
        Self { domain, ns }
    }
    /// Returns raw CLOCK_MONOTONIC nanoseconds.
    pub fn ns(self) -> u64 {
        self.ns
    }
    /// Returns the supplied kernel domain, without certifying its provenance.
    pub fn domain(self) -> ClockDomain {
        self.domain
    }
}

/// Ordered readings enclosing the complete endpoint capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadBracket {
    before: MonotonicStamp,
    after: MonotonicStamp,
}

impl ReadBracket {
    /// Validates domain and time order, without reading a clock or doing I/O.
    /// # Errors
    /// Rejects differing clock domains or reversed timestamps.
    pub fn new(before: MonotonicStamp, after: MonotonicStamp) -> Result<Self, Fault> {
        if before.domain != after.domain {
            return Err(Fault::ClockDomain);
        }
        if after.ns < before.ns {
            return Err(Fault::TimeOrder);
        }
        Ok(Self { before, after })
    }
    /// Returns the actual reading before capture.
    pub fn before(self) -> MonotonicStamp {
        self.before
    }
    /// Returns the actual reading after capture.
    pub fn after(self) -> MonotonicStamp {
        self.after
    }
}

/// Stable source identity; frame ordinal, animation time and PTS are excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SourceIdentity {
    /// One scene renderer/session revision, including effective property changes.
    Scene { session: u64, revision: u64 },
    /// One decoder/media generation with an unchanged effective configuration.
    Video { session: u64, generation: u64 },
    /// Observed CEF identity, unchanged for the complete measurement window.
    Web {
        instance: u64,
        epoch: u64,
        viewport_generation: u64,
        document_revision: u64,
        property_revision: u64,
    },
}

/// Exact native and source binding that must remain stable inside this probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasurementIdentity {
    /// Already delivered native connection/surface/geometry binding.
    pub visual: VisualBinding,
    /// Checked generation of this actual GPU renderer instance, never a frame ordinal.
    pub renderer_generation: u64,
    /// Stable renderer/session/property identity, not the current frame number.
    pub source: SourceIdentity,
}

impl MeasurementIdentity {
    fn complete(self) -> bool {
        let native = self.visual;
        native.connection_generation != 0
            && self.renderer_generation != 0
            && native.surface_generation != 0
            && native.geometry_revision != 0
            && native.size.physical.width != 0
            && native.size.physical.height != 0
            && native.size.css_size.iter().all(|size| *size != 0)
            && native.size.scale120 != 0
            && match self.source {
                SourceIdentity::Scene { session, .. } | SourceIdentity::Video { session, .. } => {
                    session != 0
                }
                SourceIdentity::Web {
                    instance,
                    document_revision,
                    ..
                } => instance != 0 && document_revision != 0,
            }
    }
}

/// Caller counters for distinct stages; source uploads are not presentations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeCounters {
    /// Presenter attempts, including skipped acquisitions and failures.
    pub attempts: u64,
    /// Successful native submissions only, including repeated source images.
    pub successful_submissions: u64,
    /// New source images uploaded, independently of successful native submission.
    pub source_uploads: u64,
    /// Source update invocations, independent of frame permission.
    pub updates: u64,
}

impl NativeCounters {
    fn difference(self, before: Self) -> Option<Self> {
        Some(Self {
            attempts: self.attempts.checked_sub(before.attempts)?,
            successful_submissions: self
                .successful_submissions
                .checked_sub(before.successful_submissions)?,
            source_uploads: self.source_uploads.checked_sub(before.source_uploads)?,
            updates: self.updates.checked_sub(before.updates)?,
        })
    }
}

/// Owned endpoint captured wholly inside its actual clock read bracket.
#[derive(Debug)]
pub struct CapturedEndpoint {
    bracket: ReadBracket,
    identity: MeasurementIdentity,
    counters: NativeCounters,
}

impl CapturedEndpoint {
    /// Owns a caller capture; neither this value nor construction certifies pixels.
    pub fn new(
        bracket: ReadBracket,
        identity: MeasurementIdentity,
        counters: NativeCounters,
    ) -> Self {
        Self {
            bracket,
            identity,
            counters,
        }
    }
    /// Returns the complete actual capture bracket.
    pub fn bracket(&self) -> ReadBracket {
        self.bracket
    }
    /// Returns the stable native/source binding.
    pub fn identity(&self) -> MeasurementIdentity {
        self.identity
    }
    /// Returns stage-specific cumulative counters.
    pub fn counters(&self) -> NativeCounters {
        self.counters
    }
}

/// Independent phases; lifecycle factory/retirement captures are not these phases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// First measurement endpoint after externally verified warmup.
    Start,
    /// Independent measurement endpoint before shutdown.
    End,
}

/// One nonce/sequence-bound request, with a fixed binary transport representation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    nonce: u64,
    sequence: u64,
    phase: Phase,
}

impl Request {
    /// Creates a request. Probe validates nonce, exact sequence and phase order.
    pub fn new(nonce: u64, sequence: u64, phase: Phase) -> Self {
        Self {
            nonce,
            sequence,
            phase,
        }
    }
    /// Returns the requested phase.
    pub fn phase(self) -> Phase {
        self.phase
    }
    /// Returns the run nonce to correlate the external control receipt.
    pub fn nonce(self) -> u64 {
        self.nonce
    }
    /// Returns the exact request sequence,1 for Start and2 for End.
    pub fn sequence(self) -> u64 {
        self.sequence
    }
    /// Encodes exactly32 little-endian bytes with zero reserved fields.
    pub fn encode(self) -> [u8; REQUEST_BYTES] {
        let mut bytes = [0; REQUEST_BYTES];
        bytes[..8].copy_from_slice(REQUEST_MAGIC);
        bytes[8..16].copy_from_slice(&self.nonce.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.sequence.to_le_bytes());
        bytes[24] = match self.phase {
            Phase::Start => 1,
            Phase::End => 2,
        };
        bytes
    }
    #[cfg(unix)]
    fn decode(bytes: &[u8]) -> Result<Self, Fault> {
        if bytes.len() != REQUEST_BYTES
            || &bytes[..8] != REQUEST_MAGIC
            || bytes[25..].iter().any(|byte| *byte != 0)
        {
            return Err(Fault::MalformedRequest);
        }
        let word = |range: std::ops::Range<usize>| {
            let mut value = [0; 8];
            value.copy_from_slice(&bytes[range]);
            u64::from_le_bytes(value)
        };
        let phase = match bytes[24] {
            1 => Phase::Start,
            2 => Phase::End,
            _ => return Err(Fault::MalformedRequest),
        };
        Ok(Self::new(word(8..16), word(16..24), phase))
    }
}

/// Evidence failure only; it never authorizes stopping or changing a wallpaper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum Fault {
    /// Malformed, oversized or unsupported control message.
    MalformedRequest = 1,
    /// Request belongs to a different run.
    WrongNonce,
    /// Duplicate, stale or out-of-order phase/sequence.
    RequestOrder,
    /// Caller could not capture this endpoint.
    CaptureFailed,
    /// Kernel clock domain changed or did not match the supplied binding.
    ClockDomain,
    /// Clock readings or submission timestamps moved backwards/repeated.
    TimeOrder,
    /// Capture preceded the declared earliest measurement start.
    BeforeWarmup,
    /// No complete bounded probe finished before its finite deadline.
    Deadline,
    /// Native/source/property generation or geometry changed.
    IdentityChanged,
    /// A cumulative stage counter reset or was inconsistent.
    CounterReset,
    /// Successful counter delta does not match the retained submission events.
    CountMismatch,
    /// End capture does not prove120s of conservative counter coverage.
    ShortSpan,
    /// End or timestamps exceeded the predeclared maximum capture span.
    SpanExceeded,
    /// Bounded timestamp storage could not retain every submission event.
    TimestampOverflow,
    /// A bounded ACK could not be delivered completely without waiting.
    AckLost,
    /// Control descriptor I/O failed.
    ControlIo,
    /// Start measurement endpoint is absent.
    MissingStart,
    /// End measurement endpoint is absent.
    MissingEnd,
    /// Caller did not confirm actual native retirement.
    RetirementUnconfirmed,
    /// Both actual phase ACK send completions were not confirmed.
    MissingAck,
    /// Caller observed exhaustion of a checked identity generation counter.
    GenerationOverflow,
    /// Caller observed exhaustion of a checked cumulative counter.
    CounterOverflow,
}

/// Explicit finite timing/storage budget, separate from absolute system uptime.
#[derive(Clone, Copy, Debug)]
pub struct ProbeSchedule {
    /// Earliest capture permitted after externally bound warmup.
    pub earliest_start: MonotonicStamp,
    /// Absolute CLOCK_MONOTONIC control/capture deadline.
    pub deadline: MonotonicStamp,
    /// Maximum actual start/end capture span, used to bound timestamp storage.
    pub max_capture_span: Duration,
    /// Existing configured submission cap, from1 through240.
    pub max_fps: u32,
}

/// Invalid opt-in setup, before any product/native callback changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigureError(&'static str);
impl fmt::Display for ConfigureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}
impl Error for ConfigureError {}

/// Validated finite opt-in configuration; no default turns measurement on.
#[derive(Debug)]
pub struct ProbeConfig {
    nonce: NonZeroU64,
    schedule: ProbeSchedule,
    max_span_ns: u64,
    stamp_limit: usize,
}

impl ProbeConfig {
    /// Validates clock/timing and derives storage from span and cap, never uptime.
    /// # Errors
    /// Rejects missing identity, invalid/oversized budgets or allocation arithmetic.
    pub fn new(nonce: u64, schedule: ProbeSchedule) -> Result<Self, ConfigureError> {
        let nonce = NonZeroU64::new(nonce).ok_or(ConfigureError("zero run nonce"))?;
        let domain = schedule.earliest_start.domain;
        if domain != schedule.deadline.domain
            || domain.boot_id == [0; 16]
            || domain.namespace_ino == 0
        {
            return Err(ConfigureError(
                "kernel clock binding missing or inconsistent",
            ));
        }
        if !(1..=240).contains(&schedule.max_fps) {
            return Err(ConfigureError("submission cap outside1..240"));
        }
        let max_span_ns = u64::try_from(schedule.max_capture_span.as_nanos())
            .map_err(|_| ConfigureError("capture span overflow"))?;
        if max_span_ns < MIN_SPAN_NS
            || schedule
                .deadline
                .ns
                .checked_sub(schedule.earliest_start.ns)
                .is_none_or(|span| span < MIN_SPAN_NS)
        {
            return Err(ConfigureError("finite capture must allow120s"));
        }
        let count =
            (u128::from(max_span_ns) * u128::from(schedule.max_fps)).div_ceil(SECOND_NS) + 2;
        let stamp_limit =
            usize::try_from(count).map_err(|_| ConfigureError("timestamp count overflow"))?;
        if stamp_limit > MAX_SUBMISSION_STAMPS {
            return Err(ConfigureError(
                "capture budget exceeds bounded timestamp storage",
            ));
        }
        Ok(Self {
            nonce,
            schedule,
            max_span_ns,
            stamp_limit,
        })
    }
    /// Returns the bounded number of retained successful submission timestamps.
    pub fn stamp_limit(&self) -> usize {
        self.stamp_limit
    }
}

#[derive(Debug)]
enum State {
    Armed,
    Started,
    Ended,
}

/// First failure is sticky; bounded accounting remains explicit under hostile input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Loss {
    /// First invalidating fault, never overwritten by later messages.
    pub first_fault: Option<Fault>,
    /// Saturated fault count; overflow is separately explicit.
    pub fault_count: u64,
    /// True if the fault counter itself exhausted its numeric range.
    pub count_overflow: bool,
}

/// Fixed-size transport acknowledgement, independent of post-retirement export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ack {
    request: Request,
    result: Result<ReadBracket, Fault>,
}

impl Ack {
    /// Returns the request that caused this ACK or rejection.
    pub fn request(self) -> Request {
        self.request
    }
    /// Returns captured endpoint timing or explicit evidence rejection.
    pub fn result(self) -> Result<ReadBracket, Fault> {
        self.result
    }
    /// Encodes one48-byte ACK; endpoint times are present only on success.
    pub fn encode(self) -> [u8; ACK_BYTES] {
        let mut bytes = [0; ACK_BYTES];
        bytes[..8].copy_from_slice(ACK_MAGIC);
        bytes[8..16].copy_from_slice(&self.request.nonce.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.request.sequence.to_le_bytes());
        bytes[24] = match self.request.phase {
            Phase::Start => 1,
            Phase::End => 2,
        };
        match self.result {
            Ok(bracket) => {
                bytes[32..40].copy_from_slice(&bracket.before.ns.to_le_bytes());
                bytes[40..48].copy_from_slice(&bracket.after.ns.to_le_bytes());
            }
            Err(fault) => bytes[25] = fault as u8,
        }
        bytes
    }
}

/// In-memory two-phase state; no native retirement, filesystem or scheduling authority.
#[derive(Debug)]
pub struct Probe {
    config: ProbeConfig,
    state: State,
    start: Option<CapturedEndpoint>,
    end: Option<CapturedEndpoint>,
    timestamps: Vec<u64>,
    last_clock: Option<u64>,
    acks_sent: [bool; 2],
    loss: Loss,
}

impl Probe {
    /// Allocates only the bounded opt-in buffer before the measurement window.
    /// # Errors
    /// Returns allocation failure, without affecting product lifecycle.
    pub fn new(config: ProbeConfig) -> Result<Self, std::collections::TryReserveError> {
        let mut timestamps = Vec::new();
        timestamps.try_reserve_exact(config.stamp_limit)?;
        Ok(Self {
            config,
            state: State::Armed,
            start: None,
            end: None,
            timestamps,
            last_clock: None,
            acks_sent: [false; 2],
            loss: Loss::default(),
        })
    }
    /// Returns current bounded evidence-loss accounting.
    pub fn loss(&self) -> Loss {
        self.loss
    }
    /// Invalidates evidence only; no stop token or presenter callback is touched.
    pub fn invalidate(&mut self, fault: Fault) {
        self.loss.first_fault.get_or_insert(fault);
        match self.loss.fault_count.checked_add(1) {
            Some(count) => self.loss.fault_count = count,
            None => self.loss.count_overflow = true,
        }
    }
    fn clock(&mut self, stamp: MonotonicStamp) -> Result<(), Fault> {
        if stamp.domain != self.config.schedule.earliest_start.domain {
            return Err(Fault::ClockDomain);
        }
        if self.last_clock.is_some_and(|previous| stamp.ns < previous) {
            return Err(Fault::TimeOrder);
        }
        self.last_clock = Some(stamp.ns);
        Ok(())
    }
    /// Checks the finite deadline at an existing caller control boundary.
    pub fn tick(&mut self, now: MonotonicStamp) {
        if let Err(fault) = self.clock(now) {
            self.invalidate(fault);
        } else if !matches!(self.state, State::Ended) && now.ns >= self.config.schedule.deadline.ns
        {
            self.invalidate(Fault::Deadline);
        }
    }
    fn request(&self, request: Request) -> Result<(), Fault> {
        if request.nonce != self.config.nonce.get() {
            return Err(Fault::WrongNonce);
        }
        match (&self.state, request.sequence, request.phase) {
            (State::Armed, 1, Phase::Start) | (State::Started, 2, Phase::End) => Ok(()),
            _ => Err(Fault::RequestOrder),
        }
    }
    /// Captures once after request validation, without formatting or output I/O.
    pub fn capture(
        &mut self,
        request: Request,
        capture: impl FnOnce(Phase) -> Result<CapturedEndpoint, Fault>,
    ) -> Ack {
        let result = (|| {
            self.request(request)?;
            if let Some(fault) = self.loss.first_fault {
                return Err(fault);
            }
            let endpoint = capture(request.phase)?;
            self.clock(endpoint.bracket.before)?;
            self.clock(endpoint.bracket.after)?;
            if endpoint.bracket.after.ns >= self.config.schedule.deadline.ns {
                return Err(Fault::Deadline);
            }
            if endpoint.counters.successful_submissions > endpoint.counters.attempts {
                return Err(Fault::CounterReset);
            }
            if !endpoint.identity.complete() {
                return Err(Fault::IdentityChanged);
            }
            let bracket = endpoint.bracket;
            match request.phase {
                Phase::Start => {
                    if bracket.before.ns < self.config.schedule.earliest_start.ns {
                        return Err(Fault::BeforeWarmup);
                    }
                    self.start = Some(endpoint);
                    self.state = State::Started;
                }
                Phase::End => {
                    if !self.acks_sent[0] {
                        return Err(Fault::MissingAck);
                    }
                    let start = self.start.as_ref().ok_or(Fault::MissingStart)?;
                    if endpoint.identity != start.identity {
                        return Err(Fault::IdentityChanged);
                    }
                    let span = bracket
                        .before
                        .ns
                        .checked_sub(start.bracket.after.ns)
                        .ok_or(Fault::TimeOrder)?;
                    if span < MIN_SPAN_NS {
                        return Err(Fault::ShortSpan);
                    }
                    if bracket.after.ns - start.bracket.before.ns > self.config.max_span_ns {
                        return Err(Fault::SpanExceeded);
                    }
                    let delta = endpoint
                        .counters
                        .difference(start.counters)
                        .ok_or(Fault::CounterReset)?;
                    if delta.successful_submissions > delta.attempts {
                        return Err(Fault::CounterReset);
                    }
                    if delta.successful_submissions != self.timestamps.len() as u64 {
                        return Err(Fault::CountMismatch);
                    }
                    self.end = Some(endpoint);
                    self.state = State::Ended;
                }
            }
            Ok(bracket)
        })();
        if let Err(fault) = result {
            self.invalidate(fault);
        }
        Ack { request, result }
    }
    /// Records a complete immediate ACK send, never an intention or peer receipt.
    ///
    /// Alternate transports must call this only after their complete bounded
    /// nonblocking write. The supplied Control performs that check itself. A
    /// successful datagram send queues data. Verify receipt at the peer separately.
    pub fn ack_sent(&mut self, ack: Ack) {
        let index = match ack.request.phase {
            Phase::Start => 0,
            Phase::End => 1,
        };
        let endpoint = if index == 0 { &self.start } else { &self.end };
        let expected_sequence = index as u64 + 1;
        if ack.request.nonce != self.config.nonce.get()
            || ack.request.sequence != expected_sequence
            || ack.result.ok() != endpoint.as_ref().map(|endpoint| endpoint.bracket)
            || self.acks_sent[index]
        {
            self.invalidate(Fault::RequestOrder);
        } else if ack.result.is_ok() {
            self.acks_sent[index] = true;
        }
    }
    /// Records one actual successful submit; repeats remain distinct submissions.
    ///
    /// Call with the actual CLOCK_MONOTONIC timestamp and stable source identity,
    /// never for an upload, callback or permission request. Before/after-window
    /// product submissions are ignored. No buffer growth or output I/O occurs.
    pub fn record_submission(&mut self, stamp: MonotonicStamp, identity: MeasurementIdentity) {
        if !matches!(self.state, State::Started) || self.loss.first_fault.is_some() {
            return;
        }
        let result = (|| {
            if !self.acks_sent[0] {
                return Err(Fault::MissingAck);
            }
            self.clock(stamp)?;
            let start = self.start.as_ref().ok_or(Fault::MissingStart)?;
            if identity != start.identity {
                return Err(Fault::IdentityChanged);
            }
            if stamp.ns < start.bracket.after.ns
                || self
                    .timestamps
                    .last()
                    .is_some_and(|previous| stamp.ns <= *previous)
            {
                return Err(Fault::TimeOrder);
            }
            if stamp.ns >= self.config.schedule.deadline.ns {
                return Err(Fault::Deadline);
            }
            if stamp.ns - start.bracket.before.ns > self.config.max_span_ns {
                return Err(Fault::SpanExceeded);
            }
            if self.timestamps.len() >= self.config.stamp_limit {
                return Err(Fault::TimestampOverflow);
            }
            self.timestamps.push(stamp.ns);
            Ok(())
        })();
        if let Err(fault) = result {
            self.invalidate(fault);
        }
    }
    /// Moves owned endpoints/storage after the caller's actual retirement check.
    ///
    /// None explicitly preserves uncertain retirement; supplied stamps must come
    /// from the caller after real native retirement, never from a timer or ACK.
    pub fn finish(mut self, retired_at: Option<MonotonicStamp>) -> ProbePacket {
        match retired_at {
            Some(stamp) => {
                if let Err(fault) = self.clock(stamp) {
                    self.invalidate(fault);
                }
            }
            None => self.invalidate(Fault::RetirementUnconfirmed),
        }
        if self.start.is_none() {
            self.invalidate(Fault::MissingStart);
        } else if self.end.is_none() {
            self.invalidate(Fault::MissingEnd);
        }
        if self.acks_sent != [true, true] {
            self.invalidate(Fault::MissingAck);
        }
        ProbePacket {
            nonce: self.config.nonce,
            start: self.start,
            end: self.end,
            timestamps: self.timestamps.into_boxed_slice(),
            retired_at,
            loss: self.loss,
            acks_sent: self.acks_sent,
        }
    }
}

/// Immutable owned observations. Successful submission never means scanout.
#[derive(Debug)]
pub struct ProbePacket {
    nonce: NonZeroU64,
    start: Option<CapturedEndpoint>,
    end: Option<CapturedEndpoint>,
    timestamps: Box<[u64]>,
    retired_at: Option<MonotonicStamp>,
    loss: Loss,
    acks_sent: [bool; 2],
}

/// Exact nearest-rank statistics for retained within-window submission gaps.
#[derive(Debug, PartialEq, Eq)]
pub struct GapQuantiles {
    /// Number of complete gaps; it is not the number of independent experiments.
    pub gap_count: usize,
    /// Exact observed50th percentile, in nanoseconds.
    pub p50_ns: u64,
    /// Exact observed95th percentile, in nanoseconds.
    pub p95_ns: u64,
    /// Exact observed99th percentile, in nanoseconds.
    pub p99_ns: u64,
}

impl ProbePacket {
    /// Returns this externally bound run nonce.
    pub fn nonce(&self) -> u64 {
        self.nonce.get()
    }
    /// Returns independent measurement endpoints, which may be absent on failure.
    pub fn endpoints(&self) -> (Option<&CapturedEndpoint>, Option<&CapturedEndpoint>) {
        (self.start.as_ref(), self.end.as_ref())
    }
    /// Returns all retained successful submission times, never sampled best frames.
    pub fn submission_timestamps_ns(&self) -> &[u64] {
        &self.timestamps
    }
    /// Returns sticky failure/loss state, without a product PASS verdict.
    pub fn loss(&self) -> Loss {
        self.loss
    }
    /// Returns whether the Start and End ACK sends completed successfully.
    pub fn ack_sends(&self) -> [bool; 2] {
        self.acks_sent
    }
    /// Returns the caller's actual post-retirement clock reading, if confirmed.
    pub fn retired_at(&self) -> Option<MonotonicStamp> {
        self.retired_at
    }
    /// Computes quantiles only after confirmed retirement and complete evidence.
    ///
    /// Only gaps whose two timestamps are inside the conservative measurement
    /// window are included. This measures successful submissions, not GPU frame
    /// time, fresh source cadence or compositor display. Fewer than two events
    /// return None. Bounded allocation/sorting occur after retirement only.
    /// # Errors
    /// Returns the first evidence fault or post-retirement allocation failure.
    pub fn gap_quantiles(&self) -> Result<Option<GapQuantiles>, QuantileError> {
        if let Some(fault) = self.loss.first_fault {
            return Err(QuantileError::Invalid(fault));
        }
        if self.retired_at.is_none() {
            return Err(QuantileError::Invalid(Fault::RetirementUnconfirmed));
        }
        let (Some(start), Some(end)) = (&self.start, &self.end) else {
            return Err(QuantileError::Invalid(Fault::MissingEnd));
        };
        let mut gaps = Vec::new();
        gaps.try_reserve_exact(self.timestamps.len().saturating_sub(1))
            .map_err(|_| QuantileError::Allocation)?;
        for pair in self.timestamps.windows(2) {
            if pair[0] >= start.bracket.after.ns && pair[1] <= end.bracket.before.ns {
                gaps.push(pair[1] - pair[0]);
            }
        }
        if gaps.is_empty() {
            return Ok(None);
        }
        gaps.sort_unstable();
        let rank = |percent: usize| gaps[(gaps.len() * percent).div_ceil(100) - 1];
        Ok(Some(GapQuantiles {
            gap_count: gaps.len(),
            p50_ns: rank(50),
            p95_ns: rank(95),
            p99_ns: rank(99),
        }))
    }
}

/// Post-retirement analysis failure, separate from wallpaper lifecycle errors.
#[derive(Debug, PartialEq, Eq)]
pub enum QuantileError {
    /// Evidence was already incomplete or invalid.
    Invalid(Fault),
    /// Bounded post-retirement gap storage could not be allocated.
    Allocation,
}
impl fmt::Display for QuantileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "submission gap analysis: {self:?}")
    }
}
impl Error for QuantileError {}

/// One existing event-loop control-boundary outcome, without lifecycle authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlPoll {
    /// No queued request; nothing was captured or sent.
    Idle,
    /// One complete ACK was queued, possibly rejecting evidence; no peer receipt.
    AckSent,
    /// Evidence is invalid and no complete ACK was delivered.
    EvidenceInvalid,
}

/// A dedicated owned connected datagram descriptor; no threads or logger exist.
#[cfg(unix)]
#[derive(Debug)]
pub struct Control {
    socket: UnixDatagram,
}

#[cfg(unix)]
impl Control {
    /// Owns a dedicated connected endpoint and makes only it nonblocking.
    ///
    /// The caller must supply a distinct control socket, not a duplicate of a
    /// product/log descriptor. Open-file-description flags are shared by dup.
    /// # Errors
    /// Returns setup I/O failure; the caller must keep product lifecycle separate.
    pub fn new(socket: UnixDatagram) -> io::Result<Self> {
        socket.peer_addr()?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket })
    }
    /// A second descriptor of the control socket for the event loop to watch:
    /// readiness only wakes the loop, requests are read by [`Self::poll`].
    /// # Errors
    /// Returns the descriptor duplication failure.
    #[cfg(target_os = "linux")]
    pub(crate) fn wake_fd(&self) -> io::Result<UnixDatagram> {
        self.socket.try_clone()
    }
    /// Consumes at most one datagram and attempts at most one immediate ACK.
    ///
    /// Capture is called only for a valid next request. Malformed floods, full
    /// queues, peer loss and capture errors invalidate evidence, never block or
    /// request product stop. The caller supplies the real clock for deadline checks.
    pub fn poll(
        &mut self,
        probe: &mut Probe,
        now: MonotonicStamp,
        capture: impl FnOnce(Phase) -> Result<CapturedEndpoint, Fault>,
    ) -> ControlPoll {
        probe.tick(now);
        let mut buffer = [0; REQUEST_BYTES + 1];
        let request = match self.socket.recv(&mut buffer) {
            Ok(size) => Request::decode(&buffer[..size]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return ControlPoll::Idle,
            Err(_) => {
                probe.invalidate(Fault::ControlIo);
                return ControlPoll::EvidenceInvalid;
            }
        };
        let ack = match request {
            Ok(request) => probe.capture(request, capture),
            Err(fault) => {
                probe.invalidate(fault);
                Ack {
                    request: Request::new(probe.config.nonce.get(), 0, Phase::Start),
                    result: Err(fault),
                }
            }
        };
        match self.socket.send(&ack.encode()) {
            Ok(ACK_BYTES) => {
                probe.ack_sent(ack);
                ControlPoll::AckSent
            }
            _ => {
                probe.invalidate(Fault::AckLost);
                ControlPoll::EvidenceInvalid
            }
        }
    }
}
