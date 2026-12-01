//! Opt-in structural counters for the offscreen bench (`sim` feature).
//!
//! Without the feature every call is an empty inline function: production
//! builds pay nothing. With it, counters are process-global relaxed atomics;
//! per-output facts live in [`crate::sim::SimDisplay`] instead.

/// One structural event on the frame path or in the presentation loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Counter {
    /// Platform loop iterations (one per event-loop dispatch), Wayland and sim.
    LoopIterations,
    /// A frame or receipt handed to another thread on the frame path.
    Handoffs,
    /// A coalesced control wake of the Shared source owner (not a frame handoff).
    ControlWakes,
    /// A wait that ended by timeout without its awaited condition (polling).
    IdleTimeoutWakes,
    /// Source productions (`prepare_layers`, or the production half of `render`).
    Productions,
    /// Scene compositions into an output texture.
    Compositions,
    /// Nanoseconds spent waiting for a renderer lock (Shared variant B).
    RendererLockWaitNanos,
    /// Number of renderer lock acquisitions measured above.
    RendererLockWaits,
    /// Scene sources prepared (a Shared group prepares one for its lifetime).
    SourcePreparations,
    /// Shared source services (scripts, sound, monitor) of a group.
    SourceServices,
    /// Part of [`Self::RendererLockWaitNanos`] spent while the holder produced.
    RendererLockWaitProduceNanos,
    /// Part of [`Self::RendererLockWaitNanos`] spent while the holder composed.
    RendererLockWaitComposeNanos,
    /// Blocking renderer lock waits of at most 100 µs.
    RendererLockWaitsUpTo100us,
    /// Blocking renderer lock waits over 100 µs and up to 500 µs.
    RendererLockWaitsUpTo500us,
    /// Blocking renderer lock waits over 500 µs and up to 1 ms.
    RendererLockWaitsUpTo1ms,
    /// Blocking renderer lock waits over 1 ms and up to 2 ms.
    RendererLockWaitsUpTo2ms,
    /// Blocking renderer lock waits over 2 ms and up to 4 ms.
    RendererLockWaitsUpTo4ms,
    /// Blocking renderer lock waits over 4 ms.
    RendererLockWaitsOver4ms,
    /// Nanoseconds a Shared source spent producing under its lock.
    ProductionNanos,
    /// Nanoseconds a Shared source spent composing under its lock.
    CompositionNanos,
    /// Frames the silent Video playback took from its decoder.
    VideoFramesDecoded,
    /// Decoded Video frames chosen for presentation.
    VideoFramesSelected,
    /// Due Video frames replaced by a later due frame in the same tick (never shown).
    VideoFramesSuperseded,
    /// Sum of the wall-time lateness of selected Video frames, nanoseconds.
    VideoLagNanos,
    /// Selected Video frames at most 20 ms late in wall time (on time at 60 Hz).
    VideoLagUpTo20ms,
    /// Selected Video frames over 20 ms and up to 50 ms late.
    VideoLagUpTo50ms,
    /// Selected Video frames over 50 ms late.
    VideoLagOver50ms,
}

impl Counter {
    /// Every counter, in index order.
    pub const ALL: [Self; 27] = [
        Self::LoopIterations,
        Self::Handoffs,
        Self::ControlWakes,
        Self::IdleTimeoutWakes,
        Self::Productions,
        Self::Compositions,
        Self::RendererLockWaitNanos,
        Self::RendererLockWaits,
        Self::SourcePreparations,
        Self::SourceServices,
        Self::RendererLockWaitProduceNanos,
        Self::RendererLockWaitComposeNanos,
        Self::RendererLockWaitsUpTo100us,
        Self::RendererLockWaitsUpTo500us,
        Self::RendererLockWaitsUpTo1ms,
        Self::RendererLockWaitsUpTo2ms,
        Self::RendererLockWaitsUpTo4ms,
        Self::RendererLockWaitsOver4ms,
        Self::ProductionNanos,
        Self::CompositionNanos,
        Self::VideoFramesDecoded,
        Self::VideoFramesSelected,
        Self::VideoFramesSuperseded,
        Self::VideoLagNanos,
        Self::VideoLagUpTo20ms,
        Self::VideoLagUpTo50ms,
        Self::VideoLagOver50ms,
    ];

