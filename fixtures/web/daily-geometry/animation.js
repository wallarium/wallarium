'use strict';
// Separate opt-in animated entry; static.html never loads this file.
const animationBits = [];
for (let bit = 0; bit < 16; ++bit) {
    const cell = document.createElement('div');
    cell.className = 'bit';
    cell.style.left = (32 + bit * 6) + 'px';
    cell.style.top = '80px';
    document.body.appendChild(cell);
    animationBits.push(cell);
}
let authoredAnimationCounter = 0;
function animate() {
    ++authoredAnimationCounter;
    for (let bit = 0; bit < 16; ++bit) {
        animationBits[bit].style.backgroundColor =
            ((authoredAnimationCounter >>> bit) & 1) ? '#fff' : '#000';
    }
    requestAnimationFrame(animate);
}
requestAnimationFrame(animate);
