(() => {
"use strict";
const $ = (id) => document.getElementById(id);
/* Every word this script shows is in the page itself, in its language; {name} is a place for a value */
const WORDS = JSON.parse($("words").textContent);
const say = (key, values = {}) => WORDS[key].replace(/\{(\w+)\}/g, (_, name) => values[name]);
const folder = document.currentScript.src;
const file = (path) => new URL(path, folder).href;
const root = document.documentElement, body = document.body;
const query = new URLSearchParams(location.search);
const quiet = matchMedia("(prefers-reduced-motion: reduce)");
const narrow = matchMedia("(max-width: 900px)");
const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x));
const smooth = (a, b, v) => { v = clamp((v - a) / (b - a)); return v * v * (3 - 2 * v); };
const mixn = (a, b, k) => a + (b - a) * k;
const lerp = (a, b, t) => a.map((v, i) => v + (b[i] - v) * t);

/* ---------- Wallpapers. base: where the name stands (part of the height from the middle) on a wide screen and on a phone ---------- */
const V = ["s", "s2", "t", "m", "a", "oa", "r", "w", "h"];
const pal = (str) => Object.fromEntries(str.split(" ").map((c, i) => [V[i], c]));
const WALLS = [
  { id: "sea", base: [-.114, .10] },
  { id: "dunes", front: true, base: [-.075, .14], light: true, pal: pal("#fff8ec #fbe0c6 #451a3c #7a4a60 #bf2c4c #ffffff #f3c8a4 #451a3c #8f1740") },
  { id: "winter", front: true, base: [-.02, .15], pal: pal("#0b2733 #154353 #eafcff #a8cdd6 #ffc261 #3a2000 #061722 #ffffff #ffc261") },
  { id: "rain", base: [-.08, .08], pal: pal("#1b1233 #2f2052 #f8edff #c3b2da #ff7dac #3b0520 #0e0920 #ffffff #ff9dc1") },
  { id: "deep", front: true, base: [-.08, .08], pal: pal("#08193c #11305f #e6f5ff #a0bfe3 #72d3ff #02223d #030b20 #ffffff #ffb3d6") },
  { id: "woods", front: true, base: [-.10, .08], pal: pal("#0b2625 #174340 #eaf8e6 #a5c9b8 #ebe47c #24260a #051514 #ffffff #ebe47c") },
];
/* The colours of the sea depend on the hour: 0 day, .35 sunset, .6 dusk, 1 night */
const HOURS = [
  [0, pal("#0b3f86 #1456ac #f0f9ff #bedbf6 #ffe27a #0a3a86 #0a2f66 #ffffff #ffe27a")],
  [.35, pal("#4a1238 #6d2148 #fff0e2 #eec0b8 #ffc46a #4a0f2c #2a0a24 #ffffff #ffc46a")],
  [.6, pal("#25165c #3a2780 #f5efff #c7b9ec #ffe08a #2b1662 #150c3c #ffffff #ffe08a")],
  [1, pal("#0c1533 #1a2750 #eaf0ff #a9b8e0 #bcd0ff #0e1848 #060a1c #ffffff #bcd0ff")],
];
const rgb = (h) => [1, 3, 5].map((i) => parseInt(h.slice(i, i + 2), 16));
const seaPal = (h) => {
  let i = 0; while (i < 2 && h > HOURS[i + 1][0]) i++;
  const [a, A] = HOURS[i], [b, B] = HOURS[i + 1], k = clamp((h - a) / (b - a));
  return Object.fromEntries(V.map((v) => { const x = rgb(A[v]), y = rgb(B[v]); return [v, `rgb(${x.map((c, j) => Math.round(mixn(c, y[j], k)))})`]; }));
};
/* Tint of the shade under text: the colour of the windows with this wallpaper at brightness 1 */
const tint = (id) => {
  const c = palOf(id).s2, v = (c[0] === "#" ? rgb(c) : c.match(/\d+/g).map(Number)).map((x) => (x / 255) ** 2.2);
  const l = v[0] * .2126 + v[1] * .7152 + v[2] * .0722; return v.map((x) => x / l);
};
const wall = (id) => WALLS.find((w) => w.id === id);
const titled = (id) => say(id);
const still = (id) => file(`still/${id}.webp`);
const S = { user: quiet.matches, battery: false, game: false, dual: false, target: 0, z: 0, quality: 1, hour: .6, goal: .6 };

/* The sections below the desktop. Each has its own wallpaper; if the visitor has put the same one on the
   desktop, the section shows the sea. The last section is the visitor's desktop again. */
const SECT = [["desk", null], ["app", "dunes"], ["features", "winter"], ["race", "rain"], ["light", "deep"], ["colors", "woods"], ["install", null]]
  .map(([id, own]) => ({ el: $(id), own, calm: [...$(id).querySelectorAll(".calm")].map((el) => { const r = document.createRange(); r.selectNodeContents(el); return r; }) }));
const worldOf = (s) => (!s.own ? mons[0].id : s.own === mons[0].id ? "sea" : s.own);

/* ---------- Films: the scenes without WebGL ---------- */
/* Firefox compiles a shader in one call of 140-430 ms. On Linux the system may kill the whole browser for that
   (SIGXCPU: 50 ms is the limit of a realtime thread), so there a scene is a looped video (made by film.mjs) under a still
   foreground, and they follow the pointer by different distances. ?gl draws with WebGL anyway, ?nogl leaves still frames. */
