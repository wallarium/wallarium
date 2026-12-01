"""Regenerate only authored two-second codec fixtures using installed FFmpeg."""
from pathlib import Path
import subprocess
import tempfile

root = Path(__file__).resolve().parent
base = ["ffmpeg", "-hide_banner", "-nostdin", "-y", "-loglevel", "warning"]


def run(arguments):
    subprocess.run(base + arguments, check=True, timeout=20)


with tempfile.TemporaryDirectory(prefix="wlr-authored-codecs-") as temporary:
    source = str(Path(temporary) / "tone.wav")
    run([
        "-f", "lavfi", "-i",
        "aevalsrc=0.25*sin(2*PI*440*t)|0.25*sin(2*PI*1760*t):s=48000:d=2:c=stereo",
        "-threads", "1", "-map_metadata", "-1", "-c:a", "pcm_s16le", source,
    ])
    for name, encoder in [
        ("tone.mp3", ["-c:a", "libmp3lame", "-b:a", "192k", "-joint_stereo", "0"]),
        ("tone.ogg", ["-c:a", "libvorbis", "-q:a", "5"]),
        ("tone.flac", ["-c:a", "flac", "-compression_level", "5"]),
    ]:
        run(["-i", source, "-threads", "1", "-map_metadata", "-1"] + encoder + [str(root / name)])
        if (root / name).stat().st_size >= 4 * 1024 * 1024:
            raise RuntimeError(f"{name} exceeds fixture byte budget")
