//! Fixed-capacity ownership of copied CEF stereo PCM callback blocks.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::WebError;

/// Why the helper stopped capturing CEF PCM. The first fault is published
/// through one atomic code (`code`/`from_code`), so callbacks never allocate
/// or compare message text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum PcmFault {
    /// Started announced something other than 48 kHz stereo.
    UnsupportedStream = 1,
    /// A new stream generation could not be started.
    StreamStart = 2,
    /// Null planes or a frame count outside 1..=4096.
    InvalidPlanes = 3,
    /// CEF reported its own audio stream error.
    NativeError = 4,
    /// The packet belongs to a stopped or not yet started generation.
    InactiveGeneration = 5,
    /// A sample is NaN or infinite. Finite samples are clamped, never refused.
    NonFiniteSample = 6,
    /// The packet timestamp precedes the previous one.
    BackwardTimestamp = 7,
    /// The packet sequence or the captured frame position overflowed.
    PositionExhausted = 8,
    /// A mailbox lock or channel failed while moving a packet to the writer.
    Transfer = 9,
    /// A consumed packet could not return to its original pool.
    Recycle = 10,
}

impl PcmFault {
    const ALL: [Self; 10] = [
        Self::UnsupportedStream,
        Self::StreamStart,
        Self::InvalidPlanes,
        Self::NativeError,
        Self::InactiveGeneration,
        Self::NonFiniteSample,
        Self::BackwardTimestamp,
        Self::PositionExhausted,
        Self::Transfer,
        Self::Recycle,
    ];

    /// Nonzero code for one atomic "first fault" slot; zero means no fault.
    pub(crate) fn code(self) -> u32 {
        self as u32
    }

    pub(crate) fn from_code(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|fault| fault.code() == code)
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::UnsupportedStream => "CEF PCM unsupported stream parameters",
            Self::StreamStart => "CEF PCM stream start failed",
            Self::InvalidPlanes => "CEF PCM requires equal stereo planes of 1..=4096 frames",
            Self::NativeError => "CEF native audio stream error",
            Self::InactiveGeneration => "CEF PCM stream generation is inactive",
            Self::NonFiniteSample => "CEF PCM sample is not finite",
            Self::BackwardTimestamp => "CEF PCM timestamp moved backward",
            Self::PositionExhausted => "CEF PCM sequence or frame position exhausted",
            Self::Transfer => "CEF PCM mailbox packet transfer failed",
            Self::Recycle => "CEF PCM mailbox recycle failed",
        }
    }
}

impl From<PcmFault> for WebError {
    fn from(fault: PcmFault) -> Self {
        WebError::Limit(fault.message())
    }
}

/// What became of a valid callback block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum Pushed {
    /// It is queued, with this many samples clamped into [-1, 1].
    Queued { clamped: usize },
    /// The writer fell behind: the block does not fit next to the `backlog`
    /// frames still owned and was not taken.
    Overflow { backlog: usize },
}

#[cfg(test)]
impl Pushed {
    /// The clamped samples of a block that had to be queued.
    #[track_caller]
    pub(crate) fn queued(self) -> usize {
        match self {
            Self::Queued { clamped } => clamped,
            Self::Overflow { backlog } => panic!("no room next to {backlog} frames"),
        }
    }
}

/// One CEF callback may contain at most 4096 frames at the fixed 48 kHz rate.
const MAX_BLOCK_FRAMES: usize = 4096;
const CHANNELS: usize = 2;
const MAX_BLOCK_SAMPLES: usize = MAX_BLOCK_FRAMES * CHANNELS;
/// Queued and checked-out blocks together contain at most 200 ms at 48 kHz.
const MAX_OWNED_FRAMES: usize = 9600;
/// Bounds packet count as well as the preallocated sample storage.
const BUFFER_COUNT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lease {
    generation: u64,
    sequence: u64,
    frames: usize,
}