const fragile = /Linux/.test(navigator.userAgent) && /Firefox/.test(navigator.userAgent) && !/Android/.test(navigator.userAgent);
const films = fragile && !query.has("gl") && !query.has("nogl");
const awake = () => !S.user && !S.battery && !document.hidden;
/* The videos of the sea lie one over another; each covers the previous ones between these hours, as in the shader */
const SEA_FILMS = [["sea.day", -2, -1], ["sea.sunset", 0, .35], ["sea.dusk", .35, .6], ["sea.night", .62, .95]];
/* The sea: the colours of the sun (top, bottom) and of the sky at the horizon by hour, the same as in the shader */
const SUN = [["#ffffff", "#fff0a8", "#ffe08a", "#ffc070"], ["#fff0b0", "#ff9a3c", "#ff5f86", "#ff5f86"], ["#9adcf6", "#ffd27a", "#ffc08a", "#6f93e0"]];
const byHour = (colors) => SEA_FILMS.slice(1).reduce((c, [, a, b], i) => lerp(c, rgb(colors[i + 1]), smooth(a, b, S.hour)), rgb(colors[0]));
const FILM_ASPECT = 1.6, FILM_HORIZON = -.032, SIDE = .045, EDGE = .012; /* SIDE, EDGE: how far the layers stick out, in heights */
class Film {
  constructor(id) {
    this.id = id; this.on = false;
    this.el = document.createElement("div"); this.el.className = "film"; this.el.setAttribute("aria-hidden", "true");
    const layer = (name, parent) => { const e = document.createElement("div"); e.className = name; parent.append(e); return e; };
    this.base = layer("base", this.el);
    this.clips = (id === "sea" ? SEA_FILMS : [[id, -2, -1]]).map(([name, from, to]) => {
      const v = document.createElement("video");
      v.muted = v.loop = v.playsInline = true; v.preload = "none"; v.tabIndex = -1;
      v.innerHTML = `<source src="${file(`film/${name}.webm`)}" type='video/webm; codecs="av01.0.08M.10"'><source src="${file(`film/${name}.mp4`)}" type="video/mp4">`;
      for (const type of ["playing", "pause"]) v.addEventListener(type, () => { this.preload(); status(); });
      this.base.append(v);
      return { v, name, from, to, seen: false };
    });
    if (id === "sea") { this.sky = layer("sky", this.el); this.sun = layer("sunlight", this.sky); this.moon = layer("moonlight", this.sky); }
    if (wall(id).front) { this.front = new Image(); this.front.className = "front"; this.front.alt = ""; this.front.src = file(`film/${id}.front.webp`); this.el.append(this.front); }
    this.tone();
  }
  /* If a video does not play, its first frame stays, and the rest still moves */
  get moves() { return this.clips.some(({ v }) => !v.paused && v.readyState > 2); }
  /* The other hours are loaded when the first one plays */
  preload() { if (this.moves) for (const c of this.clips) if (c.v.preload === "none") { this.picture(c); c.v.preload = "auto"; } }
  picture(c) { c.v.style.backgroundImage = `url(${file(`film/${c.name}.webp`)})`; }
  size(w, h) {
    if (this.w === w && this.h === h) return;
    this.w = w; this.h = h;
    if (!this.sky) return;
    const wide = Math.max(h * (1 + 2 * EDGE), (w + h * 2 * SIDE) / FILM_ASPECT);
    this.sky.style.height = `${h / 2 - FILM_HORIZON * wide}px`;
    this.el.style.setProperty("--sun", `${seaSky(w / h).R * h}px`);
    this.move();
  }
  tone() {
    this.hour = S.hour;
    this.clips.forEach((c) => { c.part = smooth(c.from, c.to, S.hour); c.v.style.opacity = c.part; });
    this.clips.forEach((c, i) => { c.seen = c.part > 0 && !this.clips.slice(i + 1).some((o) => o.part === 1); if (c.seen) this.picture(c); });
    if (this.sky) {
      const [top, bottom, sky] = SUN.map(byHour), night = smooth(.72, 1, S.hour), set = (k, c, a = 1) => this.el.style.setProperty(k, `rgb(${c.map(Math.round).join(" ")} / ${a})`);
      set("--top", top); set("--bottom", bottom); set("--ring", lerp(sky, top, .4), .105 * (1 - night));
      set("--glow", bottom, .1 * (1 - night)); set("--glow2", bottom, .035 * (1 - night)); set("--glow0", bottom, 0);
      this.moon.style.opacity = smooth(.7, .85, S.hour);
      this.move();
    }
    this.play(this.on);
  }
  play(on) {
    this.on = on;
    const lead = this.clips.find(({ v }) => !v.paused && v.readyState > 1);
    for (const c of this.clips) {
      if (!on || !c.seen) c.v.pause();
      else if (c.v.paused) {
        if (lead) c.v.currentTime = lead.v.currentTime; /* the waves of both hours go together */
        c.v.play().catch(() => {});
      }
    }
  }
  /* Called for each frame: only transforms. The distances are parts of the height, as in the shaders */
  move() {
    const { h } = this, go = (el, x, y) => { el.style.transform = `translate3d(${(x * h).toFixed(2)}px, ${(y * h).toFixed(2)}px, 0)`; };
    if (!h) return;
    if (!this.sky) go(this.base, -look[0] * EDGE, -look[1] * EDGE);
    else {
      go(this.base, -look[0] * .02, 0);
      const { sun, moon } = seaSky(this.w / h), mid = this.w / h / 2;
      go(this.sun, mid + sun[0] - look[0] * .014, .5 - sun[1] - look[1] * .014);
      go(this.moon, mid + moon[0] - look[0] * .012, .5 - moon[1] - look[1] * .012);
    }
    if (this.front) go(this.front, -look[0] * SIDE, 0);
  }
}
/* The scene as it is now, for a small picture. Without a loaded frame there is nothing to draw */
const filmPicture = (film, c) => {
  const shown = film.clips.filter((o) => o.seen && o.v.readyState > 1);
  if (!shown.length) return false;
  const { width: w, height: h } = c.canvas;
  for (const { v, part } of shown) { c.globalAlpha = part; cover(c, v, v.videoWidth, v.videoHeight); }
  c.globalAlpha = 1;
  if (film.front?.naturalWidth) cover(c, film.front, film.front.naturalWidth, film.front.naturalHeight);
  if (film.sky) {
    const { sun, moon, R } = seaSky(w / h), night = S.hour > .85, [x, y] = night ? moon : sun, r = R * h * (night ? .62 : 1), top = (.5 - y) * h - r;
    const fill = c.createLinearGradient(0, top, 0, top + 2 * r);
    [[0, SUN[0]], [1, SUN[1]]].forEach(([at, colors]) => fill.addColorStop(at, night ? "#e6ecf8" : `rgb(${byHour(colors).map(Math.round)})`));
    c.save(); c.beginPath(); c.rect(0, 0, w, h / 2 - FILM_HORIZON * Math.max(h, w / FILM_ASPECT)); c.clip();
    c.beginPath(); c.arc(w / 2 + x * h, top + r, r, 0, 7); c.fillStyle = fill; c.fill(); c.restore();
  }
  return true;
};
const cover = (c, image, iw, ih) => { const { width: w, height: h } = c.canvas, k = Math.max(w / iw, h / ih); c.drawImage(image, (w - iw * k) / 2, (h - ih * k) / 2, iw * k, ih * k); };
/* Only the films on screen play; the one of the next section is loaded shortly before it */
const allFilms = () => [...mons.map((m) => m.film), ...SECT.map((s) => s.film), peek?.film].filter(Boolean);
const roll = () => {
  if (!films) return;
  for (const m of mons) m.film.play(m.running && (m !== mons[0] || scrollY < vh));
  for (const s of SECT.slice(1)) {
    const r = s.el.getBoundingClientRect(), id = worldOf(s);
    if (s.film && s.film.id !== id) { s.film.el.remove(); s.film = null; }
    if (!s.film && awake() && r.bottom > -vh / 2 && r.top < vh * 1.5) { s.film = new Film(id); s.el.append(s.film.el); }
    s.film?.size(r.width, r.height);
    s.film?.play(awake() && r.bottom > 0 && r.top < vh);
  }
  peek?.film?.play(awake());
};
const moveFilms = (force) => {
  for (const f of allFilms()) { if (f.sky && f.hour !== S.hour) f.tone(); if (f.on || force) f.move(); }
  if (!mons[0].film.on && !force) return;
  /* The name is laid out for the whole screen; with two monitors it goes into the first one */
  const [x, y, w, h] = mons[0].rect, a = nameAt(mons[0].id, vw / vh), b = nameAt(mons[0].id, w / h);
  nameEl.style.transform = `translate3d(${(x + (b.x - look[0] * .02) * h - a.x * vh).toFixed(2)}px, ${(y + (b.y - .8325 * b.f - look[1] * .006) * h - (a.y - .8325 * a.f) * vh).toFixed(2)}px, 0) scale(${b.f * h / (a.f * vh)})`;
};

