# Layered anchors

Original project-owned synthetic scene; no Steam assets or upstream shader copies.
The tiny shaders are the same first-party known variants in
`crates/wlr-content/tests/fixtures`. TEX files contain one raw RGBA8 pixel each.

Scenario: authored layer order (IDs deliberately unsorted), bottom-left anchor
with nonuniform scale, a 90-degree rectangular layer, top-right anchor via
`horizontalalign` precedence, texture alpha multiplied by object alpha, and a
property-hidden layer whose missing model must never be read.

Expected top-first 8x8 pixel map (`B` blue, `Y` yellow, `W` white, `C` cyan,
`R` red-over-blue = RGBA 64,0,191,255; all other alpha 255):

```text
BYYBBBWW
BYYBBBWW
BYYBBBBB
BYYBBBBB
BBRCCRBB
BBRCCRBB
BBBBBBBB
BBBBBBBB
```

```sh
tools/dev cargo test -p wlr-render --test offscreen layered_anchor_fixture -- --ignored
target/debug/wallarium capture fixtures/scenes/layered-anchors --size 8x8 --output artifacts/types-scene/layered-anchors.png
```

Alignment follows the geometry-center shifts in Almamu
`a0ddce586e9ff12e9d31ca6b103f6036cc1b68fe`,
`src/WallpaperEngine/Render/Objects/CImage.cpp` (`updateScenePosition`);
`horizontalalign` precedence follows `Data/Parsers/ObjectParser.cpp`.
Unknown anchor strings fail explicitly instead of upstream's permissive substring
matching. This fixture verifies the selected native profile, not arbitrary shaders.
