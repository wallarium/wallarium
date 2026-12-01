'use strict';
// Asynchronous image completion is an authored pixel oracle, not callback-ACK or
// initial readiness. There is deliberately no file:/// prefix or network fetch.
let image = null;
let flag = false;
let failed = false;
function draw() {
  const canvas = document.querySelector('canvas');
  const ctx = canvas.getContext('2d', {alpha:false});
  if (failed) { ctx.fillStyle='#ff00ff'; ctx.fillRect(0,0,128,96); return; }
  if (!image) return;
  ctx.imageSmoothingEnabled=false;
  ctx.drawImage(image,0,0,128,64);
  ctx.fillStyle=flag ? '#00ff00' : '#ff0000';
  ctx.fillRect(0,64,128,32);
  if (!flag && !sessionStorage.getItem('jpeg-reloaded')) {
    sessionStorage.setItem('jpeg-reloaded','1');
    setTimeout(() => location.reload(),50);
  }
}
window.wallpaperPropertyListener = {
  applyUserProperties(properties) {
    if (Object.hasOwn(properties,'flag')) {
      if (typeof properties.flag.value !== 'boolean') { failed=true; draw(); return; }
      flag=properties.flag.value;
    }
    if (Object.hasOwn(properties,'picture')) {
      const url=properties.picture.value;
      if (typeof url !== 'string' || !/^\/__wlr_imports_v1\/[0-9a-f]{32}\/[0-9]+\.png$/.test(url)) {
        failed=true; draw(); return;
      }
      const loaded = new Image();
      loaded.onload = () => { image=loaded; draw(); };
      loaded.onerror = () => { failed=true; draw(); };
      loaded.src=url;
    }
    draw();
  }
};
