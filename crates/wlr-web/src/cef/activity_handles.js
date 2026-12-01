// Trusted once per main context, before authored scripts. No clocks/methods replaced.
(function() {
  'use strict';
  const get=Object.getOwnPropertyDescriptor, define=Object.defineProperty;
  const paused=get(HTMLMediaElement.prototype,'paused').get;
  const ended=get(HTMLMediaElement.prototype,'ended').get;
  const nativePlay=HTMLMediaElement.prototype.play;
  const nativePause=HTMLMediaElement.prototype.pause;
  const audioState=get(BaseAudioContext.prototype,'state').get;
  const suspend=AudioContext.prototype.suspend,resume=AudioContext.prototype.resume;
  const apply=Reflect.apply;
  const window=globalThis;
  const documentGetter=get(window,'document').get;
  const visibilityGetter=get(Document.prototype,'visibilityState').get;
  const observedDocument=document;
  let frozen=false,freezeEvents=0,resumeEvents=0;
  function witness(){
    const current=apply(documentGetter,window,[]);
    const hidden=apply(visibilityGetter,current,[])==='hidden';
    // Fixed positive28-bit metadata; counters saturate, never authored inputs.
    return (current===observedDocument?1:0)|(hidden?2:0)|(frozen?4:0)|8|
      (freezeEvents<<4)|(resumeEvents<<16);
  }
  document.addEventListener('freeze',function(event){if(event.isTrusted){frozen=true;if(freezeEvents<4095)freezeEvents++;}});
  document.addEventListener('resume',function(event){if(event.isTrusted){frozen=false;if(resumeEvents<4095)resumeEvents++;}});
  const handles=Object.freeze({
    mediaPrototype:HTMLMediaElement.prototype, paused, ended, play:nativePlay,pause:nativePause,
    audioPrototype:AudioContext.prototype,audioState,suspend,resume,
    apply, create:Object.create, define, document,
    getPrototypeOf:Object.getPrototypeOf, typeErrorPrototype:TypeError.prototype,
    frozen:function(){return frozen;}
  });
  define(globalThis,'__wlr_browser_activity_v1',{value:handles,writable:false,configurable:false,enumerable:false});
  return witness;
})()