/// An owned, interleaved left/right f32 PCM block at 48 kHz.
///
/// Return every popped block to its original queue with `recycle`, including old
/// generations. Dropping a block instead retains its lease and fails closed by
/// reducing the available budget; it never silently permits replacement audio.
#[derive(Debug)]
pub(crate) struct RawPcm {
    pub(crate) samples: Vec<f32>,
    pub(crate) timestamp: Duration,
    pub(crate) generation: u64,
    pub(crate) sequence: u64,
    slot: usize,
    lease: Lease,
    // Shared identity prevents a different queue from releasing this lease. Arc
    // cloning shares that identity with an owned packet without allocating, and
    // permits the packet to move to the writer thread.
    pool: Arc<()>,
}

/// A synchronous FIFO whose mutation is protected by its caller.
///
/// Construction allocates all sixteen sample buffers and the packet ring.
/// `push_planar`, `pop`, `start` and successful recycling never allocate. The
/// caller must treat any push error as a stream failure and an overflow as the
/// end of the generation, not continue as though the audio were contiguous.
#[derive(Debug)]
pub(crate) struct PcmQueue {
    pool: Arc<()>,
    buffers: [Option<Vec<f32>>; BUFFER_COUNT],
    leases: [Option<Lease>; BUFFER_COUNT],
    queued: VecDeque<RawPcm>,
    owned_frames: usize,
    generation: Option<u64>,
    next_sequence: u64,
    last_timestamp: Option<Duration>,
}

impl PcmQueue {
    pub(crate) fn new() -> Self {
        Self {
            pool: Arc::new(()),
            buffers: std::array::from_fn(|_| Some(Vec::with_capacity(MAX_BLOCK_SAMPLES))),
            leases: [None; BUFFER_COUNT],
            queued: VecDeque::with_capacity(BUFFER_COUNT),
            owned_frames: 0,
            generation: None,
            next_sequence: 0,
            last_timestamp: None,
        }
    }

    /// Starts a newer stream and discards only blocks still owned by this FIFO.
    /// Stale/repeated starts cannot reset the active stream. Already popped
    /// blocks continue to consume their old leases until recycled.
    pub(crate) fn start(&mut self, generation: u64) {
        if self.generation.is_some_and(|active| generation <= active) {
            return;
        }
        while let Some(block) = self.queued.pop_front() {
            self.recycle(block);
        }
        self.generation = Some(generation);
        self.next_sequence = 0;
        self.last_timestamp = None;
    }

    /// Copies a finite stereo callback block into the preallocated FIFO unless
    /// the queued and checked-out blocks leave no room for it.
    /// Timestamps must be nondecreasing; gaps are preserved without filling them.
    ///
    /// Chromium does not clamp float PCM before the audio handler (WebAudio
    /// gain above one, inter-sample codec peaks), so finite samples outside
    /// [-1, 1] are ordinary loud audio: this is the single place they are
    /// clamped. The host keeps its range check only as a guard against the helper
    /// (decision `audio/web-pcm-clamp-finite-samples`).
    ///
    /// # Errors
    /// Rejects an inactive/stale stream, NaN/Inf samples, invalid frame count,
    /// backward timestamp or exhausted sequence. Failure and overflow leave the
    /// FIFO, leases and sequence unchanged.
    pub(crate) fn push_planar(
        &mut self,
        left: &[f32],
        right: &[f32],
        timestamp: Duration,
        generation: u64,
    ) -> Result<Pushed, PcmFault> {
        if self.generation != Some(generation) {
            return Err(PcmFault::InactiveGeneration);
        }
        if left.is_empty() || left.len() > MAX_BLOCK_FRAMES || left.len() != right.len() {
            return Err(PcmFault::InvalidPlanes);
        }
        if !left.iter().chain(right).all(|sample| sample.is_finite()) {
            return Err(PcmFault::NonFiniteSample);
        }
        if self.last_timestamp.is_some_and(|last| timestamp < last) {
            return Err(PcmFault::BackwardTimestamp);
        }
        let next_sequence = self
            .next_sequence
            .checked_add(1)
            .ok_or(PcmFault::PositionExhausted)?;
        let overflow = Pushed::Overflow {
            backlog: self.owned_frames,
        };
        let owned_frames = self.owned_frames + left.len();
        if owned_frames > MAX_OWNED_FRAMES {
            return Ok(overflow);
        }
        let free = self.buffers.iter_mut().enumerate();
        let Some((slot, mut samples)) = free
            .filter_map(|(slot, buffer)| Some((slot, buffer.take()?)))
            .next()
        else {
            return Ok(overflow);
        };
        samples.clear();
        let mut clamped = 0;
        let mut clamp = |sample: f32| {
            let bounded = sample.clamp(-1.0, 1.0);
            clamped += usize::from(bounded != sample);
            bounded
        };
        // Every pooled buffer has exactly this capacity; the validated planes
        // therefore fit without growing a Vec in the callback.
        for (&left, &right) in left.iter().zip(right) {
            samples.push(clamp(left));
            samples.push(clamp(right));
        }
        let lease = Lease {
            generation,
            sequence: self.next_sequence,
            frames: left.len(),
        };
        self.leases[slot] = Some(lease);
        self.owned_frames = owned_frames;
        self.next_sequence = next_sequence;
        self.last_timestamp = Some(timestamp);
        // A free sample-buffer slot implies fewer than BUFFER_COUNT packets
        // exist, so this preallocated VecDeque cannot grow either.
        self.queued.push_back(RawPcm {
            samples,
            timestamp,
            generation,
            sequence: lease.sequence,
            slot,
            lease,
            pool: Arc::clone(&self.pool),
        });
        Ok(Pushed::Queued { clamped })
    }