/* ---------- Drawing: one WebGL context for all monitors ---------- */
const gl3 = (() => {
  const canvas = document.createElement("canvas");
  const gl = films || query.has("nogl") ? null : canvas.getContext("webgl2", { alpha: false, antialias: false, depth: false, powerPreference: "low-power" });
  if (!gl) return null;
  const par = gl.getExtension("KHR_parallel_shader_compile");
  const progs = {};
  let lost = false, nameSrc = null;
  const name = (src) => { nameSrc = src; if (!lost) { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src); gl.generateMipmap(gl.TEXTURE_2D); } };
  const setup = () => {
    for (const k in progs) delete progs[k];
    gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
    gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
    if (nameSrc) name(nameSrc); else gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4));
  };
  const start = (id) => {
    if (lost || progs[id]) return;
    const p = gl.createProgram();
    for (const [type, src] of [[gl.VERTEX_SHADER, WALL_VERTEX], [gl.FRAGMENT_SHADER, WALL_SHADERS[id]]]) {
      const s = gl.createShader(type);
      gl.shaderSource(s, src); gl.compileShader(s); gl.attachShader(p, s);
      if (query.has("probe") && !gl.getShaderParameter(s, gl.COMPILE_STATUS)) console.error(id, gl.getShaderInfoLog(s));
    }
    gl.linkProgram(p);
    progs[id] = { p, u: null, bad: false };
  };
  /* Whether the scene is ready. While its shader compiles, the screen has a still frame of it. */
  const ready = (id) => {
    if (lost) return false;
    start(id);
    const g = progs[id];
    if (g.u) return true;
    if (g.bad || (par && !gl.getProgramParameter(g.p, par.COMPLETION_STATUS_KHR))) return false;
    if (!gl.getProgramParameter(g.p, gl.LINK_STATUS)) { g.bad = true; console.warn("The scene did not compile:", id, gl.getProgramInfoLog(g.p)); return false; }
    g.u = Object.fromEntries(["R", "T", "M", "N", "B", "A", "K", "U", "V", "E", "Q", "L", "G"].map((k) => [k, gl.getUniformLocation(g.p, k)]));
    return true;
  };
  const Q = new Float32Array(24);
  /* o: box is the name; k is 0 on the first screen, 1 in a section; top, bottom are the edges of the world; calm: places under text */
  const draw = (id, W, H, t, m, o = {}) => {
    if (canvas.width < W || canvas.height < H) { canvas.width = Math.max(canvas.width, W); canvas.height = Math.max(canvas.height, H); }
    const { p, u } = progs[id], k = o.k || 0, sky = seaSky(W / H, k);
    gl.useProgram(p);
    gl.viewport(0, 0, W, H);
    gl.uniform2f(u.R, W, H); gl.uniform1f(u.T, t); gl.uniform2f(u.M, m[0], m[1]);
    gl.uniform4f(u.B, ...(o.box || [0, 0, 1, 1])); gl.uniform1f(u.A, o.box ? 1 : 0);
    gl.uniform1f(u.K, k); gl.uniform4f(u.U, sky.sun[0], sky.sun[1], sky.hy, S.hour); gl.uniform2f(u.V, ...sky.moon);
    gl.uniform2f(u.E, o.top ?? -9, o.bottom ?? 9);
    Q.fill(0); (o.calm || []).slice(0, 6).forEach((r, i) => Q.set(r, i * 4));
    gl.uniform4fv(u.Q, Q); gl.uniform1f(u.L, wall(id).light ? -.46 : .145); gl.uniform3f(u.G, ...tint(id));
    gl.enable(gl.SCISSOR_TEST); gl.scissor(0, 0, W, H);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  };
  const copy = (ctx, W, H) => ctx.drawImage(canvas, 0, canvas.height - H, W, H, 0, 0, ctx.canvas.width, ctx.canvas.height);
  canvas.addEventListener("webglcontextlost", (e) => { e.preventDefault(); lost = true; root.classList.remove("gl"); SECT.forEach((s) => s.el.classList.remove("live")); });
  canvas.addEventListener("webglcontextrestored", () => { lost = false; setup(); dirty = true; });
  setup();
  return { start, ready, draw, copy, name, gl };
})();

/* ---------- The sky above the sea: sun, moon and horizon. One formula for the scene and for the handle ---------- */
const DUSK = .6, FALL = 1.35;
const tallOf = (asp) => 1 - smooth(.65, 1, asp);
const sunY = (h, tall) => { const lo = mixn(.25, .335, tall), hi = mixn(.33, .40, tall); return h < DUSK ? mixn(hi, lo, h / DUSK) : lo - (h - DUSK) * FALL; };
const hourAt = (y, tall) => { const lo = sunY(DUSK, tall), hi = sunY(0, tall); return clamp(y > lo ? DUSK * (hi - y) / (hi - lo) : DUSK + (lo - y) / FALL); };
const seaSky = (asp, k = 0) => {
  const tall = tallOf(asp), night = smooth(.7, 1, S.hour), R = Math.min(.17, asp * .2);
  return { tall, R, hy: mixn(-.02, .149, tall) * (1 - k) + .2 * k,
    sun: [(k ? .3 : .235) * asp, sunY(S.hour, tall) + .07 * k], moon: [(k ? .33 : -.27) * asp, mixn(-.4, mixn(.30, .345, tall), night)] };
};

