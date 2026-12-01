'use strict';
// Only initial load and real resize update the static authored geometry.
const geometryBits = [];
for (let bit = 0; bit < 48; ++bit) {
    const cell = document.createElement('div');
    cell.className = 'bit';
    cell.style.left = (32 + (bit % 16) * 6) + 'px';
    cell.style.top = (32 + Math.floor(bit / 16) * 6) + 'px';
    document.body.appendChild(cell);
    geometryBits.push(cell);
}
function updateGeometry() {
    const values = [window.innerWidth, window.innerHeight,
        Math.round(window.devicePixelRatio * 120)];
    for (let bit = 0; bit < 48; ++bit) {
        geometryBits[bit].style.backgroundColor =
            ((values[Math.floor(bit / 16)] >>> (bit % 16)) & 1) ? '#fff' : '#000';
    }
}
window.addEventListener('resize', updateGeometry);
updateGeometry();
