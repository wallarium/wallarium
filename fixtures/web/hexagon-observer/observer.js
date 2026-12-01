/* Derived diagnostic only. Reads the unchanged Hexagon author's real audio and
 * geometry state; never wraps/replaces its listener, RAF, RNG or drawing methods. */
(function () {
    'use strict';
    const overlay = document.createElement('canvas');
    overlay.width = 64; overlay.height = 16;
    overlay.style.cssText = 'position:fixed;left:0;top:0;width:64px;height:16px;z-index:2147483647;filter:none;pointer-events:none';
    document.body.appendChild(overlay);
    const out = overlay.getContext('2d', {alpha:false});
    function observe() {
        const valid = typeof audio_lf === 'number' && typeof audio_hf === 'number'
            && Array.isArray(lines) && custom_color_mode === 1 && !custom_use_background_image;
        const input = valid && audio_lf + audio_hf > 0.000001;
        const geometry = valid && lines.some(function (line) {
            return line.mode === linemode_normal && Math.abs(line.shaking) > 0.000001;
        });
        out.fillStyle = '#000'; out.fillRect(0,0,64,16);
        out.fillStyle = input ? '#ff0000' : '#000'; out.fillRect(0,0,16,16);
        out.fillStyle = geometry ? '#ff0000' : '#000'; out.fillRect(16,0,16,16);
        out.fillStyle = valid ? '#00ff00' : '#ff00ff'; out.fillRect(32,0,16,16);
        requestAnimationFrame(observe);
    }
    requestAnimationFrame(observe);
})();