/* ---------- The name that stands inside the wallpaper ---------- */
const nameEl = $("name");
const FW = 6.6, FH = 2.0625, FX = .8, FY = 1.35; /* the box of the texture in font sizes */
let nameW = 4.35;
const makeName = () => {
  const c = document.createElement("canvas"); c.width = 3168; c.height = 990;
  const d = c.getContext("2d"), s = c.width / FW;
  d.fillStyle = "#000"; d.fillRect(0, 0, c.width, c.height);
  d.globalCompositeOperation = "lighter";
  d.font = `800 ${s}px Onest, sans-serif`; d.letterSpacing = `${-.045 * s}px`;
  nameW = d.measureText("Wallarium").width / s + .045;
  const put = (col, blur) => { d.shadowColor = col; d.shadowBlur = blur; d.shadowOffsetX = blur ? 5000 : 0; d.fillStyle = blur ? "#fff" : col; d.fillText("Wallarium", FX * s - d.shadowOffsetX, FY * s); };
  put("#f00", 0); put("#0f0", 43); put("#00f", 185); put("#00f", 185);
  gl3?.name(c);
};
/* Font size and place of the name in heights of the screen */
const nameAt = (id, asp) => { const b = wall(id).base, f = Math.min(.915 * asp, 2.25) / nameW; return { f, x: (asp - f * nameW) / 2, y: .5 - mixn(b[0], b[1], tallOf(asp)) }; };
const nameBox = (id, W, H, sink) => { const n = nameAt(id, W / H), f = n.f * H; return [n.x * H - FX * f, (n.y + sink) * H - FY * f, FW * f, FH * f]; };

/* ---------- Monitors ---------- */
const mouse = [0, 0], look = [0, 0];
class Monitor {
  constructor(el, id) {
    this.el = el; this.screen = el.querySelector(".screen"); this.t = 40; this.rect = [0, 0, 1, 1]; this.on = false;
    this.show(id);
  }
  show(id, from) {
    this.id = id;
    const old = this.lay, film = films ? new Film(id) : null, lay = film ? film.el : document.createElement("canvas");
    lay.classList.add("lay"); this.film = film;
    if (film) film.size(this.rect[2], this.rect[3]);
    else { lay.style.backgroundImage = `url(${still(id)})`; lay.width = lay.height = 1; this.ctx = lay.getContext("2d"); }
    this.lay = lay; this.drawn = false;
    this.screen.append(lay);
    const drop = () => { for (const n of [...this.screen.children]) if (n !== this.lay) n.remove(); };
    if (old && from && !quiet.matches) {
      const b = this.screen.getBoundingClientRect(), x = from[0] - b.left, y = from[1] - b.top;
      lay.style.setProperty("--cx", `${x}px`); lay.style.setProperty("--cy", `${y}px`);
      lay.style.setProperty("--cr", `${Math.hypot(Math.max(x, b.width - x), Math.max(y, b.height - y))}px`);
      lay.classList.add("in");
      lay.addEventListener("animationend", () => { if (this.lay === lay) drop(); }, { once: true });
    } else drop();
  }
  get running() { return this.on && awake() && !(S.game && this === mons[0]); }
  place([x, y, w, h]) { this.rect = [x, y, w, h]; Object.assign(this.el.style, { left: `${x}px`, top: `${y}px`, width: `${w}px`, height: `${h}px` }); this.film?.size(w, h); }
  /* Which worlds are visible: usually one, two at the edge of sections, and each draws only its own part */
  layers(k) {
    if (this !== mons[0]) return [{ id: this.id, k: 0 }];
    const [, y0, , h] = this.rect, out = [];
    SECT.forEach((s, i) => {
      const r = s.el.getBoundingClientRect(), last = i === SECT.length - 1;
      if (r.bottom < -vh * .13 || r.top > vh * 1.13) return;
      const l = { s, id: worldOf(s), k: i ? 1 : 0, top: i ? (r.top - y0) / h : undefined, bottom: last ? undefined : (r.bottom - y0) / h };
      if (i === 0) l.sink = clamp(scrollY / vh) * .2 * (this.id === "sea");
      if (!S.z) l.calm = s.calm.map((c) => c.getBoundingClientRect()).map((c) => (c.bottom < 0 || c.top > vh ? [0, 0, 0, 0] : [(c.left - 6) * k, (vh - c.bottom - 4) * k, (c.right + 6) * k, (vh - c.top + 4) * k]));
      out.push(l);
    });
    return out;
  }
  /* force: draw one frame even when paused, after scrolling, a new wallpaper or a new size */
  draw(dt, force) {
    if (!gl3) return false;
    if (this.running) this.t += dt; else if (!force && this.drawn) return false;
    const [, , w, h] = this.rect, dpr = Math.min(devicePixelRatio || 1, 2);
    const k = Math.min(dpr, Math.sqrt(2.4e6 / (w * h))) * S.quality;
    const W = Math.max(2, Math.round(w * k)), H = Math.max(2, Math.round(h * k));
    const ls = this.layers(H / h).map((l) => ({ ...l, ok: gl3.ready(l.id) }));
    for (const l of ls) l.s?.el.classList.toggle("live", l.ok);
    if (!ls.some((l) => l.ok)) return false;
    if (this.lay.width !== W || this.lay.height !== H) { this.lay.width = W; this.lay.height = H; }
    for (const l of ls) if (l.ok) gl3.draw(l.id, W, H, this.t, look, { ...l, box: l.k || this !== mons[0] ? null : nameBox(l.id, W, H, l.sink || 0) });
    gl3.copy(this.ctx, W, H);
    if (this === mons[0]) root.classList.toggle("gl", ls[0].ok);
    this.drawn = ls.every((l) => l.ok);
    return true;
  }
}
let vw = 1, vh = 1, dirty = true;
const mons = [];
mons.push(new Monitor($("mon1"), "sea")); mons.push(new Monitor($("mon2"), "deep"));
mons[0].on = true;

/* ---------- Colours of the desktop ---------- */
const palOf = (id) => (id === "sea" ? seaPal(S.hour) : wall(id).pal);
const painted = new Map();
const paint = (el, id) => {
  const key = id + (id === "sea" ? S.hour.toFixed(2) : "");
  if (painted.get(el) === key) return;
  painted.set(el, key);
  const p = palOf(id); for (const v of V) el.style.setProperty(`--${v}`, p[v]);
  el.style.setProperty("--pic", `url(${still(id)})`);
  el.style.setProperty("--veil", wall(id).light ? "rgb(255 240 222 / .62)" : "rgb(8 6 28 / .6)");
  el.style.colorScheme = wall(id).light ? "light" : "dark";
};
let here = SECT[0];
const paintAll = () => {
  paint(root, mons[0].id); SECT.slice(1).forEach((s) => paint(s.el, worldOf(s))); paint($("panel"), worldOf(here));
  root.style.setProperty("--mine", `url(${still(mons[0].id)})`);
  document.querySelector('meta[name="theme-color"]').content = palOf(worldOf(here)).r;
};

