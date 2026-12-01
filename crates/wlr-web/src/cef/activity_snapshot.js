function(h) {
  'use strict';
  if(this.length>32)throw Error('browser activity media count exceeds32');
  const snapshot=h.create(null);
  snapshot.count=0;
  for(let i=0;i<this.length;i++){
    const element=this[i];
    // Prototype matches alone are not native brand authority.
    let paused;
    try { paused=h.apply(h.paused,element,[]); }
    catch(error) {
      // Query includes prototype objects/forged chains; only the captured native
      // getter's native brand TypeError means this candidate is not media.
      if(h.getPrototypeOf(error)===h.typeErrorPrototype)continue;
      throw error;
    }
    const ended=h.apply(h.ended,element,[]);
    if(!paused && !ended)snapshot[snapshot.count++]=element;
  }
  return snapshot;
}
