'use strict';
// Trouble without a word about it.
(async () => { throw new Error(); })();
setTimeout(() => { throw ''; }, 100);
setTimeout(() => console.error(), 200);
setTimeout(() => console.error('\n'), 300);
