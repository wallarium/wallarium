'use strict';
window.wallpaperPropertyListener = {
  applyUserProperties() { throw new Error('user properties'); },
  applyGeneralProperties() { throw new Error('general properties'); },
};
window.wallpaperRegisterAudioListener(() => { throw new Error('spectrum'); });
window.wallpaperRegisterMediaStatusListener(() => { throw new Error('player status'); });
