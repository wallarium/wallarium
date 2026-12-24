# Compatibility

English | [Русский](ru/compatibility.md)

Wallarium plays Wallpaper Engine projects of three types: **Scene**, **Video** and **Web**.
**Application** wallpapers are not supported. The type comes from the project's metadata, and
anything Wallarium cannot play is refused with a reason instead of being drawn wrong.

The full checklist of supported scene, video and web features is on
[supported features](features.md).

## How a refusal reaches you

The picker marks application wallpapers, projects of an unknown type and presets whose base wallpaper
is missing as **Not supported** as soon as it reads their metadata. For scenes, videos and web
wallpapers, it asks the engine to check the selected wallpaper right away and the rest of the library
in the background. You can turn off **Check all wallpapers in advance** in **Settings** → **Library**.
The picker remembers the result until the project changes or the engine is updated.

The engine checks a scene by loading it in a separate process without using the GPU. If it finds
an unsupported feature, the card gets a **Not supported** badge. Hover over the card or open the
details panel to see the reason. The **Apply** button is disabled and reads **Not supported by the
engine**. If the scene loads, the details panel shows **Supported by the engine**.

A scene can still fail when you apply it if the check is still running, reaches its 10-second
deadline or could not run because the service was busy or stopped. The same can happen if the
project changes after the check or if a problem arises while preparing to render on the GPU. Your
previous wallpaper stays in place and the picker shows **Wallpaper “…” was not applied**. Open
**Details** under that message to see the engine's reason (for example, `particle operator capvelocity`).
The same reason appears in the service log (`journalctl --user -u wallarium.service -b`), and
`wallarium preview` prints it in the terminal.

In the latest check of the developer's library, 71 of its 73 scenes loaded and drew. Of the other two,
one has more script code than the limit allows, and the script of the other calls a function Wallarium
does not have. Loading proves that nothing is refused, not that every frame
matches Wallpaper Engine.

## Scene

Supported, in short (details and limits: [supported features](features.md)):

- packages (`scene.pkg`) and textures (`.tex`), image layers, blend modes, compositions and
  groups, flat perspective layers and `shape` quads;
- the built-in effects and the wallpaper's own shaders, compiled in a sandboxed worker;
- particle systems with the common emitters, initializers, operators and renderers, including
  `upright` sprites, trails and ropes, and particles that are pulled towards or pushed away from
  the mouse cursor;
- text layers with fonts, including system font aliases;
- puppet (skeletal) animation, lighting, camera shake, parallax and zoom;
- sound objects, including several files played in order, and audio-reactive effects;
- property animation, user properties and presets;
- SceneScript, run in a sandboxed worker;
- mouse input (parallax, cursor effects, particles, clicks on the wallpaper).

Refused (the reason names the feature):

- some particle setups: uncommon operators and initializers, more than one
  emitter in a system, emitter delay and duration, refraction on perspective sprites, certain atlas combinations, child systems that inherit control points;
- some shader features of individual wallpapers, and modified copies of a few built-in effects;
- perspective layers with depth or tilted in 3D, layers rotated about the X or Y axis, shapes other
  than `quad`;
- 3D model objects;
- volumetric lights;
- camera zoom below 1 and animated camera zoom;
- text in scripts other than Latin, Cyrillic, Arabic and CJK, Arabic mixed with left-to-right text,
  non-zero letter or line spacing, variable fonts;
- animated PNG and WebP images;
- scripts attached directly to an object (the old style).

Shown as partially supported (the picker names what is not played):

- puppet attachments, bone simulation (physics) and inverse kinematics: bones follow only their
  animation.

Ignored without a refusal (the scene plays, but differs from Wallpaper Engine):

- the HDR bloom settings (the standard bloom is used);
- a particle emitter placed on a control point that follows the mouse emits from its own origin;
- a script that changes a particle system's instance settings while the scene plays, for example its
  playback rate with the music: the system keeps the value the scene starts with.

Very large scenes can exceed the engine's memory budget for decoded textures and are refused with
`BudgetExceeded`; a hidden layer over the budget is skipped with a warning instead.

## Video

- The containers and codecs found on the Workshop (MP4, MKV, WebM, MOV, AVI; H.264, HEVC, VP8,
  VP9, AV1 and others), looping, sound, correct colour and aspect ratio, transparent video.
- Hardware decoding through VA-API (Intel, AMD) or Vulkan Video (NVIDIA): H.264, HEVC and AV1 in
  8 and 10 bit stay on the GPU without a copy; VP9 and other codecs are decoded on the CPU, which also takes over seamlessly
  when the GPU cannot decode the stream.
- HDR video (PQ, HLG) is shown on SDR displays with tone mapping; 10-bit video is converted on the
  GPU, 12-bit SDR video on the CPU; an unsupported format is refused with its name.
- A video that stalls or breaks mid-play keeps its last good frame on screen while the service
  restarts it.

## Web (experimental)

- HTML, CSS, JavaScript, Canvas, WebAssembly and part of WebGL in a sandboxed CEF 158 browser.
- The Wallpaper Engine web API: properties, audio visualizer data, pause notifications, mouse
  input.
- Video and sound files of the page: WebM with VP8, VP9 or AV1, MP4 with VP9 or AV1, and MP3, Ogg,
  FLAC and WAV. The browser has no H.264, HEVC or AAC, so most MP4 files do not play inside a web
  wallpaper; video wallpapers are not affected.
- No network access: pages load only their own files.
- Identical web wallpapers on several monitors share one browser; with the shared process off, each
  monitor runs its own (see [configuration](configuration.md#shared-process)). A page gets a new frame only when its picture changes, up to
  the frame limit; pages with heavy canvas or WebGL effects can drop to a few frames per second.
- Unity WebGL builds are accepted as web wallpapers but have not been confirmed on a live desktop.
- Needs the CEF runtime: see [install](install.md#web-wallpapers-the-cef-runtime).

## Application

Wallpapers that ship an executable (`.exe`) are recognised and refused. Wallarium does not run
programs from wallpapers, and there are no plans to; none of the other Linux players supports them
either.

## Presets and your own projects

- Presets (wallpapers that reuse another wallpaper with different settings) work when the base
  wallpaper is installed; the picker finds it automatically. If the base wallpaper is not in Steam
  but in your own folder or in "my projects", name its folder by its Workshop number
  and press **Rescan** (Settings, Library).
- Projects you made in the Wallpaper Engine editor ("my projects") and folders you add in
  Settings, Library, appear in the catalog next to the Workshop subscriptions.

## Differences from Wallpaper Engine on Windows

The goal is that imported wallpapers look and behave as they do in Wallpaper Engine on Windows. When
something looks different, please report it with the Workshop ID (see
[troubleshooting](troubleshooting.md#reporting-a-problem)). Wallarium deliberately does not copy
known bugs of other players.
