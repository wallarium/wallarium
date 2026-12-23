// Fixed trusted factory. A page whose WebGL context is gone and that did not take
// the restoration on itself (preventDefault) draws nothing any more.
(function(report) {
  'use strict';
  const later = setTimeout;
  addEventListener('webglcontextlost', function(event) {
    if (!event.isTrusted) return;
    // After the page's own listeners had their say.
    later(function() { if (!event.defaultPrevented) report(); }, 0);
  }, true);
  return true;
})
