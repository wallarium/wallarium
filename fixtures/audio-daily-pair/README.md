# First-party frame-coded AV pair oracle

Generate once into a NEW ignored directory:

```sh
python3 fixtures/audio-daily-pair/generate.py --output artifacts/audio-daily/pair-framecoded-av-20261114
```

The earlier `pair-coded-av-20261114` media/provenance remain unchanged. Their
per-second colors cannot establish a 50 ms phase interval and are superseded for
phase attribution by this new frame-coded artifact. No native run used either
artifact when this correction was made.

The generator uses only Python's standard library and installed FFmpeg/ffprobe.
It copies no assets and accesses no audio device, compositor or GPU. Existing
output is rejected. Before encoding it writes the complete codebook, then creates
53 seconds of 64×64, 20 fps FFV1/bgr0 Matroska with float32 stereo PCM at 48 kHz:
1,060 frames and 2,544,000 stereo sample frames. Finite temporary raw files occupy
about 36 MiB; working media buffers stay under 1 MiB. Encoding uses one thread
with a 120-second timeout; probe has a 15-second timeout and 64 KiB accepted JSON
bound. No decoding is run. Failed generation leaves the new directory for diagnosis.

Frame f=0..1059 has RGB `(24+8*(f%25),24+8*((f//25)%25),24+8*(f//625))`.
Its source interval is `[f/20,(f+1)/20)` seconds. The codebook includes each frame
ID, RGB, interval and audio index. The minimum channel distance between different
codes is 8, allowing an explicitly declared ±2 integer LSB per RGB channel capture
contract. CPU preflight checks every frame and all 125 permitted RGB perturbations
(132,500 successful unique decodes). Invalid digits, out-of-range frame IDs and
residuals over 2 LSB are rejected. The current opaque uniform-color render path
uses Rgba8Unorm→Bgra8Unorm without an sRGB decode; native verification must still
check the declared tolerance rather than enlarge it after observing results.

Second i=0..52 uses left FFT bin `[32,64,128,256,512][i//11]` and right bin
`[8,11,16,23,32,45,64,91,128,181,256][i%11]` (48,000/2,048 Hz per bin).
Amplitudes are 0.25/0.125; expected RMS 0.1767766953/0.08838834765.
An independent Python radix-two FFT with the documented Hann/window and 64
logarithmic-band policy checks distinct per-channel peak bands and 53 unique
stereo pairs, without invoking production analysis code. Exclude the first/last
150 ms of EVERY audio second from association; boundary transients are possible.
A 30-second observation requires a conservatively bounded baseline phase below
23 seconds, including timing uncertainty; otherwise the no-wrap premise fails.

## Independent attribution plan (declare before native execution)

A PNG color identifies a source-frame interval, NOT its presentation timestamp.
A capture polled at 1 Hz can contain an image up to one second old. Neither its
file timestamp nor the polling instant proves a 50 ms phase bound. PTS is useful
corroboration but cannot supply the sole expected phase.

Use a measured transition bracket in the SAME existing pair case, before takeover:

1. While B is healthy, repeatedly capture its owned rendered PNG/surface for about
   two seconds. For every request, record monotonic request-start and completion,
   and identify image publication/change independently (a fresh readback completion
   fence or capture-generation event). Decode a central flat region using all RGB
   channels and the fixed ±2 LSB contract. Bracket a consecutive-frame transition
   by the last confirmed publication of frame f and first confirmed publication
   of f+1. An under-occlusion owned-surface readback is acceptable; a composited
   desktop image of the covering wallpaper is not a B observation.
2. The bracket is valid ONLY if capture freshness/publication age has an independently
   established upper bound. If the path merely polls a 1 Hz saved PNG with unknown
   publication age, repeated reads do not prove live presentation. Either instrument
   the existing owned capture publication timestamp/fence, or retain the full
   measured age bound (potentially ≥1 s) and fail attribution when it is too broad.
   Do not infer age from player PTS or shrink it to obtain eligible audio windows.
3. From the bracket, frame-source intervals and measured age/latency bounds, retain
   a conservative B source-phase interval at one monotonic reference instant.
   Predict later intervals using monotonic elapsed time, expanding by clock/capture
   uncertainty. At a Fresh monitor window's capture timestamp, require the ENTIRE
   predicted interval within `[i+.15,i+.85]`. Only then compare the independently
   predicted stereo peak-band pair and channel RMS. Do not choose i from audio.
   Fix monitor timestamp/window alignment and RMS/band tolerances before first run.
4. Record later independent PNG colors when available. Require at least two eligible
   distinct B pairs and explicitly reject reset-to-zero, stale-A and wall-gap-jump
   predictions. Preserve their predicted intervals, observed colors and timestamps.
   An occluded path without fresh B capture, insufficient eligible windows, or an
   ambiguous phase bracket fails this oracle; it is not evidence of engine failure.

`provenance.json` records media/codebook/probe and generator/README SHA256.
ffprobe establishes container metadata only, not engine decoding, monitor capture,
synchronization or takeover. Native execution belongs to the parent's hardware slot.
