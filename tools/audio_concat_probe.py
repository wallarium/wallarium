#!/usr/bin/python3
"""CPU-only actual-origin A/B concatenation through the unchanged FFT oracle.

No audio device, native capture, decoder process, window or wallpaper operation.
The operator builds/binds the explicit SpectrumAnalyzer helper before execution.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import time
import wave

from audio_continuity_probe import analyze

RATE = 48_000
TOTAL_FRAMES = RATE * 4
CUT_BASE = RATE * 2
BLOCK = 480
WINDOW = 2048
START_NS = 1_000_000_000_000


def load_pcm(path):
    with wave.open(str(path), "rb") as source:
        if (source.getnchannels(), source.getsampwidth(), source.getframerate(), source.getcomptype()) != (2, 2, RATE, "NONE"):
            raise ValueError("requires original PCM16LE stereo48k WAV")
        count = source.getnframes()
        if not 1 <= count <= RATE * 10:
            raise ValueError("bounded1..480000 frame source required")
        pcm = source.readframes(count + 1)
        if len(pcm) != count * 4:
            raise ValueError("incomplete PCM source")
        return pcm


def source_span(pcm, origin, frames):
    if len(pcm) == 0 or len(pcm) % 4 or origin < 0 or not 0 <= frames <= RATE * 10:
        raise ValueError("invalid bounded PCM span")
    period = len(pcm) // 4
    first = origin % period
    data = pcm[first * 4:] + pcm * ((frames + period - 1) // period)
    return data[:frames * 4]


def concatenate(a, b, total, cut, origin_a=0, origin_b=0):
    if not 0 <= total <= RATE * 10 or cut is not None and not 0 <= cut <= total:
        raise ValueError("invalid concat bounds")
    if cut is None:
        return source_span(a, origin_a, total)
    return source_span(a, origin_a, cut) + source_span(b, origin_b, total - cut)


def cases():
    # gcd(480,2048)=32:64 consecutive block cuts ×32 capture offsets cover
    # every reachable FFT cut alignment. Ordering finds a possible phase reset
    # early, but a green result requires the ENTIRE declared grid, never a subset.
    yield {"name": "continuous_a", "cut": None, "capture_offset": 0}
    first = [(0, 0), (3, 0)]
    grid = first + [(block, offset) for block in range(64) for offset in range(32)
                    if (block, offset) not in first]
    for block, offset in grid:
        yield {"name": f"cut_{block:02d}_capture_{offset:02d}",
               "cut": CUT_BASE + block * BLOCK, "capture_offset": offset}


def save(path, value):
    with path.open("x") as stream:
        json.dump(value, stream, indent=2)
        stream.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--helper", type=Path, required=True)
    parser.add_argument("--helper-sha256", required=True)
    parser.add_argument("--wav-a", type=Path, required=True)
    parser.add_argument("--wav-b", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if not args.helper.is_absolute() or args.output.exists():
        parser.error("absolute explicit helper and NEW output directory required")
    args.output.mkdir(parents=True)
    result = {"status": "FAIL", "scope": "deterministic PCM concat + production SpectrumAnalyzer + unchanged oracle; no native proof",
              "actual_media_origins": {"a": 0, "b": 0}, "total_frames": TOTAL_FRAMES,
              "declared_cases": 2049, "cases": [], "native": "NOT_RUN", "automatic_retries": 0,
              "aggregate_cpu_budget_seconds": 120}
    helper_fd = None
    deadline = time.monotonic() + 120
    try:
        helper_fd = os.open(args.helper, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC)
        info = os.fstat(helper_fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid not in (0, os.getuid())
                or not info.st_mode & 0o111 or info.st_mode & 0o6022 or info.st_size > 64 << 20):
            raise ValueError("helper must be bounded trusted immutable-style executable")
        with os.fdopen(os.dup(helper_fd), "rb") as source:
            helper_bytes = source.read()
        if helper_bytes[:4] != b"\x7fELF" or hashlib.sha256(helper_bytes).hexdigest() != args.helper_sha256:
            raise ValueError("helper ELF/hash mismatch")
        result["helper_sha256"] = args.helper_sha256
        if any(path.stat().st_size > 2 << 20 for path in [args.wav_a, args.wav_b]):
            raise ValueError("WAV file exceeds2MiB bound")
        result["sources"] = {name: {"path": str(path), "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
                             for name, path in [("a", args.wav_a), ("b", args.wav_b)]}
        result["oracle_sha256"] = hashlib.sha256(Path(__file__).with_name("audio_continuity_probe.py").read_bytes()).hexdigest()
        a, b = load_pcm(args.wav_a), load_pcm(args.wav_b)
        for case in cases():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("aggregate CPU probe120s budget exhausted; incomplete grid cannot pass")
            pcm = concatenate(a, b, TOTAL_FRAMES, case["cut"])
            child = subprocess.run([f"/proc/self/fd/{helper_fd}", str(case["capture_offset"])],
                                   input=pcm, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                   pass_fds=(helper_fd,), timeout=min(10, remaining), check=False)
            (args.output / (case["name"] + ".stderr")).write_bytes(child.stderr)
            if child.returncode != 0 or len(child.stdout) > 4 << 20:
                raise RuntimeError(f"CPU projection failed or output limit exceeded: {case['name']}")
            (args.output / (case["name"] + ".jsonl")).write_bytes(child.stdout)
            rows = [json.loads(line) for line in child.stdout.splitlines()]
            if rows[0].get("synthetic_sample_clock") is not True or rows[0].get("frames") != TOTAL_FRAMES:
                raise ValueError("CPU projection identity/length mismatch")
            spectra = [row for row in rows if row.get("event") == "spectrum"]
            boundaries = [{"event": "start", "wall_unix_ns": START_NS},
                          {"event": "stop_request", "wall_unix_ns": START_NS + TOTAL_FRAMES * 1_000_000_000 // RATE}]
            analysis = analyze(spectra, boundaries)
            save(args.output / (case["name"] + ".analysis.json"), analysis)
            record = {**case, "media_origins": {"a": 0, "b": 0}, "pcm_sha256": hashlib.sha256(pcm).hexdigest(),
                      "status": analysis["status"], "flags": analysis["flags"], "unknown": analysis["unknown"],
                      "scored_seconds": analysis.get("observed_scored_seconds")}
            result["cases"].append(record)
            if analysis["status"] != "NO_FLAG_IN_OBSERVED_SAME_TONE_SPAN":
                result["status"] = "ACTUAL_ORIGIN_CONCAT_FLAG_REQUIRES_DESIGN_RESOLUTION"
                raise RuntimeError("actual-origin concat failed unchanged oracle; stop before native or design promotion")
        result["status"] = "ALL_ACTUAL_ORIGIN_CONCAT_CASES_PASS_CPU_ONLY"
    except Exception as error:
        result["error"] = f"{type(error).__name__}: {error}"
    finally:
        if helper_fd is not None:
            os.close(helper_fd)
        result["completed_cases"] = len(result["cases"])
        result["unexecuted_cases"] = result["declared_cases"] - len(result["cases"])
        save(args.output / "summary.json", result)
    print(json.dumps({"status": result["status"], "completed_cases": result["completed_cases"], "summary": str(args.output / "summary.json")}))
    return 0 if result["status"] == "ALL_ACTUAL_ORIGIN_CONCAT_CASES_PASS_CPU_ONLY" else 1


if __name__ == "__main__":
    raise SystemExit(main())
