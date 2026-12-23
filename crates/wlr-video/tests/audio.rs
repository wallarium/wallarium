use std::{
    fs::{self, File},
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};
use wlr_video::{AudioDecoder, AudioPoll, AudioSource, DecodePoll, VideoDecoder};
struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn fixture(name: &str, audio: bool) -> Fixture {
    let root = Fixture(
        std::env::temp_dir().join(format!("wlr-audio-decoder-{}-{name}", std::process::id())),
    );
    fs::create_dir(&root.0).unwrap();
    let mut cmd = Command::new("/usr/bin/ffmpeg");
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc=size=16x16:rate=10:duration=0.3",
    ]);
    if audio {
        cmd.args([
            "-itsoffset",
            "0.2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=1000:sample_rate=44100:duration=0.1",
            "-c:a",
            "pcm_s16le",
        ]);
    }
    assert!(
        cmd.args(["-c:v", "ffv1", "-pix_fmt", "bgr0", "-threads", "1", "-y"])
            .arg(root.0.join("clip.mkv"))
            .status()
            .unwrap()
            .success()
    );
    root
}
fn blocks(decoder: &mut AudioDecoder) -> Vec<(i64, Vec<f32>)> {
    let end = Instant::now() + Duration::from_secs(3);
    let mut out = Vec::new();
    loop {
        match decoder.poll_block().unwrap() {
            AudioPoll::Block(b) => out.push((b.source_pts_ns, b.samples)),
            AudioPoll::Eof => break,
            AudioPoll::Pending => thread::sleep(Duration::from_millis(1)),
        }
        assert!(Instant::now() < end);
    }
    out
}
#[test]
fn real_resample_source_offset_eof_restart_stop() {
    let fixture = fixture("offset", true);
    let path = fixture.0.join("clip.mkv");
    let AudioSource::Decoder(mut decoder) = AudioDecoder::open(File::open(&path).unwrap()).unwrap()
    else {
        panic!("audio missing")
    };
    assert_eq!(decoder.info().source_rate, 44100);
    let first = blocks(&mut decoder);
    assert_eq!(first[0].0, 200_000_000);
    assert_eq!(first.iter().map(|(_, s)| s.len() / 2).sum::<usize>(), 4800);
    assert!(first.iter().all(|(_, s)| s.len() <= 960
        && s.len() % 2 == 0
        && s.iter().all(|v| v.is_finite() && v.abs() <= 1.0)));
    assert!(first.iter().flat_map(|(_, s)| s).any(|s| s.abs() > 0.05));
    for pair in first.windows(2) {
        assert_eq!(pair[1].0 - pair[0].0, 10_000_000);
    }
    decoder.restart().unwrap();
    let second = blocks(&mut decoder);
    assert_eq!(first, second);
    decoder.seek_to_source(250_000_000).unwrap();
    let tail = blocks(&mut decoder);
    assert_eq!(tail.first().unwrap().0, 250_000_000);
    assert_eq!(tail.iter().map(|(_, s)| s.len() / 2).sum::<usize>(), 2400);

    decoder.restart().unwrap();
    thread::sleep(Duration::from_millis(50));
    let started = Instant::now();
    decoder.stop().unwrap();
    decoder.stop().unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(matches!(decoder.poll_block().unwrap(), AudioPoll::Eof));
    let mut video = VideoDecoder::open(File::open(path).unwrap()).unwrap();
    let mut frames = 0;
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        match video.poll_frame().unwrap() {
            DecodePoll::Frame(frame) => {
                assert_eq!(frame.source_pts, frames * 100_000_000);
                frames += 1;
            }
            DecodePoll::Eof => break,
            DecodePoll::Yuv420Frame(_) => panic!("RGBA-only test received YUV 4:2:0"),
            DecodePoll::DmabufFrame(_) => panic!("RGBA-only test received dmabuf"),
            DecodePoll::Pending => thread::sleep(Duration::from_millis(1)),
        }
        assert!(Instant::now() < end);
    }
    assert_eq!(video.cycle_duration(), Some(Duration::from_millis(300)));
}
#[test]
fn no_audio_is_explicit_and_bad_input_fails() {
    let fixture = fixture("silent", false);
    assert!(matches!(
        AudioDecoder::open(File::open(fixture.0.join("clip.mkv")).unwrap()).unwrap(),
        AudioSource::NoAudio
    ));
    let bad = fixture.0.join("bad.mkv");
    fs::write(&bad, b"not media").unwrap();
    assert!(AudioDecoder::open(File::open(bad).unwrap()).is_err());
    assert!(AudioDecoder::open(File::open("/dev/null").unwrap()).is_err());
}

