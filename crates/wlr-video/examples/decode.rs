//! Inspect real decoded frames without GPU or a compositor.

use std::{
    env,
    fs::File,
    thread,
    time::{Duration, Instant},
};
use wlr_video::{DecodePoll, VideoDecoder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::args_os().nth(1).ok_or("usage: decode VIDEO_FILE")?;
    let frame_limit: usize = env::args().nth(2).as_deref().unwrap_or("12").parse()?;
    let poll_millis: u64 = env::args().nth(3).as_deref().unwrap_or("1").parse()?;
    // This example's path is explicitly selected by the caller, not read from a wallpaper.
    let mut decoder = VideoDecoder::open(File::open(path)?)?;
    println!("{:?}", decoder.info());
    let started = Instant::now();
    let result = (|| {
        let mut count = 0;
        loop {
            match decoder.poll_frame()? {
                DecodePoll::Frame(frame) => {
                    let sum: u64 = frame.rgba.iter().map(|v| u64::from(*v)).sum();
                    println!(
                        "frame {count}: pts={:?} duration={:?} {}x{} stride={} checksum={sum}",
                        frame.pts, frame.duration, frame.width, frame.height, frame.stride
                    );
                    count += 1;
                    if count >= frame_limit {
                        break;
                    }
                }
                DecodePoll::Yuv420Frame(_) => {
                    return Err(wlr_video::VideoError::Protocol(
                        "RGBA-only evidence mode received YUV 4:2:0",
                    )
                    .into());
                }
                DecodePoll::DmabufFrame(_) => {
                    return Err(wlr_video::VideoError::Protocol(
                        "RGBA-only evidence mode received dmabuf",
                    )
                    .into());
                }
                DecodePoll::Pending => thread::sleep(Duration::from_millis(poll_millis)),
                DecodePoll::Eof => break,
            }
            if started.elapsed() > Duration::from_secs(15) {
                return Err("example decode deadline exceeded".into());
            }
        }
        Ok(())
    })();
    decoder.stop()?;
    result
}