    /// Stable snake-case name for reports.
    pub fn name(self) -> &'static str {
        match self {
            Self::LoopIterations => "loop_iterations",
            Self::Handoffs => "handoffs",
            Self::ControlWakes => "control_wakes",
            Self::IdleTimeoutWakes => "idle_timeout_wakes",
            Self::Productions => "productions",
            Self::Compositions => "compositions",
            Self::RendererLockWaitNanos => "renderer_lock_wait_ns",
            Self::RendererLockWaits => "renderer_lock_waits",
            Self::SourcePreparations => "source_preparations",
            Self::SourceServices => "source_services",
            Self::RendererLockWaitProduceNanos => "renderer_lock_wait_produce_ns",
            Self::RendererLockWaitComposeNanos => "renderer_lock_wait_compose_ns",
            Self::RendererLockWaitsUpTo100us => "renderer_lock_waits_le_100us",
            Self::RendererLockWaitsUpTo500us => "renderer_lock_waits_le_500us",
            Self::RendererLockWaitsUpTo1ms => "renderer_lock_waits_le_1ms",
            Self::RendererLockWaitsUpTo2ms => "renderer_lock_waits_le_2ms",
            Self::RendererLockWaitsUpTo4ms => "renderer_lock_waits_le_4ms",
            Self::RendererLockWaitsOver4ms => "renderer_lock_waits_gt_4ms",
            Self::ProductionNanos => "production_ns",
            Self::CompositionNanos => "composition_ns",
            Self::VideoFramesDecoded => "video_frames_decoded",
            Self::VideoFramesSelected => "video_frames_selected",
            Self::VideoFramesSuperseded => "video_frames_superseded",
            Self::VideoLagNanos => "video_lag_ns",
            Self::VideoLagUpTo20ms => "video_lag_le_20ms",
            Self::VideoLagUpTo50ms => "video_lag_le_50ms",
            Self::VideoLagOver50ms => "video_lag_gt_50ms",
        }
    }
}

#[cfg(feature = "sim")]
static COUNTERS: [std::sync::atomic::AtomicU64; Counter::ALL.len()] =
    [const { std::sync::atomic::AtomicU64::new(0) }; Counter::ALL.len()];

/// Adds one to `counter` (no-op without the `sim` feature).
#[inline(always)]
pub fn count(counter: Counter) {
    add(counter, 1);
}

/// Adds `amount` to `counter` (no-op without the `sim` feature).
#[inline(always)]
pub fn add(counter: Counter, amount: u64) {
    #[cfg(feature = "sim")]
    COUNTERS[counter as usize].fetch_add(amount, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "sim"))]
    let _ = (counter, amount);
}

/// Current cumulative values, indexed like [`Counter::ALL`]; zeros without the feature.
pub fn snapshot() -> [u64; Counter::ALL.len()] {
    #[cfg(feature = "sim")]
    {
        std::array::from_fn(|index| COUNTERS[index].load(std::sync::atomic::Ordering::Relaxed))
    }
    #[cfg(not(feature = "sim"))]
    {
        [0; Counter::ALL.len()]
    }
}

/// Histogram bucket of one selected Video frame `nanos` late in wall time.
pub fn video_lag_bucket(nanos: u64) -> Counter {
    match nanos {
        0..=20_000_000 => Counter::VideoLagUpTo20ms,
        20_000_001..=50_000_000 => Counter::VideoLagUpTo50ms,
        _ => Counter::VideoLagOver50ms,
    }
}

/// Histogram bucket of one blocking renderer lock wait of `nanos`.
pub fn lock_wait_bucket(nanos: u64) -> Counter {
    match nanos {
        0..=100_000 => Counter::RendererLockWaitsUpTo100us,
        100_001..=500_000 => Counter::RendererLockWaitsUpTo500us,
        500_001..=1_000_000 => Counter::RendererLockWaitsUpTo1ms,
        1_000_001..=2_000_000 => Counter::RendererLockWaitsUpTo2ms,
        2_000_001..=4_000_000 => Counter::RendererLockWaitsUpTo4ms,
        _ => Counter::RendererLockWaitsOver4ms,
    }
}
