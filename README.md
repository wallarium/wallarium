# Wallarium

English · [Русский](README.ru.md) · **[Install](#quick-start)** · [Why Wallarium](#why-wallarium) · [Troubleshooting](docs/user/troubleshooting.md)

**Live wallpapers for Linux from your Wallpaper Engine library on Steam.**

<p align="center">
  <img src="docs/images/hero.webp" alt="Wallarium on a desktop: the tray menu opens the library, a click changes the wallpaper from a snowy cabin to a purple sea, the colours of the shell follow, then comes a foggy forest with its own clock switched on, and the cabin again" width="960">
</p>
<p align="center">
The colours of the desktop change here thanks to a separate <a href="https://github.com/wallarium/wallarium-dms">plugin for Dux Modular Shell</a>.<br>
<sub>Wallpapers from the Steam Workshop: <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=2282120494">Winter Comfy</a>, <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255">Purple Ocean</a> and <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=2142532648">Foggy Forest</a></sub>
</p>

Wallarium plays scene, video and web wallpapers from [Wallpaper Engine](https://store.steampowered.com/app/431960/Wallpaper_Engine/).
You pick them in the app window, and each monitor can have its own. Wallpaper Engine itself does not need to run.
Wallarium is free and open source.

**Is it for you?**

- **Desktop:** niri, GNOME 49–51, KDE Plasma 6, Hyprland or Sway. The GNOME in Ubuntu 24.04 and Debian 13 is too old. [Full list](#requirements)
- **System:** Ubuntu 24.04, Debian 13, Fedora 44, Arch, their newer releases and derivatives; x86-64.
- **Steam:** Wallpaper Engine in your library and a few wallpapers from the Workshop. Steam downloads them on Linux too.
- **Wallpapers:** scenes, videos and web wallpapers. Most scenes and videos work; web wallpapers have no internet access.
  Application wallpapers for Windows do not run.

## Quick start

**First,** install Wallpaper Engine in Steam on this computer and subscribe to a few wallpapers in the Workshop.
[If Steam does not offer to install it](docs/user/install.md#before-you-start)

**1. Install Wallarium.** Open a terminal in your graphical session and run this without `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

The script shows what it is going to do and asks for confirmation. On Ubuntu, Debian, Fedora and Arch, Wallarium is then updated together
with the system. On Arch, the installation also runs a full system upgrade.
If you have no `curl`, as on a fresh Ubuntu or Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`

**GNOME only:** log out and back in, then run `gnome-extensions enable wallarium@wallarium.github.io`.

**2. Pick a wallpaper.** Open **Wallarium** from the application menu. It finds your Steam library by itself. Pick a monitor and one of the suggested
wallpapers, then press **Set on …**. The rest of your wallpapers are in the library: select one and press **Apply**.

**3. Add it to autostart.** To get your wallpapers after every login, add `wallarium-session start` to the autostart of your desktop:
[how to do it on each one](docs/user/install.md#start-with-your-session).

> **Upgrading from 0.1.0?** Run the command from step 1 once, log out and back in, then pick your wallpapers and settings again.
> Later updates keep them.

<details>
<summary><b>Other systems, web wallpapers, the signing key, installing by hand</b></summary>

- **Ubuntu, Debian, Fedora, Arch and derivatives:** packages are installed from the signed Wallarium repository.
- **Other distributions, or no root:** Wallarium is installed into your home directory. To update, run the command again; if you chose the home directory yourself, replace the final `sh` with `sh -s -- --home`.
- **Web wallpapers** need a browser: 120 MB more to download, or 340 MB when installing into the home directory. The script asks whether to install it.

The repository is signed with the key `0B34559EB8D7CA80FD55A4DC1A26E9D96E18C945`<!-- key fingerprint -->; the script shows the same
fingerprint before it adds the key.

To read the script first, or to install Wallarium without it, see the [installation guide](docs/user/install.md#one-command).

</details>

## What you get

<p align="center"><img src="docs/images/picker.webp" alt="The Wallarium window: a grid of wallpapers, a large preview and a map of two monitors" width="960"></p>

- **Your whole library in one window:** search, filters, previews. You can close the window; the wallpapers keep running.
- **A separate wallpaper for each monitor,** or one for all of them.
- **Settings for each wallpaper:** colours, speed, sound and anything else its author made adjustable.
- **A tray icon:** pause the wallpapers or turn them off. **Quit** closes Wallarium completely; the next start restores everything.
- **All settings in one file.** You can read it, edit it and [copy it to another computer](docs/user/configuration.md#the-settings-file).

| | |
|---|---|
| ![Ubuntu with GNOME: a colourful abstract landscape behind the dock and a desktop icon](docs/images/desktop-gnome.jpg) | ![Fedora with KDE Plasma: a purple ocean behind the panel and desktop icons](docs/images/desktop-kde.jpg) |
| GNOME on Ubuntu, [Abstract Landscape](https://steamcommunity.com/sharedfiles/filedetails/?id=1888636115) | KDE Plasma on Fedora, [Purple Ocean](https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255) |
| ![Fog over a green, wooded hillside](docs/images/foggy-forest.jpg) | ![A small lit cabin in the snow at night](docs/images/loneliness.jpg) |
| [Foggy Forest](https://steamcommunity.com/sharedfiles/filedetails/?id=2142532648) | [Loneliness](https://steamcommunity.com/sharedfiles/filedetails/?id=2275426628) |

## Why Wallarium

Wallarium is for people who want live wallpapers on Linux without a long setup. It installs with one command, a wallpaper is applied in one click, and after that it just works. It starts
quickly and puts little load on the system, and if a new wallpaper fails to start, the previous one stays on screen.

- **Fast and light.** An ordinary scene is on screen in ~300 ms and uses 3–4 % of one CPU core.
- **Everything in one app.** Scenes, videos and web wallpapers share one window and one tray icon. One line in the autostart, and your wallpapers start at
  every login.
- **If a wallpaper fails to start, the previous one stays,** and the window shows the reason. Wallpapers will not keep you from logging in either: if the desktop crashes twice within a
  minute of wallpapers starting (up to four times on Linux kernels older than 6.15), they do not start automatically at the next login.
- **Web wallpapers have no access to your files.** They run in an isolated browser with no access to files or the internet. Executables shipped inside
  wallpapers are never run.
- **Updated together with your system,** like the rest of your packages.

### Why it is fast, light and reliable

- **A static wallpaper puts almost no load on the system.** Wallarium sends a frame to the screen only when the picture has changed. The web clock black_clock, for example, produces 39
  different frames a second in both Wallarium and Waywallen; Waywallen sends 50 frames for that, Wallarium 39.
- **Pause under games, and battery saving.** Under a fullscreen window the wallpaper on that monitor is paused, and under windows that cover it the FPS is lowered. It is also paused on the lock screen and when you are
  idle, and on battery if you turn that on. [The rules and support on each desktop](docs/user/configuration.md#power-rules)
- **Video puts almost no load on the CPU.** H.264, HEVC and AV1 are decoded on the GPU when it supports them, and the frames stay in video memory. Our 4K test video used 2 % of one core.
- **A repeat start is faster.** Compiled shaders and textures are cached on disk; the cache is at most 640 MiB. From the cache an ordinary scene opens in ~300 ms instead of ~500.
- **Fast switching to recent wallpapers.** The last eight wallpapers stay loaded and paused for up to ten minutes, which is handy if each workspace has its own. Together they take at most a quarter
  of your RAM. [Which wallpapers stay loaded](docs/user/configuration.md#recent-wallpapers)
- **One wallpaper on several monitors, without doing the work twice.** Animation, particles, effects and scripts are computed once, and the final frame is put together for each monitor
  separately, at its own resolution and refresh rate. It is not a stretched copy: the picture is as sharp on a 4K monitor as on a Full HD one, as far as the wallpaper itself allows. A video is decoded
  once, and identical web wallpapers share one browser. The wallpaper settings on the monitors have to match; scenes that react to the mouse are computed for each monitor.
- **A crash in one wallpaper does not affect the others.** Different wallpapers run in separate processes: the others keep running, and the crashed one is restarted.

### Five ordinary wallpapers in three players

We took five ordinary wallpapers of every type Wallarium supports: two scenes, a 4K video and two web pages. We ran them in Wallarium and in two other
Linux programs for Wallpaper Engine wallpapers, [Waywallen](https://github.com/waywallen/waywallen) and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine).

![The same five wallpapers in Wallarium, Waywallen and linux-wallpaperengine](docs/images/comparison.jpg)

Lower is better in every row. In brackets: how much less (−) or more (+) Wallarium takes.

| | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| **Start time, s** | | | |
| Abstract Landscape, scene | **0.3** | 2.7 (−89%) | 0.5 (−41%) ¹ |
| Knight, scene | **0.3** | 2.7 (−89%) | 0.5 (−34%) ¹ |
| Animated Forest Snow, 4K video | **0.7** | 2.6 (−75%) | 0.8 (−15%) |
| black_clock, web page | 0.8 | 3.1 (−75%) | **0.7** (+10%) |
| Hexagon New, web page | **2.1** | 4.6 (−55%) | black screen |
| **CPU load, % of one core** | | | |
| Abstract Landscape | **4** | 17 (−78%) | 29 (−87%) ¹ |
| Knight | **3** | 18 (−84%) | 24 (−88%) ¹ |
| Animated Forest Snow | **2** | 3 (−28%) | 23 (−91%) |
| black_clock | **19** | 22 (−13%) | 50 (−62%) |
| Hexagon New | 123 | 124 (±0%) | black screen |
| **Memory use, MiB** | | | |
| Abstract Landscape | **142** | 275 (−48%) | 233 (−39%) ¹ |
| Knight | **146** | 294 (−50%) | 228 (−36%) ¹ |
| Animated Forest Snow | **235** | 309 (−24%) | 431 (−45%) |
| black_clock | **594** | 703 (−16%) | 736 (−19%) |
| Hexagon New | **593** | 691 (−14%) | black screen |

¹ Rendered incorrectly: Abstract Landscape does not change its colours, and the clock in Knight is unreadable. Part of the work is not done, so the numbers are too low.

### A heavy scene: DOOM Visualizer

[DOOM Visualizer](https://steamcommunity.com/sharedfiles/filedetails/?id=1427088854) is a Workshop scene based on the game DOOM. Its letters and the fire around them react
to the music playing on the computer; with loud music the fire is thousands of sparks, each moving independently. Only one other scene in our library is as heavy, so this one shows where each program
hits its limit.

We ran it in silence and with two tracks from the game, Bfg Division and Rip & Tear: the music determines how much has to be drawn. Hence the three columns.

![DOOM Visualizer in silence and under two songs. The four rows are those of the table below](docs/images/doom.jpg)

FPS: average and, in brackets, the worst second. Higher is smoother; the limit is 60.

| | Silence | Bfg Division | Rip & Tear |
|---|---:|---:|---:|
| **Wallarium 0.2.0** | **60** (60) | **56–57** (49) | **55** (52) |
| Waywallen 0.7.2 | 17 (17) | 16 (16) | 16 (16) |
| linux-wallpaperengine a0ddce5: no fire or sparks ² | 59 (60) | 59 (60) | 59 (59) |
| linux-wallpaperengine a0ddce5, earlier particle shader ² | 5 (5) | 5 (5) | 5 (5) |

- **The cost.** With Bfg Division, Wallarium delivered 3.5 times as many frames as Waywallen, but with 2.3 times the CPU load and 1.8 times the memory use, and the graphics
  card drew 71–74 W instead of 23 W.
- **What it should look like.** In Wallpaper Engine 2.7.3, which we recorded for comparison, the fire goes out in silence and flares up with the music. Wallarium does the same, but with
  Rip & Tear there is less fire than in the original. In Waywallen the fire burns in silence too.

² The Wallpaper Engine update of 24 December 2026 shipped a new particle shader that this version does not support. With the earlier shader the fire is drawn, but it does not react to the music.

### Where the others are better

Waywallen can also take wallpapers from sources other than Steam. linux-wallpaperengine is a single program with no background service.

<sub>One 2560×1440 monitor, niri, RTX 4070 SUPER, 60 FPS limit, repeat start with a warm cache; versions as in the DOOM table. DOOM: all measurements on 24 December 2026.
The five wallpapers: Wallarium on 24 December, the others on the 23rd, on the same computer. [All results and the method](docs/user/benchmarks.md)</sub>

## The colours of your wallpaper, in Dux Modular Shell (DMS)

The [DMS plugin](https://github.com/wallarium/wallarium-dms) recolours the shell and your applications to match the current wallpaper. It also adds a
**Live wallpapers** tab to the dash and an icon for the bar, so you can change the wallpaper without opening Wallarium.

| | |
|---|---|
| ![The Live wallpapers tab with a blue wallpaper and a blue shell](docs/images/dms-blue.webp) | ![The same tab with an orange wallpaper and an orange shell](docs/images/dms-orange.webp) |

You need DMS 2.1 or newer; before version 2 it was called DankMaterialShell. For the colours to work, install `matugen`; the **Wallarium** theme appears in the DMS settings after the first live wallpaper, and you select it there.
On other desktops, [a short script](docs/user/command-line.md#follow-the-wallpaper) does the same.

## Requirements

| Desktop | Support | Tested on |
|---|---|---|
| **niri** | Yes | A real computer, daily |
| **KDE Plasma 6** | Yes. Desktop icons are [turned on with one button](docs/user/install.md#kde-plasma) | Plasma 6.8 in a virtual machine |
| **GNOME 49, 50, 51** | Yes, through [the extension](docs/user/install.md#gnome) that is installed with Wallarium | GNOME 50 in a virtual machine; the extension alone on all three versions |
| **Hyprland, Sway** | Yes | Hyprland 0.57 and Sway 1.12 in virtual machines |
| **labwc** and other wlroots desktops | Yes, but only fullscreen windows pause the wallpaper; under ordinary windows the FPS is not lowered | labwc 0.20 in a virtual machine |
| Cinnamon, MATE, XFCE (X11) | Experimental | Simulated window managers only |

- **The GNOME in Ubuntu 24.04 and Debian 13** is too old. Use another desktop there.
- **Graphics card:** a Vulkan driver is required. Tested on NVIDIA and Intel Arc. AMD should work but has not been tested.
- **Other distributions:** glibc 2.39 or newer and systemd are required. Not tested.
- **macOS** is in development; there is no release. Windows is not supported.

Tried it on something else? [Tell us how it went](https://github.com/wallarium/wallarium/discussions).

## Known limitations

- **Not every scene works.** 3D models, layers tilted in 3D and some particle effects are not supported. Such scenes are marked in the window, with the reason.
  [What is supported](docs/user/features.md)
- **Web wallpapers have no internet access,** so weather and news do not load in them. WebM, MP3, and MP4 with VP9 or AV1 are played; most MP4 files use H.264 or AAC, which
  the browser does not have. Video wallpapers are not affected. Pages with heavy 3D graphics run below 60 FPS. Data that a page has saved is
  lost when you change the wallpaper or log out. [All limitations](docs/user/features.md#web-wallpapers)
- **Wallpapers do not react to the mouse** on GNOME while desktop icons are shown, and on Plasma while icons are turned on above the wallpaper.
- **The service occasionally crashes on shutdown or on resume from sleep.** We are still looking for the cause. The service restarts by itself.

## Documentation

| I want to… | |
|---|---|
| install, update or remove Wallarium | [Installation](docs/user/install.md) |
| see what the window and the tray can do | [Using Wallarium](docs/user/usage.md) |
| set up power saving and FPS, edit the settings file | [Configuration](docs/user/configuration.md) |
| find out whether my wallpaper will work | [Supported features](docs/user/features.md) |
| fix something | [Troubleshooting](docs/user/troubleshooting.md) |
| control Wallarium from a script or a program | [Command line](docs/user/command-line.md), [control socket](docs/user/control-socket.md) |
| see all the measurements | [Benchmarks](docs/user/benchmarks.md) |

Questions and ideas go to [discussions](https://github.com/wallarium/wallarium/discussions), problem reports to
[issues](https://github.com/wallarium/wallarium/issues/new/choose).

## Building from source

You need Git, C and C++ compilers, `pkg-config`, Python 3.11+ with venv, [rustup](https://rustup.rs) and the development packages of PulseAudio, fontconfig and FFmpeg.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium
tools/bootstrap
tools/dev cargo build --release --locked --workspace --bins
```

The built programs are in `target/release/`. [Package names, a trial run, checks](CONTRIBUTING.md#building) ·
[Install your build](docs/user/install-manual.md#installing-a-source-build) · [Design documents](docs/README.md)

## License and thanks

Wallarium is free software under the [GNU GPL, version 3 or later](LICENSE). Third-party components have [their own licenses](THIRD-PARTY-NOTICES.md).

Most of what Wallarium knows about the Wallpaper Engine formats comes from the
[Almamu/linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine) project. Thanks to its authors and to the authors of the wallpapers shown here.

Wallarium is independent and not affiliated with or endorsed by Valve or the developers of Wallpaper Engine. “Steam” and “Wallpaper Engine” are trademarks of their
owners. The wallpapers belong to their authors; Wallarium contains neither wallpapers nor Wallpaper Engine files.
