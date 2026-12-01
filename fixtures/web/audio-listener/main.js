'use strict';
const canvas = document.getElementById('bars');
const context = canvas.getContext('2d', {alpha: false});
context.fillStyle = 'rgb(0,0,0)';
context.fillRect(0, 0, 128, 128);
// First-party oracle: one pixel column per band, in the documented channel order.
// No timer, randomness, host console injection or audio-generated animation.
window.wallpaperRegisterAudioListener(function (levels) {
    if (!Array.isArray(levels) || levels.length !== 128) {
        context.fillStyle = 'rgb(255,0,255)';
        context.fillRect(0, 0, 128, 128);
        return;
    }
    context.fillStyle = 'rgb(0,0,0)';
    context.fillRect(0, 0, 128, 128);
    for (let band = 0; band < 128; ++band) {
        context.fillStyle = band < 64 ? 'rgb(255,0,0)' : 'rgb(0,0,255)';
        const height = Math.round(Math.min(levels[band], 1) * 128);
        context.fillRect(band, 128 - height, 1, height);
    }
});
