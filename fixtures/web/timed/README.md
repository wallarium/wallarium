# Timed first-party browser fixture

Authored for this repository, 2026-11-13; no Workshop or upstream assets/code.
The `cef_first_paint` example and the timed CEF lifecycle test use this fixture.

HTML loads a local CSS stylesheet and JavaScript file from the project asset
origin. Before the one-second JavaScript timer, the full background is RGBA
`[220,30,40,255]`; an axis-aligned rectangle at left/top 25%, width/height 50%
is `[10,60,230,255]`. After the timer, the background is `[20,210,60,255]` and
the rectangle moves to left 0, with top/width/height unchanged.

| Capture | Viewport | Background sample | Blue rectangle sample |
| --- | --- | --- | --- |
| Initial, before timer | 128×96 | (1,1) = red | (64,48) = blue |
| After the timer | 128×96 | (1,1) = green | (8,48) = blue |
| Resize in the same session | 160×90 | (1,1) = green | (8,45) = blue |

The CSS and JavaScript define these expected colors and positions independently of
CEF and the wgpu uploader. The `cef_first_paint` example checks the red-to-green
background transition and saves those paints as PNGs. The timed lifecycle test
in `crates/wlr-web/tests/cef.rs` also checks the green background after resizing.
