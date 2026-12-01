"use strict";
const version = Number(sessionStorage.getItem("version") || 0) + 1;
sessionStorage.setItem("version", version);
const context = document.getElementById("oracle").getContext("2d", {alpha:false});
let disposed = false;
let failed = false;
window.addEventListener("pagehide", function () { disposed = true; });
function draw() {
    context.fillStyle = failed || sessionStorage.getItem("disposedCalled") ? "#ff0000" : "#000";
    context.fillRect(0, 0, 128, 128);
    context.fillStyle = "rgb(0," + Math.min(version,255) + ",0)";
    context.fillRect(0,127,1,1);
}
window.wallpaperRegisterAudioListener(function (levels) {
    if (disposed) sessionStorage.setItem("disposedCalled", "yes");
    failed ||= levels.some(function (value) { return value > 0; });
    draw();
});
draw();
setInterval(draw, 50);
if (version === 1) setTimeout(function () { location.reload(); }, 350);
