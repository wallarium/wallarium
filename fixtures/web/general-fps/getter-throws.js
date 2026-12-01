'use strict';
window.wallpaperPropertyListener = Object.defineProperty({}, 'applyGeneralProperties', {
    get() { throw new Error('first-party General getter exception'); }
});
