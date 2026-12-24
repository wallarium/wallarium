# Wallarium

English · [Русский](README.ru.md) · **[Install](#quick-start)** · [Why Wallarium](#why-wallarium) · [Troubleshooting](docs/user/troubleshooting.md)

**Live wallpapers for Linux, straight from your Wallpaper Engine library on Steam.**

<p align="center">
  <img src="docs/images/hero.webp" alt="Two scenes playing in Wallarium: snow falling on a cabin by a pond, then waves under a purple sunset" width="960">
</p>
<p align="center"><sub>
<a href="https://steamcommunity.com/sharedfiles/filedetails/?id=2282120494">Winter Comfy</a> and <a href="https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255">Purple Ocean</a> from the Steam Workshop, playing in Wallarium
</sub></p>

Wallarium plays the animated scenes, videos and web pages you have in
[Wallpaper Engine](https://store.steampowered.com/app/431960/Wallpaper_Engine/). You choose them in a window, a different one for
each monitor if you like. Wallpaper Engine itself never has to run. Wallarium is free and open source.

**Is it for you?**

- **Desktop:** niri, GNOME 49–51, KDE Plasma 6, Hyprland or Sway. GNOME in Ubuntu 24.04 and Debian 13 is too old. [The whole list](#requirements)
- **System:** Ubuntu 24.04, Debian 13, Fedora 44, Arch, anything newer or based on them, on an ordinary PC (x86-64).
- **Steam:** Wallpaper Engine in your library and a few wallpapers from its Workshop. Steam downloads both on Linux too.
- **Your wallpapers:** scenes, videos and web pages. Most scenes and videos play; web wallpapers run without access to the internet.
  Windows programs do not run.

## Quick start

**Before you start,** install Wallpaper Engine in Steam on this computer and subscribe to a few wallpapers in its Workshop.
[If Steam does not offer to install it](docs/user/install.md#before-you-start)

**1. Install.** Open a terminal on your desktop and run this, without `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

It shows its plan and asks before it changes anything. On Ubuntu, Debian, Fedora and Arch, Wallarium then updates together with your
system. On Arch, the installation also updates the rest of the system.
No `curl`, as on a fresh Ubuntu or Debian? `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`

**Only on GNOME:** log out and in, then run `gnome-extensions enable wallarium@wallarium.github.io`.

**2. Choose.** Open **Wallarium** from the application menu. It finds your Steam library. Pick a monitor, pick one of the suggested
wallpapers and press **Set on …**. Everything else is in the library: click a wallpaper there and press **Apply**.

**3. Keep it after the next login.** Add `wallarium-session start` to the autostart of your desktop:
[where it goes on each one](docs/user/install.md#start-with-your-session).

> **Coming from 0.1.0?** Run the command from step 1 once, log out and in, then choose your wallpapers and settings again. From now on
> updates keep them.

<details>
<summary><b>Other systems, web wallpapers, the signing key, installing by hand</b></summary>

- **Ubuntu, Debian, Fedora, Arch and systems based on them** get packages from the signed Wallarium repository.
- **Other distributions, or no root:** Wallarium goes into your home directory. To update, run the command again, ending in `sh -s -- --home` if you chose that yourself.
- **Web wallpapers** need a browser: 120 MB more to download, or 340 MB in the home directory. The script asks whether you want it.

The repository is signed with the key `not created yet`<!-- key fingerprint -->; the script shows the same
fingerprint before it adds the key.

To read the script first, or to do without it, see the [installation guide](docs/user/install.md#one-command).

</details>

## What you get

<p align="center"><img src="docs/images/picker.webp" alt="The Wallarium window: a grid of wallpapers, a large preview and a map of two monitors" width="960"></p>

- **Your whole library in one window,** with search, filters and previews. Close it, and the wallpapers keep playing.
- **Each monitor its own wallpaper,** or one for all of them.
- **You can adjust each wallpaper:** colours, speed, sound and whatever else their author lets you change.
- **A tray icon** to pause the wallpapers or turn them off. **Quit** closes all of Wallarium, and opening it brings everything back.
- **All settings in one file** that you can read, edit and [take to another computer](docs/user/configuration.md#the-settings-file).

| | |
|---|---|
| ![Ubuntu with GNOME: a colourful abstract landscape behind the dock and a desktop icon](docs/images/desktop-gnome.jpg) | ![Fedora with KDE Plasma: a purple ocean behind the panel and desktop icons](docs/images/desktop-kde.jpg) |
| GNOME on Ubuntu, [Abstract Landscape](https://steamcommunity.com/sharedfiles/filedetails/?id=1888636115) | KDE Plasma on Fedora, [Purple Ocean](https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255) |
| ![Fog over a green, wooded hillside](docs/images/foggy-forest.jpg) | ![A small lit cabin in the snow at night](docs/images/loneliness.jpg) |
| [Foggy Forest](https://steamcommunity.com/sharedfiles/filedetails/?id=2142532648) | [Loneliness](https://steamcommunity.com/sharedfiles/filedetails/?id=2275426628) |

## Why Wallarium

Wallarium is for people who simply want live wallpapers on Linux. One command installs it, a click sets a wallpaper, and from then on it works by itself. It starts
fast, takes little from your computer, and a wallpaper that fails does not cost you the old one.

- **It is quick and light.** An ordinary scene is on your screen in a third of a second and takes 3–4 % of one processor core.
- **Everything is in one place.** Scenes, videos and web pages share one window and one tray icon. One line in the autostart, and your wallpapers are back at
  every login.
- **If a wallpaper fails, the previous one stays,** and the window says why. Wallpapers cannot lock you out either: if the desktop crashes twice within a
  minute of wallpapers starting (up to four times on Linux older than 6.15), they stay off at the next login.
- **Web wallpapers cannot reach your files.** They run in an isolated browser, without your files and without the internet. Programs that come inside
  wallpapers never run.
- **It updates with your system,** like everything else you have installed.

### What makes it quick, light and dependable

- **A wallpaper that stands still costs almost nothing.** Wallarium sends a picture to the screen only when something in it has changed. The web clock black_clock, for example, shows 39
  different pictures a second in Wallarium and in Waywallen; Waywallen sends 50 for that, Wallarium 39.
- **Games and battery come first.** A fullscreen window pauses the wallpaper on its monitor, and windows that cover it slow it down. It also pauses on the lock screen and while you are
  away, and on battery if you say so. [The rules, and what your desktop reports](docs/user/configuration.md#power-rules)
- **Video hardly touches the processor.** If the graphics card can, it decodes the usual formats, H.264, HEVC and AV1, itself, and the pictures stay in its memory. Our 4K video took 2 % of one core.
- **The second time is faster.** Prepared effects and pictures are kept on disk, at most 640 MiB. An ordinary scene then opens in 0.3 s instead of 0.5 s.
- **Going back to a recent wallpaper is almost instant.** The last eight wait, paused, for up to ten minutes; that suits a wallpaper for each workspace. They never take more than a quarter
  of your memory. [Which ones are kept](docs/user/configuration.md#recent-wallpapers)
- **The same wallpaper on several monitors is drawn once,** if its settings are the same. Only scenes that follow the mouse are drawn for each.
- **A crash stays with one wallpaper.** Different wallpapers run in separate processes, so the others play on, and the one that crashed is started again.

### Five ordinary wallpapers in three players

We took five everyday wallpapers of every kind that Wallarium plays: two scenes, a 4K video and two web pages. We played each of them in Wallarium and in two other
Linux players for Wallpaper Engine wallpapers, [Waywallen](https://github.com/waywallen/waywallen) and
[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine).

![The same five wallpapers in Wallarium, Waywallen and linux-wallpaperengine](docs/images/comparison.jpg)

Less is better in every row.

| | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| **On screen after, seconds** | | | |
| Abstract Landscape, scene | **0.3** | 2.7 | 0.5 ¹ |
| Knight, scene | **0.3** | 2.7 | 0.5 ¹ |
| Animated Forest Snow, 4K video | **0.7** | 2.6 | 0.8 |
| black_clock, web page | 0.8 | 3.1 | **0.7** |
| Hexagon New, web page | **2.1** | 4.6 | black screen |
| **Processor, % of one core** | | | |
| Abstract Landscape | **4** | 17 | 29 ¹ |
| Knight | **3** | 18 | 24 ¹ |
| Animated Forest Snow | **2** | 3 | 23 |
| black_clock | **19** | 22 | 50 |
| Hexagon New | 123 | 124 | black screen |
| **Memory, MiB** | | | |
| Abstract Landscape | **142** | 275 | 233 ¹ |
| Knight | **146** | 294 | 228 ¹ |
| Animated Forest Snow | **235** | 309 | 431 |
| black_clock | **594** | 703 | 736 |
| Hexagon New | **593** | 691 | black screen |

¹ Drawn incorrectly: Abstract Landscape does not change its colours, and Knight has no readable clock. The numbers are for less work.

### Endurance test: DOOM Visualizer

[DOOM Visualizer](https://steamcommunity.com/sharedfiles/filedetails/?id=1427088854) is a scene from the Workshop made after the game DOOM. Its letters and the fire around them answer
to the music you play, and under loud music the fire is thousands of sparks that move one by one. Only one other scene in our library comes close, so here you see where each player
reaches its limit.

We played it in silence and under two songs of the game, Bfg Division and Rip & Tear, because the music decides how much there is to draw. Those are the three columns.

![DOOM Visualizer in silence and under two songs. The four rows are those of the table below](docs/images/doom.jpg)

Frames a second: the average and, in brackets, the worst second. More is smoother; the limit was set to 60.

| | Silence | Bfg Division | Rip & Tear |
|---|---:|---:|---:|
| **Wallarium NEXT_VERSION** | **60** (60) | **56–57** (49) | **55** (52) |
| Waywallen 0.7.2 | 17 (17) | 16 (16) | 16 (16) |
| linux-wallpaperengine a0ddce5: no fire or sparks ² | 59 (60) | 59 (60) | 59 (59) |
| linux-wallpaperengine a0ddce5, earlier particle shader ² | 5 (5) | 5 (5) | 5 (5) |

- **What it costs.** Under Bfg Division, Wallarium showed 3.5 times the frames of Waywallen, took 2.3 times the processor and 1.8 times the memory, and the graphics
  card drew 71–74 W instead of 23 W.
- **What it should look like.** In Wallpaper Engine 2.7.3, which we recorded to compare, the fire goes out in silence and flares up with the music. So it does in Wallarium, but under
  Rip & Tear there is less of it than in the original. In Waywallen it burns in silence too.

² The Wallpaper Engine update of 24 December 2026 brought a new particle shader, which this version cannot use. With the earlier one it draws the fire, but the fire ignores the music.

### Where the others are better

Waywallen also takes wallpapers from sources other than Steam. linux-wallpaperengine is a single program without a background service.

<sub>One 2560×1440 monitor, niri, RTX 4070 SUPER, limit 60 frames a second, wallpapers opened before; the versions are those of the DOOM table. DOOM: everything on 24 December 2026.
The five wallpapers: Wallarium on 24 December, the others on the 23rd, on the same computer. [All results and the method](docs/user/benchmarks.md)</sub>

## The colours of your wallpaper, in DankMaterialShell

Change the wallpaper, and the shell and your programs change colour with it. The [plugin](https://github.com/wallarium/wallarium-dms) also adds a
**Live wallpapers** tab to the dash.

| | |
|---|---|
| ![The Live wallpapers tab with a blue wallpaper and a blue shell](docs/images/dms-blue.webp) | ![The same tab with an orange wallpaper and an orange shell](docs/images/dms-orange.webp) |

You need DankMaterialShell 2.1 or newer. For the colours, install `matugen`; after the first live wallpaper, choose the theme **Wallarium** in the DMS settings.
On another desktop, [a short script](docs/user/command-line.md#follow-the-wallpaper) does the same.

## Requirements

| Desktop | Works? | Tested on |
|---|---|---|
| **niri** | Yes | A real computer, every day |
| **KDE Plasma 6** | Yes. To see desktop icons, [press one button](docs/user/install.md#kde-plasma) | Plasma 6.8 in a virtual machine |
| **GNOME 49, 50, 51** | Yes, with [the extension](docs/user/install.md#gnome) that comes with Wallarium | GNOME 50 in a virtual machine; the extension alone on all three |
| **Hyprland, Sway** | Yes | Hyprland 0.57 and Sway 1.12 in virtual machines |
| **labwc** and other wlroots desktops | Yes, but only fullscreen windows pause the wallpaper, ordinary ones do not slow it down | labwc 0.20 in a virtual machine |
| Cinnamon, MATE, XFCE (X11) | Experimental | Simulated window managers |

- **Ubuntu 24.04 and Debian 13** come with a GNOME older than 49. Use another desktop there.
- **Graphics:** a card with a Vulkan driver. Tested on NVIDIA and Intel Arc. AMD should work, but has not been tested.
- **Other distributions** need glibc 2.39 or newer and systemd. Not tested.
- **macOS** is in development, there is no release. Windows is not supported.

Tried it on something else? [Tell us how it went](https://github.com/wallarium/wallarium/discussions).

## Known limitations

- **Some scenes do not play.** 3D models, layers tilted in 3D and some particle effects are missing. The window marks such scenes and says why.
  [What is supported](docs/user/features.md)
- **Web wallpapers have no internet,** so weather and news stay empty. They play WebM, MP3, and MP4 with VP9 or AV1; most MP4 files use H.264 or AAC, which
  the browser does not have. Video wallpapers are not affected. Pages with heavy 3D graphics run below 60 frames a second, and a page forgets
  what it saved when you change the wallpaper or log out. [All limits](docs/user/features.md#web-wallpapers)
- **The mouse does not reach the wallpaper** on GNOME with desktop icons shown, and on Plasma with icons above the wallpaper.
- **The service rarely crashes on shutdown or resume.** We are still looking for the cause. It starts again by itself.

## Documentation

| I want to… | |
|---|---|
| install, update or remove Wallarium | [Installation](docs/user/install.md) |
| see what the window and the tray can do | [Using Wallarium](docs/user/usage.md) |
| save power, change the frame rate, edit the settings file | [Configuration](docs/user/configuration.md) |
| know whether my wallpaper will play | [Supported features](docs/user/features.md) |
| fix something | [Troubleshooting](docs/user/troubleshooting.md) |
| control Wallarium from a script or a program | [Command line](docs/user/command-line.md), [control socket](docs/user/control-socket.md) |
| see every measurement | [Benchmarks](docs/user/benchmarks.md) |

Questions and ideas go to [discussions](https://github.com/wallarium/wallarium/discussions), problems to
[issues](https://github.com/wallarium/wallarium/issues/new/choose).

## Building from source

You need Git, C and C++ compilers, `pkg-config`, Python 3.11+ with venv, [rustup](https://rustup.rs) and the development files of PulseAudio, fontconfig and FFmpeg.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium
tools/bootstrap
tools/dev cargo build --release --locked --workspace --bins
```

The programs are then in `target/release/`. [Package names, a trial run, checks](CONTRIBUTING.md#building) ·
[Install your build](docs/user/install-manual.md#installing-a-source-build) · [Design documents](docs/README.md)

## License and thanks

Wallarium is free software under the [GNU GPL, version 3 or later](LICENSE). Components by others keep [their own licenses](THIRD-PARTY-NOTICES.md).

Most of what Wallarium knows about the Wallpaper Engine formats comes from studying
[Almamu/linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine). Thank you, and thanks to the authors of the wallpapers shown here.

Wallarium is independent and not affiliated with or endorsed by Valve or the developers of Wallpaper Engine. “Steam” and “Wallpaper Engine” are trademarks of their
owners. The wallpapers belong to their authors; Wallarium contains neither wallpapers nor Wallpaper Engine files.
