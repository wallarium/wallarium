async function(h,contexts) {
  'use strict';
  if(this.count>32 || contexts.length>32)throw Error('browser activity snapshot exceeds32');
  const audio=h.create(null);audio.count=0;
  for(let i=0;i<contexts.length;i++){
    const context=contexts[i];
    let state;
    try { state=h.apply(h.audioState,context,[]); }
    catch(error){
      if(h.getPrototypeOf(error)===h.typeErrorPrototype)continue;
      throw error;
    }
    // Only realtime AudioContext query results; user-suspended/closed untouched.
    if(state==='running')audio[audio.count++]=context;
  }
  this.audio=audio;
  for(let i=0;i<this.count;i++){
    const element=this[i];
    if(h.apply(h.paused,element,[]) || h.apply(h.ended,element,[])){
      // An author pause/ended state between queries must not be resumed by us.
      this[i]=null;continue;
    }
    h.apply(h.pause,element,[]);
  }
  for(let i=0;i<audio.count;i++){
    if(h.apply(h.audioState,audio[i],[])!=='running')throw Error('audio changed before suspension');
    await h.apply(h.suspend,audio[i],[]);
    if(h.apply(h.audioState,audio[i],[])!=='suspended')throw Error('audio suspension did not apply');
  }
  // suspend() resolving does NOT acknowledge CEF loopback lease release. The
  // separate native-hidden renderer witness remains necessary before freeze.
  return true;
}
