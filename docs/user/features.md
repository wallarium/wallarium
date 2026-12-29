# What Wallarium plays

English | [Русский](ru/features.md)

| Wallpaper | Plays? |
|---|---|
| **Scene** | Most do. If a scene needs something Wallarium does not have, it is refused with the reason |
| **Video** | Yes, all formats usual in the Workshop |
| **Web** | Yes, without access to the internet and [within some limits](#web-wallpapers) |
| **Application** | No. Wallarium never runs programs from wallpapers |

- [If a wallpaper is refused](#if-a-wallpaper-is-refused)
- [Scenes](#scenes)
- [Videos](#videos)
- [Web wallpapers](#web-wallpapers)
- [Presets and your own projects](#presets-and-your-own-projects)
- [The full list](#the-full-list), for authors and the curious

## If a wallpaper is refused

Wallarium checks the wallpaper you select at once and the rest of your library in the background, and marks each card:

- **Not supported:** it will not play. Point at the mark to see what is missing. If the reason names a part of a scene, such as
  `particle operator capvelocity`, look for it in the [full list](#the-full-list).
- **Partly works:** it plays, but the part named there is missing.
- **Unavailable:** a web wallpaper without its browser. [How to add it](install.md#web-wallpapers)

Sometimes the check is not finished when you press **Apply**, or the trouble shows only on the graphics card. Then you see **Wallpaper “…” was not
applied**; the previous one stays, and **Details** has the reason.

A mark that is missing means that nothing was refused, not that every frame is the same as in Wallpaper Engine. If something looks different there,
[tell us](troubleshooting.md#reporting-a-problem) and name the Workshop number.

## Scenes

**What works:** images and animated pictures, text, effects and the author's own shaders, particles, puppet animation, lighting, camera shake and parallax,
sound and reaction to music, the mouse, the author's options, presets and scripts.

**What a scene is refused for**

- 3D models, layers tilted in 3D, volumetric light;
- some particle systems: rare operators and initializers, more than one emitter in a system, a delayed or time-limited emitter;
- changed copies of a few built-in effects: tint, pulse, god rays, water ripple;
- text in scripts other than Latin, Cyrillic, Arabic and Chinese, Japanese or Korean, or with letter spacing;
- animated PNG and WebP pictures; camera zoom that is animated or below 1; scripts of the old style;
- pictures that take more memory than the limit allows (`BudgetExceeded`).

**What is left out, and the scene plays without it**

- physics of puppets and things attached to them: marked **Partly works**;
- HDR settings of the glow: the ordinary glow is used;
- particles that should come out at the mouse come out at their usual place;
- a script that changes a running particle system, such as its speed with the music: it keeps the value it started with.

## Videos

- MP4, MKV, WebM, MOV and AVI with H.264, HEVC, VP8, VP9, AV1 and others, with sound, also transparent. On Fedora, HEVC needs
  [the full FFmpeg](install.md#what-the-packages-do).
- H.264, HEVC and AV1 are decoded by the graphics card if it can. The processor takes over when it cannot, and always decodes VP9.
- HDR is shown in the ordinary range of brightness.
- If a video breaks while it plays, its last picture stays until Wallarium has started it again.

## Web wallpapers

**What works:** HTML, CSS, JavaScript, Canvas, WebAssembly and part of WebGL; the wallpaper's options, reaction to music, title and cover of the current track, the mouse; video
and sound files of the page, which start without a click: WebM, MP4 with VP9 or AV1, MP3, Ogg, FLAC and WAV.

**The limits**

- **No internet.** A page sees only its own files, so weather, news and online pictures stay empty.
- **No H.264, HEVC or AAC** inside a page, and most MP4 files use them. Video wallpapers are not affected.
- **Pages with heavy WebGL** run below 60 frames a second. Hexagon New, for example, reaches about 30 on an RTX 4070 SUPER.
- **Only the left mouse button** and movement reach a page: no right click, no wheel, no keyboard.
- **A page forgets** what it has saved for itself, such as a score, when you change the wallpaper or log out. The options you set in Wallarium
  are kept.
- **Unity WebGL** wallpapers are accepted, but have not been confirmed to play.

A page that stands still costs almost nothing, because it sends a frame only when something changes.

## Presets and your own projects

- **A preset** is another wallpaper with other options, so you need that wallpaper too. If the card says **Base wallpaper … missing**, subscribe to the one with
  that number.
- **Your own projects** from the Wallpaper Engine editor are in the library with the others. Add more folders in **Settings → Library**.
- If the base wallpaper of a preset is in a folder of your own, give that folder its Workshop number as a name and press **Rescan**.

## The full list

[x] is supported, [ ] is not. *Partial* names the limits. If a scene needs something that is not supported, it is refused, unless the list says otherwise; a
hidden layer that needs it is only skipped.

### Scene

#### Layers

- [x] Image layers: `.tex` textures (including compressed formats), imported PNG, JPEG, GIF and WebP
  images, animated sprite sheets and animated GIF
  (partial: animated PNG and animated WebP imports are refused)
- [x] A picture of your own in place of the author's fills the layer: what does not fit its shape is
  cropped evenly on both sides (partial: only from a preset)
- [x] Blend modes, alpha, colour, brightness, alignment, visibility
- [x] Composition layers, fullscreen layers and layers that read the scene behind them
  (`copybackground`) (partial: composition groups cannot be nested)
- [x] Groups and parent/child hierarchy: children follow their parent's position, scale, rotation and
  visibility (partial: a particle system can be neither a parent nor a child of another layer, nor a
  member of a composition group)
- [x] Solid-colour layers
- [x] Text layers with the wallpaper's fonts and with system font aliases (similar fonts are
  substituted); left/centre/right and top/centre/bottom alignment, width and row limits, live text
  from SceneScript
  (partial: Latin, Cyrillic, Arabic and CJK only; Arabic mixed with left-to-right text or digits,
  non-zero letter or line spacing, multi-line block alignment, 3D rotation and variable fonts are
  refused)
- [x] Perspective layers that lie flat in the scene
  (partial: a perspective layer with depth, tilted in 3D or with a lit material is refused)
- [x] `shape` layers of type `quad` drawn by their first effect
  (partial: other shapes are refused)
- [x] Video files (MP4) used as textures of image layers: the clip plays in a loop and pauses
  together with the scene
  (partial: the clip's own sound track is not played; a video used as a mask, an effect texture or
  a particle texture is refused)
- [ ] Layers tilted in 3D (rotation about the X or Y axis)

#### Effects

- [x] Built-in effects and the wallpaper's own shaders, translated and compiled in a sandboxed worker
  (partial: modified copies of a few built-in effects, such as tint, pulse, god rays and water ripple,
  are refused)
- [x] Multi-pass effects, effect render targets, effect masks and textures
- [x] Effects that follow the mouse pointer, including the smoothed (delayed) pointer position
- [x] Camera parallax: amount, delay and mouse influence, per-layer parallax depth
- [x] Depth parallax effect (depth map driven by the parallax position)
- [x] Layer colour blend modes (`colorBlendMode`)
  (partial: not on members of a composition group; the scene needs an opaque clear colour)
- [x] Lighting: point, spot and directional lights, ambient and sky light, lit image materials
  (partial: volumetric lights and lights rotated about X or Y are refused)
- [x] Global bloom (partial: the standard bloom only; the HDR bloom settings are ignored)
- [x] Property animations (keyframes) on layers and effect values
  (partial: a few properties, such as an animated particle instance alpha, use their static value
  with a warning)

#### Camera

- [x] Parallax (see Effects)
- [x] Camera shake
- [x] Camera zoom (partial: a zoom below 1 and an animated zoom are refused)
- [ ] Camera paths

#### Audio

- [x] Sound objects in `loop`, `single` and `random` mode, with volume, start-silent and random
  delays
- [x] Sound objects with several files played in order
  (partial: played by the background service; the standalone command-line preview leaves them silent)
- [x] Sound controlled from SceneScript (play, pause, stop, `isPlaying`, volume)
- [x] Audio visualisation: the audio spectrum in shaders (16, 32 and 64 bands, left and right),
  audio-reactive effects, audio data in SceneScript, audio-driven particle emitters
- [x] Analysis of what your computer is playing (the output monitor), never the microphone

#### Particles

Systems:

- [x] Several particle systems per scene, with per-layer overrides: count, rate, lifetime, size,
  speed, alpha, colour, brightness and control point offsets
  (partial: a particle layer with its own parallax depth is refused while camera parallax is on)
- [x] Prewarm (start time), rate limit of one particle per frame
- [x] World-space systems, perspective systems, frame blending on and off
- [x] Sprite sheet animation: `sequence` and `randomframe` modes, sequence speed
- [x] Additive and translucent particle materials, refraction
  (partial: refraction only on flat (orthographic) sprites; custom
  combinations of the particle atlas material are refused)
- [ ] More than one emitter in a single system

Emitters:

- [x] `sphererandom` (distance, directions, sign, speed)
- [x] `boxrandom`
- [x] Audio-driven emission (left, right or stereo, frequency band range, bounds, exponent)
  (partial: not in event children)
- [ ] Emitter delay and duration, random periodic emission

Initializers:

- [x] `lifetimerandom`, `sizerandom`, `alpharandom` (with exponent)
- [x] `colorrandom`, `velocityrandom`, `turbulentvelocityrandom`
- [x] `rotationrandom`, `angularvelocityrandom`
- [x] `mapsequencebetweencontrolpoints` (partial: not on a control point that follows the mouse)
- [ ] Other initializers (for example `positionoffsetrandom`, `mapsequencearoundcontrolpoint`,
  `remapinitialvalue`)

Operators:

- [x] `movement` (gravity, drag), `angularmovement`
- [x] `alphafade`, `alphachange`, `oscillatealpha`
- [x] `sizechange`, `oscillatesize`
- [x] `colorchange`
- [x] `oscillateposition`, `turbulence`
- [x] `controlpointattract` (attraction and repulsion, see control points)
- [x] `vortex` around a control point, including the audio response
  (partial: the ring shape, the kept distance to the center and a control point that follows the
  mouse are refused)
- [ ] Other operators (for example `capvelocity`, `remapvalue`, `maintaindistancetocontrolpoint`)

Renderers:

- [x] `sprite` facing the screen, `upright` or `fixed` along an axis
- [x] `spritetrail` (length, minimum and maximum length)
- [x] `rope` and `ropetrail`
  (partial: `ropetrail` together with turbulence or mouse attraction is refused)

Control points:

- [x] Up to 8 control points with offsets, world-space points
  (partial: an emitter placed on a world-space control point is refused)
- [x] Mouse follow: a control point locked to the pointer drives `controlpointattract`, so
  particles are pulled towards or pushed away from the cursor
  (partial: an emitter placed on a mouse-locked control point keeps emitting at its own origin;
  `controlpointattract` on a fixed control point is refused)
- [ ] Rotated control points

Children:

- [x] Static child systems
- [x] Event children: `eventspawn`, `eventdeath`, `eventfollow` (bursts and continuous emission)
  (partial: children that inherit control points, and static children with a custom probability or
  count, are refused)

#### Puppets

- [x] Puppet mesh and skeleton
- [x] Skeletal animation: several animation layers with rate and blend, loop, mirror and
  play-once clips
- [ ] Attachments (the scene is shown as partially supported)
- [ ] Bone simulation (physics) and inverse kinematics (bones follow only their animation; the
  scene is shown as partially supported)
- [ ] Shape (morph) animations
- [ ] Interactive puppets
- [ ] Puppets on composition layers and on perspective layers

#### 3D models

- [ ] 3D model objects (refused)

#### Scripting and properties

- [x] SceneScript in a sandboxed worker: `init`, `update`, property scripts, user property
  changes, layer API (visibility, transforms, effects, text, `getParent`, creating layers from an
  initial config), texture animations, sound API
- [x] SceneScript cursor events: enter, leave, move, down, up, click
- [x] SceneScript media events: now-playing title, artist, playback state, timeline and cover
  colours (from players that publish MPRIS)
- [x] Scripts in material constants (`constant_script`)
- [ ] Old-style scripts attached directly to an object
- [x] User properties: checkbox, slider, colour, combo, text input, file and directory; conditions
- [x] Presets (wallpapers that reuse another wallpaper with different settings)

#### Input

- [x] Mouse position: parallax, pointer-reading effects, particle control points, SceneScript
  cursor events and clicks on the wallpaper

### Video

- [x] MP4, MKV, WebM, MOV, AVI; H.264, HEVC, VP8, VP9, AV1 and others; looping; sound
- [x] Correct colour (BT.601, BT.709 and BT.2020 SDR, 8 and 10 bit on the GPU, 12 bit on the CPU) and
  aspect ratio, rotated video, interlaced video
- [x] Transparent video (VP8 and VP9 with alpha)
- [x] Hardware decoding through VA-API or Vulkan Video with a software fallback
- [x] HDR (PQ, HLG) shown on an SDR display with tone mapping (10-bit, through the GPU colour
  conversion; with CPU colour conversion it is refused with the reason)
- [ ] HDR output to an HDR display

### Web

- [x] HTML, CSS, JavaScript, Canvas, WebAssembly and part of WebGL in a sandboxed browser
- [x] Wallpaper Engine web API: `wallpaperPropertyListener` (user and general properties, pause),
  audio listener, media listeners (status, properties, thumbnail, playback, timeline)
- [x] Mouse movement and the left button
- [ ] Other mouse buttons, the wheel, the keyboard
- [ ] Storage of the page (`localStorage`, IndexedDB) kept after a change of wallpaper or a new login
- [x] Video and sound files of the page: WebM, MP4 with VP9 or AV1, MP3, Ogg, FLAC, WAV
- [ ] H.264, HEVC and AAC inside a page
- [ ] Network access (pages load only their own files)

### Application

- [ ] Application wallpapers (executables)
