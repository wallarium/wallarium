'use strict';
window.wallpaperPropertyListener = {applyGeneralProperties(properties) {
    if (properties.fps !== 30) throw new Error('invalid no-op General dispatch');
}};