/* ---------- Layout: one monitor over the whole screen, or a room with two ---------- */
let zTarget = 0, zFrom = 0, zStart = 0;
const placeName = () => { const n = nameAt(mons[0].id, vw / vh); Object.assign(nameEl.style, { fontSize: `${n.f * vh}px`, left: `${n.x * vh}px`, top: `${(n.y - .8325 * n.f) * vh}px` }); };
const layout = () => {
  const e = S.z, full = [0, 0, vw, vh], dock = $("dock").offsetHeight;
  let r1, r2;
  const top = 78, free = Math.max(150, vh - top - dock - 48), gap = narrow.matches ? 24 : 44;
  const h2 = narrow.matches ? Math.min(free, 460, (vw - 56) / 1.62) : Math.min(free, (vw * .86 - 44) / 2.08), w2 = h2 * .5625;
  const h1 = h2 * (narrow.matches ? .66 : .92), w1 = h1 * 1.6, x = (vw - w1 - w2 - gap) / 2, y = top + (free - h2) / 2;
  r1 = [x, y + h2 - h1, w1, h1]; r2 = [x + w1 + gap, y, w2, h2];
  mons[0].place(lerp(full, r1, e));
  mons[1].place(lerp([vw + 40, r2[1], r2[2], r2[3]], r2, e));
  $("room").style.setProperty("--z", e);
  mons[1].el.hidden = e < .001; mons[1].on = e >= .001;
  const at = S.dual && e > .98;
  [$("pick1"), $("pick2")].forEach((b, i) => {
    b.hidden = !at; const r = [r1, r2][i];
    Object.assign(b.style, { left: `${r[0]}px`, top: `${r[1]}px`, width: `${r[2]}px`, height: `${r[3]}px` });
  });
  if (S.game && !gameEl.classList.contains("move")) placeGame();
};
let zAnim = 0; /* 0…1: how far the second monitor is connected */
const stepZoom = (now) => {
  if (zAnim !== zTarget) {
    const p = quiet.matches ? 1 : clamp((now - zStart) / 750), k = p < .5 ? 4 * p ** 3 : 1 - (-2 * p + 2) ** 3 / 2;
    zAnim = p >= 1 ? zTarget : zFrom + (zTarget - zFrom) * k;
  }
  const z = zAnim * (1 - clamp(scrollY / (vh * .5)));
  if (z === S.z) return false;
  S.z = z; layout(); status(); return true;
};

/* ---------- Frames ---------- */
let last = 0, frames = 0, fpsAt = 0, slow = 0;
const fpsEl = $("fps");
if (films) fpsEl.removeAttribute("title"); /* a film has no frame rate of the page to show */
const status = () => {
  body.classList.toggle("paused", S.user || S.battery);
  $("play").setAttribute("aria-label", say(S.user || S.battery ? "resume" : "pause"));
  if (!mons[0].running) fpsEl.textContent = say("paused");
  else if (!gl3) { const moving = films && allFilms().some((f) => f.moves); fpsEl.textContent = say(moving ? "film" : "still"); }
  roll();
};
const FRAME = 1000 / 30;
const tick = (now) => {
  requestAnimationFrame(tick);
  if (document.hidden) return;
  const moved = stepZoom(now), d = now - last;
  if (!moved && !dirty && d < FRAME - 4) return;
  last = now;
  const dt = Math.min(d, 100) / 1000, force = moved || dirty; dirty = false;
  if (S.hour !== S.goal) {
    S.hour = Math.abs(S.goal - S.hour) < .003 || quiet.matches || grab ? S.goal : S.hour + (S.goal - S.hour) * (1 - Math.exp(-dt * 4));
    dirty = true; paintAll();
  }
  look[0] += (mouse[0] - look[0]) * .07; look[1] += (mouse[1] - look[1]) * .07;
  if (films) { if (force) roll(); moveFilms(force); }
  let drew = false;
  mons.forEach((m, i) => { if (m.on && m.draw(dt, force) && i === 0) drew = true; });
  placeSun();
  if (drew && mons[0].running) {
    frames++;
    /* Too slow: draw smaller, not less often. */
    slow = d > 48 && d < 400 ? slow + 1 : Math.max(0, slow - .5);
    if (slow > 12 && S.quality > .45) { S.quality *= .8; slow = 0; }
  }
  if (now - fpsAt > 1000) {
    if (mons[0].running && gl3) fpsEl.textContent = `${Math.min(30, Math.round(frames * 1000 / (now - fpsAt)))} FPS`;
    frames = 0; fpsAt = now;
  }
};
addEventListener("scroll", () => { dirty = true; mark(); }, { passive: true });
addEventListener("pointermove", (e) => { if (S.user || S.battery || e.pointerType === "touch") return; mouse[0] = e.clientX / vw * 2 - 1; mouse[1] = e.clientY / vh * 2 - 1; }, { passive: true });
document.addEventListener("visibilitychange", () => { last = performance.now(); dirty = true; status(); });
const resize = () => { vw = root.clientWidth; vh = root.clientHeight; placeName(); layout(); mark(); dirty = true; };
addEventListener("resize", resize);

/* ---------- The sun: pulled down it makes sunset and night, the moon pulled down makes day again ---------- */
const sun = $("sun");
let grab = null;
const placeSun = () => {
  const show = (!!gl3 || films) && mons[0].id === "sea" && !S.dual && S.z === 0 && scrollY < vh;
  if (sun.hidden === show) sun.hidden = !show;
  if (!show) return;
  const q = seaSky(vw / vh), night = S.hour > .85, [x, y] = night ? q.moon : q.sun, c = night ? .012 : .014;
  sun.style.setProperty("--d", `${q.R * 2 * vh * (night ? .62 : 1)}px`);
  sun.style.setProperty("--x", `${vw / 2 + (x - look[0] * c) * vh}px`);
  sun.style.setProperty("--y", `${(.5 - y - look[1] * c) * vh}px`);
};
const setHour = (h) => {
  S.goal = clamp(h); dirty = true;
  sun.setAttribute("aria-valuenow", Math.round(S.goal * 100));
  sun.setAttribute("aria-valuetext", say(h < .2 ? "day" : h < .5 ? "sunset" : h < .8 ? "dusk" : "night"));
  root.classList.add("touched");
};
sun.addEventListener("pointerdown", (e) => {
  grab = { y: e.clientY, moon: S.hour > .85, from: seaSky(vw / vh).sun[1] };
  root.classList.add("drag"); sun.setPointerCapture(e.pointerId); e.preventDefault(); sun.focus({ preventScroll: true });
});
sun.addEventListener("pointermove", (e) => {
  if (!grab) return;
  const d = (e.clientY - grab.y) / vh;
  setHour(grab.moon ? 1 - Math.max(0, d) * 1.6 : hourAt(grab.from - d, tallOf(vw / vh)));
});
for (const t of ["pointerup", "pointercancel"]) sun.addEventListener(t, () => {
  if (!grab) return;
  if (S.goal > .74) setHour(1); /* it has set: night */
  grab = null; root.classList.remove("drag");
});
sun.addEventListener("keydown", (e) => {
  const d = { ArrowDown: .08, ArrowRight: .08, ArrowUp: -.08, ArrowLeft: -.08 }[e.key];
  const h = d ? S.goal + d : e.key === "Home" ? 0 : e.key === "End" ? 1 : null;
  if (h !== null) { setHour(h); e.preventDefault(); }
});

