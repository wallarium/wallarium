# Supported features

English | [Русский](ru/features.md)

This page lists which Wallpaper Engine features Wallarium plays. It is a checklist of engine
capabilities, not of individual wallpapers: a wallpaper works when every feature it uses is
supported. When a scene uses something from the unsupported part of the list, Wallarium refuses it
with a reason instead of drawing it wrong; a hidden layer that uses such a feature is skipped with a
warning instead. A few features are ignored rather than refused; the list says so where that is the
case. How a refusal reaches you is described in [compatibility](compatibility.md).

## Feature list

A short overview. Items marked *(partial)* or with a note work with limits;
the exact limits are in [Details](#details).

- [x] Layers
  - [x] Image
  - [x] Composition / Fullscreen
  - [x] Text *(partial)*
  - [x] Solid colour
  - [x] Groups and hierarchy
  - [x] Perspective *(flat only)*
  - [x] Shape *(quad only)*
  - [x] Video textures inside a scene *(no sound)*
- [x] Effects
  - [x] Built-in and authored shaders
  - [x] Mouse position with delay
  - [x] Parallax
  - [x] Depth parallax
  - [x] ColorBlendMode
  - [x] Lighting *(no volumetric lights)*
  - [x] Global bloom *(no HDR settings)*
  - [x] Property animations
- [x] Camera
  - [x] Parallax
  - [x] Shake
  - [x] Zoom
  - [ ] Path
- [x] Audio
  - [x] Loop
  - [x] Random
  - [x] Several files in order
  - [x] Visualization
  - [x] Sound control from SceneScript
- [x] Particle system
  - [x] Renderers (sprite, trail, rope)
  - [x] Emitters *(one per system)*
  - [x] Initializers *(the common ones)*
  - [x] Operators *(the common ones)*
  - [x] Control points
    - [x] Mouse follow (attract and repel)
  - [x] Children
  - [x] Audio response
- [x] Puppet
  - [x] Mesh
  - [x] Skeleton
  - [x] Animation
  - [ ] Attachments
  - [ ] Bone simulation
  - [ ] Shape animations
  - [ ] Interactive
- [ ] 3D model
- [x] SceneScript (with cursor and media events)
- [x] User properties
- [x] Presets
- [x] Video
  - [x] Hardware decoding (VA-API, Vulkan Video on NVIDIA)
  - [x] Transparent video
  - [x] HDR *(tone mapped to SDR)*
- [x] Web *(experimental)*
  - [x] Wallpaper Engine web API
  - [x] Mouse input
  - [ ] Network access
- [ ] Application wallpapers

## Details

How to read the list:

- [x] supported
- [x] supported with limits (partial: the limits)
- [ ] not supported

### Scene

#### Layers

- [x] Image layers: `.tex` textures (including compressed formats), imported PNG, JPEG, GIF and WebP
  images, animated sprite sheets and animated GIF
  (partial: animated PNG and animated WebP imports are refused)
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
  (experimental)
- [x] Wallpaper Engine web API: `wallpaperPropertyListener` (user and general properties, pause),
  audio listener, media listeners (status, properties, thumbnail, playback, timeline)
- [x] Mouse input
- [x] Video and sound files of the page: WebM, MP4 with VP9 or AV1, MP3, Ogg, FLAC, WAV
- [ ] H.264, HEVC and AAC inside a page
- [ ] Network access (pages load only their own files)

### Application

- [ ] Application wallpapers (executables)
