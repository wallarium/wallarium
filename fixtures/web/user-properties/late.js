'use strict';
// This uses the existing production spectrum bridge only as a first-party authored
// control signal; no local browser audio capability, sink or capture is enabled.
// Host sends it only AFTER observing NoListener + Ready(property0).
wallpaperRegisterAudioListener(function(levels) {
  if (levels[0] <= 0.5 || window.wallpaperPropertyListener) return;
  window.wallpaperPropertyListener = { applyUserProperties(properties) {
    if (Object.keys(properties).length !== 7 || properties.phase.value !== 1 || properties.choice.text !== 'Numeric') throw Error('late full replay');
    document.documentElement.style.background = '#134f9d';
  }};
});
