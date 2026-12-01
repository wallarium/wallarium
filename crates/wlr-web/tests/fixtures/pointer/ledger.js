"use strict";
(() => {
    // 3072 fixed 4CSS-pixel cells: exact integer physical cell sizes at DPR1/1.25.
    // No canvas scaling/interpolation or dynamic allocation proportional to input.
    const cells = [];
    const root = document.getElementById("pixels");
    for (let bit = 0; bit < 3072; ++bit) {
        const cell = document.createElement("i");
        cell.style.left = ((bit % 64) * 4) + "px";
        cell.style.top = (Math.floor(bit / 64) * 4) + "px";
        root.appendChild(cell);
        cells.push(cell);
    }
    const records = [];
    let total = 0;
    let fault = false;
    function paint() {
        const words = [0x5054, 1, total, records.length, innerWidth, innerHeight,
            Math.round(devicePixelRatio * 120), Math.round(scrollY)];
        for (const record of records) words.push(...record);
        for (let bit = 0; bit < cells.length; ++bit) {
            const word = words[Math.floor(bit / 16)] || 0;
            const value = (word >>> (15 - bit % 16)) & 1;
            cells[bit].style.backgroundColor = fault ? "#ff00ff" : (value ? "#fff" : "#000");
        }
    }
    const types = {mousemove:1, mousedown:2, mouseup:3, click:4, mouseleave:5};
    function record(event) {
        // Only native DOM handlers add records. No dispatchEvent/JS input injection.
        const target = event.target.id === "a" ? 1 : event.target.id === "b" ? 2 : event.target.id === "nav" ? 3 : 0;
        const row = [types[event.type], target, Number(event.isTrusted), event.clientX,
            event.clientY, event.pageX, event.pageY, event.offsetX, event.offsetY,
            event.button + 1, event.buttons];
        if (++total > 64 || row.some(value => !Number.isInteger(value) || value < 0 || value > 65535)) fault = true;
        if (records.length === 16) records.shift();
        records.push(row);
        paint();
        // Deliberate scroll is caused by a genuine complete click on regionB.
        if (event.type === "click" && target === 2) window.scrollTo(0, 32);
        if (event.type === "click" && target === 3) location.href = "new.html";
    }
    for (const type of ["mousemove", "mousedown", "mouseup", "click"]) document.addEventListener(type, record);
    document.documentElement.addEventListener("mouseleave", record);
    window.addEventListener("scroll", paint);
    window.addEventListener("resize", paint);
    paint();
})();
