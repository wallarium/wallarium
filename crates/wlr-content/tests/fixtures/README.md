# First-party shader identity fixtures

These four small GLSL files were authored for this repository; they contain no Steam
or Workshop shader source. They describe the native profile's supported operations:
MVP-transformed scene-quad vertices, straight RGBA texture sampling multiplied by
object color, and CPU-prepared sprite vertices/UVs/color. Blend state is supplied by
the material. They are actual additional supported source variants, not test-only
bypasses: the production loader checks their identities in the same way as the
measured canonical shared shaders. Missing shader sources remain errors.

`loading.rs` writes these files into disposable projects and checks both stages of
`genericimage2` and `genericparticle` through project/package/shared precedence.
The renderer's independent file-to-GPU test uses the same image fixture files and
checks asymmetric RGBA pixels, so acceptance does not depend on proprietary assets.

Identity normalization accepts CRLF as LF; it preserves a lone CR because it can
change JavaScript automatic semicolon insertion. No arbitrary source compilation
or semantic inference from shader names is implied by these fixtures.
