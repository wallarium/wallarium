async function(h) {
  'use strict';
  if(this.count>32)throw Error('invalid browser activity media snapshot');
  if(!this.audio || this.audio.count>32)throw Error('invalid browser activity audio snapshot');
  for(let i=0;i<this.audio.count;i++){
    const context=this.audio[i];
    // A close/restart since our native suspension is not permission to override
    // author lifecycle. Fail closed instead of presenting a false resumed state.
    if(h.apply(h.audioState,context,[])!=='suspended')throw Error('audio lifecycle changed while pausing');
    await h.apply(h.resume,context,[]);
    if(h.apply(h.audioState,context,[])!=='running')throw Error('audio resume did not become running');
  }
  for(let i=0;i<this.count;i++){
    const element=this[i];
    if(element===null)continue;
    if(!h.apply(h.paused,element,[]) || h.apply(h.ended,element,[]))throw Error('media lifecycle changed while pausing');
    // Native playback invocation, never an authored override/global registry.
    await h.apply(h.play,element,[]);
    if(h.apply(h.paused,element,[]))throw Error('media resume did not become playing');
  }
  return true;
}
