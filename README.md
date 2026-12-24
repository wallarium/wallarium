# Wallarium

English | [Русский](README.ru.md)

**Your Wallpaper Engine library, live on the Linux desktop: scenes, videos and web wallpapers on GNOME, KDE Plasma, Hyprland, Sway and niri, at a fraction of the CPU and memory.**

<p align="center">
  <img src="docs/images/hero.webp" alt="Two Wallpaper Engine scenes rendered by Wallarium: a snowy cabin by a pond, then waves rolling under a purple sunset" width="960">
</p>
<p align="center"><sub>
Rendered by Wallarium: <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=2282120494">Winter Comfy</a> and <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255">Purple Ocean</a>, Steam Workshop wallpapers by their authors.
</sub></p>

Wallarium is a live-wallpaper engine written in Rust on top of wgpu (Vulkan). It plays the
wallpapers you already own in [Wallpaper Engine](https://store.steampowered.com/app/431960/Wallpaper_Engine/)
on Steam, straight from your Steam library, and comes with a picker window and a tray icon.

- **Your desktop, your distribution.** One engine for GNOME, KDE Plasma, Hyprland, Sway, niri and more, with
  ready-made packages for Ubuntu, Debian and Fedora and an archive that also runs on Arch. See
  [Supported systems](#supported-systems).
- **A real picker.** Browse your Workshop subscriptions with animated previews, search, filters and
  compatibility badges. Pick monitors on a map that follows your real layout, tweak the wallpaper's
  own properties and presets, and set its sound.
- **Tray icon.** Pause, resume, stop and start everything without opening a window.
- **Out of your way.** Wallpapers pause on their own under fullscreen windows, when the screen is
  locked and when you are idle. Covered monitors drop to 15 frames/s. On battery you choose: keep
  going, slow down or pause.
- **Sandboxed web wallpapers.** Web wallpapers run in an isolated Chromium (CEF) with no network
  by default and no access to your files. Shaders and scripts from scenes are compiled and run in
  separate sandboxed processes.

> Wallarium 0.1.0 is an early public release. It runs every day on its developer's desktop, but
> expect rough edges: see [Known limitations](#known-limitations).

## Why Wallarium

**It draws the wallpaper its author made.** The fire in [DOOM Visualizer](https://steamcommunity.com/sharedfiles/filedetails/?id=1427088854)
is out in silence and flares up with the music, as in Wallpaper Engine. In Waywallen 0.7.2 it also burns in silence.
linux-wallpaperengine a0ddce5 draws no fire or sparks with the Wallpaper Engine files of 2026-12-24; with the particle shader from
before that update it draws them, in silence too. We measured the response to sound, the pull and push of the mouse and the way sparks
spread on Wallpaper Engine 2.7.3 itself. One difference is left here: under Rip & Tear our fire is thinner than the original's.

![DOOM Visualizer in silence and with music in three players](docs/images/doom.jpg)

**Heavy scenes stay smooth.** The same wallpaper at 2560×1440 on an RTX 4070 SUPER, limit 60 fps, measured on 2026-12-24:

| Frames per second, average (worst second) | Silence | Bfg Division | Rip & Tear |
|---|---:|---:|---:|
| **Wallarium** | **60 (60)** | **57 (49)** | **55 (52)** |
| Waywallen | 17 (17) | 16 (16) | 16 (16) |
| linux-wallpaperengine, earlier particle shader | 5 (5) | 5 (5) | 5 (5) |
| linux-wallpaperengine, current files: no particles drawn | 59 (60) | 59 (60) | 59 (59) |

This costs more: with music Wallarium takes 2.3 times the CPU of Waywallen, 1.8 times its memory and three times the power, for 3.5 times
the frames.

**Light ones cost little.** The two ordinary scenes we measured take 3–4 % of one CPU core and about 145 MiB and are on the screen 0.3 s after
the start. In Waywallen it is 17–18 %, 274–294 MiB and 2.7 s (measured a day earlier on the same computer).

**Your wallpaper stays where it is.** If a new one does not start, the previous one stays and Wallarium says why. A wallpaper that crashes is
started again by itself, and given up with a reason if it keeps crashing. If the desktop itself goes down twice within a minute of the
wallpapers starting (up to four times on Linux kernels older than 6.15), they wait for you at the next login instead of starting.

**One settings file.** Your settings live in `~/.config/wallarium/config.toml`. Edit it in any editor and the service and the open window
follow; `wallarium config check` names the line of a mistake. Copy the file to another computer, and the wallpapers that are in Steam
there too come up the same way.

**It says what it cannot draw.** A wallpaper that needs something Wallarium does not support is refused with the reason; the few features
it ignores instead are [listed](docs/user/features.md).

**Where the others are better.** linux-wallpaperengine opens black_clock slightly faster and is a single program with no service to run.
Waywallen takes wallpapers from sources beyond Steam and sends more frames of black_clock without the 60 fps limit. All numbers,
including the ones we lose: [Performance](#performance) and [benchmarks](docs/user/benchmarks.md).

## Supported systems


| | |
|---|---|
| ![Wallarium on Ubuntu 26.04 with GNOME 50, desktop icons on top of the wallpaper](docs/images/desktop-gnome.jpg) | ![Wallarium on Fedora 44 with KDE Plasma 6.8, desktop icons and panel on top of the wallpaper](docs/images/desktop-kde.jpg) |
| Ubuntu 26.04, GNOME 50, [Abstract Landscape](https://steamcommunity.com/sharedfiles/filedetails/?id=1888636115) | Fedora 44, KDE Plasma 6.8, [Purple Ocean](https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255) |

**Desktops**

| Desktop | Status | Checked on |
|---|---|---|
| **niri** | Supported | Real hardware, every day |
| **GNOME 49, 50, 51** (Wayland) | Supported through the bundled [GNOME Shell extension](docs/user/install.md#gnome) | GNOME 50 on Ubuntu 26.04 in a virtual machine; the extension also passes an automated check with two monitors on 49, 50 and 51 |
| **KDE Plasma 6** (Wayland) | Supported; desktop icons stay visible with the bundled [Wallarium wallpaper type](docs/user/install.md#start-with-your-session) | Plasma 6.8 on Fedora 44 in a virtual machine |
| **Hyprland** | Supported | Hyprland 0.57 in a virtual machine |
| **Sway** | Supported | Sway 1.12 in a virtual machine |
| **labwc** and other wlroots compositors | Supported; covered windows are not detected, only fullscreen ones | labwc 0.20 in a virtual machine |
| Cinnamon, MATE, XFCE (X11) | Experimental | Simulated window managers only |
| macOS | Coming soon | The first build runs on a real Mac; the picker and process handling are still being finished |
| Windows | Not supported | |

GNOME shows its own background in the overview and on the lock screen. While desktop icons are shown on
GNOME, or the Wallarium wallpaper type is chosen on Plasma, the wallpaper does not react to the mouse.

**Distributions** (x86-64)

| Distribution | How to install | Notes |
|---|---|---|
| **Ubuntu 26.04** | [One command](#quick-start) | |
| **Ubuntu 24.04** | [One command](#quick-start) | Its GNOME 46 is too old for the extension; use another desktop |
| **Debian 13** | [One command](#quick-start) | Its GNOME 48 is too old for the extension; use another desktop |
| **Fedora 44** | [One command](#quick-start) | HEVC video needs FFmpeg from RPM Fusion |
| **Arch, CachyOS, EndeavourOS, Manjaro** | [One command](#quick-start) | Checked on Arch |
| Others with glibc 2.39 or newer and systemd | [One command](#quick-start), installs into the home directory | Not tested |

**Graphics:** NVIDIA (the developer's daily machine) and Intel (Arc: 71 of 73 Workshop scenes drew, hardware
video decoding works) are checked on real hardware. AMD should work through Mesa and has not been tested.

If you run Wallarium on something marked "virtual machine" or "not tested",
[tell us how it went](https://github.com/wallarium/wallarium/discussions), good or bad.

## Gallery

All frames below were rendered by Wallarium at 1920×1080 (`wallarium capture`). The wallpapers
belong to their authors; click a name to open its Steam Workshop page.

| | |
|---|---|
| ![Abstract Landscape](docs/images/abstract-landscape.jpg) | ![Winter Comfy](docs/images/winter-comfy.jpg) |
| [Abstract Landscape](https://steamcommunity.com/sharedfiles/filedetails/?id=1888636115) | [Winter Comfy](https://steamcommunity.com/sharedfiles/filedetails/?id=2282120494) |
| ![Foggy Forest](docs/images/foggy-forest.jpg) | ![Loneliness](docs/images/loneliness.jpg) |
| [Foggy Forest](https://steamcommunity.com/sharedfiles/filedetails/?id=2142532648) | [Loneliness](https://steamcommunity.com/sharedfiles/filedetails/?id=2275426628) |

<p align="center"><img src="docs/images/picker.webp" alt="The Wallarium picker: Workshop catalog, preview and monitor map" width="960"></p>
<p align="center"><sub>The picker: your Workshop library, a preview with the wallpaper's properties, and a map of your monitors.</sub></p>

## Quick start

You need Wallpaper Engine in your Steam library (it is a Windows app, but Steam downloads it and your
Workshop subscriptions on Linux too) and one of the [supported desktops](#supported-systems).

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

On Ubuntu, Debian, Fedora, Arch and systems based on them this adds the signed Wallarium repository and
installs the packages, so **new versions arrive with the updates of your system**. On other distributions,
or without root, it installs the release archive into your home directory; the same command updates it. The
script first shows what it is going to do, and asks whether you want web wallpapers (a browser runtime,
120 MB more to download).

Without `curl`, as on a fresh Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`.
The repository is signed with the key `not created yet`<!-- key fingerprint -->; the script shows the same
fingerprint before it adds the key.
To read the script first, or to install the files by hand, see
[the installation guide](docs/user/install.md#one-command).

**Then:**

1. Installed from your desktop session, the wallpaper service is running already; otherwise start it there:
   `wallarium-session start`. On GNOME, first log out and in, then
   [switch on the extension](docs/user/install.md#gnome).
2. Open **Wallarium** from your application menu (or run `wallarium-picker`). A short setup
   wizard finds your Steam library and the Wallpaper Engine assets, and offers a few wallpapers
   that are known to work.
3. Pick a wallpaper, pick a monitor, press **Apply**.
4. Make it start with your session: see [Autostart](docs/user/install.md#start-with-your-session).

Full instructions, including the optional web-wallpaper runtime and uninstalling:
[docs/user/install.md](docs/user/install.md).

## Requirements

- **Linux on x86-64** with **glibc 2.39 or newer** and a Vulkan driver (Mesa for Intel and AMD, or the
  NVIDIA driver).
- A [supported desktop](#supported-systems): a Wayland compositor with layer-shell, or GNOME 49 or newer
  with the bundled extension.
- **systemd** user session (the engine runs as a user service).
- **FFmpeg** (`ffmpeg`, `ffprobe`) for video wallpapers and scene sound; hardware
  video decoding works with FFmpeg 6 to 9;
  **PulseAudio** or **PipeWire** (with its PulseAudio server) for sound.
- **bubblewrap** for the sandbox of web wallpapers.
- **Wallpaper Engine on Steam.** Wallarium reads your Workshop subscriptions and the shared
  `assets` folder of Wallpaper Engine; many scenes need it.
- Web wallpapers additionally need the **CEF 158** browser runtime and a distribution with merged
  `/usr` (Arch, Fedora, Debian 12+, Ubuntu and most current distributions). On Ubuntu 24.04 and 26.04
  an installation from the archive starts them only after you
  [add an AppArmor profile](docs/user/install.md#web-wallpapers-on-ubuntu); the deb package brings its own.
- The tray icon needs a panel that shows StatusNotifierItem icons (Waybar, KDE, DankMaterialShell
  and similar).

## What works

| Wallpaper type | Status |
|---|---|
| **Scene** | Supported. Images, effects and authored shaders, particles, text, puppet animation, lighting, camera parallax, sound and audio-reactive effects, user properties and presets, SceneScript. Particles include trails, ropes and cursor-reactive effects (particles pulled towards or pushed away from the mouse). Not every scene works yet: unsupported features are refused with a clear reason instead of drawing garbage. Full list: [supported features](docs/user/features.md). |
| **Video** | Supported. Hardware decoding through VA-API or Vulkan Video with a CPU fallback, looping, sound. HDR and high-bit-depth video are limited. |
| **Web** | **Experimental.** HTML, CSS, JavaScript, Canvas and part of WebGL in a sandboxed browser, with properties, audio visualizers and mouse input. Slower than the other two types (see [Performance](#performance)). |
| **Application** | **Not supported.** Wallarium never runs executables shipped inside wallpapers. Unity WebGL builds are treated as Web wallpapers. |

The picker marks application wallpapers and presets without their base wallpaper as **Not supported**.
When the engine finds an unsupported feature while checking a scene, the picker marks it the same
way, shows why and disables **Apply**. If you press **Apply** before the check finishes and the
engine refuses the scene, the previous wallpaper stays in place and the picker shows the reason.
In the latest check of the developer's own library, 71 of 73 scenes loaded and drew. See
[supported features](docs/user/features.md) and [compatibility](docs/user/compatibility.md).

Desktops, distributions and graphics cards: [Supported systems](#supported-systems).

## Performance

![The same five wallpapers in three players](docs/images/comparison.jpg)

Wallarium (build c5393f25, on the way from 0.1.0 to the next version) was measured on 2026-12-24, the newest
[Waywallen](https://github.com/waywallen/waywallen) (0.7.2, Wallpaper Engine plugin 0.4.3) and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) (git a0ddce5) on 2026-12-23: two scenes, one 4K video and two
web pages, limited to 60 fps, on an RTX 4070 SUPER with a 180 Hz monitor. Waywallen was run again on one scene on the 24th to
check that the days compare: CPU and board power were within 5 %, memory, frames and start the same.

**Wallarium is ahead of Waywallen in start time and memory on all five wallpapers**, and level with it on much of
the rest. linux-wallpaperengine opens black_clock faster, but costs more on nearly everything else.

| One monitor, warm caches | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| First picture: scenes / video, s | **0.3 / 0.6** | 2.7 / 2.6 | 0.5 / 0.8 |
| First picture: black_clock / Hexagon New, s | 0.8 / **2.1** | 3.1 / 4.6 | **0.7** / black screen |
| Memory: scenes / video, MiB | **142–146 / 235** | 274–294 / 309 | 227–233 / 430 |
| Memory: black_clock / Hexagon New, MiB | **594 / 592** | 703 / 691 | 735 / black screen |
| CPU: scenes / video, % of a core | **3–4** / 2 | 17–18 / 3 | 24–29 / 23 |

**Level**

- **Hexagon New against Waywallen:** power (+46–54 and +47 W over idle), CPU (123 and 124 % of a core) and frames (29–30 and 31 a second).
- **Different frames of black_clock:** 39 a second in Wallarium and Waywallen; Waywallen sends 50 and Wallarium 39, because it sends one only
  when the page changes.
- **Power for the two scenes** against Waywallen: +8–9 W each on Abstract Landscape, +5–6 and +5–8 W on Knight.

**Behind**

- **Power for the video and black_clock:** +5 W and +13 W over idle against +2 W and +10 W in Waywallen. The idle differed between the two
  days, and when the new build and 0.1.0 ran black_clock in turns, their power differed by less than the spread of the runs; see the
  [benchmarks](docs/user/benchmarks.md#board-power-the-build-or-the-evening).
- **black_clock appears later** than in linux-wallpaperengine: 0.80 s against 0.70–0.75 s.
- **Without the 60 fps limit** Waywallen sends more frames of black_clock: 162 a second against 112–113.
- **niri works slightly harder** with Wallarium than with Waywallen on the two scenes: 4.4–4.9 % of a core against 3.5–3.9 %.

**linux-wallpaperengine draws both scenes incorrectly**, so its numbers there are for less work:

- **Abstract Landscape** keeps one colour. The scene is made to cycle through all of them, which changes the whole picture all the
  time; in linux-wallpaperengine only a few highlights and specks of dust move, about 1 % of the pixels.
- **Knight** has no readable clock: it is drawn tiny at the bottom, lost among the flowers, instead of at the top.
- **Hexagon New** is a black screen.

Even so, on a real monitor Wallarium runs these scenes with less than two thirds of its memory and about an eighth of its CPU load.
Only the power for Abstract Landscape is higher: +8–9 W against +7 W, for the full colour cycle.
linux-wallpaperengine also redraws the 30 fps video 60 times a second, which is extra work. The video in all three
matches the file.

**Two monitors** were tested on virtual outputs only: no real second screen was driven, so take those numbers as a guide.
Scenes added the least power in Wallarium there too; Hexagon New ran at 25–30 fps in Wallarium and 30 in Waywallen, and at 21–31 and 30
next to a scene on the other monitor, with overlapping ranges.

All numbers and the method: [docs/user/benchmarks.md](docs/user/benchmarks.md).

## Comparison

- **[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine)** is the pioneer and the reference Wallarium
  learned the formats from: one command-line program that also runs on X11. It opens black_clock fastest and has no window,
  tray or service of its own.
- **[Waywallen](https://github.com/waywallen/waywallen)** is a wallpaper manager with its own window and sources beyond Steam;
  Wallpaper Engine support is a plugin.
  Two differences we came across in version 0.7.2: the sparks along the sword in
  [this scene](https://steamcommunity.com/sharedfiles/filedetails/?id=946001349) do not appear (nor do they in
  linux-wallpaperengine); and in niri, with the `place-within-backdrop` rule that keeps the wallpaper visible in the
  overview, the wallpaper does not get the mouse. Wallarium draws the sparks and gets the mouse with that rule too.
- **Wallarium** starts sooner than Waywallen and, on the five wallpapers above, takes less memory than both. It comes with a picker, a tray,
  a service that restores your wallpapers, and power policies.

## Known limitations

- **Web wallpapers are experimental.** Pages with heavy canvas or WebGL effects can be very slow.
  Identical web wallpapers on several monitors share one browser, so on monitors of the same size
  and scale the cursor and hover effects over one monitor also appear on the other; switching the
  shared process off gives each monitor its own browser at the cost of more CPU and memory.
- **Not every scene works.** Some particle operators and shader features, 3D-tilted layers and 3D models
  are still missing; a video inside a scene plays without its sound.
  If the engine detects an unsupported feature during the scene load check, the picker marks the
  scene as **Not supported** and shows the reason before you apply it; a scene with puppet physics
  is marked **Partially supported** and names what is not played. See
  [supported features](docs/user/features.md).
- **Application wallpapers** (executables) are not supported and will not be.
- **GNOME needs an extension.** It comes with Wallarium and needs GNOME 49 or newer. GNOME, KDE
  Plasma, Hyprland, Sway and labwc were tested in a virtual machine only; niri is the only desktop
  tested every day.
- **Upgrades start clean.** A new version does not carry over the previous version's saved state if
  its format changed: the old file is kept aside as `*.old-v<N>` and you pick your wallpapers again.
- **Rare service crashes on shutdown or resume** are known and under investigation; the service
  restarts itself after a crash.
- **x86-64 Linux only** for now. macOS support is coming soon (see [supported systems](#supported-systems)); Windows is not supported.

More symptoms and fixes: [docs/user/troubleshooting.md](docs/user/troubleshooting.md).

## Documentation

- [Installation](docs/user/install.md): one command, packages, release archive, web runtime, autostart, updates, uninstall.
- [Usage](docs/user/usage.md): the picker, the tray and the command line.
- [The control socket](docs/user/control-socket.md): for programs that follow or control the wallpaper.
- [Configuration](docs/user/configuration.md): frame rate, power policies, sound, where files live.
- [Supported features](docs/user/features.md): a checklist of the scene, video and web features.
- [Compatibility](docs/user/compatibility.md): what plays and what does not.
- [Troubleshooting](docs/user/troubleshooting.md): logs and common problems.
- [Benchmarks](docs/user/benchmarks.md): all measurements against other players and the method.

The [docs/](docs/README.md) folder also holds the design documents the project is built against
(in Russian).

## Building from source

You need `git`, a C compiler, Python 3.11+, [rustup](https://rustup.rs), and the development
files of PulseAudio, fontconfig and FFmpeg (`libpulse-dev`, `libfontconfig-dev`, `libavformat-dev`,
`libavcodec-dev`, `libavutil-dev` on Debian and Ubuntu; included in the regular packages on Arch).
Hardware decoding on NVIDIA also needs the Vulkan headers at build time (`vulkan-headers` on Arch,
`libvulkan-dev` on Debian and Ubuntu) and FFmpeg 9. The Rust version is pinned in `rust-toolchain.toml`;
`tools/bootstrap` installs it together with local copies of CMake and Ninja under `.local/` (it
does not touch system packages), and `tools/dev` puts them on `PATH`.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium
tools/bootstrap
tools/dev cargo build --release --locked --workspace --bins
```

This builds `wallarium` (engine and service), its helper processes, `wallarium-picker` and
`wallarium-tray` in `target/release/`. To install that build as your user service and add the
picker and tray to the application menu, see
[Installing a source build](docs/user/install.md#installing-a-source-build).

Try a wallpaper without installing anything:

```sh
W=~/.local/share/Steam/steamapps/workshop/content/431960/1888636115
A=~/.local/share/Steam/steamapps/common/wallpaper_engine/assets
target/release/wallarium preview "$W" --assets "$A" \
  --shader-worker "$PWD/target/release/wlr-shader-worker" \
  --script-worker "$PWD/target/release/wlr-script-worker"
```

A video wallpaper decodes on the GPU only with the decode helper of the build, otherwise
on the CPU: add `--video-hwdec "$PWD/target/release/wlr-video-hwdec"`. An installed service takes
the helper from its installation.

Checks used by the project:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo nextest run --workspace --all-features --locked
```

## License

Wallarium is free software, licensed under the **GNU General Public License v3.0 or later**
(GPL-3.0-or-later), see [LICENSE](LICENSE). Bundled third-party components keep their own
licenses, listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

**Disclaimer.** Wallarium is an independent project. It is not affiliated with, endorsed by or
connected to Wallpaper Engine, its developers, or Valve Corporation. "Wallpaper Engine" and "Steam"
are trademarks of their respective owners. Wallarium ships no wallpapers and no Wallpaper Engine
files: it plays the wallpapers from your own Steam library, which you obtain through Steam under
its terms. The wallpapers shown in this README belong to their authors.

## Acknowledgements

- [Almamu/linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine): most of what
  Wallarium knows about the Wallpaper Engine file formats, shaders and effects comes from studying
  this project. Thank you.
- The authors of the Workshop wallpapers shown here, and everyone who publishes wallpapers on the
  Steam Workshop.
- [wgpu](https://wgpu.rs), [CEF](https://bitbucket.org/chromiumembedded/cef), [FFmpeg](https://ffmpeg.org),
  [Slint](https://slint.dev) and the many Rust crates Wallarium is built on.
