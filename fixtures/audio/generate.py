#!/usr/bin/env python3
"""Generate an original 1 s video/audio timing oracle in a new output directory."""

import argparse
import json
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="new directory; existing paths are refused")
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=False)
    video = "color=c=black:size=64x64:rate=20:duration=1,drawbox=c=white:t=fill:enable='lt(t,0.2)'"
    audio = "aevalsrc='if(lt(t,0.2),0.25*sin(2*PI*750*t),0)|if(lt(t,0.2),0.125*sin(2*PI*3000*t),0)':s=48000:d=1:c=stereo"
    subprocess.run([
        "/usr/bin/ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", video, "-f", "lavfi", "-i", audio,
        "-map", "0:v:0", "-map", "1:a:0", "-c:v", "ffv1", "-pix_fmt", "bgr0",
        "-threads", "1", "-c:a", "pcm_f32le", "-ar", "48000", "-ac", "2",
        "-n", str(args.output / "clip.mkv"),
    ], check=True, timeout=10)
    (args.output / "project.json").write_text(json.dumps({
        "type": "video", "file": "clip.mkv", "title": "Original white/tone audio timing oracle",
    }) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