    /// Checks out the oldest block without releasing its frame or packet budget.
    pub(crate) fn pop(&mut self) -> Option<RawPcm> {
        self.queued.pop_front()
    }

    /// Consumes a checked-out block and reuses its allocation when still suitable.
    /// Foreign blocks cannot release this queue's budget. If the caller replaced
    /// or resized the allocation, that slot is retired rather than reallocated.
    pub(crate) fn recycle(&mut self, mut block: RawPcm) {
        if !Arc::ptr_eq(&self.pool, &block.pool) || self.leases[block.slot] != Some(block.lease) {
            return;
        }
        self.leases[block.slot] = None;
        self.owned_frames -= block.lease.frames;
        if block.samples.capacity() == MAX_BLOCK_SAMPLES {
            block.samples.clear();
            self.buffers[block.slot] = Some(block.samples);
        }
    }
}

impl Default for PcmQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct Producer {
    queue: PcmQueue,
    returned: Receiver<RawPcm>,
    ready: SyncSender<RawPcm>,
}

impl Producer {
    fn drain_returns(&mut self) -> Result<(), PcmFault> {
        for _ in 0..BUFFER_COUNT {
            match self.returned.try_recv() {
                Ok(block) => self.queue.recycle(block),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Err(PcmFault::Recycle),
            }
        }
        Ok(())
    }
}

/// Transfers fixed PCM-buffer ownership without sharing the writer's lock.
///
/// Started/Packet callers serialize only their CPU state: at most sixteen
/// returned packets and a 4096-frame stereo copy. No decoder, JS, host I/O or
/// capacity wait occurs under that lock. The writer's pop/recycle path never
/// takes it. Both channels contain at most sixteen existing pool packets; the
/// original queue charges ready, returned and checked-out packets until recycled.
#[derive(Debug)]
pub(crate) struct PcmMailbox {
    producer: Mutex<Producer>,
    ready: Mutex<Receiver<RawPcm>>,
    returned: SyncSender<RawPcm>,
    generation: AtomicU64,
    pool: Arc<()>,
}

impl PcmMailbox {
    pub(crate) fn new() -> Self {
        let queue = PcmQueue::new();
        let pool = Arc::clone(&queue.pool);
        let (ready_tx, ready_rx) = mpsc::sync_channel(BUFFER_COUNT);
        let (returned_tx, returned_rx) = mpsc::sync_channel(BUFFER_COUNT);
        Self {
            producer: Mutex::new(Producer {
                queue,
                returned: returned_rx,
                ready: ready_tx,
            }),
            ready: Mutex::new(ready_rx),
            returned: returned_tx,
            generation: AtomicU64::new(0),
            pool,
        }
    }

