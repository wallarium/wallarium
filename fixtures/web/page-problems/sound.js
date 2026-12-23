'use strict';
// Nothing here is broken, though much of it raises an error event or rejects.
const video = document.getElementById('background');
// No background is chosen: 923576681 does this with its default settings.
video.setAttribute('src', '');
video.play();
// Then one is, and its number comes as a second property.
setTimeout(() => {
  video.setAttribute('src', 'vp8.webm');
  video.play();
  video.setAttribute('src', 'vp9.webm');
  video.play();
}, 300);
// The page takes care of what it expects to fail.
addEventListener('error', event => { if (event.message.includes('expected')) event.preventDefault(); });
addEventListener('unhandledrejection', event => { if (event.reason?.expected) event.preventDefault(); });
setTimeout(() => { throw new Error('expected'); }, 400);
setTimeout(() => Promise.reject(Object.assign(new Error('mine'), { expected: true })), 500);
const fallback = document.createElement('video');
fallback.onerror = () => { fallback.src = 'vp8.webm'; };
fallback.src = 'h264.mp4';
document.documentElement.append(fallback);
// A size that never settles is a notice of the browser and no exception.
setTimeout(() => new ResizeObserver(() => {
  video.style.height = `${100 + frame % 50}px`;
}).observe(video), 600);
setTimeout(() => Promise.reject('only a word'), 700);
