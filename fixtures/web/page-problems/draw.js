'use strict';
// The page is alive as long as its frames change.
let frame = 0;
(function draw() {
  frame += 1;
  document.documentElement.style.background = frame % 2 ? '#102030' : '#302010';
  requestAnimationFrame(draw);
})();
