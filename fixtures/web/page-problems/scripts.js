'use strict';
setTimeout(async () => { await null; missingName(); }, 100);
setTimeout(() => console.error('said by the page'), 200);
setTimeout(() => { console.warn('a warning'); console.log('a note'); }, 300);