/* ---------- The picker ---------- */
const cards = $("cards");
for (const w of WALLS) {
  const b = document.createElement("button");
  b.type = "button"; b.className = "card"; b.dataset.id = w.id;
  b.innerHTML = `<img src="${still(`${w.id}.s`)}" alt="" width="320" height="200"><span class="on"></span><b>${titled(w.id)}</b>`;
  b.addEventListener("click", (e) => {
    const r = b.getBoundingClientRect();
    apply(w.id, [e.detail ? e.clientX : r.left + r.width / 2, e.detail ? e.clientY : r.top + r.height / 2]);
  });
  cards.append(b);
}
/* A scene the program does not support: the desktop keeps its wallpaper */
const bad = document.createElement("button");
bad.type = "button"; bad.className = "card bad";
bad.innerHTML = `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3l7.800 4.500v9L12 21l-7.800-4.500v-9zM12 12l7.800-4.500M12 12v9M12 12L4.200 7.500"/></svg><b>${say("scene3d")}</b>`;
bad.addEventListener("click", () => {
  bad.classList.remove("shake"); bad.offsetWidth; bad.classList.add("shake");
  toast(say("failed", { title: titled(mons[S.dual ? S.target : 0].id) }));
});
cards.append(bad);
/* The card under the pointer comes alive */
let peek = null;
const stopPeek = () => { if (peek) { clearInterval(peek.timer); peek.view.remove(); peek = null; } };
cards.addEventListener("pointerover", (e) => {
  const b = e.target.closest(".card");
  if (e.pointerType !== "mouse" || peek?.b === b) return;
  stopPeek();
  if (!b?.dataset.id || S.user || S.battery || !(gl3 || films)) return;
  if (films) {
    const film = new Film(b.dataset.id); b.querySelector("img").after(film.el);
    film.size(b.clientWidth, b.clientHeight); peek = { b, view: film.el, film }; roll(); return;
  }
  const canvas = document.createElement("canvas"); canvas.width = 320; canvas.height = 200; canvas.style.visibility = "hidden";
  const ctx = canvas.getContext("2d"); let t = 40;
  b.querySelector("img").after(canvas);
  peek = { b, view: canvas, timer: setInterval(() => { if (document.hidden || !gl3.ready(b.dataset.id)) return; gl3.draw(b.dataset.id, 320, 200, t += .04, [0, 0]); gl3.copy(ctx, 320, 200); canvas.style.visibility = ""; }, 40) };
});
cards.addEventListener("pointerleave", stopPeek);

const apply = (id, from) => {
  document.querySelector(".nudge")?.classList.remove("nudge");
  const m = mons[S.dual ? S.target : 0];
  if (m.id !== id) m.show(id, from);
  dirty = true; placeName(); refresh();
};
const refresh = () => {
  paintAll();
  const names = ["DP-1", "HDMI-A-1"];
  for (const b of cards.querySelectorAll("[data-id]")) {
    const on = mons.map((m, i) => (i === 0 || S.dual) && m.id === b.dataset.id);
    b.setAttribute("aria-pressed", S.dual ? on[S.target] : on[0]);
    b.querySelector(".on").innerHTML = S.dual ? on.map((o, i) => (o ? `<span>${names[i]}</span>` : "")).join("") : "";
  }
  [$("pick1"), $("pick2")].forEach((b, i) => {
    b.setAttribute("aria-pressed", S.target === i);
    b.querySelector("span").textContent = titled(mons[i].id);
    b.setAttribute("aria-label", say("monitor", { name: names[i], title: titled(mons[i].id) }));
  });
  const where = $("where"); where.hidden = !S.dual;
  if (S.dual) {
    where.innerHTML = `${say("where", { name: names[S.target] })} ${narrow.matches ? "" : `${say("other")} `}<button type="button">${say("both")}</button>`;
    where.querySelector("button").onclick = () => { const o = mons[1 - S.target]; if (o.id !== mons[S.target].id) o.show(mons[S.target].id); dirty = true; placeName(); refresh(); };
  }
  mark(); status();
};

let toastTimer;
const toast = (text) => { const t = $("toast"); t.textContent = text; t.classList.toggle("low", here !== SECT[0]); t.classList.add("show"); clearTimeout(toastTimer); toastTimer = setTimeout(() => t.classList.remove("show"), 5200); };

/* ---------- The second monitor ---------- */
const dualLabel = () => { $("dual").querySelector("span").textContent = say(S.dual ? "disconnect" : "connect"); };
const setDual = (on) => {
  if (on && scrollY > 4) scrollTo({ top: 0 });
  if (on && mons[1].id === mons[0].id) mons[1].show(mons[0].id === "deep" ? "winter" : "deep");
  S.dual = on; S.target = on ? 1 : 0;
  body.classList.toggle("dual", on);
  $("dual").setAttribute("aria-pressed", on); dualLabel();
  refresh(); layout(); zFrom = zAnim; zTarget = on ? 1 : 0; zStart = performance.now(); dirty = true;
};
$("dual").addEventListener("click", () => setDual(!S.dual));
$("pick1").addEventListener("click", () => { S.target = 0; refresh(); });
$("pick2").addEventListener("click", () => { S.target = 1; refresh(); });

/* ---------- Pause and battery ---------- */
const setBattery = (on) => {
  S.battery = on; $("battery").hidden = !on;
  const b = $("unplug"); b.setAttribute("aria-pressed", on); b.textContent = say(on ? "plug" : "unplug");
  status();
};
$("play").addEventListener("click", () => { if (S.battery) { setBattery(false); S.user = false; } else S.user = !S.user; status(); });
$("unplug").addEventListener("click", () => { setBattery(!S.battery); toast(say(S.battery ? "unplugged" : S.user ? "pluggedPaused" : "plugged")); });

