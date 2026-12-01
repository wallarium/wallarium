// A deliberately delayed *fixture resource*, never an engine readiness policy.
// Its final literal color is the independent first-frame oracle.
const fixtureStart = performance.now();
while (performance.now() - fixtureStart < 200) { /* bounded fixture-only work */ }
document.documentElement.style.background = 'rgb(31,117,203)';
window.addEventListener('DOMContentLoaded', () => {
  document.body.style.background = 'rgb(31,117,203)';
});
