'use strict';
// Says the track being played, if it asks for it.
console.error('before the track');
window.wallpaperRegisterMediaStatusListener(() => console.error('a player'));
setTimeout(() => {
  window.wallpaperRegisterMediaPropertiesListener(({ title }) => {
    if (!title) return;
    console.error(title);
    new Image().src = `${title}.webp`;
  });
}, 500);
