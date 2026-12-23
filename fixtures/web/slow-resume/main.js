"use strict";
let tick = 0;
setInterval(() => {
  document.body.style.background = ++tick % 2 ? "rgb(20, 210, 60)" : "rgb(220, 30, 40)";
}, 50);
// The page keeps its only thread, as a starved renderer does.
document.addEventListener("resume", () => {
  const until = performance.now() + Number(document.body.dataset.busyMs);
  while (performance.now() < until);
});
