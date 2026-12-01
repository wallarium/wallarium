//! Bounded opt-in forensic recorder; owned only by the capture worker until join.
use crate::AudioError;
use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::Instant,
};

pub const MONITOR_RAW_MAX_FRAMES: u64 = 384_000;
pub const MONITOR_RAW_MAX_EVENTS: usize = 4096;
pub const MONITOR_RAW_METADATA_BYTES: usize = 512 * 1024;

/// Validated fixed allocation budget, never extended during acquisition.
#[derive(Debug, Clone, Copy)]
pub struct MonitorRawLimits {
    frames: u64,
}
impl MonitorRawLimits {
    /// # Errors
    /// Rejects more than eight seconds of 48 kHz stereo payload.
    pub fn new(max_frames: NonZeroU64) -> Result<Self, AudioError> {
        if max_frames.get() > MONITOR_RAW_MAX_FRAMES {
            return Err(AudioError::Input("raw frame cap exceeds384000"));
        }
        Ok(Self {
            frames: max_frames.get(),
        })
    }
    pub fn max_frames(self) -> u64 {
        self.frames
    }
}
/// First observed acquisition defect; never cleared by reconnect or later data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorRawFault {
    FrameCap,
    EventCap,
    CounterOverflow,
    Hole,
    GenerationChanged,
    BadFrame,
    NonFinite,
    Format,
    NativeError,
    NoData,
    WallDeadline,
}
/// Bounded metadata only. Unknown record-side server overflow is not a zero count.
#[derive(Debug, Clone, Copy)]
pub struct MonitorRawStatus {
    pub generation: u64,
    pub identity: Option<MonitorRawIdentity>,
    pub ready: bool,
    pub first_ready: Option<Instant>,
    pub first_data: Option<Instant>,
    pub observed_bytes: u64,
    pub observed_frames: Option<u64>,
    pub stored_bytes: usize,
    pub stored_frames: Option<usize>,
    pub events: usize,
    pub max_frames: u64,
    pub max_events: usize,
    pub first_fault: Option<MonitorRawFault>,
    pub admission_fault: Option<MonitorRawFault>,
    pub stopped: bool,
    pub stopped_at: Option<Instant>,
    pub joined: bool,
    /// This Pulse record API does not observe server record overflow.
    pub server_overflow_observable: bool,
    pub server_overflow_count: Option<u64>,
}
impl MonitorRawStatus {
    fn initial(limits: MonitorRawLimits) -> Self {
        Self {
            generation: 0,
            identity: None,
            ready: false,
            first_ready: None,
            first_data: None,
            observed_bytes: 0,
            observed_frames: Some(0),
            stored_bytes: 0,
            stored_frames: Some(0),
            events: 0,
            max_frames: limits.frames,
            max_events: MONITOR_RAW_MAX_EVENTS,
            first_fault: None,
            admission_fault: None,
            stopped: false,
            stopped_at: None,
            joined: false,
            server_overflow_observable: false,
            server_overflow_count: None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MonitorRawEventKind {
    Attempt,
    Ready,
    Data,
    Hole,
    Disconnect,
    Error,
    Stopped,
}
/// Sample-format code of interleaved little-endian `f32` in the Pulse protocol
/// (`PA_SAMPLE_FLOAT32LE`), the only format a raw identity accepts.
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only the Pulse capture feeds the recorder")
)]
pub(crate) const FORMAT_F32LE: i32 = 5;
/// Actual reciprocal native identities and negotiated stream properties.
#[derive(Debug, Clone, Copy)]
pub struct MonitorRawIdentity {
    pub source_index: u32,
    pub sink_index: u32,
    pub source_output_index: u32,
    pub format_code: i32,
    pub rate: u32,
    pub channels: u8,
    pub channel_map: [u8; 2],
}
/// Advisory native timing only: never an exact sample alignment or clock proof.
#[derive(Debug, Clone, Copy, Default)]
pub struct MonitorRawTiming {
    pub latency: Option<(bool, u64)>,
    pub read_index: Option<(i64, bool)>,
}
const FRAME_KNOWN: u16 = 1;
const IDENTITY_KNOWN: u16 = 2;
const LATENCY_KNOWN: u16 = 4;
const LATENCY_NEGATIVE: u16 = 8;
const READ_KNOWN: u16 = 16;
const READ_CORRUPT: u16 = 32;
const FRAME_COUNT_KNOWN: u16 = 64;
/// Fixed-size event. Optional values use flags internally to keep4096 records<=512KiB.
#[derive(Debug, Clone, Copy)]
pub struct MonitorRawEvent {
    pub kind: MonitorRawEventKind,
    pub observed_at: Instant,
    pub generation: u64,
    pub ordinal: u64,
    pub chunk_ordinal: u64,
    pub raw_byte_offset: u32,
    pub raw_byte_len: u32,
    capture_frame: u64,
    frames: u32,
    flags: u16,
    source_index: u32,
    sink_index: u32,
    source_output_index: u32,
    format_code: i32,
    rate: u32,
    channels: u8,
    channel_map: [u8; 2],
    latency_us: u64,
    read_index: i64,
}
const _: () = assert!(
    std::mem::size_of::<MonitorRawEvent>() * MONITOR_RAW_MAX_EVENTS <= MONITOR_RAW_METADATA_BYTES
);
impl MonitorRawEvent {
    /// Only Data consumes a raw-file range; Hole's byte length is observed loss.
    pub fn raw_byte_range(&self) -> Option<(u32, u32)> {
        (self.kind == MonitorRawEventKind::Data)
            .then_some((self.raw_byte_offset, self.raw_byte_len))
    }
    pub fn first_capture_frame(&self) -> Option<u64> {
        (self.flags & FRAME_KNOWN != 0).then_some(self.capture_frame)
    }
    pub fn frame_count(&self) -> Option<u32> {
        (self.flags & FRAME_COUNT_KNOWN != 0).then_some(self.frames)
    }
    pub fn identity(&self) -> Option<MonitorRawIdentity> {
        (self.flags & IDENTITY_KNOWN != 0).then_some(MonitorRawIdentity {
            source_index: self.source_index,
            sink_index: self.sink_index,
            source_output_index: self.source_output_index,
            format_code: self.format_code,
            rate: self.rate,
            channels: self.channels,
            channel_map: self.channel_map,
        })
    }
    pub fn timing(&self) -> MonitorRawTiming {
        MonitorRawTiming {
            latency: (self.flags & LATENCY_KNOWN != 0)
                .then_some((self.flags & LATENCY_NEGATIVE != 0, self.latency_us)),
            read_index: (self.flags & READ_KNOWN != 0)
                .then_some((self.read_index, self.flags & READ_CORRUPT != 0)),
        }
    }
}
/// Owned forensic bytes/events, available only after successful explicit worker join.
/// Invalid acquisition remains invalid; this type never declares continuity PASS.
#[derive(Debug)]
pub struct MonitorRawRecording {
    pub armed_at: Instant,
    pub bytes: Vec<u8>,
    pub events: Vec<MonitorRawEvent>,
    pub status: MonitorRawStatus,
}
pub(crate) struct Recorder {
    armed_at: Instant,
    bytes: Vec<u8>,
    events: Vec<MonitorRawEvent>,
    status: MonitorRawStatus,
    shared: Arc<Mutex<MonitorRawStatus>>,
    identity: Option<MonitorRawIdentity>,
    next_event: u64,
    next_chunk: u64,
    halted: bool,
}
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "only the Pulse capture feeds the recorder")
)]
impl Recorder {
    pub(crate) fn allocate(
        limits: MonitorRawLimits,
    ) -> Result<(Self, Arc<Mutex<MonitorRawStatus>>), AudioError> {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(limits.frames as usize * 8)
            .map_err(|_| AudioError::Input("raw allocation failed"))?;
        bytes.resize(limits.frames as usize * 8, 0);
        let mut events = Vec::new();
        events
            .try_reserve_exact(MONITOR_RAW_MAX_EVENTS)
            .map_err(|_| AudioError::Input("raw metadata allocation failed"))?;
        if bytes.capacity() > limits.frames as usize * 8
            || events.capacity() * std::mem::size_of::<MonitorRawEvent>()
                > MONITOR_RAW_METADATA_BYTES
        {
            return Err(AudioError::Input(
                "raw allocation exceeds declared storage bounds",
            ));
        }
        let status = MonitorRawStatus::initial(limits);
        let shared = Arc::new(Mutex::new(status));
        Ok((
            Self {
                armed_at: Instant::now(),
                bytes,
                events,
                status,
                shared: Arc::clone(&shared),
                identity: None,
                next_event: 0,
                next_chunk: 0,
                halted: false,
            },
            shared,
        ))
    }
    pub(crate) fn expired(&mut self) -> bool {
        self.observe_deadline_at(Instant::now())
    }
    fn observe_deadline_at(&mut self, now: Instant) -> bool {
        if now.saturating_duration_since(self.armed_at) < std::time::Duration::from_secs(10) {
            return false;
        }
        // The loop can expire without another native Data/Ready event. Record the
        // admission fault independently of remaining event capacity before exit.
        self.halt(MonitorRawFault::WallDeadline);
        self.publish();
        true
    }
    fn publish(&self) {
        *self.shared.lock().expect("raw status lock poisoned") = self.status;
    }
    fn fault(&mut self, fault: MonitorRawFault) {
        self.status.first_fault.get_or_insert(fault);
    }
    fn halt(&mut self, fault: MonitorRawFault) {
        self.fault(fault);
        self.status.admission_fault.get_or_insert(fault);
        self.halted = true;
    }
    fn room(&mut self) -> bool {
        if self.halted {
            return false;
        }
        if self.events.len() >= MONITOR_RAW_MAX_EVENTS {
            self.halt(MonitorRawFault::EventCap);
            return false;
        }
        if self.next_event == u64::MAX {
            self.halt(MonitorRawFault::CounterOverflow);
            return false;
        }
        true
    }
    fn event(
        &mut self,
        kind: MonitorRawEventKind,
        at: Instant,
        raw_len: u32,
        frames: Option<(u64, u32)>,
        timing: MonitorRawTiming,
    ) {
        if !self.room() {
            self.publish();
            return;
        }
        let mut event = MonitorRawEvent {
            kind,
            observed_at: at,
            generation: self.status.generation,
            ordinal: self.next_event,
            chunk_ordinal: self.next_chunk,
            raw_byte_offset: self.status.stored_bytes as u32,
            raw_byte_len: raw_len,
            capture_frame: 0,
            frames: 0,
            flags: 0,
            source_index: 0,
            sink_index: 0,
            source_output_index: 0,
            format_code: 0,
            rate: 0,
            channels: 0,
            channel_map: [0; 2],
            latency_us: 0,
            read_index: 0,
        };
        if matches!(kind, MonitorRawEventKind::Data | MonitorRawEventKind::Hole)
            && raw_len.is_multiple_of(8)
        {
            event.flags |= FRAME_COUNT_KNOWN;
            event.frames = raw_len / 8;
        }
        if let Some((first, count)) = frames {
            event.flags |= FRAME_KNOWN | FRAME_COUNT_KNOWN;
            event.capture_frame = first;
            event.frames = count;
        }
        if let Some(identity) = self.identity {
            event.flags |= IDENTITY_KNOWN;
            event.source_index = identity.source_index;
            event.sink_index = identity.sink_index;
            event.source_output_index = identity.source_output_index;
            event.format_code = identity.format_code;
            event.rate = identity.rate;
            event.channels = identity.channels;
            event.channel_map = identity.channel_map;
        }
        if let Some((negative, us)) = timing.latency {
            event.flags |= LATENCY_KNOWN;
            event.latency_us = us;
            if negative {
                event.flags |= LATENCY_NEGATIVE;
            }
        }
        if let Some((index, corrupt)) = timing.read_index {
            event.flags |= READ_KNOWN;
            event.read_index = index;
            if corrupt {
                event.flags |= READ_CORRUPT;
            }
        }
        self.events.push(event);
        self.next_event += 1;
        self.status.events = self.events.len();
    }
    pub(crate) fn attempt(&mut self, generation: u64) {
        if self.status.generation != 0 {
            self.fault(MonitorRawFault::GenerationChanged);
            self.status.observed_frames = None;
        }
        self.status.generation = generation;
        self.status.ready = false;
        self.next_chunk = 0;
        self.identity = None;
        self.status.identity = None;
        self.event(
            MonitorRawEventKind::Attempt,
            Instant::now(),
            0,
            None,
            MonitorRawTiming::default(),
        );
        self.publish();
    }
    pub(crate) fn ready(&mut self, identity: Option<MonitorRawIdentity>) {
        let now = Instant::now();
        self.identity = identity;
        self.status.identity = identity;
        if self.expired() {
            return;
        }
        let valid = identity.is_some_and(|i| {
            i.format_code == FORMAT_F32LE
                && i.rate == 48000
                && i.channels == 2
                && i.channel_map == [1, 2]
        });
        self.status.ready = valid;
        if valid {
            self.status.first_ready.get_or_insert(now);
        } else {
            self.fault(MonitorRawFault::Format);
        }
        self.event(
            MonitorRawEventKind::Ready,
            now,
            0,
            None,
            MonitorRawTiming::default(),
        );
        self.publish();
    }
    fn advance(&mut self, bytes: usize) -> Option<(u64, u32)> {
        let Some(total) = self.status.observed_bytes.checked_add(bytes as u64) else {
            self.halt(MonitorRawFault::CounterOverflow);
            self.status.observed_frames = None;
            return None;
        };
        self.status.observed_bytes = total;
        if !bytes.is_multiple_of(8) {
            self.fault(MonitorRawFault::BadFrame);
            self.status.observed_frames = None;
            return None;
        }
        let Ok(count) = u32::try_from(bytes / 8) else {
            self.halt(MonitorRawFault::CounterOverflow);
            self.status.observed_frames = None;
            return None;
        };
        let first = self.status.observed_frames?;
        let Some(end) = first.checked_add(u64::from(count)) else {
            self.halt(MonitorRawFault::CounterOverflow);
            self.status.observed_frames = None;
            return None;
        };
        self.status.observed_frames = Some(end);
        Some((first, count))
    }
    pub(crate) fn data(&mut self, bytes: &[u8], at: Instant, timing: MonitorRawTiming) {
        if self.expired() {
            return;
        }
        if bytes.is_empty() {
            self.fault(MonitorRawFault::BadFrame);
        } else {
            self.status.first_data.get_or_insert(at);
        }
        let frames = self.advance(bytes.len());
        if bytes
            .as_chunks::<4>()
            .0
            .iter()
            .any(|raw| !f32::from_le_bytes(*raw).is_finite())
        {
            self.fault(MonitorRawFault::NonFinite);
        }
        if self.next_chunk == u64::MAX {
            self.halt(MonitorRawFault::CounterOverflow);
        }
        if self.room() {
            if bytes.len() > 3840 {
                self.halt(MonitorRawFault::BadFrame);
            } else if bytes.len() > self.bytes.len() - self.status.stored_bytes {
                self.halt(MonitorRawFault::FrameCap);
            } else {
                let start = self.status.stored_bytes;
                self.bytes[start..start + bytes.len()].copy_from_slice(bytes);
                self.event(
                    MonitorRawEventKind::Data,
                    at,
                    bytes.len() as u32,
                    frames,
                    timing,
                );
                self.status.stored_bytes += bytes.len();
                self.status.stored_frames = if bytes.len().is_multiple_of(8) {
                    self.status
                        .stored_frames
                        .map(|frames| frames + bytes.len() / 8)
                } else {
                    None
                };
            }
        }
        if let Some(next) = self.next_chunk.checked_add(1) {
            self.next_chunk = next;
        } else {
            self.halt(MonitorRawFault::CounterOverflow);
        }
        self.publish();
    }
    pub(crate) fn hole(&mut self, bytes: usize, at: Instant, timing: MonitorRawTiming) {
        self.fault(MonitorRawFault::Hole);
        let frames = self.advance(bytes);
        if let Ok(bytes) = u32::try_from(bytes) {
            self.event(MonitorRawEventKind::Hole, at, bytes, frames, timing);
        } else {
            self.halt(MonitorRawFault::CounterOverflow);
        }
        self.publish();
    }
    pub(crate) fn counter_overflow(&mut self) {
        self.halt(MonitorRawFault::CounterOverflow);
        self.publish();
    }
    pub(crate) fn bad_frame(&mut self, unstored_bytes: usize) {
        self.fault(MonitorRawFault::BadFrame);
        if unstored_bytes != 0 {
            self.advance(unstored_bytes);
            self.halt(MonitorRawFault::BadFrame);
        }
        self.publish();
    }
    pub(crate) fn error(&mut self) {
        self.fault(MonitorRawFault::NativeError);
        self.status.ready = false;
        self.event(
            MonitorRawEventKind::Error,
            Instant::now(),
            0,
            None,
            MonitorRawTiming::default(),
        );
        self.publish();
    }
    pub(crate) fn disconnect(&mut self) {
        self.status.ready = false;
        self.event(
            MonitorRawEventKind::Disconnect,
            Instant::now(),
            0,
            None,
            MonitorRawTiming::default(),
        );
        self.publish();
    }
    pub(crate) fn stopped(&mut self) {
        if self.status.first_data.is_none() {
            self.fault(MonitorRawFault::NoData);
        }
        self.status.stopped_at = Some(Instant::now());
        self.status.stopped = true;
        self.status.ready = false;
        self.event(
            MonitorRawEventKind::Stopped,
            Instant::now(),
            0,
            None,
            MonitorRawTiming::default(),
        );
        self.publish();
    }
    pub(crate) fn unconfirmed(mut self) -> MonitorRawRecording {
        self.bytes.truncate(self.status.stored_bytes);
        MonitorRawRecording {
            armed_at: self.armed_at,
            bytes: self.bytes,
            events: self.events,
            status: self.status,
        }
    }
    pub(crate) fn joined(mut self) -> MonitorRawRecording {
        self.status.joined = true;
        self.publish();
        self.bytes.truncate(self.status.stored_bytes);
        MonitorRawRecording {
            armed_at: self.armed_at,
            bytes: self.bytes,
            events: self.events,
            status: self.status,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn make_recorder(frames: u64) -> Recorder {
        Recorder::allocate(MonitorRawLimits::new(NonZeroU64::new(frames).unwrap()).unwrap())
            .unwrap()
            .0
    }
    fn identity() -> MonitorRawIdentity {
        MonitorRawIdentity {
            source_index: 7,
            sink_index: 8,
            source_output_index: 9,
            format_code: FORMAT_F32LE,
            rate: 48000,
            channels: 2,
            channel_map: [1, 2],
        }
    }
    #[test]
    fn raw_trace_exact_bits_offsets_counts_and_stopped_is_not_joined() {
        let mut recorder = make_recorder(480);
        recorder.attempt(1);
        recorder.ready(Some(identity()));
        let samples = [0x80000000_u32, 0x3e800000, 0x00000001, 0xbf000000];
        let bytes: Vec<u8> = samples.into_iter().flat_map(u32::to_le_bytes).collect();
        recorder.data(
            &bytes[..8],
            Instant::now(),
            MonitorRawTiming {
                latency: Some((true, 12)),
                read_index: Some((-8, true)),
            },
        );
        recorder.data(&bytes[8..], Instant::now(), MonitorRawTiming::default());
        recorder.stopped();
        assert!(!recorder.status.joined);
        assert_eq!(recorder.status.stored_frames, Some(2));
        assert_eq!(recorder.status.observed_frames, Some(2));
        let recording = recorder.joined();
        assert!(recording.status.joined);
        assert_eq!(recording.bytes, bytes);
        let events: Vec<_> = recording
            .events
            .iter()
            .filter(|event| event.kind == MonitorRawEventKind::Data)
            .collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].raw_byte_range(), Some((0, 8)));
        assert_eq!(events[1].raw_byte_range(), Some((8, 8)));
        assert_eq!(events[1].first_capture_frame(), Some(1));
        assert_eq!(events[1].chunk_ordinal, 1);
        assert_eq!(events[0].timing().latency, Some((true, 12)));
        assert_eq!(events[0].timing().read_index, Some((-8, true)));
        assert_eq!(recording.status.server_overflow_count, None);
        assert!(!recording.status.server_overflow_observable);
    }
    #[test]
    fn raw_trace_caps_halt_admission_without_growth_or_partial_pass() {
        assert!(MonitorRawLimits::new(NonZeroU64::new(384001).unwrap()).is_err());
        let mut recorder = make_recorder(1);
        let byte_capacity = recorder.bytes.capacity();
        let event_capacity = recorder.events.capacity();
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        assert_eq!(recorder.status.first_fault, Some(MonitorRawFault::FrameCap));
        assert_eq!(recorder.status.observed_frames, Some(2));
        assert_eq!(recorder.status.stored_frames, Some(1));
        assert_eq!(recorder.bytes.capacity(), byte_capacity);
        assert_eq!(recorder.events.capacity(), event_capacity);
        assert_eq!(recorder.joined().bytes.len(), 8);
        let mut recorder = make_recorder(1);
        for _ in 0..=MONITOR_RAW_MAX_EVENTS {
            recorder.event(
                MonitorRawEventKind::Stopped,
                Instant::now(),
                0,
                None,
                MonitorRawTiming::default(),
            );
        }
        assert_eq!(recorder.events.len(), MONITOR_RAW_MAX_EVENTS);
        assert_eq!(recorder.status.first_fault, Some(MonitorRawFault::EventCap));
        assert!(
            std::mem::size_of::<MonitorRawEvent>() * MONITOR_RAW_MAX_EVENTS
                <= MONITOR_RAW_METADATA_BYTES
        );
    }
    #[test]
    fn raw_trace_hole_generation_nonfinite_bad_frame_are_forensic_not_zeros() {
        let mut recorder = make_recorder(10);
        recorder.attempt(1);
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        recorder.hole(16, Instant::now(), MonitorRawTiming::default());
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        assert_eq!(recorder.status.stored_bytes, 16);
        let hole = recorder
            .events
            .iter()
            .find(|event| event.kind == MonitorRawEventKind::Hole)
            .unwrap();
        assert_eq!(hole.raw_byte_range(), None);
        assert_eq!(hole.frame_count(), Some(2));
        let last = recorder.events.last().unwrap();
        assert_eq!(last.first_capture_frame(), Some(3));
        recorder.attempt(2);
        assert_eq!(recorder.status.first_fault, Some(MonitorRawFault::Hole));
        assert_eq!(recorder.status.observed_frames, None);
        let mut nonfinite = make_recorder(10);
        let bytes = [f32::NAN.to_bits(), f32::INFINITY.to_bits()]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        nonfinite.data(&bytes, Instant::now(), MonitorRawTiming::default());
        assert_eq!(
            nonfinite.status.first_fault,
            Some(MonitorRawFault::NonFinite)
        );
        assert_eq!(nonfinite.joined().bytes, bytes);
        let mut partial = make_recorder(10);
        partial.data(&[1, 2, 3], Instant::now(), MonitorRawTiming::default());
        assert_eq!(partial.status.first_fault, Some(MonitorRawFault::BadFrame));
        assert_eq!(partial.status.observed_frames, None);
        assert_eq!(partial.status.stored_frames, None);
        assert_eq!(partial.joined().bytes, [1, 2, 3]);
        let mut changed = make_recorder(10);
        changed.attempt(1);
        changed.attempt(2);
        assert_eq!(
            changed.status.first_fault,
            Some(MonitorRawFault::GenerationChanged)
        );
    }
    #[test]
    fn raw_trace_counter_overflow_is_sticky_outside_event_storage() {
        let mut recorder = make_recorder(1);
        recorder.next_event = u64::MAX;
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        assert_eq!(
            recorder.status.first_fault,
            Some(MonitorRawFault::CounterOverflow)
        );
        assert_eq!(recorder.status.stored_bytes, 0);
        recorder.stopped();
        assert!(recorder.status.stopped);
        assert!(!recorder.status.joined);
        assert_eq!(
            recorder.status.admission_fault,
            Some(MonitorRawFault::CounterOverflow)
        );
        let mut bytes = make_recorder(1);
        bytes.status.observed_bytes = u64::MAX;
        bytes.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        assert_eq!(
            bytes.status.first_fault,
            Some(MonitorRawFault::CounterOverflow)
        );
    }
    #[test]
    fn raw_trace_idle_hard_deadline_is_invalid_without_new_data() {
        let mut recorder = make_recorder(480);
        recorder.attempt(1);
        recorder.ready(Some(identity()));
        recorder.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        let deadline = recorder.armed_at + std::time::Duration::from_secs(10);
        assert!(!recorder.observe_deadline_at(deadline - std::time::Duration::from_nanos(1)));
        assert_eq!(recorder.status.first_fault, None);
        assert!(recorder.observe_deadline_at(deadline));
        assert!(recorder.observe_deadline_at(deadline));
        recorder.stopped();
        let recording = recorder.joined();
        assert_eq!(recording.bytes, [0; 8]);
        assert!(recording.status.joined && recording.status.stopped);
        assert_eq!(
            recording.status.first_fault,
            Some(MonitorRawFault::WallDeadline)
        );
        assert_eq!(
            recording.status.admission_fault,
            Some(MonitorRawFault::WallDeadline)
        );
    }
    #[test]
    fn raw_trace_deadline_format_and_empty_data_cannot_publish_valid_barriers() {
        let mut wrong = make_recorder(480);
        let mut bad = identity();
        bad.channel_map = [2, 1];
        wrong.attempt(1);
        wrong.ready(Some(bad));
        assert!(!wrong.status.ready);
        assert_eq!(wrong.status.first_ready, None);
        assert_eq!(wrong.status.first_fault, Some(MonitorRawFault::Format));
        let mut empty = make_recorder(480);
        empty.data(&[], Instant::now(), MonitorRawTiming::default());
        assert_eq!(empty.status.first_data, None);
        assert_eq!(empty.status.first_fault, Some(MonitorRawFault::BadFrame));
        let mut late = make_recorder(480);
        late.armed_at = Instant::now() - std::time::Duration::from_secs(11);
        late.data(&[0; 8], Instant::now(), MonitorRawTiming::default());
        assert_eq!(late.status.first_data, None);
        assert_eq!(late.status.stored_bytes, 0);
        assert_eq!(
            late.status.admission_fault,
            Some(MonitorRawFault::WallDeadline)
        );
    }
}
