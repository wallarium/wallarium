"use strict";
let tick = 0;
setInterval(() => {
  document.body.style.background = ++tick % 2 ? "rgb(20, 210, 60)" : "rgb(220, 30, 40)";
}, 50);
// The page keeps its only thread, as a heavy or a starved one does.
function work(ms) {
  const until = performance.now() + ms;
  while (performance.now() < until);
}
window.wallpaperPropertyListener = {
  applyUserProperties(properties) {
    work(1000 * (properties.work?.value ?? 0));
  },
  applyGeneralProperties() {},
};
let heard = false;
window.wallpaperRegisterAudioListener((bands) => {
  if (heard || bands[0] <= 0.5) return;
  heard = true;
  work(Number(document.body.dataset.soundMs));
});
addEventListener("load", () => {
  setTimeout(work, 0, Number(document.body.dataset.loadMs));
});
