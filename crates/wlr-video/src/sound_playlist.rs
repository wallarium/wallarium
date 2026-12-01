//! Deterministic schedule of an authored `playbackmode: random` sound object.
//!
//! Wallpaper Engine plays one randomly chosen track of the object, waits a
//! random authored delay in `[mintime, maxtime]` and plays another. Upstream
//! Almamu a0ddce58 (CSound.cpp `load`) has no random mode: every stream plays
//! once, simultaneously. This port follows the editor semantics instead.
//!
//! The schedule is a pure function of track lengths, delay bounds and seed, so a
//! media position maps to the same track and offset after a seek, a native
//! recovery or a hand-over to another group member. The same track never plays
//! twice in a row when the object has more than one track (port policy).

/// One playlist member's identity and authored policy, shared by its tracks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RandomTrack {
    /// Sources with an equal value form one playlist, in source order.
    pub playlist: u32,
    /// Authored delay bounds between tracks in seconds, ordered in `0..=86400`.
    pub delay: [f32; 2],
    /// Schedule seed; equal for every track of the playlist.
    pub seed: u64,
}

/// Output sample rate of the scene mixer.
const RATE: u64 = 48_000;
/// Upper bound on segments examined ahead of a query before reporting silence.
const LOOKAHEAD: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cursor {
    /// Media frame where the next generated segment starts.
    start: u64,
    previous: Option<usize>,
    rng: u64,
}

/// One scheduled play of a track over media frames `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Segment {
    pub start: u64,
    pub end: u64,
}

/// What a track does at and after a queried media frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// The track's next (or current) play; `start` may precede the query.
    Play(Segment),
    /// No play of this track within the lookahead; silent before `until`.
    Silent { until: u64 },
}

/// Owned per-track view of one schedule; queries are amortized O(1) forward.
#[derive(Debug, Clone)]
pub(crate) struct Playlist {
    lengths: Vec<u64>,
    gap: [u64; 2],
    origin: Cursor,
    cursor: Cursor,
}

impl Playlist {
    /// Builds a schedule over nonzero track lengths in mixer frames.
    ///
    /// # Errors
    /// Empty or zero-length tracks, more than eight tracks and unordered,
    /// negative, nonfinite or over-day delay bounds.
    pub(crate) fn new(lengths: Vec<u64>, delay: [f32; 2], seed: u64) -> Result<Self, &'static str> {
        if lengths.is_empty() || lengths.len() > 8 || lengths.contains(&0) {
            return Err("random playlist requires one to eight nonempty tracks");
        }
        if delay.iter().any(|value| !value.is_finite())
            || delay[0] < 0.
            || delay[1] < delay[0]
            || delay[1] > 86_400.
        {
            return Err("random sound delay outside ordered 0..86400 seconds");
        }
        let gap = delay.map(|seconds| (f64::from(seconds) * RATE as f64).round() as u64);
        let origin = Cursor {
            start: 0,
            previous: None,
            rng: seed,
        };
        Ok(Self {
            lengths,
            gap,
            origin,
            cursor: origin,
        })
    }

    /// Generates the segment at `cursor` and the cursor after its delay.
    fn step(&self, cursor: Cursor) -> (usize, Segment, Cursor) {
        let mut rng = cursor.rng;
        let count = self.lengths.len() as u64;
        let track = match cursor.previous {
            Some(previous) if count > 1 => {
                let pick = (splitmix(&mut rng) % (count - 1)) as usize;
                if pick >= previous { pick + 1 } else { pick }
            }
            _ => (splitmix(&mut rng) % count) as usize,
        };
        let span = self.gap[1] - self.gap[0];
        let gap = if span == 0 {
            self.gap[0]
        } else {
            self.gap[0] + splitmix(&mut rng) % (span + 1)
        };
        let end = cursor.start.saturating_add(self.lengths[track]);
        let next = Cursor {
            start: end.saturating_add(gap),
            previous: Some(track),
            rng,
        };
        (
            track,
            Segment {
                start: cursor.start,
                end,
            },
            next,
        )
    }

    /// Returns `track`'s play containing `frame`, or its next play after it.
    ///
    /// Forward queries reuse the retained cursor; a backward query restarts
    /// from the origin, so any position is reachable after a seek.
    pub(crate) fn next_for(&mut self, track: usize, frame: u64) -> Next {
        if frame < self.cursor.start {
            self.cursor = self.origin;
        }
        let mut probe = self.cursor;
        for _ in 0..LOOKAHEAD {
            let (chosen, segment, next) = self.step(probe);
            if chosen == track && segment.end > frame {
                return Next::Play(segment);
            }
            // Only segments wholly before the query advance the retained cursor.
            if next.start <= frame && probe == self.cursor {
                self.cursor = next;
            }
            if next.start == probe.start {
                // Saturated at the end of representable media time.
                break;
            }
            probe = next;
        }
        Next::Silent {
            until: probe.start.max(frame.saturating_add(1)),
        }
    }
}

fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(test)]
#[path = "sound_playlist_tests.rs"]
mod tests;
