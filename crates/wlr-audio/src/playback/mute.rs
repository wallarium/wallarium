use crate::{BLOCK_FRAMES, CHANNELS};
use std::{collections::VecDeque, mem::size_of};

const FRAME_BYTES: usize = CHANNELS * size_of::<f32>();

/// Software mute envelope, advanced by frames written to the native stream.
pub(super) struct MuteRamp {
    target: f32,
    start: f32,
    current: f32,
    remaining: usize,
}

impl MuteRamp {
    pub(super) fn new(muted: bool) -> Self {
        let level = mute_level(muted);
        Self {
            target: level,
            start: level,
            current: level,
            remaining: 0,
        }
    }

    pub(super) fn write(
        &mut self,
        muted: bool,
        volume: f32,
        pcm: &mut VecDeque<f32>,
        bytes: &mut [u8],
    ) {
        let target = mute_level(muted);
        if target != self.target {
            self.start = self.current;
            self.target = target;
            self.remaining = BLOCK_FRAMES;
        }
        for frame in bytes.as_chunks_mut::<FRAME_BYTES>().0 {
            let gain = volume * self.next_level();
            for sample in frame.as_chunks_mut::<4>().0 {
                let value = pcm.pop_front().expect("PCM queue bounds the write length") * gain;
                *sample = value.to_le_bytes();
            }
        }
    }

    fn next_level(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.current = self.target;
            } else {
                let progress = (BLOCK_FRAMES - self.remaining) as f32 / BLOCK_FRAMES as f32;
                self.current = self.start + (self.target - self.start) * progress;
            }
        }
        self.current
    }
}

fn mute_level(muted: bool) -> f32 {
    if muted { 0. } else { 1. }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VOLUME: f32 = 0.75;

    fn write(ramp: &mut MuteRamp, muted: bool, n: usize) -> Vec<[f32; CHANNELS]> {
        let mut pcm = VecDeque::from(vec![1.; n * CHANNELS]);
        let mut bytes = vec![0; n * FRAME_BYTES];
        ramp.write(muted, VOLUME, &mut pcm, &mut bytes);
        assert!(pcm.is_empty());
        bytes
            .as_chunks::<FRAME_BYTES>()
            .0
            .iter()
            .map(|frame| {
                let samples = frame.as_chunks::<4>().0;
                std::array::from_fn(|channel| f32::from_le_bytes(samples[channel]))
            })
            .collect()
    }

    fn close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1e-6, "{actual} vs {expected}");
    }

    #[test]
    fn mute_is_linear_for_480_stereo_frames_across_short_writes() {
        let mut ramp = MuteRamp::new(false);
        let mut frames = write(&mut ramp, true, 173);
        frames.extend(write(&mut ramp, true, 0));
        frames.extend(write(&mut ramp, true, 200));
        frames.extend(write(&mut ramp, true, 108));
        let mut previous = VOLUME;
        for (i, [left, right]) in frames[..480].iter().copied().enumerate() {
            assert_eq!(left, right);
            assert!(left < previous);
            close(left, VOLUME * (479 - i) as f32 / 480.);
            previous = left;
        }
        assert_eq!(frames[479..], [[0.; CHANNELS]; 2]);
    }

    #[test]
    fn unmute_reverses_from_current_gain_and_reaches_volume_after_480_frames() {
        let mut ramp = MuteRamp::new(false);
        let before = write(&mut ramp, true, 120);
        let current = before[119][0];
        let frames = write(&mut ramp, false, 481);
        let mut previous = current;
        for (i, [left, right]) in frames[..480].iter().copied().enumerate() {
            assert_eq!(left, right);
            assert!(left > previous);
            close(left, current + (VOLUME - current) * (i + 1) as f32 / 480.);
            previous = left;
        }
        assert_eq!(frames[479..], [[VOLUME; CHANNELS]; 2]);
    }

    #[test]
    fn initially_muted_is_silent_from_the_first_frame() {
        let mut ramp = MuteRamp::new(true);
        assert_eq!(write(&mut ramp, true, 481), vec![[0.; CHANNELS]; 481]);
    }
}