#[test]
#[ignore = "needs the gate's null sink WLR_AUDIO_TEST_SINK on its isolated Pulse server"]
fn real_audio_master_offsets_unequal_ends_three_cycles() {
    use wlr_video::{VideoAudioOpen, VideoAudioSession};
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").expect("the audio gate supplies the null sink");
    assert!(
        sink.starts_with("wlr_audio_test_"),
        "only task-owned sink names admitted"
    );
    for (name, audio_start, video_duration, audio_duration, cycle_ms) in [
        ("positive-lead", "1.0", "0.5", "0.2", 500),
        ("negative-lead-long-audio", "0.4", "0.2", "0.9", 900),
        ("short-audio-long-video", "1.0", "0.9", "0.2", 900),
    ] {
        let root = Fixture(
            std::env::temp_dir().join(format!("wlr-audio-session-{}-{name}", std::process::id())),
        );
        fs::create_dir(&root.0).unwrap();
        let path = root.0.join("clip.mkv");
        assert!(
            Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-itsoffset",
                    "0.7",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("testsrc=size=16x16:rate=20:duration={video_duration}"),
                    "-itsoffset",
                    audio_start,
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("sine=frequency=1000:sample_rate=48000:duration={audio_duration}"),
                    "-c:v",
                    "ffv1",
                    "-pix_fmt",
                    "bgr0",
                    "-threads",
                    "1",
                    "-c:a",
                    "pcm_s16le",
                    "-y"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let VideoAudioOpen::Session(mut session) = VideoAudioSession::open(
            File::open(path).unwrap(),
            wlr_audio::PlaybackOptions {
                sink: Some(sink.clone()),
                volume: 0.1,
                muted: false,
            },
        )
        .unwrap() else {
            panic!("missing audio")
        };
        let end = Instant::now() + Duration::from_secs(8);
        let mut max_delta = Duration::ZERO;
        let mut frames = 0;
        let mut previous_pts = None;
        let mut last_clock = Duration::ZERO;
        while session.completed_loops() < 3 {
            if let Some(frame) = session.tick().unwrap() {
                let snapshot = session.playback_snapshot();
                let clock = snapshot
                    .played
                    .expect("presented frame requires audio clock");
                assert!(clock >= last_clock);
                last_clock = clock;
                assert!(frame.pts <= clock);
                let delta = clock - frame.pts;
                max_delta = max_delta.max(delta);
                assert!(
                    delta <= Duration::from_millis(150),
                    "{name}: frame drift {delta:?}"
                );
                if let Some(previous) = previous_pts {
                    assert!(frame.pts >= previous);
                }
                previous_pts = Some(frame.pts);
                frames += 1;
            }
            assert!(
                Instant::now() < end,
                "{name}: no three cycles, state={:?}",
                session.playback_snapshot()
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(frames >= 3);
        let played = session.playback_snapshot().played.unwrap();
        assert!(played >= Duration::from_millis(cycle_ms * 3));
        eprintln!(
            "AUDIO_MASTER {name}: frames={frames} loops={} played={played:?} max_delta={max_delta:?}",
            session.completed_loops()
        );
        session.stop().unwrap();
    }
}

#[test]
#[ignore = "needs the gate's null sink WLR_AUDIO_TEST_SINK on its isolated Pulse server"]
fn audio_underflow_resumes_the_same_stream_without_media_rewind() {
    use wlr_video::{VideoAudioOpen, VideoAudioSession};
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").expect("the audio gate supplies the null sink");
    assert!(sink.starts_with("wlr_audio_test_"));
    let fixture = fixture("underflow", true);
    let VideoAudioOpen::Session(mut session) = VideoAudioSession::open(
        File::open(fixture.0.join("clip.mkv")).unwrap(),
        wlr_audio::PlaybackOptions {
            sink: Some(sink),
            volume: 0.1,
            muted: false,
        },
    )
    .unwrap() else {
        panic!("missing audio")
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut last_pts = Duration::ZERO;
    while session.playback_snapshot().played.unwrap_or_default() < Duration::from_millis(200) {
        if let Some(frame) = session.tick().unwrap() {
            last_pts = frame.pts;
        }
        thread::sleep(Duration::from_millis(10));
        assert!(Instant::now() < deadline);
    }
    let anchor = session.playback_snapshot().played.unwrap();
    thread::sleep(Duration::from_millis(1200));
    let old_generation = session.playback_snapshot().generation;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut presented = 0;
    loop {
        if let Some(frame) = session.tick().unwrap() {
            assert!(frame.pts >= last_pts);
            last_pts = frame.pts;
            presented += 1;
        }
        let snapshot = session.playback_snapshot();
        if snapshot.state == wlr_audio::PlaybackState::Playing && presented >= 5 {
            assert!(
                snapshot.underruns > 0,
                "the pause outlasted all the buffered sound"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "playback did not resume: {snapshot:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(session.playback_snapshot().generation, old_generation);
    assert!(session.playback_snapshot().played.unwrap() >= anchor);
    eprintln!(
        "AUDIO_RECOVERY anchor={anchor:?} last_frame={last_pts:?} frames={presented} generation={}",
        session.playback_snapshot().generation
    );
    session.stop().unwrap();
    for _ in 0..5 {
        assert!(session.tick().unwrap().is_none());
    }
}

#[test]
#[ignore = "requires local real media WLR_VIDEO_REAL_MEDIA and the gate's null sink WLR_AUDIO_TEST_SINK"]
fn real_wallpaper_audio_master_two_loops_monitor_pcm() {
    use wlr_video::{VideoAudioOpen, VideoAudioSession};
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").expect("the audio gate supplies the null sink");
    assert!(sink.starts_with("wlr_audio_test_"));
    let path =
        std::env::var_os("WLR_VIDEO_REAL_MEDIA").expect("explicit local real media required");
    let mut monitor =
        wlr_audio::MonitorCapture::new(wlr_audio::MonitorTarget::Sink(sink.clone())).unwrap();
    let VideoAudioOpen::Session(mut session) = VideoAudioSession::open(
        File::open(path).unwrap(),
        wlr_audio::PlaybackOptions {
            sink: Some(sink),
            volume: 0.1,
            muted: false,
        },
    )
    .unwrap() else {
        panic!("real wallpaper has no audio")
    };
    let width = session.info().width;
    let height = session.info().height;
    let deadline = Instant::now() + Duration::from_secs(40);
    let mut frames = 0;
    let mut max_delta = Duration::ZERO;
    let mut peak_rms = 0_f32;
    let mut nonzero_snapshots = 0;
    let mut peak_rss_kib = 0;
    while session.completed_loops() < 2 {
        if let Some(frame) = session.tick().unwrap() {
            frames += 1;
            let clock = session.playback_snapshot().played.unwrap();
            max_delta = max_delta.max(clock.saturating_sub(frame.pts));
            assert!(
                clock.saturating_sub(frame.pts) <= Duration::from_millis(150),
                "A/Vframe clock drift"
            );
        }
        let spectrum = monitor.snapshot(Instant::now());
        let rms = spectrum.rms[0].max(spectrum.rms[1]);
        peak_rms = peak_rms.max(rms);
        if rms > 0.00001 {
            nonzero_snapshots += 1;
        }
        if let Ok(status) = fs::read_to_string("/proc/self/status")
            && let Some(rss) = status
                .lines()
                .find(|s| s.starts_with("VmRSS:"))
                .and_then(|s| s.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u64>().ok())
        {
            peak_rss_kib = peak_rss_kib.max(rss);
        }
        assert!(
            Instant::now() < deadline,
            "two real loops did not complete, state={:?}",
            session.playback_snapshot()
        );
        thread::sleep(Duration::from_millis(10));
    }
    let played = session.playback_snapshot().played.unwrap();
    assert!(frames > 20);
    assert!(
        nonzero_snapshots > 10,
        "monitor must observe actual nonsilent PCM; peak={peak_rms}"
    );
    assert_eq!(session.playback_snapshot().underruns, 0);
    eprintln!(
        "REAL_WALLPAPER_AUDIO {width}x{height} loops={} frames={frames} played={played:?} peak_monitor_rms={peak_rms} nonzero_monitor_snapshots={nonzero_snapshots} max_clockdelta={max_delta:?} peak_process_rss_kib={peak_rss_kib}",
        session.completed_loops()
    );
    session.stop().unwrap();
    monitor.stop().unwrap();
}

#[test]
fn local_wav_mp3_ogg_flac_and_source_seek_are_real_pcm() {
    let root =
        Fixture(std::env::temp_dir().join(format!("wlr-audio-formats-{}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    for (extension, codec) in [
        ("wav", "pcm_s16le"),
        ("mp3", "libmp3lame"),
        ("ogg", "libvorbis"),
        ("flac", "flac"),
    ] {
        let path = root.0.join(format!("tone.{extension}"));
        assert!(
            Command::new("/usr/bin/ffmpeg")
                .args([
                    "-nostdin",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=750:sample_rate=44100:duration=0.3",
                    "-c:a",
                    codec,
                    "-n"
                ])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        let AudioSource::Decoder(mut decoder) =
            AudioDecoder::open(File::open(path).unwrap()).unwrap()
        else {
            panic!("missing audio {extension}")
        };
        let pcm = blocks(&mut decoder);
        assert!(!pcm.is_empty(), "{extension}");
        assert!(
            pcm.iter().flat_map(|(_, s)| s).any(|s| s.abs() > 0.05),
            "{extension}"
        );
        decoder.seek_to_source(150_000_000).unwrap();
        let tail = blocks(&mut decoder);
        assert!(!tail.is_empty(), "seek {extension}");
        assert!(
            tail[0].0 >= 149_000_000 && tail[0].0 <= 151_000_000,
            "{extension}: {}",
            tail[0].0
        );
        decoder.seek_to_source(2_000_000_000).unwrap();
        assert!(blocks(&mut decoder).is_empty(), "beyond EOF {extension}");
    }
}

#[test]
fn prepared_cpu_owners_survive_activation_failure_and_cancel_without_native() {
    use wlr_video::{PrepareCancel, SceneSoundInput, SceneSoundSession, VideoAudioSession};
    let fixture = fixture("prepared", true);
    let mut video = VideoAudioSession::prepare(File::open(fixture.0.join("clip.mkv")).unwrap())
        .unwrap()
        .unwrap();
    assert!(
        video
            .activate(
                wlr_audio::PlaybackOptions {
                    volume: f32::NAN,
                    ..Default::default()
                },
                None
            )
            .is_err()
    );
    video.stop().unwrap();
    video.stop().unwrap();
    let mut sound = SceneSoundSession::prepare(vec![SceneSoundInput {
        input: File::open(fixture.0.join("clip.mkv")).unwrap(),
        looping: true,
        volume: 2.,
        random: None,
    }])
    .unwrap();
    assert!(
        sound
            .activate(
                wlr_audio::PlaybackOptions {
                    volume: f32::NAN,
                    ..Default::default()
                },
                None
            )
            .is_err()
    );
    sound.stop().unwrap();
    sound.stop().unwrap();
    let cancel = PrepareCancel::new();
    cancel.cancel();
    assert!(matches!(
        VideoAudioSession::prepare_cancellable(
            File::open(fixture.0.join("clip.mkv")).unwrap(),
            &cancel
        ),
        Err(wlr_video::VideoAudioError::Decode(
            wlr_video::VideoError::Cancelled
        ))
    ));
}

#[test]
fn absolute_video_seek_preserves_nonzero_source_pts() {
    let root =
        Fixture(std::env::temp_dir().join(format!("wlr-video-source-seek-{}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.join("clip.mkv");
    assert!(
        Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-itsoffset",
                "0.7",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=16x16:rate=10:duration=1",
                "-c:v",
                "ffv1",
                "-pix_fmt",
                "bgr0",
                "-threads",
                "1",
                "-n"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let mut decoder = VideoDecoder::open(File::open(path).unwrap()).unwrap();
    decoder.seek_to_source(950_000_000).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let frame = loop {
        match decoder.poll_frame().unwrap() {
            DecodePoll::Frame(frame) => break frame,
            DecodePoll::Yuv420Frame(_) => panic!("RGBA-only test received YUV 4:2:0"),
            DecodePoll::DmabufFrame(_) => panic!("RGBA-only test received dmabuf"),
            DecodePoll::Pending => thread::yield_now(),
            DecodePoll::Eof => panic!("missing seek frame"),
        };
        assert!(Instant::now() < deadline);
    };
    assert_eq!(frame.source_pts, 1_000_000_000);
    decoder.stop().unwrap();
}

#[test]
#[ignore = "needs the gate's null sink WLR_AUDIO_TEST_SINK on its isolated Pulse server"]
fn nv12_audio_master_keeps_rgba_clock_and_drift_bounds() {
    use wlr_video::{MediaFrame, VideoAudioOpen, VideoAudioSession, VideoOutput};
    let sink = std::env::var("WLR_AUDIO_TEST_SINK").expect("the audio gate supplies the null sink");
    assert!(
        sink.starts_with("wlr_audio_test_"),
        "only task-owned sink names admitted"
    );
    let root = Fixture(std::env::temp_dir().join(format!("wlr-nv12-audio-{}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    let path = root.0.join("clip.mp4");
    // Video leads audio and outlasts it, so the loop spans both offsets.
    assert!(
        Command::new("/usr/bin/ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=64x64:rate=20:duration=0.6",
                "-itsoffset",
                "0.15",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000:duration=0.3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                // FFmpeg 9 output colour options do not tag lavfi frames; tag them in the graph.
                "-vf",
                "setparams=range=tv:color_primaries=bt709:color_trc=bt709:colorspace=bt709",
                "-chroma_sample_location",
                "left",
                "-threads",
                "1",
                "-c:a",
                "aac",
                "-y",
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    for output in [VideoOutput::RgbaSrgb, VideoOutput::Yuv420 { p010: false }] {
        let VideoAudioOpen::Session(mut session) = VideoAudioSession::open_with_output(
            File::open(&path).unwrap(),
            wlr_audio::PlaybackOptions {
                sink: Some(sink.clone()),
                volume: 0.1,
                muted: false,
            },
            output,
        )
        .unwrap() else {
            panic!("missing audio")
        };
        let end = Instant::now() + Duration::from_secs(8);
        let (mut frames, mut max_delta, mut previous, mut last_clock) =
            (0, Duration::ZERO, None, Duration::ZERO);
        while session.completed_loops() < 3 {
            if let Some(frame) = session.tick_output().unwrap() {
                assert_eq!(
                    matches!(frame, MediaFrame::Yuv420(_)),
                    output == VideoOutput::Yuv420 { p010: false },
                    "{output:?}: frame format follows the decoder output"
                );
                let clock = session
                    .playback_snapshot()
                    .played
                    .expect("presented frame requires audio clock");
                assert!(clock >= last_clock);
                last_clock = clock;
                assert!(frame.pts() <= clock);
                let delta = clock - frame.pts();
                max_delta = max_delta.max(delta);
                assert!(
                    delta <= Duration::from_millis(150),
                    "{output:?}: drift {delta:?}"
                );
                if let Some(previous) = previous {
                    assert!(frame.pts() >= previous);
                }
                previous = Some(frame.pts());
                frames += 1;
            }
            assert!(Instant::now() < end, "{output:?}: no three cycles");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(frames >= 3);
        let played = session.playback_snapshot().played.unwrap();
        assert!(played >= Duration::from_millis(600 * 3));
        eprintln!(
            "AUDIO_MASTER {output:?}: frames={frames} loops={} played={played:?} max_delta={max_delta:?}",
            session.completed_loops()
        );
        session.stop().unwrap();
    }
}
