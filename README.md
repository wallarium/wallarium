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

- **Light on resources.** A 4K H.264 video across two monitors costs **8.5 % of one CPU core and
  108 MiB**, against 64 % and about 500 MiB for linux-wallpaperengine on the same machine. Scenes use
  about **half the CPU of Waywallen**. See [Performance](#performance), including where Wallarium loses.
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
| **Ubuntu 26.04** | deb package or archive | |
| **Ubuntu 24.04** | deb package or archive | Its GNOME 46 is too old for the extension; use another desktop |
| **Debian 13** | deb package or archive | Its GNOME 48 is too old for the extension; use another desktop |
| **Fedora 44** | rpm package or archive | HEVC video needs FFmpeg from RPM Fusion |
| **Arch, CachyOS, EndeavourOS, Manjaro** | [Package recipe](docs/user/install.md#arch-linux-aur) or archive | |
| Others with glibc 2.39 or newer and systemd | Archive | Not tested |

**Graphics:** NVIDIA (the developer's daily machine) and Intel (Arc: 70 of 73 Workshop scenes drew, hardware
video decoding works) are checked on real hardware. AMD should work through Mesa and has not been tested.

If you run Wallarium on something marked "virtual machine" or "not tested",
[tell us how it went](https://github.com/wallarium/wallarium/issues), good or bad.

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

**Ubuntu, Debian, Fedora.** Download the `wallarium` package for your distribution from the
[latest release](https://github.com/wallarium/wallarium/releases/latest) into an empty folder, together
with `wallarium-cef135` if you want web wallpapers, and install them from there:

```sh
sudo apt install ./wallarium*.deb     # Ubuntu 24.04, 26.04, Debian 13
sudo dnf install ./wallarium*.rpm     # Fedora 44
```

**Arch Linux and derivatives.** The packages are not in the AUR yet; until they are, build the
prebuilt-binary package from its recipe in this repository:

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si   # prebuilt release
```

`packaging/aur/wallarium-git` builds the latest `main` from source instead. Web wallpapers additionally need
`wallarium-cef135-bin` (the CEF browser runtime).

**Any of them, without root.** The archive from the same release installs into your home directory. On
Ubuntu, web wallpapers then need [one more step](docs/user/install.md#web-wallpapers-on-ubuntu).

```sh
tar --zstd -xf wallarium-0.1.0-x86_64-linux.tar.zst
cd wallarium-0.1.0-x86_64-linux
./install.sh
```

**Then:**

1. Start the service from your graphical session: `wallarium-session start` (`install.sh` does it for you
   on Wayland). On GNOME, first log out and in, then [switch on the extension](docs/user/install.md#gnome).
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
- Web wallpapers additionally need the **CEF 135** browser runtime and a distribution with merged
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
In the latest check of the developer's own library, 68 of 70 scenes loaded and drew. See
[supported features](docs/user/features.md) and [compatibility](docs/user/compatibility.md).

Desktops, distributions and graphics cards: [Supported systems](#supported-systems).

## Performance

Measured on 2026-12-01 against [Waywallen](https://github.com/waywallen/waywallen) 0.6.1 and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) (git a0ddce5), on the same
laptop, same wallpapers, same frame-rate limits.

Each cell is **Wallarium / Waywallen / linux-wallpaperengine**, the range over two runs. Lower is better
for CPU, memory and GPU; frames/s should match the content (30 for scenes and web, the source rate for video).
"n/s" — the player showed no picture for this wallpaper.

| Wallpaper | Monitors | CPU, % of one core | PSS, MiB | GPU busy, % | Frames/s per output | niri CPU, % of one core |
|---|---:|---:|---:|---:|---:|---:|
| Abstract Landscape (scene)¹ | 1 | 4.4–4.8 / 10.0–12.1 / 2.6 | 85 / 80–98 / 159–160 | 13 / 17–20 / 39–40 | 30 / 30 / 30 | 9.7–10.5 / 8.5–8.7 / 10.4–10.9 |
| Abstract Landscape (scene)¹ | 2 | 5.7–6.3 / 10.0–11.6 / 3.1–3.2 | 87–88 / 80–98 / 160 | 17–18 / 21 / 44 | 30 / 30 / 30 | 10.8–11.2 / 8.5–8.7 / 11.9–12.4 |
| Winter Comfy (scene)³ | 1 | 4.1–4.4 / 10.0–10.6 / 2.8–4.0 | 73–74 / 80–97 / 165 | 10 / 11 / 30–31 | 30 / 30 / 30 | 10.2–10.4 / 8.1–8.5 / 10.9–13.5 |
| Winter Comfy (scene)³ | 2 | 5.3–5.6 / 10.2–13.1 / 3.5–3.6 | 75–77 / 80–97 / 166–170 | 13 / 13–15 / 40–41 | 30 / 30 / 30 | 10.2–10.9 / 8.0–8.4 / 11.1–11.8 |
| Animated Forest Snow (video, 4K H.264, 30 fps) | 1 | 6.9–7.1 / 7.7–8.8 / 28.0–40.0 | 108–109 / 112–117 / 205–388 | 12–13 / 15 / 44–51 | 30 / 30 / 56–59² | 9.7–10.3 / 8.9–9.3 / 15.3–16.1 |
| Animated Forest Snow (video, 4K H.264, 30 fps) | 2 | 8.5 / 8.4–9.0 / 64.3–64.6 | 108 / 112–118 / 434–519 | 14–16 / 18–19 / 69–70 | 30 / 30 / 58–59² | 9.6–9.7 / 7.8–8.8 / 18.1–18.2 |
| Floating In Space (video, 1080p H.264, 24 fps) | 1 | 4.5–4.8 / 7.5–8.0 / 13.1–13.2 | 94–95 / 104 / 356–361 | 7 / 6 / 26–28 | 24 / 24 / 58² | 9.1–9.2 / 8.7–8.8 / 16.0–16.3 |
| Floating In Space (video, 1080p H.264, 24 fps) | 2 | 5.1–5.5 / 8.0–9.3 / 22.7–24.5 | 95 / 103–104 / 565–566 | 8 / 7–9 / 45–46 | 24 / 24 / 57–59² | 8.9–9.4 / 7.4–8.0 / 15.0 |
| black_clock (web) | 1 | 16.1–17.9 / 16.4–18.9 / 39.5–41.7 | 492–496 / 397–415 / 597–601 | 25–26 / 24–25 / 14 | 20 / 29 / 25–27 | 6.2–6.6 / 7.8–8.1 / 10.5–10.7 |
| black_clock (web) | 2 | 33.0–34.9 / 18.4–18.7 / 66.1–66.9 | 707–708 / 394–408 / 889–900 | 32–34 / 26–27 / 18–19 | 20–21 / 29 / 16–18 | 7.6–7.9 / 7.9–8.2 / 9.0–9.4 |
| Hexagon New (web, Canvas 2D) | 1 | 35.1–42.5 / 32.5–34.0 / n/s | 487–488 / 370–374 / n/s | 95 / 94–95 / n/s | 3–4 / 11 / n/s | 4.0–4.5 / 5.9–6.4 / n/s |
| Hexagon New (web, Canvas 2D) | 2 | 28.3–44.7 / 31.1–33.1 / n/s | 680–683 / 360–368 / n/s | 93 / 94 / n/s | 1 / 11 / n/s | 3.8 / 5.9–6.1 / n/s |

¹ linux-wallpaperengine does not run this scene's colour cycle, so it does less work here than the other two.
² linux-wallpaperengine redraws video at its 60 fps cap instead of the source rate.
³ linux-wallpaperengine renders this scene incompletely (no lighting, no water motion), so it does less work here than the other two.

Application wallpapers are not in the table: none of the three players supports them.

**Where Wallarium loses.** Web is its weak spot: on two monitors black_clock uses about 1.8× the CPU
and memory of Waywallen, because in the measured version each monitor got its own sandboxed browser
([#1](https://github.com/wallarium/wallarium/issues/1)). Identical web wallpapers now share one
browser; these rows have not been measured again yet. On the GPU-heavy Hexagon New it shows
1–4 frames/s against Waywallen's 11 ([#2](https://github.com/wallarium/wallarium/issues/2)).
On scenes linux-wallpaperengine uses less CPU (but 2–3× more GPU and about twice the memory).

Two columns need a note. black_clock's ~20 frames/s is not a slowdown: the page animates for only
about half of every second, and Wallarium sends a frame only when the picture changes, while Waywallen
sends one on every tick. The niri column is not like for like either: Waywallen does not draw on the
layer niri uses for wallpapers, so niri does less work for it.

<details>
<summary>How it was measured</summary>

- Laptop with Intel Core Ultra 9 285H, integrated Intel Arc graphics (Mesa 26.3.1), 32 GB RAM, Linux 7.3, niri 26.04; on AC power, `performance` power profile.
- Monitors: built-in 2880×1800 @ 120 Hz, scale 1.25, and external 2560×1440 @ 144 Hz, scale 1. "1 monitor" draws only on the built-in panel; the external one stays on with an empty desktop.
- Each player ran the way it ships: Wallarium's service with one shared process for the same wallpaper on two monitors, Waywallen 0.6.1 with its Wallpaper Engine plugin 0.3.4, linux-wallpaperengine (git a0ddce5) with one `--screen-root` per monitor. Sound off everywhere; 30 fps limit for scenes and web, 60 for video.
- Runs alternate A,B,C,C,B,A per wallpaper and monitor setup; each run is 10 s warm-up and 30 s measured, sampled once a second. A screenshot before and after every run confirms a moving, non-empty picture.
- CPU is the whole process tree, browser processes included, from its cgroup; memory is the median PSS; GPU is the player's own busy time on the render and video engines (DRM fdinfo); frames/s are new buffers sent to the compositor per monitor; niri is measured separately and never added in.
- Short windows, two runs per player: treat differences of a few percent as noise.

</details>

## Comparison

All three projects let Linux users enjoy Wallpaper Engine content, and Wallarium would not exist
without the work that went into the other two.

- **[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine)** is the pioneer: a
  command-line player in C++/OpenGL that also runs on X11 and wherever its window can be placed. It
  is the reference Wallarium learned the Wallpaper Engine formats from. Compared with it, Wallarium
  adds a picker, a tray, a background service with saved assignments and power policies, sandboxes,
  and uses much less memory and GPU time; linux-wallpaperengine is lighter on CPU for scenes.
- **[Waywallen](https://github.com/waywallen/waywallen)** is a wallpaper manager with its own GUI,
  several wallpaper sources beyond Steam and GNOME and KDE integrations. Its Wallpaper Engine
  support comes through a plugin. It is currently ahead of Wallarium on web wallpapers; Wallarium uses
  about half its CPU on scenes and less on video.

Pick the one that suits your desktop; the numbers above should help.

## Known limitations

- **Web wallpapers are experimental.** Pages with heavy canvas or WebGL effects can be very slow.
  Identical web wallpapers on several monitors share one browser, so on monitors of the same size
  and scale the cursor and hover effects over one monitor also appear on the other; switching the
  shared process off gives each monitor its own browser at the cost of more CPU and memory.
- **Not every scene works.** Some particle operators, shader features, 3D-tilted layers, 3D models
  and video textures inside scenes are still missing.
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

- [Installation](docs/user/install.md): release archive, AUR, deb and rpm, web runtime, autostart, uninstall.
- [Usage](docs/user/usage.md): the picker, the tray and the command line.
- [Configuration](docs/user/configuration.md): frame rate, power policies, sound, where files live.
- [Supported features](docs/user/features.md): a checklist of the scene, video and web features.
- [Compatibility](docs/user/compatibility.md): what plays and what does not.
- [Troubleshooting](docs/user/troubleshooting.md): logs and common problems.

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
