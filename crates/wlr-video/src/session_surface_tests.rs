use super::*;
use crate::hw::protocol::{PlaneRecord, RECORD_BYTES, Record};
use crate::recovery::test_output::TestOutput;
use std::io::Write;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;
const FRAME_TIME: Duration = Duration::from_micros(6_250);
const CYCLE: Duration = Duration::from_millis(50);

fn short_audio() -> File {
    use rustix::fs::{MemfdFlags, memfd_create};

    // WAV with 480 stereo PCM frames at 48 kHz (10 ms).
    let pcm = [0x10; 480 * 4];
    let size = pcm.len() as u32;
    let mut file = File::from(memfd_create("short-video-audio", MemfdFlags::CLOEXEC).unwrap());
    file.write_all(b"RIFF").unwrap();
    file.write_all(&(36 + size).to_le_bytes()).unwrap();
    file.write_all(b"WAVEfmt ").unwrap();
    file.write_all(&16_u32.to_le_bytes()).unwrap();
    file.write_all(&1_u16.to_le_bytes()).unwrap();
    file.write_all(&2_u16.to_le_bytes()).unwrap();
    file.write_all(&48_000_u32.to_le_bytes()).unwrap();
    file.write_all(&192_000_u32.to_le_bytes()).unwrap();
    file.write_all(&4_u16.to_le_bytes()).unwrap();
    file.write_all(&16_u16.to_le_bytes()).unwrap();
    file.write_all(b"data").unwrap();
    file.write_all(&size.to_le_bytes()).unwrap();
    file.write_all(&pcm).unwrap();
    file
}

fn video_pass(seek: Option<i64>, hardware: bool, max_held: Option<usize>) -> crate::Decoder {
    assert!(seek.is_none() && hardware);
    let max_held = max_held.expect("dmabuf pass has a surface limit");
    let records: Vec<_> = (0..8)
        .map(|id| {
            Record {
                id,
                width: WIDTH,
                height: HEIGHT,
                modifier: 0,
                objects: 1,
                format: crate::Yuv420Format::Nv12,
                planes: [0, WIDTH * HEIGHT].map(|offset| PlaneRecord {
                    object: 0,
                    offset,
                    pitch: WIDTH,
                }),
            }
            .encode()
        })
        .collect();
    let checksums: Vec<_> = records
        .iter()
        .map(|record| crate::frame::payload_adler32(record))
        .collect();
    // Ordinary descriptors stand in for dmabufs. The eighth frame of the
    // seven-surface standby pass has to wait for a real release on the socket.
    let script = format!(
        r##"
import array, os, socket
sock = socket.socket(fileno=1)
os.write(2, b"#tb 0: 1/160\n#dimensions 0: {WIDTH}x{HEIGHT}\n#sar 0: 1/1\n")
with open("/dev/null", "rb") as obj:
    fds = array.array("i", [obj.fileno()])
    for pts, (record, checksum) in enumerate(zip({records:?}, {checksums:?})):
        if pts >= {max_held}:
            assert len(sock.recv(8, socket.MSG_WAITALL)) == 8, "missing surface release"
        data = bytes(record)
        sock.sendmsg([data[:1]], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, fds)])
        sock.sendall(data[1:])
        os.write(2, f"0, 0, {{pts}}, 1, {RECORD_BYTES}, 0x{{checksum:08x}}\n".encode())
"##
    );
    let mut decoder = crate::tests::controlled_hw(&script, max_held);
    decoder.info.width = WIDTH;
    decoder.info.height = HEIGHT;
    decoder
}

#[test]
fn sound_starts_when_the_standby_pass_runs_out_of_surfaces() {
    let input = short_audio();
    let AudioSource::Decoder(mut audio) = AudioDecoder::open(input.try_clone().unwrap()).unwrap()
    else {
        panic!("fixture has PCM audio");
    };
    let mut video = VideoDecoder::open_test_dmabuf(input, WIDTH, HEIGHT, video_pass).unwrap();
    let prepare = crate::PrepareCancel::new();
    let first_frame = crate::prepare::first_video(&mut video, &prepare).unwrap();
    let first_block = crate::prepare::first_audio(&mut audio, &prepare).unwrap();
    assert_eq!(first_block.samples.len() / 2, 480);
    let mut prepared = PreparedVideoAudio {
        video: Some(video),
        audio: Some(audio),
        cleanup_fault: None,
        first_frame: Some(first_frame),
        first_block: Some(first_block),
    };
    let output = TestOutput::new(12_000);
    let mut session = prepared
        .activate_with(|| Ok(RecoveringPlayback::simulated(output.clone())))
        .unwrap();

    // Keep the test clock stopped until playing and the second audio decoder
    // have both caught up to the seven video frames. That is 93.75 ms of PCM.
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.playback_snapshot().state != PlaybackState::Playing || output.queued() < 4_500 {
        session.tick_output().unwrap();
        if session.playback_snapshot().state == PlaybackState::Playing {
            assert_eq!(
                session.frames.iter().filter(|f| f.pts() >= CYCLE).count(),
                7,
                "playback started before all standby surfaces were held"
            );
        }
        assert!(
            Instant::now() < deadline,
            "playback never started with {} PCM frames queued",
            output.queued()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(output.queued(), 4_500);

    let cycle_frames = checked_media_frames(CYCLE).unwrap();
    assert!(output.consume(cycle_frames));
    let due = session.tick_output().unwrap().expect("second cycle starts");
    assert_eq!(due.pts(), CYCLE);
    drop(due); // The helper may now publish the eighth frame.

    let eighth_pts = CYCLE + FRAME_TIME * 7;
    assert!(output.consume(checked_media_frames(eighth_pts).unwrap() - cycle_frames));
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = session.tick_output().unwrap()
            && frame.pts() == eighth_pts
        {
            assert_eq!(frame.source_pts(), (FRAME_TIME * 7).as_nanos() as i64);
            assert!(matches!(frame, MediaFrame::Dmabuf(_)));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "second cycle never showed frame 8"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    session.stop().unwrap();
}
