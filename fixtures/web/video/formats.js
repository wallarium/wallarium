'use strict';
// What the browser plays and what it does not, and a file read whole by a script.
(async () => {
  const outcome = file => new Promise(done => {
    const media = document.createElement('video');
    media.autoplay = true;
    media.addEventListener('timeupdate', () => media.currentTime > 0 && done('plays'));
    media.addEventListener('error', () => done('error ' + media.error.code));
    media.src = file;
    document.body.append(media);
  });
  for (const [file, expected] of [
    ['vp8.webm', 'plays'], ['vp9.webm', 'plays'], ['av1.webm', 'plays'],
    ['vp9.mp4', 'plays'], ['av1.mp4', 'plays'],
    ['opus.m4a', 'plays'], ['flac.m4a', 'plays'], ['mp3.m4a', 'plays'],
    ['vorbis.ogg', 'plays'], ['opus.opus', 'plays'], ['flac.oga', 'plays'],
    ['mp3.mp3', 'plays'], ['flac.flac', 'plays'], ['wav.wav', 'plays'],
    ['h264.mp4', 'error 4'], ['hevc.mp4', 'error 4'], ['aac.m4a', 'error 4'], ['aac.aac', 'error 4'],
  ]) {
    const actual = await Promise.race([outcome(file), sleep(5).then(() => 'nothing')]);
    if (actual !== expected) failed(`${file}: ${actual}, not ${expected}`);
  }
  const response = await fetch('long.webm');
  const size = (await response.blob()).size;
  if (size !== Number(response.headers.get('Content-Length')) || size <= 4 << 20) {
    failed('fetch: ' + size);
  }
  passed();
})().catch(error => failed(error.message));
