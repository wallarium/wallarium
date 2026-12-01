'use strict';
// First-party version of the observed operation, not copied proprietary code:
// prefix file:/// + callback value, create img, assign src, draw loaded image.
let image = null;
let flag = false;
let failed = false;
function draw() {
  const ctx=document.querySelector('canvas').getContext('2d',{alpha:false});
  if (failed) { ctx.fillStyle='#ff00ff'; ctx.fillRect(0,0,128,96); return; }
  if (!image) return;
  ctx.imageSmoothingEnabled=false;
  ctx.drawImage(image,0,0,128,64);
  ctx.fillStyle=flag ? '#00ff00' : '#ff0000';
  ctx.fillRect(0,64,128,32);
}
function nativeSemantics() {
  const descriptor=Object.getOwnPropertyDescriptor(HTMLImageElement.prototype,'src');
  if (!descriptor.enumerable || !descriptor.configurable || typeof descriptor.get!=='function') throw Error('descriptor flags');
  const element=document.createElement('img');
  let coercions=0;
  descriptor.set.call(element,{toString(){coercions++;return 'about:blank';}});
  if (coercions!==1 || element.getAttribute('src')!=='about:blank') throw Error('coercion');
  const marker=new Error('expected coercion exception');
  let same=false;
  try { descriptor.set.call(element,{toString(){throw marker;}}); } catch(error) { same=error===marker; }
  if (!same) throw Error('exception identity');
  let receiver=false;
  try { descriptor.set.call({},'about:blank'); } catch(error) { receiver=error instanceof TypeError; }
  if (!receiver) throw Error('receiver brand');
  let symbol=false;
  try { descriptor.set.call(element,Symbol('no implicit string')); } catch(error) { symbol=error instanceof TypeError; }
  if (!symbol) throw Error('symbol coercion');
}
function request(url,route,allowed) {
  return new Promise((resolve,reject)=>{
    const element=document.createElement('img');
    element.onload=()=>allowed ? resolve(element) : reject(Error('unauthorized alias loaded'));
    element.onerror=()=>allowed ? reject(Error('selected alias failed')) : resolve(null);
    element.src=url;
    if (element.getAttribute('src')!==(allowed ? route : url)) reject(Error('alias changed unexpectedly'));
  });
}
window.wallpaperPropertyListener={applyUserProperties(properties){
  if (Object.hasOwn(properties,'flag')) {
    if (typeof properties.flag.value!=='boolean') throw Error('bool type');
    flag=properties.flag.value;
  }
  if (Object.hasOwn(properties,'picture')) {
    nativeSemantics();
    const route=properties.picture.value;
    const matched=typeof route==='string' && /^\/__wlr_imports_v1\/([0-9a-f]{32})\/0\.png$/.exec(route);
    if (!matched) throw Error('selected URI');
    const foreign=(matched[1][0]==='a'?'b':'a')+matched[1].slice(1);
    const bad=[
      'file:///etc/passwd',
      'file://foreign-authority'+route,
      'file:///'+route.replace(matched[1],foreign),
      'file:///'+route.replace('/0.png','/1.png'),
      'file:///'+route.replace('/0.png','/00.png'),
      'file:///'+route.replace('__wlr_imports','__wlr%5Fimports'),
      'file:///'+route+'?extra=1',
      'file:///'+route.replace('/0.png','/%2e%2e/0.png'),
      'file:///'+route.replace('/0.png','/%252e%252e.png')
    ];
    Promise.all([
      request('file://'+route,route,true),
      request('file:///'+route,route,true),
      ...bad.map(url=>request(url,route,false))
    ]).then(images=>{image=images[1];draw();}).catch(()=>{failed=true;draw();});
  }
  draw();
}};