    /// Starts a newer generation without acquiring the writer's receiver lock.
    /// Ready packets from older generations are retired by `pop`; already
    /// checked-out packets retain their leases until explicitly recycled.
    pub(crate) fn start(&self, generation: u64) -> Result<(), PcmFault> {
        let mut producer = self.producer.lock().map_err(|_| PcmFault::StreamStart)?;
        producer.drain_returns()?;
        producer.queue.start(generation);
        if let Some(active) = producer.queue.generation {
            self.generation.store(active, Ordering::Release);
        }
        Ok(())
    }

    /// Copies a packet without waiting for the writer or for channel capacity
    /// (see [`PcmQueue::push_planar`]). Older PCM is never replaced: after an
    /// overflow the caller starts a new generation, and the writer returns the
    /// blocks of the old one unread.
    pub(crate) fn push_planar(
        &self,
        left: &[f32],
        right: &[f32],
        timestamp: Duration,
        generation: u64,
    ) -> Result<Pushed, PcmFault> {
        let mut producer = self.producer.lock().map_err(|_| PcmFault::Transfer)?;
        producer.drain_returns()?;
        let pushed = producer
            .queue
            .push_planar(left, right, timestamp, generation)?;
        if matches!(pushed, Pushed::Overflow { .. }) {
            return Ok(pushed);
        }
        let block = producer.queue.pop().ok_or(PcmFault::Transfer)?;
        match producer.ready.try_send(block) {
            Ok(()) => Ok(pushed),
            // Retain the charged packet even on an impossible channel/pool
            // accounting mismatch. The caller receives a terminal error.
            Err(TrySendError::Full(block) | TrySendError::Disconnected(block)) => {
                producer.queue.queued.push_front(block);
                Err(PcmFault::Transfer)
            }
        }
    }

    /// Pops the oldest current-generation packet without taking producer state.
    /// Stale ready packets return through the same bounded ownership channel.
    pub(crate) fn pop(&self) -> Result<Option<RawPcm>, PcmFault> {
        let ready = self.ready.lock().map_err(|_| PcmFault::Transfer)?;
        for _ in 0..BUFFER_COUNT {
            match ready.try_recv() {
                Ok(block) if self.is_current(&block) => return Ok(Some(block)),
                Ok(block) => self.recycle(block)?,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(PcmFault::Transfer),
            }
        }
        Ok(None)
    }

    /// Allows the writer to recheck a pending block after a stream restart.
    /// A generation change does not revoke an already checked-out buffer lease.
    pub(crate) fn is_current(&self, block: &RawPcm) -> bool {
        Arc::ptr_eq(&self.pool, &block.pool)
            && block.generation == self.generation.load(Ordering::Acquire)
    }

    /// Returns ownership without acquiring any producer or receiver mutex.
    /// The next Started/Packet call reclaims its original charged pool slot.
    pub(crate) fn recycle(&self, block: RawPcm) -> Result<(), PcmFault> {
        if !Arc::ptr_eq(&self.pool, &block.pool) {
            return Err(PcmFault::Recycle);
        }
        self.returned.try_send(block).map_err(|_| PcmFault::Recycle)
    }
}

impl Default for PcmMailbox {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_interleave_and_fifo_preserve_sequence_timestamps_and_gaps() {
        let mut queue = PcmQueue::new();
        queue.start(7);
        queue
            .push_planar(&[0.25, -0.5], &[-0.75, 1.0], Duration::ZERO, 7)
            .expect("valid stereo planes")
            .queued();
        queue
            .push_planar(&[0.5], &[0.75], Duration::from_secs(2), 7)
            .expect("a timestamp gap does not invent or remove samples")
            .queued();
        assert!(
            queue
                .push_planar(&[0.0], &[0.0], Duration::from_secs(1), 7)
                .is_err(),
            "backward timestamp must leave existing FIFO intact"
        );
        let first = queue.pop().expect("first accepted packet");
        assert_eq!(first.samples, [0.25, -0.75, -0.5, 1.0]);
        assert_eq!(first.timestamp, Duration::ZERO);
        assert_eq!((first.generation, first.sequence), (7, 0));
        let second = queue.pop().expect("second accepted packet");
        assert_eq!(second.samples, [0.5, 0.75]);
        assert_eq!(second.timestamp, Duration::from_secs(2));
        assert_eq!((second.generation, second.sequence), (7, 1));
        assert!(queue.pop().is_none(), "no invented gap-filling packets");
        queue.recycle(first);
        queue.recycle(second);
        assert_eq!(queue.owned_frames, 0);
    }

