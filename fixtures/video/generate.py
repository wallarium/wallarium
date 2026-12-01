#!/usr/bin/env python3
"""Generate an original, tiny RGB/VFR video project; no downloaded assets."""

import argparse
import json
from pathlib import Path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    subprocess.run([
        "/usr/bin/ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "testsrc=size=64x32:rate=10:duration=0.4",
        "-vf", "setpts=N*N/(10*TB)", "-fps_mode", "passthrough",
        "-c:v", "ffv1", "-pix_fmt", "bgr0", "-threads", "1",
        "-y", str(args.output / "clip.mkv"),
    ], check=True, timeout=10)
    (args.output / "project.json").write_text(json.dumps({
        "type": "video", "file": "clip.mkv", "title": "Original VFR test pattern",
    }) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
