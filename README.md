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

- **Desktop:** niri, GNOME 49–51, KDE Plasma 6, Hyprland or Sway. [The whole list](#requirements)
- **System:** Ubuntu 24.04, Debian 13, Fedora 44, Arch, anything newer or based on them, on an ordinary PC (x86-64).
- **Steam:** Wallpaper Engine in your library and a few wallpapers from its Workshop. Steam downloads both on Linux too.
- **Your wallpapers:** scenes, videos and web pages. Most scenes and videos play; web wallpapers run without access to the internet.
  Windows programs do not run.

## Quick start

**1. Install.** Open a terminal on your desktop and run this, without `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

It shows its plan and asks before it changes anything. From then on Wallarium updates together with your system.
On Arch, the installation also updates the rest of the system.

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
- **Other distributions, or no root:** Wallarium goes into your home directory. To update, run the command again.
- **Web wallpapers** need a browser: 120 MB more to download, or 340 MB in the home directory. The script asks whether you want it.
- **No `curl`,** as on a fresh Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`

The repository is signed with the key `not created yet`<!-- key fingerprint -->; the script shows the same
fingerprint before it adds the key.

To read the script first, or to do without it, see the [installation guide](docs/user/install.md#one-command).

</details>

## What you get

<p align="center"><img src="docs/images/picker.webp" alt="The Wallarium window: a grid of wallpapers, a large preview and a map of two monitors" width="960"></p>

- **Your whole library in one window,** with search, filters and previews. Close it, and the wallpapers keep playing.
- **Each monitor its own wallpaper,** or one for all of them.
- **Wallpapers the way you like them:** colours, speed, sound and whatever else their author lets you change.
- **Full power for games.** A fullscreen window pauses the wallpaper on its monitor. It also pauses while you are away, and on battery if
  you say so. [Change the rules](docs/user/configuration.md#power-rules)
- **A tray icon** to pause the wallpapers or turn them off. **Quit** closes all of Wallarium, and opening it brings everything back.
- **All settings in one file** that you can read, edit and [take to another computer](docs/user/configuration.md#the-settings-file).
- **New versions with your system updates.** There is nothing to download by hand.

| | |
|---|---|
| ![Ubuntu with GNOME: a colourful abstract landscape behind the dock and a desktop icon](docs/images/desktop-gnome.jpg) | ![Fedora with KDE Plasma: a purple ocean behind the panel and desktop icons](docs/images/desktop-kde.jpg) |
| GNOME on Ubuntu, [Abstract Landscape](https://steamcommunity.com/sharedfiles/filedetails/?id=1888636115) | KDE Plasma on Fedora, [Purple Ocean](https://steamcommunity.com/sharedfiles/filedetails/?id=1616639255) |
| ![Fog over a green, wooded hillside](docs/images/foggy-forest.jpg) | ![A small lit cabin in the snow at night](docs/images/loneliness.jpg) |
| [Foggy Forest](https://steamcommunity.com/sharedfiles/filedetails/?id=2142532648) | [Loneliness](https://steamcommunity.com/sharedfiles/filedetails/?id=2275426628) |

## Why Wallarium

**The fire follows your music.** In [DOOM Visualizer](https://steamcommunity.com/sharedfiles/filedetails/?id=1427088854) the fire around the
letters goes out in silence and flares up with the music, as in Wallpaper Engine 2.7.3, which we recorded to compare. In Waywallen it burns in
silence too. linux-wallpaperengine draws no fire with the current Wallpaper Engine files; with the earlier ones its fire ignores the
music. We are not all the way there either: under Rip & Tear our fire is thinner than the original.

![DOOM Visualizer in silence and under two songs. The four rows are those of the table below](docs/images/doom.jpg)

**A heavy scene moves smoothly.** Frames a second in the same scene, average and, in brackets, the worst second:

| Limit: 60 frames a second | Silence | Bfg Division | Rip & Tear |
|---|---:|---:|---:|
| **Wallarium NEXT_VERSION** | **60** (60) | **56–57** (49) | **55** (52) |
| Waywallen 0.7.2 | 17 (17) | 16 (16) | 16 (16) |
| linux-wallpaperengine a0ddce5, current files: no fire or sparks | 59 (60) | 59 (60) | 59 (59) |
| linux-wallpaperengine a0ddce5, earlier particle shader | 5 (5) | 5 (5) | 5 (5) |

This has its price. Under Bfg Division, Wallarium showed 3.5 times the frames of Waywallen, took 2.3 times the CPU and 1.8 times the memory, and
the graphics card drew 71–74 W instead of 23 W.

**Everyday scenes appear at once and cost little.** Two ordinary scenes, opened for the second time or later:

| | Wallarium | Waywallen | linux-wallpaperengine |
|---|---:|---:|---:|
| On screen after | **0.3 s** | 2.7 s | 0.5 s |
| CPU, share of one core | **3–4 %** | 17–18 % | 24–29 % |
| Memory, MiB | **142–146** | 274–294 | 227–233 |

linux-wallpaperengine draws both scenes incorrectly, so its numbers are for less work.

**A wallpaper that fails does not take the old one away.** If a new one does not start, the previous one stays, and the window says why.

**A wallpaper cannot lock you out of your desktop.** If the desktop crashes twice within a minute of wallpapers starting (up to four times on Linux
older than 6.15), they stay off at the next login until you turn them on.

**Other people's code stays in a box.** Web wallpapers run in an isolated browser without access to the internet or your files. Programs that
come inside wallpapers never run.

**Where the others are better**

- **[Waywallen](https://github.com/waywallen/waywallen)** also takes wallpapers from sources other than Steam. The graphics card drew less with it on our
  test video (+2 W over idle against +5 W) and on the web clock black_clock (+10 W against +13 W). Without a frame limit it sends more frames of that
  clock: 162 a second against 112–113.
- **[linux-wallpaperengine](https://github.com/Almamu/linux-wallpaperengine)** is a single program without a background service, and it opens the same clock
  a little sooner: in 0.70–0.75 s against 0.80 s.

<sub>One 2560×1440 monitor, niri, RTX 4070 SUPER. DOOM: everything on 24 December 2026. The rest: Wallarium on 24 December, the others on the 23rd; the card drew about
2.4 W less at idle on the second day, so compare those watts with care. [All results and the method](docs/user/benchmarks.md)</sub>

## The colours of your wallpaper, in DankMaterialShell

Change the wallpaper, and the shell and your programs change colour with it. The [plugin](https://github.com/wallarium/wallarium-dms) also adds a
**Live wallpapers** tab to the dash.

| | |
|---|---|
| ![The Live wallpapers tab with a blue wallpaper and a blue shell](docs/images/dms-blue.webp) | ![The same tab with an orange wallpaper and an orange shell](docs/images/dms-orange.webp) |

You need DankMaterialShell 2.1 or newer. For the colours, install `matugen` and choose the theme **Wallarium** in the DMS settings.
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
- **Web wallpapers have no internet,** so weather and news stay empty. They play WebM, MP3 and some MP4 files; most MP4 files need H.264 or AAC, which the
  browser does not have. Video wallpapers are not affected. Pages with heavy 3D graphics run below 60 frames a second, and a page forgets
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

You need Git, a C compiler, Python 3.11+ with venv, [rustup](https://rustup.rs) and the development files of PulseAudio, fontconfig and FFmpeg.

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
