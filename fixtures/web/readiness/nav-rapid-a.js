// Actual authored navigation, triggered through the existing renderer listener.
// The host can retain its old immutable canvas while this context is replaced.
let navigating = false;
window.wallpaperRegisterAudioListener(levels => {
  if (levels[1] > 0.5) location.replace('missing-old-context.html');
  if (!navigating && levels[0] > 0.5) {
    navigating = true;
    location.replace('nav-intermediate.html');
  }
});
