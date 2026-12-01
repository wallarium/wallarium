# Compatibility

English | [Русский](ru/compatibility.md)

Wallarium plays Wallpaper Engine projects of three types: **Scene**, **Video** and **Web**.
**Application** wallpapers are not supported. The type comes from the project's metadata, and
anything Wallarium cannot play is refused with a reason instead of being drawn wrong.

Before you apply a wallpaper, the picker asks the engine and marks the card **Supported by the
engine**, **Partially supported** or **Not supported by the engine** with the reason. In the
developer's library of 128 Workshop items (scenes, videos and web pages), 105 played in the last full
compatibility run; most of the rest stop on one missing feature listed below.

## Scene

Supported:

- packages (`scene.pkg`) and textures (`.tex`), image layers, blend modes, compositions and
  groups;
- the built-in effects and the wallpaper's own shaders, compiled in a sandboxed worker;
- particle systems with the common emitters, initializers, operators and renderers;
- text layers with fonts, including system font aliases;
- puppet (skeletal) animation, models, lighting, the camera and parallax;
- sound objects and audio-reactive effects;
- property animation, user properties and presets;
- SceneScript, run in a sandboxed worker;
- mouse input (parallax, cursor effects, clicks on the wallpaper).

Not supported yet (the picker names the feature):

- some particle modes (refraction on perspective sprites, `upright` sprites, certain atlas
  combinations);
- some shader features of individual wallpapers;
- perspective image layers and `shape` layers;
- video files used as textures inside a scene;
- sound objects that play several files in a sequence;
- text that is not valid UTF-8.

Very large scenes can exceed the engine's memory budget for decoded textures and are refused with
`BudgetExceeded`.

## Video

- The containers and codecs found on the Workshop (MP4, MKV, WebM, MOV, AVI; H.264, HEVC, VP8,
  VP9, AV1 and others), looping, sound, correct colour and aspect ratio, transparent video.
- Hardware decoding through VA-API (H.264 frames go straight to the GPU without a copy); the CPU
  takes over seamlessly when the GPU cannot decode the stream.
- HDR and high-bit-depth video are limited; an unsupported format is refused with its name.
- A video that stalls or breaks mid-play keeps its last good frame on screen while the service
  restarts it.

## Web (experimental)

- HTML, CSS, JavaScript, Canvas, WebAssembly and part of WebGL in a sandboxed CEF 135 browser.
- The Wallpaper Engine web API: properties, audio visualizer data, pause notifications, mouse
  input.
- No network access: pages load only their own files.
- Each monitor runs its own browser; frame rate is lower than in Wallpaper Engine (about 20
  frames/s for a light page), and WebGL-heavy pages can drop to a few frames per second.
- Unity WebGL builds are accepted as web wallpapers but have not been confirmed on a live desktop.
- Needs the CEF runtime: see [install](install.md#web-wallpapers-the-cef-runtime).

## Application

Wallpapers that ship an executable (`.exe`) are recognised and refused. Wallarium does not run
programs from wallpapers, and there are no plans to; none of the other Linux players supports them
either.

## Presets and your own projects

- Presets (wallpapers that reuse another wallpaper with different settings) work when the base
  wallpaper is installed; the picker finds it automatically.
- Projects you made in the Wallpaper Engine editor ("my projects") and folders you add in
  Settings, Library, appear in the catalog next to the Workshop subscriptions.

## Differences from Wallpaper Engine on Windows

The goal is that imported wallpapers look and behave as they do in Wallpaper Engine on Windows. When
something looks different, please report it with the Workshop ID (see
[troubleshooting](troubleshooting.md#reporting-a-problem)). Wallarium deliberately does not copy
known bugs of other players.
