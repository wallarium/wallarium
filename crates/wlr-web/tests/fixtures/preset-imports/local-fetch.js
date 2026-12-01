'use strict';
// First-party endpoint/CSP semantics. Failed network alone never proves denial.
function check(value,message){if(!value)throw Error(message);}
function content(value){
  check(value.token==='firstparty-local-json' && value.local===true,'JSON fields');
  check(Array.isArray(value.color) && value.color.length===4 && value.color.every((v,i)=>v===[17,101,231,255][i]),'JSON color');
}
const ctx=document.querySelector('canvas').getContext('2d',{alpha:false});
function paint(color){ctx.fillStyle=color;ctx.fillRect(0,0,128,96);}
paint('#000000');
function xhr(){return new Promise((resolve,reject)=>{
  const request=new XMLHttpRequest();request.open('GET','local-fetch.json');request.timeout=2500;
  request.onload=()=>{try{check(request.status===200,'XHR status');content(JSON.parse(request.responseText));resolve();}catch(e){reject(e);}};
  request.onerror=request.ontimeout=()=>reject(Error('XHR failure'));request.send();
});}
function denied(url,match){
  let listener;
  const evidence=new Promise(resolve=>{
    listener=event=>{
      if(event.effectiveDirective==='connect-src' && event.disposition==='enforce' && match(event.blockedURI))resolve();
    };
    document.addEventListener('securitypolicyviolation',listener);
  });
  const rejection=fetch(url).then(()=>{throw Error('forbidden connect succeeded');},()=>{});
  return Promise.all([evidence,rejection]).finally(()=>document.removeEventListener('securitypolicyviolation',listener));
}
const foreignPort=location.port==='49151'?'49152':'49151';
const foreignOrigin='http://127.0.0.1:'+foreignPort;
const foreign=foreignOrigin+'/blocked.json';
async function head(url,mime,length) {
  const response=await fetch(url,{method:'HEAD',headers:{Range:'bytes=0-0'}});
  check(response.status===200,'HEAD status');
  check(response.headers.get('Content-Type')===mime,'HEAD MIME');
  check(response.headers.get('Content-Length')===String(length),'HEAD representation length');
  check(response.headers.get('Content-Range')===null,'HEAD ignores range');
  check((await response.arrayBuffer()).byteLength===0,'HEAD has no body');
}
async function jsonAndHead() {
  const response=await fetch('local-fetch.json');check(response.status===200,'fetch status');
  const bytes=await response.arrayBuffer();content(JSON.parse(new TextDecoder().decode(bytes)));
  await head('local-fetch.json','application/json',bytes.byteLength);
}
function loadImage(url,attribute) {return new Promise((resolve,reject)=>{
  const image=new Image();
  image.onload=()=>{try{
    check(image.naturalWidth===2 && image.naturalHeight===2,'image extent');
    const canvas=document.createElement('canvas');canvas.width=2;canvas.height=2;
    const probe=canvas.getContext('2d');probe.drawImage(image,0,0);
    const rgba=probe.getImageData(0,0,2,2).data;
    for(let i=0;i<rgba.length;i++)check(rgba[i]===[17,101,231,255][i%4],'image literal pixels');
    resolve(image);
  }catch(error){reject(error);}};
  image.onerror=()=>reject(Error('image load'));
  if(attribute) {
    image.setAttribute('src','file://'+url);
    check(image.getAttribute('src')===url,'setAttribute exact alias');
  } else image.src=url;
});}
async function audioRanges() {
  const part=await fetch('local-audio.wav',{headers:{Range:'bytes=44-47'}});
  check(part.status===206 && part.headers.get('Content-Type')==='audio/wav','audio partial');
  check(part.headers.get('Content-Range')==='bytes 44-47/52' && part.headers.get('Content-Length')==='4','partial metadata');
  const pcm=new Uint8Array(await part.arrayBuffer());
  check(pcm.length===4 && pcm.every((value,i)=>value===[0,0,255,127][i]),'PCM literal bytes');
  const unsatisfied=await fetch('local-audio.wav',{headers:{Range:'bytes=52-'}});
  check(unsatisfied.status===416 && unsatisfied.headers.get('Content-Range')==='bytes */52','unsatisfied metadata');
  check(unsatisfied.headers.get('Content-Length')==='0' && (await unsatisfied.arrayBuffer()).byteLength===0,'unsatisfied empty body');
}
const imported=new Promise((resolve,reject)=>{
  window.wallpaperPropertyListener={applyUserProperties(properties){
    if(!Object.hasOwn(properties,'picture'))return;
    const route=properties.picture.value;
    if(typeof route!=='string' || !/^\/__wlr_imports_v1\/[0-9a-f]{32}\/0\.png$/.test(route)){reject(Error('import catalogue'));return;}
    resolve(route);
  }};
});
const operations=imported.then(async route=>{
  const ordinaryBytes=await fetch('local-image.png').then(response=>{check(response.status===200,'ordinary image HTTP');return response.arrayBuffer();});
  const images=await Promise.all([
    loadImage('local-image.png',false),loadImage(route,true),
    head(route,'image/png',ordinaryBytes.byteLength),jsonAndHead(),xhr(),audioRanges(),
    fetch('local-fetch.json',{method:'POST'}).then(response=>check(response.status===404,'POST must remain404')),
    denied(foreign,uri=>uri===foreignOrigin || uri.startsWith(foreignOrigin+'/')),
    denied('data:application/json,{"local":false}',uri=>uri==='data' || uri==='data:' || uri.startsWith('data:'))
  ]);
  return images[1];
});
let timer;
const deadline=new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error('bounded3s policy deadline')),3000);});
Promise.race([operations,deadline]).then(image=>{clearTimeout(timer);ctx.imageSmoothingEnabled=false;ctx.drawImage(image,0,0,128,96);}).catch(error=>{clearTimeout(timer);console.error('local HTML scenario: '+error.message);paint('#ff00ff');});
