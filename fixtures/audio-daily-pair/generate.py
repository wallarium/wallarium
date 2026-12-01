#!/usr/bin/env python3
"""Generate a fresh, first-party 53-second coded AV oracle; no device access."""
import argparse
import cmath
import hashlib
import json
import itertools
import math
from pathlib import Path
import struct
import subprocess

RATE, FPS, SECONDS, SIDE = 48000, 20, 53, 64
LEFT_BINS = [32, 64, 128, 256, 512]
RIGHT_BINS = [8, 11, 16, 23, 32, 45, 64, 91, 128, 181, 256]


def fft(values):
    """Independent radix-two DFT, used only for CPU codebook preflight."""
    n = len(values)
    if n == 1:
        return values
    even, odd = fft(values[::2]), fft(values[1::2])
    products = [cmath.exp(-2j * math.pi * k / n) * odd[k] for k in range(n // 2)]
    return [even[k] + products[k] for k in range(n // 2)] + [even[k] - products[k] for k in range(n // 2)]


def peak_band(bin_number):
    values = [math.sin(2 * math.pi * bin_number * n / 2048) *
              (0.5 - 0.5 * math.cos(2 * math.pi * n / 2048)) for n in range(2048)]
    transformed = fft(values)
    bands = [0.0] * 64
    edges = [20 * 1000 ** (i / 64) for i in range(65)]
    for k in range(1, 1024):
        hz = k * RATE / 2048
        for band in range(64):
            if edges[band] <= hz < edges[band + 1]:
                bands[band] = max(bands[band], abs(transformed[k]) * 4 / 2048)
                break
    return max(range(64), key=bands.__getitem__)


def frame_rgb(frame):
    return [24 + 8 * (frame % 25), 24 + 8 * ((frame // 25) % 25),
            24 + 8 * (frame // 625)]


def decode_rgb(rgb):
    digits = [(channel - 24 + 4) // 8 for channel in rgb]
    if any(not 0 <= digit < 25 for digit in digits):
        raise ValueError('invalid frame color digit')
    frame = digits[0] + 25 * digits[1] + 625 * digits[2]
    if frame >= SECONDS * FPS or any(abs(a - b) > 2 for a, b in zip(rgb, frame_rgb(frame))):
        raise ValueError('color outside declared two-LSB frame-code tolerance')
    return frame


def digest(path):
    result = hashlib.sha256()
    with path.open('rb') as source:
        while chunk := source.read(1 << 20):
            result.update(chunk)
    return result.hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[2]
    output = args.output.resolve()
    if not output.is_relative_to(repository / 'artifacts') or output.exists():
        parser.error('output must be a new directory inside ignored artifacts/')
    left_peaks = [peak_band(k) for k in LEFT_BINS]
    right_peaks = [peak_band(k) for k in RIGHT_BINS]
    assert len(set(left_peaks)) == 5 and len(set(right_peaks)) == 11
    intervals = []
    for i in range(SECONDS):
        left, right = i // 11, i % 11
        intervals.append(dict(index=i, start_s=i, end_s=i + 1,
                              eligible_start_s=i + .15, eligible_end_s=i + .85,
                              left_hz=LEFT_BINS[left] * RATE / 2048,
                              right_hz=RIGHT_BINS[right] * RATE / 2048,
                              left_peak_band=left_peaks[left], right_peak_band=right_peaks[right]))
    assert len({(r['left_peak_band'], r['right_peak_band']) for r in intervals}) == SECONDS
    frame_codes = [dict(frame_id=f, rgb=frame_rgb(f), start_s=f / FPS,
                        end_s=(f + 1) / FPS, audio_index=f // FPS)
                   for f in range(SECONDS * FPS)]
    assert len({tuple(f['rgb']) for f in frame_codes}) == SECONDS * FPS
    # Exhaust every integer RGB perturbation admitted by the capture contract.
    for frame in frame_codes:
        for delta in itertools.product(range(-2, 3), repeat=3):
            observed = [channel + d for channel, d in zip(frame['rgb'], delta)]
            assert decode_rgb(observed) == frame['frame_id']
    output.mkdir(parents=True)
    metadata = dict(schema=2, duration_s=SECONDS, fps=FPS, width=SIDE, height=SIDE,
                    sample_rate=RATE, channels=2, amplitudes=[.25, .125],
                    expected_rms=[.25 / math.sqrt(2), .125 / math.sqrt(2)],
                    transition_exclusion_s=.15, fft_window=2048,
                    analyzer_policy='independent Python FFT; Hann; max-bin 64 logarithmic bands 20..20000 Hz',
                    capture_rgb_tolerance_lsb=2, frame_codes=frame_codes,
                    cpu_frame_validation=dict(unique_frames=1060, perturbations_per_frame=125,
                                              successful_decodes=132500),
                    intervals=intervals)
    descriptor = dict(type='video', file='coded-av.mkv', title='First-party frame-coded AV pair oracle')
    (output / 'project.json').write_text(json.dumps(descriptor, indent=2) + '\n')
    # Commit the complete expected codebook before producing the media.
    (output / 'codebook.json').write_text(json.dumps(metadata, indent=2) + '\n')
    video, audio = output / 'source.bgr0', output / 'source.f32le'
    with video.open('xb') as frames, audio.open('xb') as samples:
        for entry in intervals:
            for f in range(entry['index'] * FPS, (entry['index'] + 1) * FPS):
                r, g, b = frame_rgb(f)
                frames.write(bytes([b, g, r, 0]) * SIDE * SIDE)
            pcm = bytearray()
            for n in range(RATE):
                # Coherent analysis bins; transitions are excluded by the declared margin.
                t = entry['index'] + n / RATE
                pcm.extend(struct.pack('<ff', .25 * math.sin(2 * math.pi * entry['left_hz'] * t),
                                       .125 * math.sin(2 * math.pi * entry['right_hz'] * t)))
            samples.write(pcm)
    command = ['ffmpeg', '-nostdin', '-v', 'error', '-n', '-f', 'rawvideo', '-pixel_format', 'bgr0',
               '-video_size', '64x64', '-framerate', '20', '-i', str(video), '-f', 'f32le',
               '-ar', '48000', '-ac', '2', '-i', str(audio), '-map', '0:v:0', '-map', '1:a:0',
               '-c:v', 'ffv1', '-level', '3', '-pix_fmt', 'bgr0', '-c:a', 'pcm_f32le',
               '-t', '53', '-threads', '1', str(output / 'coded-av.mkv')]
    subprocess.run(command, check=True, timeout=120, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    probe = subprocess.run(['ffprobe', '-v', 'error', '-show_streams', '-show_format', '-of', 'json',
                            str(output / 'coded-av.mkv')], check=True, timeout=15,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert len(probe.stdout) < 65536
    info = json.loads(probe.stdout)
    assert abs(float(info['format']['duration']) - SECONDS) < .001
    streams = info['streams']
    assert len(streams) == 2
    assert streams[0]['codec_name'] == 'ffv1' and streams[0]['pix_fmt'] == 'bgr0'
    assert streams[1]['codec_name'] == 'pcm_f32le' and streams[1]['sample_rate'] == '48000'
    assert streams[1]['channels'] == 2
    (output / 'ffprobe.json').write_bytes(probe.stdout)
    video.unlink()
    audio.unlink()
    files = [output / name for name in ('project.json', 'codebook.json', 'coded-av.mkv', 'ffprobe.json')]
    files += [Path(__file__).resolve(), Path(__file__).with_name('README.md').resolve()]
    manifest = [{'path': str(p.relative_to(repository)), 'bytes': p.stat().st_size, 'sha256': digest(p)} for p in files]
    (output / 'provenance.json').write_text(json.dumps(manifest, indent=2) + '\n')
    print(json.dumps(manifest, indent=2))


if __name__ == '__main__':
    main()
