// SceneScript host environment for one scene runtime. Evaluated before any
// authored module. This file is trusted, but its bookkeeping shares the heap
// with untrusted modules: it is NOT the integrity boundary. The Rust side
// validates every value of the final result (types, bounds, identities).
(function bootstrap(host, setupJson) {
  'use strict';
  const G = globalThis;
  const defineProperty = Object.defineProperty;
  const freeze = Object.freeze;
  const create = Object.create;
  const hasOwn = Object.hasOwn;
  const keysOf = Object.keys;
  const isFiniteNumber = Number.isFinite;
  const isArray = Array.isArray;
  const stringify = JSON.stringify;
  const parse = JSON.parse;
  const ProxyC = Proxy;
  const ReflectGet = Reflect.get;
  const ReflectApply = Reflect.apply;
  const arraySort = Array.prototype.sort;
  const TypeErrorC = TypeError;
  // Engine resource errors (out of memory, stack overflow) are never treated
  // as an ordinary module exception: the Rust side faults the whole runtime.
  const InternalErrorC = typeof InternalError === 'function' ? InternalError : null;
  const RangeErrorC = RangeError;
  const StringC = String;
  const Float32ArrayC = Float32Array;
  const WeakMapC = WeakMap;
  const wmGet = WeakMap.prototype.get;
  const wmSet = WeakMap.prototype.set;
  const indexOf = String.prototype.indexOf;
  const slice = String.prototype.slice;
  const codePointAt = Function.prototype.call.bind(String.prototype.codePointAt);
  const M = Math;
  const sqrt = M.sqrt, abs = M.abs, floor = M.floor, round = M.round, ceil = M.ceil;
  const minF = M.min, maxF = M.max, cos = M.cos, sin = M.sin, atan2 = M.atan2, imul = M.imul;
  const PI = M.PI;
  const reportUnsupported = host.unsupported;

  const setup = parse(setupJson);
  const MAX_VALUE = 1e8;
  const MAX_TEXT = 4096;
  const MAX_LAYERS = 4096;
  const MAX_CURSOR_EVENTS = 2048;
  const MAX_MEDIA_EVENTS = 8;
  const MAX_NAME = 512;
  const MAX_TIMERS = 256;
  const MAX_TIMER_CALLS = 1024;
  const MAX_STORAGE_KEYS = 256;
  const MAX_STORAGE_BYTES = 65536;
  const MAX_DIAGNOSTICS = 64;
  const MAX_DIAGNOSTIC_BYTES = 200;
  const MAX_SOUND_VOLUME = 4;

  // While the scene is prepared an unknown API refuses it by name. Once it is
  // shown, only the module that made the call stops (decision
  // `scenescript/live-unsupported-disables-module`), even if it catches this.
  let shown = false;
  function unsupported(name) {
    const text = 'unsupported SceneScript API: ' + name;
    if (shown && current !== null) current.refused = text;
    else reportUnsupported(StringC(name));
    throw new TypeErrorC(text);
  }
  // Proxy over a fixed API object: unknown members are explicit refusals,
  // never silently undefined. Symbols and thenable probes stay undefined.
  function guard(target, prefix, writable) {
    return new ProxyC(target, {
      get(t, key) {
        if (typeof key === 'symbol') return undefined;
        if (key in t) return ReflectGet(t, key, t);
        if (key === 'then' || key === 'toJSON') return undefined;
        return unsupported(prefix + key);
      },
      set(t, key, value) {
        if (typeof key !== 'symbol' && writable && hasOwn(writable, key)) {
          writable[key](value);
          return true;
        }
        return unsupported(prefix + StringC(key) + ' (write)');
      },
      defineProperty(t, key) { return unsupported(prefix + StringC(key) + ' (define)'); },
      deleteProperty(t, key) { return unsupported(prefix + StringC(key) + ' (delete)'); },
      setPrototypeOf() { return unsupported(prefix + 'prototype (write)'); },
    });
  }

  function finite(n, what) {
    if (typeof n !== 'number' || !isFiniteNumber(n) || abs(n) > MAX_VALUE) {
      throw new TypeErrorC(what + ' must be a finite number');
    }
    return n;
  }

  // ---------------------------------------------------------------- vectors
  class Vec2 {
    constructor(x, y) {
      if (x !== null && typeof x === 'object') { y = x.y; x = x.x; }
      else if (typeof x === 'string') { const p = parseNumbers(x); x = p[0]; y = p[1]; }
      else if (y === undefined && typeof x === 'number') { y = x; }
      this.x = x === undefined ? 0 : +x;
      this.y = y === undefined ? 0 : +y;
    }
    copy() { return new Vec2(this.x, this.y); }
    add(o) { return typeof o === 'number' ? new Vec2(this.x + o, this.y + o) : new Vec2(this.x + o.x, this.y + o.y); }
    subtract(o) { return typeof o === 'number' ? new Vec2(this.x - o, this.y - o) : new Vec2(this.x - o.x, this.y - o.y); }
    multiply(o) { return typeof o === 'number' ? new Vec2(this.x * o, this.y * o) : new Vec2(this.x * o.x, this.y * o.y); }
    divide(o) { return typeof o === 'number' ? new Vec2(this.x / o, this.y / o) : new Vec2(this.x / o.x, this.y / o.y); }
    length() { return sqrt(this.x * this.x + this.y * this.y); }
    lengthSqr() { return this.x * this.x + this.y * this.y; }
    normalize() { const l = this.length(); return l > 0 ? this.divide(l) : new Vec2(0, 0); }
    dot(o) { return this.x * o.x + this.y * o.y; }
    distance(o) { return this.subtract(o).length(); }
    mix(o, t) { return new Vec2(this.x + (o.x - this.x) * t, this.y + (o.y - this.y) * t); }
    negate() { return new Vec2(-this.x, -this.y); }
    abs() { return new Vec2(abs(this.x), abs(this.y)); }
    min(o) { return new Vec2(minF(this.x, o.x), minF(this.y, o.y)); }
    max(o) { return new Vec2(maxF(this.x, o.x), maxF(this.y, o.y)); }
    round() { return new Vec2(round(this.x), round(this.y)); }
    floor() { return new Vec2(floor(this.x), floor(this.y)); }
    ceil() { return new Vec2(ceil(this.x), ceil(this.y)); }
    perpendicular() { return new Vec2(-this.y, this.x); }
    equals(o) { return o != null && this.x === o.x && this.y === o.y; }
    toString() { return this.x + ' ' + this.y; }
  }
  class Vec3 {
    constructor(x, y, z) {
      if (x !== null && typeof x === 'object') { z = x.z; y = x.y; x = x.x; }
      else if (typeof x === 'string') { const p = parseNumbers(x); x = p[0]; y = p[1]; z = p[2]; }
      else if (y === undefined && z === undefined && typeof x === 'number') { y = x; z = x; }
      this.x = x === undefined ? 0 : +x;
      this.y = y === undefined ? 0 : +y;
      this.z = z === undefined ? 0 : +z;
    }
    copy() { return new Vec3(this.x, this.y, this.z); }
    add(o) { return typeof o === 'number' ? new Vec3(this.x + o, this.y + o, this.z + o) : new Vec3(this.x + o.x, this.y + o.y, this.z + (o.z || 0)); }
    subtract(o) { return typeof o === 'number' ? new Vec3(this.x - o, this.y - o, this.z - o) : new Vec3(this.x - o.x, this.y - o.y, this.z - (o.z || 0)); }
    multiply(o) { return typeof o === 'number' ? new Vec3(this.x * o, this.y * o, this.z * o) : new Vec3(this.x * o.x, this.y * o.y, this.z * (o.z === undefined ? 1 : o.z)); }
    divide(o) { return typeof o === 'number' ? new Vec3(this.x / o, this.y / o, this.z / o) : new Vec3(this.x / o.x, this.y / o.y, this.z / (o.z === undefined ? 1 : o.z)); }
    length() { return sqrt(this.x * this.x + this.y * this.y + this.z * this.z); }
    lengthSqr() { return this.x * this.x + this.y * this.y + this.z * this.z; }
    normalize() { const l = this.length(); return l > 0 ? this.divide(l) : new Vec3(0, 0, 0); }
    dot(o) { return this.x * o.x + this.y * o.y + this.z * o.z; }
    cross(o) { return new Vec3(this.y * o.z - this.z * o.y, this.z * o.x - this.x * o.z, this.x * o.y - this.y * o.x); }
    distance(o) { return this.subtract(o).length(); }
    mix(o, t) { return new Vec3(this.x + (o.x - this.x) * t, this.y + (o.y - this.y) * t, this.z + (o.z - this.z) * t); }
    negate() { return new Vec3(-this.x, -this.y, -this.z); }
    abs() { return new Vec3(abs(this.x), abs(this.y), abs(this.z)); }
    min(o) { return new Vec3(minF(this.x, o.x), minF(this.y, o.y), minF(this.z, o.z)); }
    max(o) { return new Vec3(maxF(this.x, o.x), maxF(this.y, o.y), maxF(this.z, o.z)); }
    round() { return new Vec3(round(this.x), round(this.y), round(this.z)); }
    floor() { return new Vec3(floor(this.x), floor(this.y), floor(this.z)); }
    ceil() { return new Vec3(ceil(this.x), ceil(this.y), ceil(this.z)); }
    reflect(n) { const d = 2 * this.dot(n); return new Vec3(this.x - d * n.x, this.y - d * n.y, this.z - d * n.z); }
    equals(o) { return o != null && this.x === o.x && this.y === o.y && this.z === o.z; }
    toString() { return this.x + ' ' + this.y + ' ' + this.z; }
  }
  class Vec4 {
    constructor(x, y, z, w) {
      if (x !== null && typeof x === 'object') { w = x.w; z = x.z; y = x.y; x = x.x; }
      else if (typeof x === 'string') { const p = parseNumbers(x); x = p[0]; y = p[1]; z = p[2]; w = p[3]; }
      else if (y === undefined && z === undefined && w === undefined && typeof x === 'number') { y = x; z = x; w = x; }
      this.x = x === undefined ? 0 : +x;
      this.y = y === undefined ? 0 : +y;
      this.z = z === undefined ? 0 : +z;
      this.w = w === undefined ? 0 : +w;
    }
    copy() { return new Vec4(this.x, this.y, this.z, this.w); }
    add(o) { return typeof o === 'number' ? new Vec4(this.x + o, this.y + o, this.z + o, this.w + o) : new Vec4(this.x + o.x, this.y + o.y, this.z + o.z, this.w + o.w); }
    subtract(o) { return typeof o === 'number' ? new Vec4(this.x - o, this.y - o, this.z - o, this.w - o) : new Vec4(this.x - o.x, this.y - o.y, this.z - o.z, this.w - o.w); }
    multiply(o) { return typeof o === 'number' ? new Vec4(this.x * o, this.y * o, this.z * o, this.w * o) : new Vec4(this.x * o.x, this.y * o.y, this.z * o.z, this.w * o.w); }
    divide(o) { return typeof o === 'number' ? new Vec4(this.x / o, this.y / o, this.z / o, this.w / o) : new Vec4(this.x / o.x, this.y / o.y, this.z / o.z, this.w / o.w); }
    length() { return sqrt(this.x * this.x + this.y * this.y + this.z * this.z + this.w * this.w); }
    dot(o) { return this.x * o.x + this.y * o.y + this.z * o.z + this.w * o.w; }
    mix(o, t) { return new Vec4(this.x + (o.x - this.x) * t, this.y + (o.y - this.y) * t, this.z + (o.z - this.z) * t, this.w + (o.w - this.w) * t); }
    equals(o) { return o != null && this.x === o.x && this.y === o.y && this.z === o.z && this.w === o.w; }
    toString() { return this.x + ' ' + this.y + ' ' + this.z + ' ' + this.w; }
  }
  function parseNumbers(text) {
    const out = [];
    let start = -1;
    for (let i = 0; i <= text.length; ++i) {
      const space = i === text.length || text[i] === ' ' || text[i] === '\t' || text[i] === '\n';
      if (space && start >= 0) { out[out.length] = +slice.call(text, start, i); start = -1; }
      else if (!space && start < 0) start = i;
      if (out.length >= 4) break;
    }
    return out;
  }
  function readVec(value, n, what) {
    const array = isArray(value);
    if (!array && (value === null || typeof value !== 'object')) throw new TypeErrorC(what + ' requires a vector');
    const out = [finite(array ? value[0] : value.x, what), finite(array ? value[1] : value.y, what)];
    if (n > 2) out[2] = finite(array ? value[2] : value.z, what);
    if (n > 3) out[3] = finite(array ? value[3] : value.w, what);
    return out;
  }
  function makeVec(c) {
    if (c.length === 2) return new Vec2(c[0], c[1]);
    if (c.length === 3) return new Vec3(c[0], c[1], c[2]);
    return new Vec4(c[0], c[1], c[2], c[3]);
  }
  function readText(value, what) {
    if (typeof value === 'number' && isFiniteNumber(value)) value = StringC(value);
    if (typeof value !== 'string') throw new TypeErrorC(what + ' requires a string');
    // Authored scripts hide text with '\0': the original engine reads C strings.
    const nul = indexOf.call(value, '\0');
    if (nul >= 0) value = slice.call(value, 0, nul);
    let bytes = 0;
    for (let i = 0; i < value.length; ++i) {
      const point = codePointAt(value, i);
      if (point < 0x80) bytes += 1;
      else if (point < 0x800) bytes += 2;
      else if (point >= 0x10000) {
        bytes += 4;
        ++i; // The code point consumed both UTF-16 units.
      } else {
        // Rust's JSON decoder rejects unpaired surrogates.
        if (point >= 0xd800 && point <= 0xdfff) {
          throw new TypeErrorC(what + ' contains an unpaired UTF-16 surrogate');
        }
        bytes += 3;
      }
      if (bytes > MAX_TEXT) throw new RangeErrorC(what + ' exceeds ' + MAX_TEXT + ' UTF-8 bytes');
    }
    return value;
  }
  function readBool(value, what) {
    if (typeof value === 'boolean') return value;
    if (typeof value === 'number' && isFiniteNumber(value)) return value !== 0;
    throw new TypeErrorC(what + ' requires a boolean');
  }
  // Converts a JS value into the fixed representation of one value kind.
  function convert(kind, value, what) {
    switch (kind) {
      case 'bool': return readBool(value, what);
      case 'number': return finite(value, what);
      case 'vec2': return readVec(value, 2, what);
      case 'vec3': return readVec(value, 3, what);
      case 'vec4': return readVec(value, 4, what);
      case 'text': return readText(value, what);
    }
    throw new TypeErrorC('unknown value kind');
  }
  function toScript(kind, value) {
    return kind === 'vec2' || kind === 'vec3' || kind === 'vec4' ? makeVec(value) : value;
  }

  // ---------------------------------------------------------------- layers
  const LAYER_KINDS = {
    origin: 'vec3', scale: 'vec3', angles: 'vec3', alpha: 'number', color: 'vec3',
    visible: 'bool', text: 'text', pointsize: 'number', parallaxDepth: 'vec2', alignment: 'text',
  };
  const ALIGNMENTS = {
    center: 'center', centre: 'center', left: 'left', right: 'right', top: 'top', bottom: 'bottom',
    topleft: 'topleft', topright: 'topright', bottomleft: 'bottomleft', bottomright: 'bottomright',
  };
  const SKIP_LAYER_VALUE = {};
  const handles = new WeakMapC();
  const layers = [];
  const order = [];
  const canvas = setup.canvas;

  function recordOf(handle, what) {
    const rec = handle !== null && typeof handle === 'object' ? ReflectApply(wmGet, handles, [handle]) : undefined;
    if (rec === undefined || rec.destroyed) throw new TypeErrorC(what + ' requires a live layer');
    return rec;
  }
  // Change marks since the last report (`result` or `changes`): every write
  // that can change a layer's reported state goes through one of the
  // functions below, which mark the layer. `rec.dirty`, `effect.dirty` and
  // `sound.dirty` stay cumulative: they decide what a layer reports, the
  // marks decide which layers report.
  let touched = [];
  let orderTouched = false;
  let touchedPrograms = [];
  let reportedDiagnostics = 0;
  function touch(rec) {
    if (!rec.touched) { rec.touched = true; touched[touched.length] = rec; }
  }
  function touchProgram(p) {
    if (!p.touched) { p.touched = true; touchedPrograms[touchedPrograms.length] = p; }
  }
  function isTextProperty(key) { return key === 'text' || key === 'pointsize'; }
  function layerValue(kind, key, value, prefix = 'layer.') {
    if (isTextProperty(key) && kind !== 'text') unsupported(prefix + key + ' on a non-text layer');
    let v;
    if (key === 'pointsize') {
      if (value === undefined) return SKIP_LAYER_VALUE;
      if (typeof value !== 'number') throw new TypeErrorC('layer.pointsize must be a number');
      if (!isFiniteNumber(value) || value <= 0 || value > MAX_VALUE) {
        throw new RangeErrorC('layer.pointsize must be finite, positive and at most ' + MAX_VALUE);
      }
      v = value;
    } else {
      v = convert(LAYER_KINDS[key], value, 'layer.' + key);
    }
    if (key === 'alignment') {
      if (!hasOwn(ALIGNMENTS, v)) unsupported('layer.alignment ' + slice.call(v, 0, 32));
      v = ALIGNMENTS[v];
    }
    return v;
  }
  function setLayer(rec, key, value) {
    if (isTextProperty(key) && rec.kind !== 'text') unsupported('layer.' + key + ' on a non-text layer');
    if (key === 'alignment' && typeof value === 'string' && hasOwn(ALIGNMENTS, value)) value = ALIGNMENTS[value];
    // Before anything is converted: scripts write the same values every frame.
    if (reported(rec, key) && holds(rec.values[key], value)) return;
    storeLayer(rec, key, layerValue(rec.kind, key, value));
  }
  // Whether writing the held value again has nothing to report. An unchanged
  // authored point size needs no report either; a clone still sends its config
  // on its first write.
  function reported(rec, key) {
    return rec.dirty[key] === true || (key === 'pointsize' && rec.created === null);
  }
  // Whether converting `value` would give `held`: a finite number, a boolean,
  // a string or an array of 2-3 finite numbers.
  function holds(held, value) {
    if (!isArray(held)) return held === value;
    if (value === null || typeof value !== 'object') return false;
    if (isArray(value)) return held[0] === value[0] && held[1] === value[1] && (held.length === 2 || held[2] === value[2]);
    return held[0] === value.x && held[1] === value.y && (held.length === 2 || held[2] === value.z);
  }
  function storeLayer(rec, key, v) {
    if (v === SKIP_LAYER_VALUE) return;
    // A different spelling of the held value (text after a NUL) marks nothing.
    if (reported(rec, key) && holds(rec.values[key], v)) return;
    rec.values[key] = v;
    rec.dirty[key] = true;
    touch(rec);
  }
  // Effects of a layer (IEffect): stable handles, visibility only. Material
  // access (getMaterial, setMaterialProperty, executeMaterialFunction) is an
  // explicit refusal through the handle's unknown-member path.
  function newEffect(rec, index, init) {
    const effect = { rec, index, name: init.name, visible: init.visible, dirty: false, handle: null };
    effect.handle = new ProxyC(create(null), {
      get(t, key) {
        if (typeof key === 'symbol') return undefined;
        if (rec.destroyed) unsupported('destroyed layer access');
        if (key === 'visible') return effect.visible;
        if (key === 'name') return effect.name;
        if (key === 'then' || key === 'toJSON') return undefined;
        return unsupported('effect.' + key);
      },
      set(t, key, value) {
        if (key !== 'visible') return unsupported('effect.' + StringC(key) + ' (write)');
        if (rec.destroyed) unsupported('destroyed layer access');
        setEffectVisible(effect, value);
        return true;
      },
      has(t, key) { return key === 'visible' || key === 'name'; },
      defineProperty(t, key) { return unsupported('effect.' + StringC(key) + ' (define)'); },
      deleteProperty(t, key) { return unsupported('effect.' + StringC(key) + ' (delete)'); },
      setPrototypeOf() { return unsupported('effect prototype (write)'); },
    });
    return effect;
  }
  function setEffectVisible(effect, value) {
    const visible = readBool(value, 'effect.visible');
    if (effect.dirty && effect.visible === visible) return;
    effect.visible = visible;
    effect.dirty = true;
    touch(effect.rec);
  }
  // getEffect(index | custom name): undefined when there is no such effect.
  function findEffect(rec, key) {
    if (typeof key === 'number') {
      if (!isFiniteNumber(key)) return undefined;
      const e = rec.effects[floor(key)];
      return e === undefined ? undefined : e.handle;
    }
    if (typeof key !== 'string' || key.length === 0) return undefined;
    for (let i = 0; i < rec.effects.length; ++i) if (rec.effects[i].name === key) return rec.effects[i].handle;
    return undefined;
  }
  // Albedo animation of a sprite-sheet layer (ITextureAnimation, decision
  // 269). `frames` are the shown frame durations in seconds. Joined, the
  // instance follows the shared animation clock (scene runtime); play, stop,
  // pause, setFrame and a rate write detach it onto its own position, which
  // advances by frametime x rate per tick while playing; join() reattaches.
  const animations = [];
  function newAnimation(frames, rec) {
    const starts = [];
    let total = 0;
    for (let i = 0; i < frames.length; ++i) { starts[i] = total; total += frames[i]; }
    const a = { joined: true, playing: true, rate: 1, pos: 0, total, handle: null };
    const wrap = p => (total > 0 ? ((p % total) + total) % total : 0);
    const position = () => (a.joined ? wrap(clock.runtime) : a.pos);
    // Every script-side state change goes through here; it marks the layer.
    function detach() {
      touch(rec);
      if (a.joined) { a.pos = wrap(clock.runtime); a.joined = false; }
    }
    function frameAt(p) {
      let frame = 0;
      for (let i = 1; i < starts.length; ++i) if (starts[i] <= p) frame = i;
      return frame;
    }
    const methods = freeze({
      play() { detach(); a.playing = true; },
      pause() { detach(); a.playing = false; },
      stop() { detach(); a.playing = false; a.pos = 0; },
      isPlaying() { return a.joined || a.playing; },
      getFrame() { return frameAt(position()); },
      setFrame(frame) {
        const n = finite(frame, 'textureAnimation.setFrame');
        detach();
        a.pos = starts[maxF(0, minF(starts.length - 1, floor(n)))];
      },
      join() { touch(rec); a.joined = true; a.playing = true; },
    });
    a.handle = new ProxyC(create(null), {
      get(t, key) {
        if (typeof key === 'symbol') return undefined;
        if (key === 'frameCount') return frames.length;
        if (key === 'duration') return total;
        if (key === 'rate') return a.rate;
        if (hasOwn(methods, key)) return methods[key];
        if (key === 'then' || key === 'toJSON') return undefined;
        return unsupported('textureAnimation.' + key);
      },
      set(t, key, value) {
        if (key !== 'rate') return unsupported('textureAnimation.' + StringC(key) + ' (write)');
        const rate = finite(value, 'textureAnimation.rate');
        detach();
        a.rate = rate;
        return true;
      },
      has(t, key) { return key === 'frameCount' || key === 'duration' || key === 'rate' || hasOwn(methods, key); },
      defineProperty(t, key) { return unsupported('textureAnimation.' + StringC(key) + ' (define)'); },
      deleteProperty(t, key) { return unsupported('textureAnimation.' + StringC(key) + ' (delete)'); },
      setPrototypeOf() { return unsupported('textureAnimation prototype (write)'); },
    });
    a.advance = dt => {
      if (!a.joined && a.playing) { a.pos = wrap(a.pos + dt * a.rate); touch(rec); }
    };
    animations[animations.length] = a;
    return a;
  }
  // Sound layers (ISoundLayer, decisions `audio/isoundlayer-api`, `audio/scene-sound-control-trait`): play/pause/stop/isPlaying
  // and volume change only this record. The host reads the cumulative state
  // from the result and turns transitions into playback commands; a playback
  // that ended on its own comes back as a tick input, never as a query.
  function newSound(init) {
    if (init === undefined || init === null) return null;
    return { state: init.state, volume: init.volume, starts: init.starts, dirty: false };
  }
  function setSoundVolume(rec, value) {
    const v = finite(value, 'layer.volume');
    const clamped = v < 0 ? 0 : v > MAX_SOUND_VOLUME ? MAX_SOUND_VOLUME : v;
    // Only a change is reported: modules return the same value every frame.
    if (clamped !== rec.sound.volume) {
      rec.sound.volume = clamped;
      rec.sound.dirty = true;
      touch(rec);
    }
  }
  function soundMethods(rec) {
    const s = rec.sound;
    return {
      // Starts from the beginning when stopped, resumes when paused.
      play() {
        if (s.state === 'playing') return;
        if (s.state === 'stopped') s.starts = (s.starts + 1) >>> 0;
        s.state = 'playing';
        s.dirty = true;
        touch(rec);
      },
      pause() {
        if (s.state !== 'playing') return;
        s.state = 'paused';
        s.dirty = true;
        touch(rec);
      },
      stop() {
        if (s.state === 'stopped') return;
        s.state = 'stopped';
        s.dirty = true;
        touch(rec);
      },
      isPlaying() { return s.state === 'playing'; },
    };
  }
  // A layer handle. Its members are accessors of one shared prototype, so a
  // read or write runs only the code of that member. Every other name passes
  // through the prototype chain to `unknownMembers`, which refuses it by name.
  //
  // Scripts reach the prototypes too, and all layers share them: what would
  // change one is refused as on the handle. The handlers inherit nothing, or a
  // script could add a trap through `Object.prototype`.
  const objectRefusals = {
    __proto__: null,
    defineProperty(t, key) { return unsupported('layer.' + StringC(key) + ' (define)'); },
    deleteProperty(t, key) { return unsupported('layer.' + StringC(key) + ' (delete)'); },
    setPrototypeOf() { return unsupported('layer prototype (write)'); },
  };
  const unknownMembers = new ProxyC(freeze(create(null)), freeze({
    __proto__: null,
    ...objectRefusals,
    get(t, key, handle) {
      if (typeof key === 'symbol') return undefined;
      const rec = liveRecord(handle, key);
      if (hasOwn(rec.methods, key)) return rec.methods[key];
      if (key === 'then' || key === 'toJSON') return undefined;
      return unsupported('layer.' + key);
    },
    set(t, key) { return unsupported('layer.' + StringC(key) + ' (write)'); },
    has() { return false; },
  }));
  let recordOfHandle;
  // A member read or written through an object that only inherits from a handle
  // or wraps it.
  function foreign(key) { return unsupported('layer.' + key + ' through another object'); }
  function liveRecord(handle, key) {
    const rec = recordOfHandle(handle, key);
    if (rec.destroyed) unsupported('destroyed layer access');
    return rec;
  }
  // Refusals an accessor cannot give: they concern the handle as an object.
  const handleTraps = freeze({
    __proto__: null,
    ...objectRefusals,
    has(t, key) {
      if (typeof key !== 'string') return false;
      const rec = recordOfHandle(t, key);
      return key in layerMembers || hasOwn(rec.methods, key) || (key === 'volume' && rec.sound !== null);
    },
  });
  const layerMembers = create(unknownMembers);
  // Returning the object from the base constructor puts the private field of
  // the derived class on it, also when it is a proxy.
  class Given { constructor(object) { return object; } }
  class LayerRecord extends Given {
    #rec;
    constructor(object, rec) { super(object); this.#rec = rec; }
    static {
      recordOfHandle = (handle, key) => (#rec in handle ? handle.#rec : foreign(key));
      const member = (key, get, set) => defineProperty(layerMembers, key, { get, set });
      for (const key of keysOf(LAYER_KINDS)) {
        const kind = LAYER_KINDS[key];
        const text = isTextProperty(key);
        member(key, function () {
          const rec = #rec in this ? this.#rec : foreign(key);
          if (rec.destroyed) unsupported('destroyed layer access');
          return text && rec.kind !== 'text' ? undefined : toScript(kind, rec.values[key]);
        }, function (value) {
          const rec = #rec in this ? this.#rec : foreign(key);
          if (rec.destroyed) unsupported('destroyed layer access');
          // Writing undefined to a writable property keeps its value (decision `scenescript/undefined-write-keeps-value`).
          if (value === undefined && !(text && rec.kind !== 'text')) return;
          setLayer(rec, key, value);
        });
      }
      const readOnly = key => () => unsupported('layer.' + key + ' (write)');
      member('name', function () { return liveRecord(this, 'name').name; }, readOnly('name'));
      member('id', function () { return liveRecord(this, 'id').id; }, readOnly('id'));
      // IImageLayer.solid: click-event participation (decision `particles/layer-solid-stored-bool`).
      member('solid', function () { return liveRecord(this, 'solid').solid; }, function (value) {
        const rec = liveRecord(this, 'solid');
        if (value !== undefined) rec.solid = readBool(value, 'layer.solid');
      });
    }
  }
  freeze(layerMembers);
  // ISoundLayer.volume exists only on layers with sound.
  const soundMembers = freeze(create(layerMembers, {
    volume: {
      get() { return liveRecord(this, 'volume').sound.volume; },
      set(value) {
        const rec = liveRecord(this, 'volume');
        if (value !== undefined) setSoundVolume(rec, value);
      },
    },
  }));
  function newHandle(rec) {
    const members = new LayerRecord(create(rec.sound === null ? layerMembers : soundMembers), rec);
    return new LayerRecord(new ProxyC(members, handleTraps), rec);
  }
  function newLayer(init, created) {
    if (layers.length >= MAX_LAYERS) throw new RangeErrorC('scene layer limit');
    const rec = {
      id: layers.length, name: init.name, kind: init.kind, created, destroyed: false, init,
      solid: init.solid === undefined || init.solid === null ? true : init.solid,
      cursorDownAccepted: false,
      programs: [],
      parent: init.parent === undefined ? null : init.parent, effects: [], methods: null,
      values: {
        origin: init.origin, scale: init.scale, angles: init.angles, alpha: init.alpha,
        color: init.color, visible: init.visible, text: init.text === null ? '' : init.text,
        pointsize: init.pointsize, parallaxDepth: init.parallax_depth, alignment: init.alignment,
      },
      dirty: create(null),
      touched: false,
      handle: null,
    };
    const effectInits = init.effects === undefined ? [] : init.effects;
    for (let i = 0; i < effectInits.length; ++i) rec.effects[i] = newEffect(rec, i, effectInits[i]);
    const frames = init.texture_animation;
    rec.animation = frames === undefined || frames === null ? null : newAnimation(frames, rec);
    rec.sound = newSound(init.sound);
    const methods = {
      // Undefined unless the albedo is a sprite sheet (IImageLayer docs).
      getTextureAnimation: () => (rec.animation === null ? undefined : rec.animation.handle),
      getEffect: key => findEffect(rec, key),
      getEffectCount: () => rec.effects.length,
      // Undefined without a parent, as documented for ILayer.getParent.
      getParent: () => {
        const p = rec.parent === null ? undefined : layers[rec.parent];
        return p === undefined || p.destroyed ? undefined : p.handle;
      },
    };
    if (rec.sound !== null) {
      const sound = soundMethods(rec);
      for (const key of keysOf(sound)) methods[key] = sound[key];
    }
    rec.methods = freeze(methods);
    const handle = newHandle(rec);
    rec.handle = handle;
    ReflectApply(wmSet, handles, [handle, rec]);
    layers[layers.length] = rec;
    order[order.length] = rec;
    touch(rec);
    orderTouched = true;
    return rec;
  }
  for (let i = 0; i < setup.layers.length; ++i) newLayer(setup.layers[i], null);

  function orderIndex(rec) {
    for (let i = 0; i < order.length; ++i) if (order[i] === rec) return i;
    return -1;
  }
  function removeFromOrder(rec) {
    const i = orderIndex(rec);
    if (i >= 0) {
      for (let j = i; j + 1 < order.length; ++j) order[j] = order[j + 1];
      order.length = order.length - 1;
      orderTouched = true;
    }
  }

  // ---------------------------------------------------------------- programs
  let current = null;
  const programs = [];
  const diagnostics = [];
  function diagnose(text) {
    if (diagnostics.length < MAX_DIAGNOSTICS) diagnostics[diagnostics.length] = slice.call(StringC(text), 0, MAX_DIAGNOSTIC_BYTES);
  }
  for (let i = 0; i < setup.programs.length; ++i) {
    const p = setup.programs[i];
    const binding = p.binding;
    programs[i] = {
      index: i, layer: layers[p.layer], property: p.property,
      layerKey: binding === 'detached' || binding === 'volume' ? null : binding,
      // A sound layer's `volume` program shares its value with thisLayer.volume.
      volume: binding === 'volume',
      kind: p.value.kind, value: p.value.value, dirty: false, touched: false,
      overrides: p.properties, live: false, ns: null, workshop: null, refused: null,
      // `effects/<n>/visible` shares its value with getEffect(n).visible.
      effect: p.effect === undefined || p.effect === null ? null : layers[p.layer].effects[p.effect],
    };
    const bound = programs[i].layer.programs;
    bound[bound.length] = programs[i];
  }
  function programValue(program) {
    if (program.volume) return program.layer.sound.volume;
    if (program.effect !== null) return program.effect.visible;
    if (program.layerKey !== null) return toScript(LAYER_KINDS[program.layerKey], program.layer.values[program.layerKey]);
    return toScript(program.kind, program.value);
  }
  function assignProgram(program, value) {
    if (value === undefined) return;
    if (typeof value === 'number' &&
        (program.kind === 'vec2' || program.kind === 'vec3' || program.kind === 'vec4')) {
      // The vector converter reads and validates only the required components.
      value = [value, value, value, value];
    }
    if (program.volume) {
      setSoundVolume(program.layer, value);
    } else if (program.effect !== null) {
      setEffectVisible(program.effect, value);
    } else if (program.layerKey !== null) {
      setLayer(program.layer, program.layerKey, value);
    } else {
      program.value = convert(program.kind, value, program.property);
      program.dirty = true;
      touchProgram(program);
    }
  }
  // Runs one authored callback as its owner. An exception disables only this
  // module (as the original keeps the previous value); unsupported API usage
  // before the scene is shown was recorded host-side and refuses it there.
  function invoke(program, fn, args) {
    const previous = current;
    current = program;
    try {
      const value = ReflectApply(fn, undefined, args);
      if (program.refused !== null) throw new TypeErrorC(program.refused);
      return { ok: true, value };
    } catch (error) {
      if (InternalErrorC !== null && error instanceof InternalErrorC) throw error;
      // QuickJS throws null when it cannot even allocate the out-of-memory
      // InternalError. A module throwing null itself faults the runtime too.
      if (error === null) throw error;
      program.live = false;
      touchProgram(program);
      let name = 'Error';
      try { name = error && typeof error === 'object' ? StringC(error.name) : typeof error; } catch (_) { /* hostile getter */ }
      let message = '';
      try { message = error && typeof error === 'object' ? StringC(error.message) : StringC(error); } catch (_) { /* hostile getter */ }
      const layer = slice.call(StringC(program.layer.name), 0, 48);
      diagnose('module ' + program.index + ' (' + program.property + ' of layer "' + layer + '") disabled: ' + name + ': ' + message);
      return { ok: false };
    } finally {
      current = previous;
    }
  }

  function makeMediaEvent(event) {
    switch (event.kind) {
      case 'mediaStatusChanged': return { enabled: event.enabled };
      case 'mediaPropertiesChanged': return {
        title: event.title,
        artist: event.artist,
        subTitle: event.sub_title,
        albumTitle: event.album_title,
        albumArtist: event.album_artist,
        genres: event.genres,
        contentType: event.content_type,
      };
      case 'mediaThumbnailChanged': return {
        hasThumbnail: event.has_thumbnail,
        primaryColor: makeVec(event.primary),
        secondaryColor: makeVec(event.secondary),
        tertiaryColor: makeVec(event.tertiary),
        textColor: makeVec(event.text),
        highContrastColor: makeVec(event.high_contrast),
      };
      case 'mediaPlaybackChanged': return { state: event.state };
      case 'mediaTimelineChanged': return { position: event.position, duration: event.duration };
    }
  }

  function dispatchMedia(events) {
    const count = minF(events.length, MAX_MEDIA_EVENTS);
    for (let i = 0; i < count; ++i) {
      const event = events[i];
      for (let j = 0; j < programs.length; ++j) {
        const program = programs[j];
        if (!program.live || program.layer.destroyed) continue;
        const fn = program.ns[event.kind];
        if (typeof fn === 'function') invoke(program, fn, [makeMediaEvent(event)]);
      }
    }
  }

  // The solid snapshot governs the whole cursorDown series. Other events check
  // current solidity at each handler. Each live module on a surviving layer
  // gets a fresh event if it exports the handler.
  function dispatchCursor(events) {
    const count = minF(events.length, MAX_CURSOR_EVENTS);
    let downSeriesEnd = 0;
    for (let i = 0; i < count; ++i) {
      const event = events[i];
      const kind = event.kind;
      const down = kind === 'cursorDown';
      if (down && i >= downSeriesEnd) {
        for (downSeriesEnd = i; downSeriesEnd < count && events[downSeriesEnd].kind === 'cursorDown'; ++downSeriesEnd) {
          const layer = events[downSeriesEnd].layer;
          if (!hasOwn(layers, layer)) continue;
          const rec = layers[layer];
          rec.cursorDownAccepted = !rec.destroyed && rec.solid;
        }
      }
      if (!hasOwn(layers, event.layer)) continue;
      const rec = layers[event.layer];
      const captured = hasOwn(event, 'captured') && event.captured === true;
      if ((down || captured || kind === 'cursorClick') && !rec.cursorDownAccepted) continue;
      for (let j = 0; j < rec.programs.length; ++j) {
        if (rec.destroyed || (!down && !rec.solid)) break;
        const program = rec.programs[j];
        if (!program.live || !hasOwn(program.ns, kind)) continue;
        const fn = program.ns[kind];
        if (typeof fn === 'function') {
          const cursorEvent = {
            worldPosition: makeVec(event.world),
            localPosition: makeVec(event.local),
            hitBox: null,
          };
          invoke(program, fn, [cursorEvent]);
        }
      }
      // A hovered Up may still be followed by Click.
      if (kind === 'cursorClick' || (captured && kind === 'cursorUp')) rec.cursorDownAccepted = false;
    }
  }

  // ---------------------------------------------------------------- scene
  function resolveConfig(config) {
    if (typeof config === 'string') return { image: config };
    if (config !== null && typeof config === 'object' && typeof config.image === 'string') return config;
    if (config !== null && typeof config === 'object' && ReflectApply(wmGet, configs, [config]) !== undefined) return config;
    return unsupported('thisScene.createLayer configuration without image');
  }
  // getInitialLayerConfig (decision `particles/initial-layer-config-clone`): a fresh plain object with the
  // layer's authored values. createLayer of it clones the authored layer
  // (model, size, material, effects) with the object's current values; the
  // template identity lives host-side, so a script cannot forge it.
  const configs = new WeakMapC();
  function initialConfig(rec) {
    const init = rec.init;
    const c = {
      name: rec.name, origin: makeVec(init.origin), scale: makeVec(init.scale),
      angles: makeVec(init.angles), alpha: init.alpha, color: makeVec(init.color),
      visible: init.visible, parallaxDepth: makeVec(init.parallax_depth), alignment: init.alignment,
    };
    if (rec.kind === 'text') {
      c.text = init.text === null ? '' : init.text;
      c.pointsize = init.pointsize;
    }
    if (rec.created !== null) c.image = rec.created.asset;
    ReflectApply(wmSet, configs, [c, rec]);
    return c;
  }
  const sceneTarget = {
    getLayer(name) {
      if (typeof name === 'number') { const r = layers[name]; return r && !r.destroyed ? r.handle : null; }
      name = StringC(name);
      for (let i = 0; i < layers.length; ++i) if (!layers[i].destroyed && layers[i].name === name) return layers[i].handle;
      return null;
    },
    getLayerIndex(layer) { return orderIndex(recordOf(layer, 'thisScene.getLayerIndex')); },
    getLayerCount() { return order.length; },
    enumerateLayers() {
      const out = [];
      for (let i = 0; i < order.length; ++i) out[i] = order[i].handle;
      return out;
    },
    createLayer(config) {
      const c = resolveConfig(config);
      const source = ReflectApply(wmGet, configs, [c]);
      // An authored layer's own config clones that layer; a created one's
      // config is its model again.
      const template = source !== undefined && source.created === null && !source.destroyed ? source : null;
      let image = '';
      if (template === null) {
        image = readText(c.image, 'createLayer image');
        if (image.length === 0 || image.length > MAX_NAME) throw new TypeErrorC('createLayer image path');
      }
      const keys = keysOf(c);
      for (const key of keys) {
        if (key !== 'image' && !hasOwn(LAYER_KINDS, key) && key !== 'name') unsupported('thisScene.createLayer option ' + slice.call(key, 0, 32));
      }
      const base = template === null ? {
        kind: 'image',
        origin: [canvas[0] / 2, canvas[1] / 2, 0], scale: [1, 1, 1], angles: [0, 0, 0],
        alpha: 1, color: [1, 1, 1], visible: true, text: null, parallax_depth: [0, 0], alignment: 'center',
      } : template.init;
      const name = c.name;
      const layerName = typeof name === 'string' ? readText(name, 'layer name') : '';
      // Read script-owned configuration and convert it before registering the layer.
      const values = [];
      for (const key of keys) {
        if (hasOwn(LAYER_KINDS, key)) {
          values[values.length] = [key, layerValue(base.kind, key, c[key], 'thisScene.createLayer option ')];
        }
      }
      const rec = newLayer({
        name: layerName,
        kind: base.kind,
        origin: base.origin, scale: base.scale, angles: base.angles,
        alpha: base.alpha, color: base.color, visible: base.visible, text: base.text,
        pointsize: base.pointsize, parallax_depth: base.parallax_depth,
        alignment: base.alignment, solid: base.solid,
      }, {
        asset: image,
        workshop: current && typeof current.workshop === 'string' ? current.workshop : null,
        template: template === null ? null : template.id,
      });
      for (let i = 0; i < values.length; ++i) {
        storeLayer(rec, values[i][0], values[i][1]);
      }
      return rec.handle;
    },
    getInitialLayerConfig(layer) {
      let rec;
      if (typeof layer === 'number') rec = layers[layer];
      else if (typeof layer === 'string') {
        for (let i = 0; i < layers.length && rec === undefined; ++i) if (!layers[i].destroyed && layers[i].name === layer) rec = layers[i];
      } else rec = recordOf(layer, 'thisScene.getInitialLayerConfig');
      return rec === undefined || rec.destroyed ? null : initialConfig(rec);
    },
    destroyLayer(layer) {
      const rec = recordOf(layer, 'thisScene.destroyLayer');
      if (rec.created === null) unsupported('thisScene.destroyLayer of an authored layer');
      rec.destroyed = true;
      touch(rec);
      removeFromOrder(rec);
    },
    sortLayer(layer, index) {
      const rec = recordOf(layer, 'thisScene.sortLayer');
      index = floor(finite(index, 'thisScene.sortLayer index'));
      removeFromOrder(rec);
      index = maxF(0, minF(order.length, index));
      for (let j = order.length; j > index; --j) order[j] = order[j - 1];
      order[index] = rec;
      orderTouched = true;
    },
  };

  // ---------------------------------------------------------------- engine
  const clock = { runtime: 0, frametime: 0, epoch: setup.epoch_millis, cursor: [canvas[0] / 2, canvas[1] / 2], down: false };
  const audioBuffers = [];
  const engineTarget = {
    get frametime() { return clock.frametime; },
    get runtime() { return clock.runtime; },
    get timeOfDay() { return (clock.epoch % 86400000) / 86400000; },
    get canvasSize() { return new Vec2(canvas[0], canvas[1]); },
    get screenResolution() { return new Vec2(canvas[0], canvas[1]); },
    registerAudioBuffers(resolution) {
      const n = resolution === undefined ? 16 : resolution;
      if (n !== 16 && n !== 32 && n !== 64) throw new RangeErrorC('audio resolution must be 16, 32 or 64');
      if (audioBuffers.length >= 64) throw new RangeErrorC('audio buffer limit');
      const buffer = freeze({ left: new Float32ArrayC(n), right: new Float32ArrayC(n), average: new Float32ArrayC(n), resolution: n });
      audioBuffers[audioBuffers.length] = buffer;
      return buffer;
    },
    isDesktopDevice() { return true; },
    isMobileDevice() { return false; },
    isWallpaper() { return true; },
    isScreensaver() { return false; },
    isRunningInEditor() { return false; },
    AUDIO_RESOLUTION_16: 16,
    AUDIO_RESOLUTION_32: 32,
    AUDIO_RESOLUTION_64: 64,
  };
  const inputTarget = {
    get cursorScreenPosition() { return new Vec2(clock.cursor[0], clock.cursor[1]); },
    get cursorWorldPosition() { return new Vec3(clock.cursor[0], clock.cursor[1], 0); },
    get cursorLeftDown() { return clock.down; },
  };

  // ---------------------------------------------------------------- timers
  let timers = [];
  let nextTimer = 1;
  function addTimer(fn, delay, repeat) {
    if (typeof fn !== 'function') throw new TypeErrorC('timer callback must be a function');
    if (current === null) throw new TypeErrorC('timer outside a module');
    if (timers.length >= MAX_TIMERS) throw new RangeErrorC('timer limit');
    const ms = delay === undefined ? 0 : maxF(0, finite(+delay, 'timer delay'));
    const id = nextTimer++;
    timers[timers.length] = { id, fn, owner: current, due: clock.runtime * 1000 + ms, interval: repeat ? maxF(1, ms) : 0 };
    return id;
  }
  function clearTimer(id) {
    const kept = [];
    for (let i = 0; i < timers.length; ++i) if (timers[i].id !== id) kept[kept.length] = timers[i];
    timers = kept;
  }
  // Timers run before updates, never catch up missed intervals (original
  // reschedules from the current time).
  function runTimers() {
    const now = clock.runtime * 1000;
    let calls = 0;
    for (;;) {
      let next = null;
      for (let i = 0; i < timers.length; ++i) {
        const t = timers[i];
        if (t.due <= now && (next === null || t.due < next.due || (t.due === next.due && t.id < next.id))) next = t;
      }
      if (next === null) return;
      if (++calls > MAX_TIMER_CALLS) throw new RangeErrorC('timer call limit per tick');
      if (next.interval > 0) next.due = now + next.interval; else clearTimer(next.id);
      if (!next.owner.live) { clearTimer(next.id); continue; }
      invoke(next.owner, next.fn, []);
    }
  }

  // ---------------------------------------------------------------- globals
  let seed = setup.seed >>> 0;
  function random() {
    // mulberry32: deterministic per runtime, not cryptographic.
    seed = (seed + 0x6d2b79f5) >>> 0;
    let t = seed;
    t = imul(t ^ (t >>> 15), t | 1);
    t ^= t + imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  }
  const NativeDate = G.Date;
  const now = () => clock.epoch;
  function SnapshotDate(...args) {
    const value = new NativeDate(...(args.length ? args : [now()]));
    return new.target ? value : value.toString();
  }
  SnapshotDate.prototype = NativeDate.prototype;
  defineProperty(SnapshotDate, 'now', { value: now });
  defineProperty(SnapshotDate, 'parse', { value: NativeDate.parse });
  defineProperty(SnapshotDate, 'UTC', { value: NativeDate.UTC });
  defineProperty(NativeDate.prototype, 'constructor', { value: SnapshotDate, writable: false, configurable: false });
  freeze(SnapshotDate);

  const storage = new Map();
  let consoleCalls = 0;
  const noop = () => { consoleCalls++; };
  const constant = (name, value) => defineProperty(G, name, { value, writable: false, configurable: false, enumerable: false });
  const denied = () => { throw new TypeErrorC('capability unavailable'); };

  function createScriptProperties() {
    const program = current;
    if (program === null) unsupported('createScriptProperties outside a module');
    const overrides = program.overrides;
    const values = {};
    let finished = false;
    const add = kind => definition => {
      if (finished || definition === null || typeof definition !== 'object' || typeof definition.name !== 'string') {
        throw new TypeErrorC('script property definition');
      }
      let value = hasOwn(overrides, definition.name) ? overrides[definition.name] : definition.value;
      if (kind === 'combo' && value === undefined && isArray(definition.options) && definition.options.length > 0) {
        const first = definition.options[0];
        value = first !== null && typeof first === 'object' ? first.value : undefined;
      }
      if (kind === 'color' && typeof value === 'string') value = new Vec3(value);
      values[definition.name] = value;
      return builder;
    };
    const builder = guard({
      addCheckbox: add('checkbox'), addSlider: add('slider'), addCombo: add('combo'),
      addText: add('text'), addTextInput: add('text'), addColor: add('color'),
      finish() { finished = true; return values; },
    }, 'createScriptProperties().');
    return builder;
  }

  constant('Vec2', Vec2);
  constant('Vec3', Vec3);
  constant('Vec4', Vec4);
  constant('MediaPlaybackEvent', freeze({
    PLAYBACK_STOPPED: 0,
    PLAYBACK_PLAYING: 1,
    PLAYBACK_PAUSED: 2,
  }));
  constant('engine', guard(engineTarget, 'engine.'));
  constant('input', guard(inputTarget, 'input.'));
  constant('thisScene', guard(sceneTarget, 'thisScene.'));
  constant('shared', {});
  constant('console', freeze({ log: noop, info: noop, warn: noop, error: noop, debug: noop, trace: noop }));
  constant('localStorage', guard({
    LOCATION_GLOBAL: 0,
    LOCATION_SCREEN: 1,
    get(key) {
      const v = storage.get(StringC(key));
      return v === undefined ? undefined : parse(v);
    },
    set(key, value) {
      key = StringC(key);
      const text = stringify(value);
      if (text === undefined || text.length > MAX_STORAGE_BYTES) throw new RangeErrorC('localStorage value limit');
      if (!storage.has(key) && storage.size >= MAX_STORAGE_KEYS) throw new RangeErrorC('localStorage key limit');
      storage.set(key, text);
    },
    delete(key) { storage.delete(StringC(key)); },
    remove(key) { storage.delete(StringC(key)); },
    clear() { storage.clear(); },
  }, 'localStorage.'));
  constant('createScriptProperties', createScriptProperties);
  constant('setTimeout', (fn, ms) => addTimer(fn, ms, false));
  constant('setInterval', (fn, ms) => addTimer(fn, ms, true));
  constant('clearTimeout', id => clearTimer(id));
  constant('clearInterval', id => clearTimer(id));
  defineProperty(G, 'thisLayer', { get() { return current === null ? undefined : current.layer.handle; }, configurable: false });
  defineProperty(G, 'thisObject', { get() { return current === null ? undefined : current.layer.handle; }, configurable: false });
  constant('Date', SnapshotDate);
  defineProperty(M, 'random', { value: random, writable: false, configurable: false });
  for (const fn of [function () {}, function* () {}, async function () {}, async function* () {}]) {
    defineProperty(Object.getPrototypeOf(fn), 'constructor', { value: denied, writable: false, configurable: false });
  }
  constant('eval', denied);
  constant('Function', denied);

  // ---------------------------------------------------------------- libraries
  function smoothStep(lo, hi, v) {
    const t = maxF(0, minF(1, (v - lo) / (hi - lo)));
    return t * t * (3 - 2 * t);
  }
  function hsv2rgb(hsv) {
    // Classic unclamped formula; saturation/value above one are kept as the
    // original passes them to the shader, which saturates the final colour.
    const h = hsv.x, s = hsv.y, v = hsv.z;
    const scaled = (h - floor(h)) * 6;
    const i = floor(scaled);
    const f = scaled - i;
    const p = v * (1 - s), q = v * (1 - f * s), t = v * (1 - (1 - f) * s);
    switch (i % 6) {
      case 0: return new Vec3(v, t, p);
      case 1: return new Vec3(q, v, p);
      case 2: return new Vec3(p, v, t);
      case 3: return new Vec3(p, q, v);
      case 4: return new Vec3(t, p, v);
      default: return new Vec3(v, p, q);
    }
  }
  function rgb2hsv(rgb) {
    const r = rgb.x, g = rgb.y, b = rgb.z;
    const max = maxF(r, g, b), min = minF(r, g, b), d = max - min;
    let h = 0;
    if (d > 0) {
      if (max === r) h = ((g - b) / d) % 6;
      else if (max === g) h = (b - r) / d + 2;
      else h = (r - g) / d + 4;
      h /= 6;
      if (h < 0) h += 1;
    }
    return new Vec3(h, max === 0 ? 0 : d / max, max);
  }
  const libraries = freeze({
    WEMath: freeze({
      PI, TAU: PI * 2, deg2rad: PI / 180, rad2deg: 180 / PI,
      mix: (a, b, t) => a + (b - a) * t,
      smoothStep,
      clamp: (v, lo, hi) => maxF(lo, minF(hi, v)),
    }),
    WEColor: freeze({
      hsv2rgb,
      rgb2hsv,
      normalizeColor: c => new Vec3(c.x / 255, c.y / 255, c.z / 255),
      expandColor: c => new Vec3(c.x * 255, c.y * 255, c.z * 255),
    }),
    WEVector: freeze({
      angleVector2: degrees => new Vec2(cos(degrees * PI / 180), sin(degrees * PI / 180)),
      vectorAngle2: v => atan2(v.y, v.x) * 180 / PI,
    }),
  });
  constant('__weLibraries', libraries);

  // ---------------------------------------------------------------- host API
  function snapshotValue(kind, value) { return { kind, value }; }
  function layerOutcome(rec) {
    const changes = {};
    for (const key of keysOf(rec.dirty)) changes[key === 'parallaxDepth' ? 'parallax_depth' : key] = rec.values[key];
    const effects = [];
    for (let e = 0; e < rec.effects.length; ++e) {
      const effect = rec.effects[e];
      if (effect.dirty) effects[effects.length] = { index: effect.index, visible: effect.visible };
    }
    if (effects.length > 0) changes.effects = effects;
    // A detached animation reports its own position; joined, the
    // renderer follows the scene clock.
    if (rec.animation !== null && !rec.animation.joined) changes.texture_animation = rec.animation.pos;
    if (rec.sound !== null && rec.sound.dirty) {
      changes.sound = { state: rec.sound.state, volume: rec.sound.volume, starts: rec.sound.starts };
    }
    return { created: rec.created, destroyed: rec.destroyed, changes };
  }
  function programOutcome(p) {
    return { live: p.live, value: p.layerKey === null && p.dirty ? snapshotValue(p.kind, p.value) : null };
  }
  function orderIds() {
    const out = [];
    for (let i = 0; i < order.length; ++i) out[i] = order[i].id;
    return out;
  }
  // Live runtimes read the result every tick: report each suppressed batch once.
  function reportConsole() {
    if (consoleCalls > 0) { diagnose('console output suppressed: ' + consoleCalls + ' calls'); consoleCalls = 0; }
  }
  // Runs only after a report is built: clearing first would drop the changes.
  function clearMarks() {
    for (let i = 0; i < touched.length; ++i) touched[i].touched = false;
    touched = [];
    for (let i = 0; i < touchedPrograms.length; ++i) touchedPrograms[i].touched = false;
    touchedPrograms = [];
    orderTouched = false;
    reportedDiagnostics = diagnostics.length;
  }
  return freeze({
    // Module evaluation runs as its owner so top-level thisLayer works.
    enter(index) { current = index < 0 ? null : programs[index]; },
    register(index, ns) {
      const program = programs[index];
      program.ns = ns;
      program.live = true;
      touchProgram(program);
      const workshop = ns.__workshopId;
      if (typeof workshop === 'string' && workshop.length <= 32) program.workshop = workshop;
    },
    fail(index, name) {
      programs[index].live = false;
      touchProgram(programs[index]);
      diagnose('module ' + index + ' (' + programs[index].property + ') not loaded: ' + name);
    },
    // init(value) then applyUserProperties(all) once, in authored order.
    start() {
      for (let i = 0; i < programs.length; ++i) {
        const p = programs[i];
        if (!p.live) continue;
        const init = p.ns.init;
        if (typeof init === 'function') {
          const r = invoke(p, init, [programValue(p)]);
          if (r.ok && r.value !== undefined) {
            current = p;
            try { assignProgram(p, r.value); } catch (e) { p.live = false; touchProgram(p); diagnose('module ' + i + ' init result rejected'); } finally { current = null; }
          }
        }
      }
      for (let i = 0; i < programs.length; ++i) {
        const p = programs[i];
        if (!p.live) continue;
        const apply = p.ns.applyUserProperties;
        if (typeof apply === 'function') invoke(p, apply, [parse(stringify(setup.user_properties))]);
      }
      shown = true;
    },
    tick(json) {
      const input = parse(json);
      clock.runtime = input.runtime;
      clock.frametime = input.frametime;
      for (let i = 0; i < animations.length; ++i) animations[i].advance(input.frametime);
      clock.epoch = input.epoch_millis;
      if (input.cursor !== null) clock.cursor = input.cursor;
      clock.down = input.cursor_down;
      // Playback that ended on its own since the last tick (host snapshot).
      const ended = input.sound_ended === undefined ? [] : input.sound_ended;
      for (let i = 0; i < ended.length; ++i) {
        const rec = layers[ended[i].layer];
        const s = rec === undefined ? null : rec.sound;
        if (s !== null && s.starts === ended[i].starts && s.state === 'playing') {
          s.state = 'stopped';
          s.dirty = true;
          touch(rec);
        }
      }
      // Each buffer reads the host spectrum of its own resolution; null is silence.
      for (let b = 0; b < audioBuffers.length; ++b) {
        const buffer = audioBuffers[b];
        const audio = input.audio;
        const source = audio === null ? null
          : buffer.resolution === 16 ? audio.bands16
          : buffer.resolution === 32 ? audio.bands32 : audio.bands64;
        for (let i = 0; i < buffer.resolution; ++i) {
          const l = source === null ? 0 : source.left[i];
          const r = source === null ? 0 : source.right[i];
          buffer.left[i] = l; buffer.right[i] = r; buffer.average[i] = (l + r) / 2;
        }
      }
      if (hasOwn(input, 'media_events')) dispatchMedia(input.media_events);
      if (hasOwn(input, 'cursor_events')) dispatchCursor(input.cursor_events);
      runTimers();
      for (let i = 0; i < programs.length; ++i) {
        const p = programs[i];
        if (!p.live) continue;
        const update = p.ns.update;
        if (typeof update !== 'function') continue;
        const r = invoke(p, update, [programValue(p)]);
        if (r.ok && r.value !== undefined) {
          current = p;
          try { assignProgram(p, r.value); } catch (e) {
            p.live = false;
            touchProgram(p);
            diagnose('module ' + i + ' (' + p.property + ') result rejected: ' + StringC(e && e.message));
          } finally { current = null; }
        }
      }
    },
    // Whole cumulative outcome; clears the change marks.
    result() {
      reportConsole();
      const outLayers = [];
      for (let i = 0; i < layers.length; ++i) outLayers[i] = layerOutcome(layers[i]);
      const outPrograms = [];
      for (let i = 0; i < programs.length; ++i) outPrograms[i] = programOutcome(programs[i]);
      const text = stringify({ layers: outLayers, order: orderIds(), programs: outPrograms, diagnostics });
      clearMarks();
      return text;
    },
    // Marked layers and programs (ascending), the order and diagnostics only
    // when they may have changed; then clears the marks. Shaped as SceneDelta.
    changes() {
      reportConsole();
      const recs = touched;
      ReflectApply(arraySort, recs, [(a, b) => a.id - b.id]);
      const outLayers = [];
      for (let i = 0; i < recs.length; ++i) outLayers[i] = [recs[i].id, layerOutcome(recs[i])];
      const progs = touchedPrograms;
      ReflectApply(arraySort, progs, [(a, b) => a.index - b.index]);
      const outPrograms = [];
      for (let i = 0; i < progs.length; ++i) outPrograms[i] = [progs[i].index, programOutcome(progs[i])];
      const text = stringify({
        layers: outLayers,
        order: orderTouched ? orderIds() : null,
        programs: outPrograms,
        diagnostics: diagnostics.length !== reportedDiagnostics ? diagnostics : null,
      });
      clearMarks();
      return text;
    },
  });
})