/* ---------- The game ---------- */
if (matchMedia("(pointer: coarse)").matches) document.querySelector(".ghud span").textContent = say("touchGame");
const gameEl = $("game"), gc = gameEl.querySelector("canvas"), g2 = gc.getContext("2d");
let run = null;
const setRect = (r, rad) => Object.assign(gameEl.style, { left: `${r[0]}px`, top: `${r[1]}px`, width: `${r[2]}px`, height: `${r[3]}px`, borderRadius: `${rad}px` });
/* On a phone the game always takes the whole screen: it is too small in a little monitor */
const inMonitor = () => S.dual && !narrow.matches;
const placeGame = () => { const d = inMonitor(); gameEl.classList.toggle("windowed", d); setRect(d ? mons[0].rect : [0, 0, vw, vh], d ? 14 : 0); };
const openGame = () => {
  const b = $("game-open").getBoundingClientRect();
  if (scrollY) scrollTo({ top: 0, behavior: "instant" });
  setRect([b.left, b.top, b.width, b.height], 14); gameEl.hidden = false; gameEl.style.opacity = 0;
  gameEl.offsetWidth; gameEl.classList.add("move"); gameEl.style.opacity = 1; placeGame();
  body.classList.add("locked"); document.querySelector("main").inert = $("panel").inert = $("room").inert = !inMonitor();
  setTimeout(() => {
    gameEl.classList.remove("move"); if (!run) return; S.game = true; status();
    /* The frame on which the wallpaper stopped */
    const c = gameEl.querySelector(".under canvas").getContext("2d"), { film, lay } = mons[0];
    if (!(film && filmPicture(film, c))) {
      const img = !film && lay.width > 2 ? lay : cards.querySelector(`[data-id=${mons[0].id}] img`);
      cover(c, img, img.naturalWidth || img.width, img.naturalHeight || img.height);
    }
    c.fillStyle = "#0b0b12d0"; c.beginPath(); c.arc(240, 150, 74, 0, 7); c.fill(); c.fillStyle = "#fff"; c.fillRect(214, 116, 18, 68); c.fillRect(248, 116, 18, 68);
    if (inMonitor()) toast(say("windowed"));
  }, quiet.matches ? 0 : 460);
  $("game-close").focus({ preventScroll: true });
  newGame(); requestAnimationFrame(gameFrame);
};
const closeGame = () => {
  if (!run) return;
  run = null; S.game = false; status(); dirty = true;
  document.querySelector("main").inert = $("panel").inert = $("room").inert = false; body.classList.remove("locked");
  const b = $("game-open").getBoundingClientRect();
  gameEl.classList.add("move"); setRect([b.left, b.top, b.width, b.height], 14); gameEl.style.opacity = 0;
  setTimeout(() => { gameEl.hidden = true; gameEl.classList.remove("move"); }, quiet.matches ? 0 : 440);
  $("game-open").focus({ preventScroll: true });
};
$("game-open").addEventListener("click", openGame);
$("game-close").addEventListener("click", closeGame);
const keys = new Set();
addEventListener("keydown", (e) => {
  if (!run) return;
  if (e.key === "Escape") closeGame();
  if (e.key.startsWith("Arrow")) { keys.add(e.key); e.preventDefault(); }
  if (e.key === "Tab" && !inMonitor()) { e.preventDefault(); $("game-close").focus(); }
});
addEventListener("keyup", (e) => keys.delete(e.key));
gameEl.addEventListener("pointermove", (e) => { if (run) { const r = gameEl.getBoundingClientRect(); run.tx = (e.clientX - r.left) / r.width; run.ty = (e.clientY - r.top) / r.height; } });
const newGame = () => { run = { x: .5, y: .62, tx: .5, ty: .62, rocks: [], stars: Array.from({ length: 90 }, () => [Math.random(), Math.random(), .2 + Math.random()]), time: 0, next: 0, boom: 0, last: performance.now() }; };
const rock = () => ({ x: Math.random(), y: -.12, r: .022 + Math.random() * .05, v: .22 + Math.random() * .22, a: Math.random() * 6, s: (Math.random() - .5) * 2, p: Array.from({ length: 9 }, () => .72 + Math.random() * .4), h: [28, 200, 330][Math.floor(Math.random() * 3)] });
const gameFrame = (now) => {
  if (!run) return;
  requestAnimationFrame(gameFrame);
  if (document.hidden) { run.last = now; return; }
  const G = run, dt = Math.min(.05, (now - G.last) / 1000); G.last = now;
  const W = gameEl.clientWidth, H = gameEl.clientHeight;
  if (gc.width !== W || gc.height !== H) { gc.width = W; gc.height = H; }
  const U = Math.min(W, H * 1.4), sp = 1 + G.time / 45;
  G.time += dt;
  if (keys.has("ArrowLeft")) G.tx = clamp(G.tx - dt * .8); if (keys.has("ArrowRight")) G.tx = clamp(G.tx + dt * .8);
  if (keys.has("ArrowUp")) G.ty = clamp(G.ty - dt * .8); if (keys.has("ArrowDown")) G.ty = clamp(G.ty + dt * .8);
  const px = G.x; G.x += (G.tx - G.x) * Math.min(1, dt * 9); G.y += (G.ty - G.y) * Math.min(1, dt * 9);
  if ((G.next -= dt) < 0) { G.rocks.push(rock()); G.next = .42 / sp; }
  g2.fillStyle = "#050508"; g2.fillRect(0, 0, W, H);
  for (const s of G.stars) { s[1] = (s[1] + dt * s[2] * .22 * sp) % 1; g2.fillStyle = `rgba(200,210,255,${.25 + s[2] * .4})`; g2.fillRect(s[0] * W, s[1] * H, 1.6 * s[2] + .6, (3 + 9 * s[2]) * sp); }
  g2.lineJoin = "round"; g2.lineWidth = Math.max(1.5, U / 520);
  const X = G.x * W, Y = G.y * H, R = U * .02;
  for (const k of G.rocks) {
    k.y += k.v * dt * sp; k.a += k.s * dt;
    const x = k.x * W, y = k.y * H, r = k.r * U;
    g2.beginPath(); k.p.forEach((q, i) => { const a = k.a + i / 9 * 6.283; g2.lineTo(x + Math.cos(a) * r * q, y + Math.sin(a) * r * q); }); g2.closePath();
    const f = g2.createRadialGradient(x - r * .4, y - r * .5, r * .1, x, y, r * 1.2); f.addColorStop(0, `hsl(${k.h} 45% 46%)`); f.addColorStop(1, `hsl(${k.h} 50% 11%)`);
    g2.fillStyle = f; g2.fill(); g2.strokeStyle = `hsl(${k.h} 85% 74%)`; g2.stroke();
    if (Math.hypot(x - X, y - Y) < r * .85 + R * .6 && G.boom <= 0) { G.boom = .7; G.time = 0; }
  }
  G.rocks = G.boom > .68 ? [] : G.rocks.filter((k) => k.y < 1.2);
  g2.save(); g2.translate(X, Y); g2.rotate(clamp((G.x - px) * 26, -.6, .6));
  const fl = R * (1.5 + Math.random() * .8);
  g2.fillStyle = "#ffb35c"; g2.beginPath(); g2.moveTo(-R * .4, R * .8); g2.lineTo(0, R * .8 + fl); g2.lineTo(R * .4, R * .8); g2.fill();
  g2.fillStyle = "#f3f6ff"; g2.beginPath(); g2.moveTo(0, -R * 1.7); g2.lineTo(R * 1.15, R); g2.lineTo(0, R * .55); g2.lineTo(-R * 1.15, R); g2.closePath(); g2.fill();
  g2.fillStyle = "#58c8ff"; g2.beginPath(); g2.ellipse(0, -R * .25, R * .28, R * .5, 0, 0, 7); g2.fill(); g2.restore();
  if (G.boom > 0) { G.boom -= dt; g2.strokeStyle = `rgba(255,190,110,${G.boom})`; g2.lineWidth = 5; g2.beginPath(); g2.arc(X, Y, (.7 - G.boom) * U * .5 + 1, 0, 7); g2.stroke(); }
  $("score").textContent = Math.floor(G.time * 10);
};