    #[test]
    fn exact_200_ms_budget_includes_checked_out_packets_without_hidden_loss() {
        let mut queue = PcmQueue::new();
        queue.start(1);
        for frames in [4096, 4096, 1408] {
            queue
                .push_planar(&vec![0.25; frames], &vec![-0.25; frames], Duration::ZERO, 1)
                .expect("exactly 9600 queued frames fit")
                .queued();
        }
        assert_eq!(queue.owned_frames, 9600);
        let first = queue.pop().expect("oldest packet is retained by writer");
        assert_eq!(
            queue.push_planar(&[0.0], &[0.0], Duration::ZERO, 1),
            Ok(Pushed::Overflow { backlog: 9600 }),
            "pop must not free the writer's inflight frame budget"
        );
        queue.recycle(first);
        queue
            .push_planar(&[0.5], &[-0.5], Duration::ZERO, 1)
            .expect("recycling releases only the consumed packet")
            .queued();
        let remaining: Vec<_> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(
            remaining.iter().map(|b| b.sequence).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(
            remaining
                .iter()
                .map(|b| b.samples.len() / 2)
                .collect::<Vec<_>>(),
            [4096, 1408, 1]
        );
        for block in remaining {
            queue.recycle(block);
        }
        assert_eq!(queue.owned_frames, 0);
    }

    #[test]
    fn restart_drops_only_queued_generation_and_retains_inflight_budget() {
        let mut queue = PcmQueue::new();
        queue.start(3);
        queue
            .push_planar(&[0.0; 1024], &[0.0; 1024], Duration::from_secs(9), 3)
            .expect("old generation packet")
            .queued();
        let inflight = queue.pop().expect("writer owns old generation");
        queue
            .push_planar(&[0.0; 1024], &[0.0; 1024], Duration::from_secs(10), 3)
            .expect("old queued packet")
            .queued();
        queue.start(4);
        assert_eq!(queue.owned_frames, 1024, "old inflight packet still counts");
        queue
            .push_planar(&[0.1], &[-0.1], Duration::ZERO, 4)
            .expect("new generation restarts its clock and sequence")
            .queued();
        queue.start(3);
        queue.start(4);
        assert!(
            queue
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 3)
                .is_err(),
            "late callback cannot clear or enter the new generation"
        );
        let new = queue.pop().expect("new generation remains queued");
        assert_eq!((new.generation, new.sequence), (4, 0));
        assert_eq!(new.samples, [0.1, -0.1]);
        queue.recycle(inflight);
        assert_eq!(queue.owned_frames, 1);
        queue.recycle(new);
        assert_eq!(queue.owned_frames, 0);
    }

    #[test]
    fn invalid_planes_and_samples_cannot_consume_sequence_or_pool() {
        let mut queue = PcmQueue::new();
        assert!(
            queue
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .is_err()
        );
        queue.start(1);
        for (left, right) in [
            (vec![], vec![]),
            (vec![0.0], vec![0.0, 0.0]),
            (vec![0.0; 4097], vec![0.0; 4097]),
            (vec![f32::NAN], vec![0.0]),
            (vec![0.0], vec![f32::INFINITY]),
            (vec![f32::NEG_INFINITY], vec![0.0]),
        ] {
            assert!(queue.push_planar(&left, &right, Duration::ZERO, 1).is_err());
        }
        assert_eq!(queue.owned_frames, 0);
        assert_eq!(queue.next_sequence, 0);
        assert!(queue.buffers.iter().all(Option::is_some));
        assert_eq!(
            queue.push_planar(&[f32::NAN], &[0.0], Duration::ZERO, 1),
            Err(PcmFault::NonFiniteSample)
        );
        assert_eq!(
            queue.push_planar(&[-1.0], &[1.0], Duration::ZERO, 1),
            Ok(Pushed::Queued { clamped: 0 }),
            "finite boundary samples are accepted unchanged"
        );
    }

