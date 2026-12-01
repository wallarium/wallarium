'use strict';
const context = document.getElementById('oracle').getContext('2d', {alpha: false});
context.fillStyle = '#000'; context.fillRect(0, 0, 128, 128);
let nonzeroWasEverDelivered = false;
let calls = 0;
window.wallpaperRegisterAudioListener(function (levels) {
    nonzeroWasEverDelivered ||= levels.some(function (level) { return level > 0; });
    context.fillStyle = nonzeroWasEverDelivered ? '#ff0000' : '#000';
    context.fillRect(0, 0, 128, 128);
    context.fillStyle = 'rgb(0,' + Math.min(++calls, 255) + ',0)';
    context.fillRect(0, 127, 1, 1);
});
