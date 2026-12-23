'use strict';
// Plays the file around twice, jumps, and stands longer than the server keeps a
// connection whose reader stopped.
(async () => {
  const video = document.getElementById('video');
  let loops = 0;
  let last = 0;
  video.addEventListener('timeupdate', () => {
    if (video.currentTime < last - 1) loops += 1;
    last = video.currentTime;
  });
  video.addEventListener('error', () => failed('media error ' + video.error.code));
  await until('it starts', () => video.currentTime > 0.2, 5);
  await until('it goes around twice', () => loops === 2, 20);
  const middle = video.duration / 2;
  video.currentTime = middle;
  await until('it jumps', () => !video.seeking && video.currentTime > middle, 5);
  video.pause();
  const stood = video.currentTime;
  await sleep(4);
  await video.play();
  await until('it goes on', () => video.currentTime > stood + 0.3, 5);
  passed();
})().catch(error => failed(error.message));