    #[test]
    fn finite_samples_outside_unit_range_are_clamped_and_counted() {
        let mut queue = PcmQueue::new();
        queue.start(1);
        assert_eq!(
            queue.push_planar(
                &[1.5, -1.0001, 0.5],
                &[-2.0, 1.0, f32::MAX],
                Duration::ZERO,
                1
            ),
            Ok(Pushed::Queued { clamped: 4 })
        );
        let block = queue.pop().expect("clamped packet queued");
        assert_eq!(block.samples, [1.0, -1.0, -1.0, 1.0, 0.5, 1.0]);
        queue.recycle(block);
    }

    #[test]
    fn fault_codes_round_trip_and_zero_means_none() {
        assert_eq!(PcmFault::from_code(0), None);
        for fault in PcmFault::ALL {
            assert_ne!(fault.code(), 0);
            assert_eq!(PcmFault::from_code(fault.code()), Some(fault));
        }
        assert_eq!(PcmFault::from_code(PcmFault::ALL.len() as u32 + 1), None);
    }

    #[test]
    fn packet_pool_exhaustion_is_explicit_and_recycling_reuses_allocation() {
        let mut queue = PcmQueue::new();
        let ring_capacity = queue.queued.capacity();
        queue.start(1);
        let mut checked_out = Vec::new();
        for _ in 0..BUFFER_COUNT {
            queue
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .expect("preallocated packet available")
                .queued();
            checked_out.push(queue.pop().expect("packet checked out"));
        }
        assert_eq!(queue.owned_frames, BUFFER_COUNT);
        assert_eq!(
            queue.push_planar(&[0.0], &[0.0], Duration::ZERO, 1),
            Ok(Pushed::Overflow {
                backlog: BUFFER_COUNT
            })
        );
        let block = checked_out.pop().expect("one packet can be recycled");
        let pointer = block.samples.as_ptr();
        queue.recycle(block);
        queue
            .push_planar(&[0.0; 4096], &[0.0; 4096], Duration::ZERO, 1)
            .expect("full callback fits returned allocation")
            .queued();
        let reused = queue.pop().expect("returned slot used");
        assert_eq!(
            reused.samples.as_ptr(),
            pointer,
            "sample allocation is reused"
        );
        assert_eq!(reused.samples.capacity(), MAX_BLOCK_SAMPLES);
        assert_eq!(
            queue.queued.capacity(),
            ring_capacity,
            "packet ring never grows"
        );
        queue.recycle(reused);
        for block in checked_out {
            queue.recycle(block);
        }
        assert_eq!(queue.owned_frames, 0);
    }

    #[test]
    fn foreign_packets_cannot_release_matching_sequence_in_another_queue() {
        let mut first = PcmQueue::new();
        let mut second = PcmQueue::new();
        first.start(1);
        second.start(1);
        for queue in [&mut first, &mut second] {
            queue
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .expect("independent queues can have matching metadata")
                .queued();
        }
        second.recycle(first.pop().expect("foreign packet"));
        assert_eq!(
            second.owned_frames, 1,
            "foreign ownership cannot release budget"
        );
        assert_eq!(
            first.owned_frames, 1,
            "lost packet remains charged at its origin"
        );
        let own = second.pop().expect("own packet remains queued");
        second.recycle(own);
        assert_eq!(second.owned_frames, 0);
    }

