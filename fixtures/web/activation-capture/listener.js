'use strict';
let applied = false;
window.wallpaperPropertyListener = {applyGeneralProperties(properties) {
    if (applied || properties.fps !== 30) throw new Error('invalid activation General dispatch');
    applied = true;
    document.documentElement.style.background = '#ff0000';
}};
window.wallpaperRegisterAudioListener(function (bands) {
    if (applied && bands[0] > 0.5) document.documentElement.style.background = '#00ff00';
});
