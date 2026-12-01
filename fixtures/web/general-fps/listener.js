'use strict';
const late = document.currentScript.dataset.late === 'true';
const reloaded = location.pathname.endsWith('/reloaded.html');
let calls = 0;
let userCalls = 0;
function applyUserProperties(properties) {
    userCalls++;
    if (userCalls !== 1 || properties.enabled.value !== true) {
        throw new Error('invalid configured user callback');
    }
}
function applyGeneralProperties(properties) {
    calls++;
    const fps = properties.fps;
    const descriptor = Object.getOwnPropertyDescriptor(properties, 'fps');
    if (calls !== 1 || (!late && fps === 60 && userCalls !== 1) || Object.keys(properties).join(',') !== 'fps' ||
        typeof fps !== 'number' || (fps !== 1 && fps !== 60) ||
        !descriptor || descriptor.configurable || !descriptor.writable || !descriptor.enumerable) {
        document.documentElement.style.background = '#ff00ff';
        throw new Error('invalid direct configured FPS or duplicate invocation');
    }
    document.documentElement.style.background = reloaded ? '#00ff00' : fps === 1 ? '#ff0000' : '#0000ff';
}
if (!late) window.wallpaperPropertyListener = {applyGeneralProperties, applyUserProperties};
window.wallpaperRegisterAudioListener(function (bands) {
    if (bands[0] <= 0.5) return;
    if (late) {
        window.wallpaperPropertyListener = {applyGeneralProperties};
    } else if (!reloaded) {
        location.href = 'reloaded.html';
    }
});
