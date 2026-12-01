# First-party scene audio oracle

`project.json` and `scene.json` are repository-owned descriptors. `generate.py`
creates repository-owned TEX masks/pixels and two PCM16 stereo WAV tracks. To
exercise the production named pulse implementation without adding a special test
profile, the generated fixture also requires three **external** verified shader
sources. The generator copies only the known pulse vert/frag and blending include
from a read-only shader project/shared directory into ignored `artifacts/`.
External sources are never generated or copied into tracked fixture directories.

```sh
python3 fixtures/audio-daily-scene/generate.py \
  --shader-project /path/to/known/pulse/project \
  --shared-assets /path/to/shared/assets \
  --output artifacts/audio-daily-scene
 tools/dev cargo run -p wlr-content --example inspect --locked -- artifacts/audio-daily-scene
```

The verified source project uses PKGV0013 and the known pulse source identities
recorded in the generator. Output must be a new directory inside this repository's
ignored artifacts directory. No device, compositor, script or external program is
started. All input counts, text names, table ranges and read sizes are bounded.

Two distinct sound objects each contain exactly one asset, mode loop, startsilent
false. Their period is exactly1.2seconds at48kHz:

| Source | Channel / tone | Active interval each period | Authored gain | Expected RMS at host volume100 |
| --- | --- | --- | --- | --- |
| left.wav | L187.5Hz, peak0.2 | 0.2≤t<0.6seconds | 0.5 | L≈0.070711, R0 |
| right.wav | R3000Hz, peak0.2 | 0.7≤t<1.1seconds | 0.25 | L0, R≈0.035355 |

The other intervals are silence. Host gain multiplies these RMS values; PCM16
quantization introduces a small error. Native startup offsets mean tests should
match ordered transitions, rather than assume the process launch is sample zero.

The64×32 image starts atRGB(64,32,16). The **authored** pulse consumes only left
spectrum16, bins0..15, bounds0..0.001. Its red mask covers only the left32columns;
right32columns must remain unchanged. Positive left response can double masked
RGB to(128,64,32); right-only markers must not trigger it. These are fixture oracle
parameters, not changes to real Rick&Morty's authored channel/bounds/gain settings.
Mute must silence both owned tracks while explicit external MONITOR analysis stays
independent. Live RMS, monitor→GPU causality and group ownership require the parent
session's exclusive native test; CPU generation/inspection proves none of those.
