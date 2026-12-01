window.wallpaperRegisterAudioListener(levels => {
  // Only the replacement context may receive this second authored command.
  // A still-live A listener would instead navigate to a missing document.
  if (levels[1] > 0.5) {
    document.documentElement.style.background = 'rgb(61,173,43)';
    document.body.style.background = 'rgb(61,173,43)';
  }
});
