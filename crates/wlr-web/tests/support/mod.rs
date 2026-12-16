//! Fixtures shared by the native CEF test targets.
use std::path::{Path, PathBuf};

/// A private directory removed when dropped.
pub struct TemporaryRoot(PathBuf);
impl TemporaryRoot {
    pub fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TemporaryRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The `audio-playback` page in a private root named after `name` and this
/// process, with its looping `tone.wav`: a 440 Hz tone on the left channel and a
/// 1760 Hz tone on the right, one second long.
pub fn audio_playback(name: &str) -> TemporaryRoot {
    let root = TemporaryRoot(std::env::temp_dir().join(format!("{name}-{}", std::process::id())));
    std::fs::create_dir(root.path()).expect("private authored audio root");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/web/audio-playback");
    for file in ["index.html", "main.js"] {
        std::fs::copy(fixture.join(file), root.path().join(file))
            .expect("copy authored media fixture");
    }
    std::fs::write(root.path().join("tone.wav"), wav_tones())
        .expect("write tiny authored stereo WAV");
    root
}

fn wav_tones() -> Vec<u8> {
    let frames = 48000u32;
    let bytes = frames * 4;
    let mut wav = Vec::with_capacity(bytes as usize + 44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(bytes + 36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&48000u32.to_le_bytes());
    wav.extend_from_slice(&192000u32.to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&bytes.to_le_bytes());
    for index in 0..frames {
        for frequency in [440.0, 1760.0] {
            let sample = (0.25
                * (std::f64::consts::TAU * frequency * f64::from(index) / 48000.0).sin()
                * f64::from(i16::MAX))
            .round() as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
    }
    wav
}
