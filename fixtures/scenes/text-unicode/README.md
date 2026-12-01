# Static Unicode text scene

First-party 320x180 Scene consumer fixture: property-backed AБ, combining acute,
and a separate Arabic run. Shared font asset root must explicitly be
fixtures/fonts/dejavu-sans (DejaVuSans.ttf and its full redistribution license).
No ambient font fallback, baseline reinterpretation or GL vflip compensation.

Expected CPU structure: three ordered translucent image quads, authored colors,
alpha and transforms, with shaped masks. This is a representative consumer input,
not an independent layout/coverage or visible RTL oracle. GPU/native evidence
requires a separate native run. No runtime check has run yet.
