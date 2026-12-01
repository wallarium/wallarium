# Timed first-party browser fixture

Authored for this repository, 2026-11-13; no Workshop or upstream assets/code.
This trusted fixture is the only content of the `first_party_probe` and
`cef_first_paint` examples and of the real-CEF lifecycle tests.

HTML loads a local CSS stylesheet and JavaScript file from the synthetic asset
origin. Before the one-second JavaScript timer, the full background is RGBA
`[220,30,40,255]`; an axis-aligned rectangle at left/top 25%, width/height 50%
is `[10,60,230,255]`. After the timer, the background is `[20,210,60,255]` and
the rectangle moves to left 0, with top/width/height unchanged.

| Capture | Viewport | Background sample | Blue rectangle sample |
| --- | --- | --- | --- |
| Initial, before timer | 128×96 | (1,1) = red | (64,48) = blue |
| After an additional 1250 ms | 128×96 | (1,1) = green | (8,48) = blue |
| Resize in the same session | 160×90 | (1,1) = green | (8,45) = blue |

These expected colors/layout come from the authored CSS/JS, independently of the
browser screenshot and wgpu uploader. Browser time runs normally; captured timestamps
are actual elapsed wall time since document load, not deterministic presentation PTS.
The example validates all CPU pixels equal the shared wgpu readback and checks these
samples before saving PNGs. It fails if scheduling delayed the initial capture beyond
the timer. This screenshot probe makes no realtime playback or WE API claim.
