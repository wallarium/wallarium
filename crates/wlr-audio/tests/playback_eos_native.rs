//! Native playback test. Follow the reviewed test procedure and use a private
//! 48 kHz, unity-gain, f32 null sink named `wlr-eos-*`, with no other routed clients.
//! The operator owns route creation/removal and protection of desktop processes.
//! This test never changes defaults, modules, device volume or any system sink.
//! A captured marker proves a server-monitor tail, not physical speaker timing.
use std::{
    num::NonZeroU64,
    thread,
    time::{Duration, Instant},
};
use wlr_audio::{
    BLOCK_FRAMES, CHANNELS, MonitorCapture, MonitorRawLimits, MonitorTarget, Playback,
    PlaybackOptions, SAMPLE_RATE, SubmitStatus,
};

const FRAMES: usize = 4_800;
const TAIL_FRAMES: usize = 137;
fn marker() -> Vec<f32> {
    let mut state = 0x8a41_6f29_u32;
    (0..TAIL_FRAMES * CHANNELS)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            // Binary fractions survive an owned unity f32 route exactly.
            (if state & 1 == 0 { -1. } else { 1. }) * (0.125 + ((state >> 1) & 7) as f32 / 64.)
        })
        .collect()
}
#[test]
#[ignore = "ENV only: reviewed protocol/GO and owned isolated Pulse route required"]
fn exact_final_tail_survives_native_drain_disconnect_and_join() {
    assert_eq!(
        std::env::var("WLR_AUDIO_EOS_NATIVE_GO").as_deref(),
        Ok("owned-isolated-route-v1")
    );
    let sink = std::env::var("WLR_AUDIO_EOS_OWNED_SINK").expect("owned sink required");
    assert!(
        sink.starts_with("wlr-eos-")
            && sink.len() <= 128
            && sink
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    );
    let limits =
        MonitorRawLimits::new(NonZeroU64::new(u64::from(SAMPLE_RATE) * 8).unwrap()).unwrap();
    let mut capture =
        MonitorCapture::new_with_raw_trace(MonitorTarget::Sink(sink.clone()), limits).unwrap();
    let ready_by = Instant::now() + Duration::from_secs(2);
    loop {
        let status = capture.raw_status().unwrap();
        assert!(
            status.first_fault.is_none(),
            "raw capture fault: {status:?}"
        );
        if status.ready && status.first_data.is_some() {
            break;
        }
        assert!(
            Instant::now() < ready_by,
            "owned monitor never produced data: {status:?}"
        );
        thread::sleep(Duration::from_millis(2));
    }
    let mut playback = Playback::new(PlaybackOptions {
        sink: Some(sink),
        volume: 1.,
        muted: false,
    })
    .unwrap();
    let tail = marker();
    let mut pcm = vec![0.0625; FRAMES * CHANNELS];
    pcm[(FRAMES - TAIL_FRAMES) * CHANNELS..].copy_from_slice(&tail);
    let base = Duration::from_secs(9);
    for (index, block) in pcm.chunks(BLOCK_FRAMES * CHANNELS).enumerate() {
        let pts = base
            + Duration::from_nanos(
                (index as u64 * BLOCK_FRAMES as u64 * 1_000_000_000) / u64::from(SAMPLE_RATE),
            );
        assert_eq!(playback.submit(block, pts).unwrap(), SubmitStatus::Accepted);
    }
    playback.start();
    playback.begin_finish().unwrap();
    assert!(
        playback
            .submit(&[0.5; CHANNELS], base + Duration::from_millis(100))
            .is_err()
    );
    let report = loop {
        if let Some(report) = playback.poll_finish().unwrap() {
            break report;
        }
        thread::sleep(Duration::from_millis(1));
    };
    assert!(!playback.retirement_pending());
    assert!(report.drained && !report.empty);
    assert_eq!(report.final_frame, FRAMES as u64);
    assert_eq!(report.base_pts, Some(base));
    assert_eq!(playback.snapshot().underruns, 0);
    assert!(playback.snapshot().error.is_none());
    // Let the independent recorder dispatch the last already-consumed monitor data.
    thread::sleep(Duration::from_millis(200));
    capture.stop().unwrap();
    let recording = capture.take_raw_recording().unwrap();
    assert!(
        recording.status.first_fault.is_none(),
        "invalid capture: {:?}",
        recording.status
    );
    let samples: Vec<_> = recording
        .bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_le_bytes(*bytes))
        .collect();
    assert!(samples.iter().all(|value| value.is_finite()));
    let matching: Vec<_> = samples
        .windows(tail.len())
        .enumerate()
        .filter_map(|(offset, window)| {
            (offset.is_multiple_of(CHANNELS)
                && window
                    .iter()
                    .zip(&tail)
                    .all(|(a, b)| (a - b).abs() < 0.00001))
            .then_some(offset / CHANNELS)
        })
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "exact final marker missing or repeated: {matching:?}"
    );
    eprintln!(
        "audio-eos-native generation={} accepted_frames={} final_frame={} tail_frames={} tail_capture_frame={} captured_frames={} drained={} actual_joined={}",
        report.generation,
        FRAMES,
        report.final_frame,
        TAIL_FRAMES,
        matching[0],
        samples.len() / CHANNELS,
        report.drained,
        !playback.retirement_pending()
    );
}
