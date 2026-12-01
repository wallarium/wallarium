'use strict';
// Native lifecycle qualification only; never connected to a host playback device.
const canvas=document.querySelector('canvas'),ctx=canvas.getContext('2d');
const dom=document.querySelector('audio'),detached=new Audio('tone.wav');
const userPaused=new Audio('tone.wav');
detached.loop=true;userPaused.loop=true;
// queryObjects must skip prototype-chain matches lacking the native media brand.
const forged=Object.create(HTMLMediaElement.prototype);
const audio=new AudioContext({sampleRate:48000});
const userSuspended=new AudioContext({sampleRate:48000});
const suspendedReady=userSuspended.suspend();
const forgedContext=Object.create(AudioContext.prototype);
const oscillator=audio.createOscillator(),gain=audio.createGain();
gain.gain.value=.1;oscillator.connect(gain).connect(audio.destination);
let configured=false,starting=false,beforeProgress=null;
let timers=0,rafs=0,iterations=0,started=false,snapshot=null,good=false,failed=false,cycles=0;
setInterval(()=>timers++,20);
document.querySelector('#motion').addEventListener('animationiteration',()=>iterations++);
function draw(){
  rafs++;
  if(beforeProgress&&!started&&timers>beforeProgress.timers&&rafs>beforeProgress.rafs&&iterations>beforeProgress.iterations&&
     mediaAdvance(dom,beforeProgress.dom)>.03&&mediaAdvance(detached,beforeProgress.detached)>.03&&audio.currentTime>beforeProgress.audio+.03)started=true;
  if(started&&userSuspended.state!=='suspended')failed=true;
  ctx.fillStyle=failed?'rgb(255,0,0)':good?'rgb(17,101,231)':'rgb(0,0,255)';
  ctx.fillRect(0,0,128,96);
  if(!good&&!failed){ctx.fillStyle=`rgb(${rafs%200+20},0,0)`;ctx.fillRect(0,0,1,1);if(started){ctx.fillStyle='rgb(255,255,255)';ctx.fillRect(1,0,1,1);}}
  requestAnimationFrame(draw);
}
requestAnimationFrame(draw);
function start(){
  if(starting)return;starting=true;oscillator.start();
  Promise.all([dom.play(),detached.play(),userPaused.play(),audio.resume(),suspendedReady]).then(()=>{
    userPaused.pause();
    // Product operations must use pre-authored native handles, not these methods.
    const poisoned=function(){failed=true;throw new Error('authored override invoked');};
    dom.pause=poisoned;dom.play=poisoned;detached.pause=poisoned;detached.play=poisoned;
    audio.suspend=poisoned;audio.resume=poisoned;
    beforeProgress={timers,rafs,iterations,dom:dom.currentTime,detached:detached.currentTime,audio:audio.currentTime};
  }).catch(()=>{failed=true;});
}
window.wallpaperPropertyListener={applyUserProperties(properties){
  if(typeof properties.bootPaused?.value!=='boolean'){failed=true;return;}
  configured=true;
  if(!properties.bootPaused.value)start();
}};
function mediaAdvance(element,before){return (element.currentTime-before+element.duration)%element.duration;}
document.addEventListener('freeze',e=>{
  if(!e.isTrusted)return;
  if(!configured)failed=true;
  if(started&&(!dom.paused||!detached.paused||!userPaused.paused||audio.state!=='suspended'||userSuspended.state!=='suspended'))failed=true;
  good=false;
  snapshot={bootstrap:!started,timers,rafs,iterations,dom:dom.currentTime,detached:detached.currentTime,
    audio:audio.currentTime,wall:Date.now(),mono:performance.now()};
});
document.addEventListener('resume',e=>{
  if(!e.isTrusted)return;
  const s=snapshot;
  if(!s||(!s.bootstrap&&(timers!==s.timers||rafs!==s.rafs||iterations!==s.iterations||
     !dom.paused||!detached.paused||!userPaused.paused||
     (cycles===0&&(Date.now()-s.wall<600||performance.now()-s.mono<600))||
     mediaAdvance(dom,s.dom)>.25||mediaAdvance(detached,s.detached)>.25||audio.currentTime-s.audio>.25)))failed=true;
  const until=performance.now()+2000;
  let running=null;
  function restored(){
    if(failed)return;
    // Bootstrap does not race trusted restoration by resuming AudioContext itself.
    if(s.bootstrap&&!starting&&audio.state==='running')start();
    if(!dom.paused&&!detached.paused&&userPaused.paused&&userSuspended.state==='suspended'&&audio.state==='running'){
      if(!running)running={timers,rafs,iterations,dom:dom.currentTime,detached:detached.currentTime,audio:audio.currentTime};
      if(timers>running.timers&&rafs>running.rafs&&iterations>running.iterations&&
         mediaAdvance(dom,running.dom)>.03&&mediaAdvance(detached,running.detached)>.03&&audio.currentTime>running.audio+.03){
        cycles++;good=!s.bootstrap;return;
      }
    }
    if(performance.now()>until){failed=true;return;}
    setTimeout(restored,10);
  }
  restored();
});
