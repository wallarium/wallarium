'use strict';
// The native oracle validates actual CEF-decoded PCM, not this play promise.
document.getElementById('player').play().catch(function () {
    document.body.style.backgroundColor = 'rgb(255,0,255)';
});