    #[test]
    fn sequence_exhaustion_is_an_error_without_mutating_fifo() {
        let mut queue = PcmQueue::new();
        queue.start(1);
        queue.next_sequence = u64::MAX;
        assert!(
            queue
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .is_err()
        );
        assert_eq!(queue.owned_frames, 0);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_modified_packet_allocation_is_retired_without_reallocation() {
        let mut queue = PcmQueue::new();
        queue.start(1);
        queue
            .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
            .expect("valid packet")
            .queued();
        let mut block = queue.pop().expect("caller may consume its owned samples");
        block.samples = Vec::new();
        queue.recycle(block);
        assert_eq!(queue.owned_frames, 0);
        assert_eq!(
            queue.buffers.iter().filter(|b| b.is_some()).count(),
            BUFFER_COUNT - 1
        );
    }

    #[test]
    fn queue_and_owned_packets_can_move_to_the_writer_thread() {
        fn assert_send<T: Send>() {}
        assert_send::<PcmQueue>();
        assert_send::<RawPcm>();
    }

    #[test]
    fn a_held_consumer_pop_lock_cannot_fault_or_block_a_valid_callback() {
        let mailbox = Arc::new(PcmMailbox::new());
        mailbox.start(1).expect("start PCM generation");
        mailbox
            .push_planar(&[0.25], &[-0.25], Duration::ZERO, 1)
            .expect("first queued packet")
            .queued();
        let (held_tx, held_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let writer_mailbox = Arc::clone(&mailbox);
        let writer = std::thread::spawn(move || {
            // Hold precisely the lock used by pop, simulating descheduling in
            // that critical section. The callback must still finish first.
            let ready = writer_mailbox.ready.lock().expect("writer receiver lock");
            held_tx.send(()).expect("announce held writer lock");
            release_rx.recv().expect("controlled writer release");
            let block = ready.try_recv().expect("first FIFO packet");
            assert_eq!(block.sequence, 0);
            assert_eq!(block.samples, [0.25, -0.25]);
            drop(ready);
            writer_mailbox.recycle(block).expect("recycle first packet");
        });
        held_rx.recv().expect("writer lock is held before callback");
        let callback_mailbox = Arc::clone(&mailbox);
        let (finished_tx, finished_rx) = mpsc::sync_channel(1);
        let callback = std::thread::spawn(move || {
            finished_tx
                .send(callback_mailbox.push_planar(&[0.5], &[-0.5], Duration::from_millis(1), 1))
                .expect("return callback result");
        });
        let while_writer_held = finished_rx.recv_timeout(Duration::from_secs(2));
        release_tx
            .send(())
            .expect("always release held writer lock");
        writer.join().expect("writer exits");
        callback.join().expect("callback exits");
        while_writer_held
            .expect("callback finishes while consumer lock remains held")
            .expect("consumer overlap is not a terminal PCM fault")
            .queued();
        let second = mailbox
            .pop()
            .expect("pop current packet")
            .expect("second packet preserved");
        assert_eq!(
            (second.sequence, second.timestamp),
            (1, Duration::from_millis(1))
        );
        assert_eq!(second.samples, [0.5, -0.5]);
        mailbox.recycle(second).expect("recycle second packet");
        assert!(mailbox.pop().expect("queue empty").is_none());
    }

    #[test]
    fn writer_recycling_never_acquires_producer_state() {
        let mailbox = Arc::new(PcmMailbox::new());
        mailbox.start(1).expect("start PCM generation");
        mailbox
            .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
            .expect("packet")
            .queued();
        let block = mailbox.pop().expect("pop").expect("owned packet");
        let producer = mailbox.producer.lock().expect("hold callback state");
        let writer_mailbox = Arc::clone(&mailbox);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let writer = std::thread::spawn(move || {
            done_tx
                .send(writer_mailbox.recycle(block))
                .expect("writer result");
        });
        let without_producer = done_rx.recv_timeout(Duration::from_secs(2));
        drop(producer);
        writer.join().expect("writer exits");
        without_producer
            .expect("recycle finishes without producer lock")
            .expect("valid recycle");
        mailbox
            .push_planar(&[1.0], &[-1.0], Duration::ZERO, 1)
            .expect("reclaimed buffer reused")
            .queued();
    }

    #[test]
    fn mailbox_real_saturation_takes_nothing_past_200_ms_and_preserves_fifo() {
        let mailbox = PcmMailbox::new();
        mailbox.start(1).expect("start stream");
        for frames in [4096, 4096, 1408] {
            mailbox
                .push_planar(&vec![0.25; frames], &vec![-0.25; frames], Duration::ZERO, 1)
                .expect("200 ms fit")
                .queued();
        }
        let first = mailbox.pop().expect("pop").expect("inflight packet");
        assert_eq!(
            mailbox.push_planar(&[0.0], &[0.0], Duration::ZERO, 1),
            Ok(Pushed::Overflow { backlog: 9600 }),
            "inflight remains charged"
        );
        mailbox
            .recycle(first)
            .expect("writer returns consumed packet");
        mailbox
            .push_planar(&[0.5], &[-0.5], Duration::ZERO, 1)
            .expect("next callback drains returns")
            .queued();
        let mut sequences = Vec::new();
        while let Some(block) = mailbox.pop().expect("FIFO pop") {
            sequences.push((block.sequence, block.samples.len() / 2));
            mailbox.recycle(block).expect("return block");
        }
        assert_eq!(sequences, [(1, 4096), (2, 1408), (3, 1)]);
    }

    #[test]
    fn mailbox_restart_filters_stale_ready_packets_and_retains_old_inflight() {
        let mailbox = PcmMailbox::new();
        mailbox.start(1).expect("old stream");
        mailbox
            .push_planar(&[0.25], &[-0.25], Duration::ZERO, 1)
            .expect("old inflight")
            .queued();
        let old_inflight = mailbox.pop().expect("pop").expect("old packet");
        mailbox
            .push_planar(&[0.5], &[-0.5], Duration::from_secs(1), 1)
            .expect("old ready packet")
            .queued();
        mailbox.start(2).expect("new generation");
        assert!(!mailbox.is_current(&old_inflight));
        mailbox
            .start(1)
            .expect("late start cannot restore old stream");
        assert!(
            mailbox
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .is_err()
        );
        mailbox
            .push_planar(&[1.0], &[-1.0], Duration::ZERO, 2)
            .expect("new packet")
            .queued();
        let current = mailbox
            .pop()
            .expect("pop filters old ready")
            .expect("new packet");
        assert_eq!((current.generation, current.sequence), (2, 0));
        assert_eq!(current.samples, [1.0, -1.0]);
        assert!(mailbox.pop().expect("old packet not leaked").is_none());
        mailbox
            .recycle(old_inflight)
            .expect("old inflight lease still returned");
        mailbox.recycle(current).expect("current lease returned");
        mailbox.start(3).expect("drain returns at restart");
        let producer = mailbox.producer.lock().expect("inspect accounting");
        assert_eq!(producer.queue.owned_frames, 0);
        assert!(producer.queue.buffers.iter().all(Option::is_some));
    }

    #[test]
    fn mailbox_packet_channels_cannot_expand_the_sixteen_buffer_pool() {
        let mailbox = PcmMailbox::new();
        mailbox.start(1).expect("start stream");
        for _ in 0..BUFFER_COUNT {
            mailbox
                .push_planar(&[0.0], &[0.0], Duration::ZERO, 1)
                .expect("fixed pool packet")
                .queued();
        }
        assert_eq!(
            mailbox.push_planar(&[0.0], &[0.0], Duration::ZERO, 1),
            Ok(Pushed::Overflow {
                backlog: BUFFER_COUNT
            })
        );
        for sequence in 0..BUFFER_COUNT {
            let block = mailbox
                .pop()
                .expect("pop")
                .expect("all queued packets retained");
            assert_eq!(block.sequence, sequence as u64);
            mailbox
                .recycle(block)
                .expect("all returned packets fit fixed channel");
        }
        mailbox
            .push_planar(&[0.0; 4096], &[0.0; 4096], Duration::ZERO, 1)
            .expect("all returns reclaimed without pool growth")
            .queued();
        let producer = mailbox.producer.lock().expect("inspect pool");
        assert_eq!(producer.queue.owned_frames, 4096);
        assert_eq!(
            producer
                .queue
                .buffers
                .iter()
                .filter(|b| b.is_some())
                .count(),
            BUFFER_COUNT - 1
        );
    }
}
