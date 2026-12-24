'use strict';
// The right half of the page is black while it works, green when everything went as it
// should and red when something did not; the title says what.
function state(color, text) {
  if (document.title.startsWith('failed')) return;
  document.title = text;
  document.getElementById('state').style.background = color;
}
const failed = text => state('rgb(255,0,0)', 'failed: ' + text);
const passed = () => state('rgb(0,255,0)', 'passed');
const sleep = seconds => new Promise(done => setTimeout(done, seconds * 1000));
async function until(what, condition, seconds) {
  for (let left = seconds * 20; !condition(); left -= 1) {
    if (left <= 0) throw new Error(what);
    await sleep(0.05);
  }
}