/* ---------- The start race: the times are measured ones, and the clock is real ---------- */
/* The page has the final times; while a lane runs, its clock replaces the time */
const lanes = [...$("lanes").children].map((el) => { const clock = el.querySelector(".count span"), text = clock.textContent; return { el, clock, text, time: parseFloat(text.replace(",", ".")) }; });
const seconds = (x) => x.toLocaleString(root.lang, { minimumFractionDigits: 1, maximumFractionDigits: 1 });
let raceId = 0;
const finishLane = (l) => { l.el.classList.add("done"); l.clock.textContent = l.text; };
const resetLane = (l) => { l.el.classList.remove("done"); l.clock.textContent = seconds(0); };
const race = () => {
  const id = ++raceId, t0 = performance.now();
  lanes.forEach(resetLane);
  const step = (now) => {
    if (id !== raceId) return;
    const t = Math.max(0, now - t0) / 1000; let left = 0;
    for (const l of lanes) if (!l.el.classList.contains("done")) { if (t >= l.time) finishLane(l); else { left++; l.clock.textContent = seconds(t); } }
    if (left) requestAnimationFrame(step);
  };
  requestAnimationFrame(step);
};
$("again").addEventListener("click", race);
if (quiet.matches || !("IntersectionObserver" in window)) lanes.forEach(finishLane);
else { lanes.forEach(resetLane); new IntersectionObserver((es, o) => { if (es[0].isIntersecting) { o.disconnect(); race(); } }, { threshold: .7 }).observe(lanes[0].el); }

const numbers = (vs) => {
  $("nums").querySelectorAll("[data-vs]").forEach((n) => { n.hidden = n.dataset.vs !== vs; });
  document.querySelectorAll(".seg button").forEach((b) => b.setAttribute("aria-pressed", b.dataset.vs === vs));
};
document.querySelectorAll(".seg button").forEach((b) => b.addEventListener("click", () => numbers(b.dataset.vs)));

/* ---------- The panel: where we are and whose wallpaper this is ---------- */
/* "Colours" has no item in the panel, so nothing is marked there */
const links = [...document.querySelectorAll(".ws")], TAB = { desk: 0, app: 1, features: 1, race: 2, light: 2, install: 3 };
const mark = () => {
  here = SECT.findLast((s) => s.el.getBoundingClientRect().top < vh * .45) || SECT[0];
  links.forEach((a, k) => (k === TAB[here.el.id] ? a.setAttribute("aria-current", "true") : a.removeAttribute("aria-current")));
  $("now").textContent = say(here.own ? "now" : "yours", { title: titled(worldOf(here)) });
  $("take").hidden = !here.own;
  paintAll();
};
$("take").addEventListener("click", () => {
  const id = worldOf(here);
  scrollTo({ top: 0, behavior: "instant" }); if (S.dual) S.target = 0;
  apply(id, [vw / 2, vh / 2]); cards.querySelector(`[data-id=${id}]`).focus({ preventScroll: true });
});

/* ---------- Small things ---------- */
document.querySelectorAll(".copy").forEach((b) => b.addEventListener("click", async () => {
  const code = b.closest(".command").querySelector("code");
  let done = "copied";
  try { await navigator.clipboard.writeText(code.textContent); }
  catch { getSelection().selectAllChildren(code); if (!document.execCommand("copy")) done = "selected"; }
  b.textContent = say(done); setTimeout(() => { b.textContent = say("copy"); }, 2000);
}));
const clock = () => { const d = new Date(); $("clock").textContent = d.toLocaleTimeString(root.lang, { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }); };
clock(); setInterval(clock, 5000);
/* The recording plays, and is loaded, only when it is on screen */
const film = document.querySelector("#colors video");
if (!quiet.matches && "IntersectionObserver" in window) new IntersectionObserver(([e]) => (e.isIntersecting ? film.play().catch(() => {}) : film.pause()), { threshold: .5 }).observe(film);
quiet.addEventListener("change", () => { S.user = quiet.matches; status(); });
narrow.addEventListener("change", refresh);

if (matchMedia("(pointer: coarse)").matches) $("picker-t").textContent = say("tap");
dualLabel(); refresh(); resize();
if (!quiet.matches) cards.children[1].classList.add("nudge");
document.fonts.load("800 100px Onest", "Wallarium").catch(() => {}).then(() => { makeName(); placeName(); dirty = true; requestAnimationFrame(tick); });
/* The other scenes are compiled in advance, one by one, so that a click works at once */
if (gl3) { gl3.start("sea"); WALLS.slice(1).forEach((w, i) => setTimeout(() => gl3.start(w.id), 700 + i * 400)); }
/* ?probe: for making the still frames and for checks */
if (query.has("probe")) window.probe = { gl3, S, mons, WALLS, SECT, look, setHour, nameBox, redraw: () => { dirty = true; } };
})();
