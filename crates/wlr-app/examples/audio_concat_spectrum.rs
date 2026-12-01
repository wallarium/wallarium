//! CPU-only PCM16 stereo projection through the production spectrum analyzer.
//! Synthetic sample-clock timestamps are not native capture observations.
use anyhow::{Context, Result, ensure};
use std::io::{Read, Write};
use std::time::{Duration, Instant};

const START_NS: u64 = 1_000_000_000_000;
const MAX_BYTES: usize = 48_000 * 10 * 4;

fn main() -> Result<()> {
    let offset: usize = std::env::args()
        .nth(1)
        .context("capture offset frames required")?
        .parse()?;
    ensure!(offset < 2048, "capture offset exceeds one FFT window");
    let mut pcm = Vec::new();
    std::io::stdin()
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut pcm)?;
    ensure!(
        !pcm.is_empty() && pcm.len() <= MAX_BYTES && pcm.len().is_multiple_of(4),
        "bounded PCM16 stereo required"
    );
    ensure!(offset < pcm.len() / 4, "capture offset past PCM end");
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    writeln!(
        out,
        "{}",
        serde_json::json!({"event":"cpu_projection","synthetic_sample_clock":true,
        "start_unix_ns":START_NS,"rate":48000,"capture_offset_frames":offset,"frames":pcm.len()/4})
    )?;
    let base = Instant::now();
    let mut analyzer = wlr_audio::SpectrumAnalyzer::new(1);
    let mut windows = 0;
    for (index, frame) in pcm.as_chunks::<4>().0.iter().enumerate().skip(offset) {
        let samples = [
            i16::from_le_bytes([frame[0], frame[1]]) as f32 / 32768.,
            i16::from_le_bytes([frame[2], frame[3]]) as f32 / 32768.,
        ];
        let elapsed_ns = (index as u64 + 1) * 1_000_000_000 / 48_000;
        let captured = base + Duration::from_nanos(elapsed_ns);
        if let Some(snapshot) = analyzer.push(&samples, captured)? {
            let wall = START_NS + elapsed_ns;
            windows = snapshot.sequence;
            writeln!(
                out,
                "{}",
                serde_json::json!({"event":"spectrum","now_unix_ns":wall,
                "captured_unix_ns_estimate":wall,"capture_age_ms":0.,
                "captured_at_monotonic":format!("{captured:?}"),"generation":snapshot.generation,
                "sequence":snapshot.sequence,"state":format!("{:?}",snapshot.state),
                "rms":snapshot.rms,"peak":snapshot.peak,
                "left":snapshot.left.as_slice(),"right":snapshot.right.as_slice()})
            )?;
        }
    }
    writeln!(
        out,
        "{}",
        serde_json::json!({"event":"cpu_projection_end","windows":windows})
    )?;
    out.flush()?;
    Ok(())
}
