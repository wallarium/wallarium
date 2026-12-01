# Integrated static Scene text proof — source frozen before GPU

Three first-party512x256 scenes use the explicit shared font root
fixtures/fonts/dejavu-sans (font SHA6038a160…; full license/provenance there):
center: exact F08 Latin32 `AV gyp`; transform: exact Arabic32 with scale1.25/.75
and rotation.3rad; overlap: exact Arabic-marks64 twice, colocated, red then cyan,
alpha.6/.7. The identical-mask overlap amendment was approved before GPU to make
reverse-order control decisive. Latin's integrated crop/centering distinction is
subpixel and weak; existing consumer CPU bearing/space cases provide stronger
coverage. No new trailing-space shape or unobserved contextual advance is inferred.

The scenes specify `pointsize` in points at 300 DPI (7.68 pt = 32 px/em, 15.36 pt = 64 px/em), and the references record size in px/em.

reference/ contains three ORIGINAL262144-byte native alpha canvases, copied
byte-for-byte from admitted F08 native outputs. Original metadata stays unchanged
in ignored artifacts; selected provenance records source locator/hash, font,
settings, versions, advances and bounds without local absolute paths/user dumps.
Candidate language is unset; native reference used und (retained scope distinction).
F08 implementation oracle is Pango/HarfBuzz/FreeType/Cairo, not specification proof.

Independent expected placement uses only native baseline64,128, logical advance
and native ink bounds, inverse authored transform and bilinear sampling of the
original alpha canvas. Crop vertical center uses floor(minY)/ceil(maxY) native
ink pixel bounds; horizontal baseline uses advance/2. Never candidate-aligned,
fit, mirrored, rescaled to improve agreement, or reconstructed from candidate masks.
The authored origin is a logical quad center. Pixel y is top-down; scene y is up.

Frozen limits before GPU: RGB normalized L1 over max-channel energy<=.06
(F08 cross-rasterizer.05 plus.01 for two-stage interpolation/compositing UNORM);
max-RGB support at16 requires IoU>=.90, alpha exactly255 on the authored opaque
black scene background. Alpha modulation is proved through source-over RGB;
transparent-background output alpha is outside this Scene loader profile.
Geometry native edge allowance1pixel means width/height may differ2pixels,
crop-center shift1pixel before scale/rotation; transforms and colors stay exact.

CPU tests load actual Scene geometry and independently verify mirror, vertical2px
translation (every case) and reverse-overlap controls fail at least one fixed
criterion. If sensitivity fails, this is a source/oracle fault before GPU, never
permission to widen thresholds. One ignored GPU test reuses one Gpu for all three
cases and panics immediately on any initialization/capture/comparison failure.
No GPU/native/build/test execution occurred during source preparation.
