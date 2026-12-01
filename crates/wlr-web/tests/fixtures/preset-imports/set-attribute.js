'use strict';
// First-party semantic fixture; no authored/source asset copying.
const ctx=document.querySelector('canvas').getContext('2d',{alpha:false});
const native=Element.prototype.setAttribute;
let image=null, flag=false, failed=false;
function check(value,message) { if(!value) throw Error(message); }
function draw() {
  if(failed) {ctx.fillStyle='#ff00ff';ctx.fillRect(0,0,128,96);return;}
  if(!image)return;
  ctx.imageSmoothingEnabled=false;ctx.drawImage(image,0,0,128,64);
  ctx.fillStyle=flag?'#00ff00':'#ff0000';ctx.fillRect(0,64,128,32);
}
function semantics(route) {
  const descriptor=Object.getOwnPropertyDescriptor(HTMLImageElement.prototype,'setAttribute');
  const original=Object.getOwnPropertyDescriptor(Element.prototype,'setAttribute');
  const method=descriptor.value;
  check(Element.prototype.setAttribute===native,'global native');
  for(const key of ['writable','enumerable','configurable'])check(descriptor[key]===original[key],'flags');
  check(method.name==='setAttribute' && method.length===2,'method metadata');
  let construct=false;try{new method('src','x');}catch(e){construct=e instanceof TypeError;}check(construct,'not constructor');
  const el=new Image();
  const div=document.createElement('div');
  check(method.call(div,'src','file://'+route)===undefined,'borrowed native return');
  check(div.getAttribute('src')==='file://'+route,'non-image Element stays literal');
  const svg=document.createElementNS('http://www.w3.org/2000/svg','svg');
  method.call(svg,'src','file:///'+route);
  check(svg.getAttribute('src')==='file:///'+route,'SVG stays literal');
  for(const args of [[],['src']]) {
    let threw=false;try{Reflect.apply(method,el,args);}catch(e){threw=e instanceof TypeError;}check(threw,'missing arguments');
  }
  for(const receiver of [null,undefined,17,{}]) {
    let bad=false;try{method.call(receiver,'src','file://'+route);}catch(e){bad=e instanceof TypeError;}check(bad,'mapped receiver brand');
  }
  const marker=new Error('identity');
  let touched=0;
  let brand=false;try{method.call({}, {toString(){touched++;return 'src';}}, {toString(){touched++;return route;}});}catch(e){brand=e instanceof TypeError;}
  check(brand && touched===0,'brand before coercion');
  const order=[];
  check(method.call(el,{toString(){order.push('name');return 'src';}}, {toString(){order.push('value');return 'about:blank';}})===undefined,'native return');
  check(order.join(',')==='name,value' && el.getAttribute('src')==='about:blank','coercion order');
  for(const args of [
    [{toString(){throw marker;}},'x'],
    ['src',{toString(){throw marker;}}]
  ]) {let same=false;try{Reflect.apply(method,el,args);}catch(e){same=e===marker;}check(same,'exception identity');}
  for(const args of [[Symbol('name'),'x'],['src',Symbol('value')]]) {
    let threw=false;try{Reflect.apply(method,el,args);}catch(e){threw=e instanceof TypeError;}check(threw,'symbol');
  }
  method.call(el,'data-probe','file://'+route,{toString(){throw marker;}});
  check(el.getAttribute('data-probe')==='file://'+route,'non-src unchanged/extra ignored');
  method.call(el,'SRC','file://'+route);
  check(el.getAttribute('src')==='file://'+route,'exact lowercase only');
  method.call(el,'src',{toString(){return 'file://'+route;}});
  check(el.getAttribute('src')==='file://'+route,'object not mapped');
}
function request(url,route,allowed,useSetter=false) {
  return new Promise((resolve,reject)=>{
    const el=new Image();
    const timer=setTimeout(()=>reject(Error('bounded image deadline')),2500);
    function finish(ok) {clearTimeout(timer);ok?resolve(el):reject(Error('image outcome'));}
    el.onload=()=>finish(allowed);el.onerror=()=>finish(!allowed);
    if(useSetter)el.src=url;else el.setAttribute('src',url,{toString(){throw Error('extra coerced');}});
    if(el.getAttribute('src')!==(allowed?route:url)){clearTimeout(timer);reject(Error('mapping'));}
  });
}
if(!Object.hasOwn(HTMLImageElement.prototype,'setAttribute')) {
  ctx.fillStyle='#47270b';ctx.fillRect(0,0,128,96); // BGRA11,39,71,255
} else {
  window.wallpaperPropertyListener={applyUserProperties(properties){
    if(Object.hasOwn(properties,'flag'))flag=properties.flag.value;
    if(Object.hasOwn(properties,'picture')) {
      try {
        const route=properties.picture.value;
        const match=/^\/__wlr_imports_v1\/([0-9a-f]{32})\/0\.png$/.exec(route);
        check(!!match,'selected route');semantics(route);
        const foreign=(match[1][0]==='a'?'b':'a')+match[1].slice(1);
        const bad=[
          'file://foreign'+route,
          'file://'+route.replace(match[1],foreign),
          'file://'+route.replace('/0.png','/1.png'),
          'file://'+route.replace('/0.png','/00.png'),
          'file://'+route.replace('__wlr_imports','__wlr%5Fimports'),
          'file://'+route+'?near=1'
        ];
        Promise.all([request('file://'+route,route,true),request('file:///'+route,route,true),request('file://'+route,route,true,true),...bad.map(url=>request(url,route,false))])
          .then(images=>{
            const probe=document.createElement('canvas');probe.width=2;probe.height=2;
            const pixels=probe.getContext('2d');
            for(const loaded of images.slice(0,3)) {
              check(loaded.naturalWidth===2 && loaded.naturalHeight===2,'literal extent');
              pixels.clearRect(0,0,2,2);pixels.drawImage(loaded,0,0);
              const rgba=pixels.getImageData(0,0,2,2).data;
              for(let i=0;i<rgba.length;i++)check(rgba[i]===[17,101,231,255][i%4],'literal PNG');
            }
            image=images[1];draw();
          }).catch(()=>{failed=true;draw();});
      }catch(e){failed=true;draw();throw e;}
    }
    draw();
  }};
}
