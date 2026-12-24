# Installing Wallarium

English | [Русский](ru/install.md)

This page covers installing Wallarium, the optional runtime for web wallpapers, starting it with
your session and removing it. For what you need first, see
[Requirements](../../README.md#requirements).

- [One command](#one-command)
- [Before you start](#before-you-start)
- [Adding the repository by hand](#adding-the-repository-by-hand)
- [What the packages do](#what-the-packages-do)
- [Arch Linux: building from a recipe](#arch-linux-building-from-a-recipe)
- [Release archive (Ubuntu, Debian, Fedora, Arch)](#release-archive-ubuntu-debian-fedora-arch)
- [Web wallpapers: the CEF runtime](#web-wallpapers-the-cef-runtime)
- [First run](#first-run)
- [Start with your session](#start-with-your-session)
- [Updating](#updating)
- [Uninstalling](#uninstalling)
- [Installing a source build](#installing-a-source-build)

## One command

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

Without `curl`: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`. Run it as your own user,
without `sudo`: it asks for root itself when it needs it. To read it first, download it, look at it and run
`sh install.sh`.

| System (x86-64) | What it does | Updates |
|---|---|---|
| Ubuntu 24.04 and later, Debian 13 and later, Fedora 44, Arch, and systems based on them | adds the signed Wallarium repository and installs the packages | with the updates of the system |
| other distributions with glibc 2.39 or newer; systems with a read-only `/usr`, such as Fedora Silverblue and SteamOS; users without root | downloads the [release archive](#release-archive-ubuntu-debian-fedora-arch), checks its SHA-256 and installs it into the home directory | run the same command again |

The script shows its steps and asks before it changes anything; pacman and dnf then ask once more
themselves. Running it again is safe: it updates Wallarium and keeps your choices. Without a terminal (in
a script of your own) it does not ask and takes the defaults. On Arch it installs through `pacman -Syu`,
which also updates the rest of the system, because Arch does not support partial updates.

**Web wallpapers** need a browser runtime: 120 MB more to download as a package, 340 MB with the archive. The
script asks; the default is yes.

Options go after `sh -s --`, for example `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --no-web`:

| Option | Meaning |
|---|---|
| `--web`, `--no-web` | with or without web wallpapers, instead of the question; also adds or removes them later |
| `--home` | the archive in the home directory, even where there are packages |
| `--remove` | remove Wallarium and its repository; settings and chosen wallpapers stay |
| `--yes` | ask nothing |
| `--dry-run` | only show the steps |

**If you installed the archive before,** the command replaces it with the packages: it installs them, removes
the copy from your home directory and keeps your settings and chosen wallpapers. With `--home` it updates the
copy instead. Packages installed by hand from the release page are simply updated.

Continue with [First run](#first-run).

## Before you start

1. **Wallpaper Engine in Steam.** Install Wallpaper Engine (app 431960) in Steam. It is a Windows
   application, but you never run it: Wallarium only needs the files Steam downloads. If Steam does
   not offer to install it, enable Steam Play for all other titles in Steam's Compatibility
   settings. What matters is that `steamapps/common/wallpaper_engine` exists.
2. **Subscribe to wallpapers** on the [Steam Workshop](https://steamcommunity.com/app/431960/workshop/).
   Steam downloads them to `steamapps/workshop/content/431960`. Wallarium finds the regular,
   Flatpak and Snap Steam installs and every Steam library folder by itself.
3. **System packages**, only for the release archive: the packages bring theirs, except the driver of an
   NVIDIA card. The engine needs a Vulkan driver, FFmpeg, bubblewrap and the PulseAudio
   client library (PipeWire's PulseAudio server works). For example:

   | Distribution | Packages |
   |---|---|
   | Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, a Vulkan driver (`vulkan-intel`, `vulkan-radeon` or `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` |
   | Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (or the NVIDIA driver), `ffmpeg`, `bubblewrap`, `libpulse0`, `bzip2`, `binutils` |
   | Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (or the NVIDIA driver), `ffmpeg-free` with `openh264` for H.264, or `ffmpeg` from RPM Fusion for HEVC too, `bubblewrap`, `pulseaudio-libs`, `bzip2`, `binutils` |

   Wallarium looks for `ffmpeg`, `ffprobe` and `bwrap` only in system directories (`/usr/bin` and
   similar), owned by root. A copy in your home directory is not used.

## Adding the repository by hand

This is what the command does. The package `wallarium-repository` adds the address of the repository and the key
it is signed with; a later change of either arrives as an update of this package.

**Ubuntu, Debian:**

```sh
wget https://wallarium.github.io/wallarium/wallarium-repository.deb
sudo apt install ./wallarium-repository.deb
sudo apt update && sudo apt install wallarium wallarium-web
```

**Fedora:**

```sh
sudo dnf install https://wallarium.github.io/wallarium/wallarium-repository.rpm
sudo dnf install wallarium wallarium-web
```

dnf shows the key before it accepts it: compare the fingerprint with the one in the
[README](../../README.md#quick-start).

**Arch, CachyOS and others with pacman 6.1 or newer:** install the package, add the line
`Include = /etc/pacman.d/wallarium.conf` at the end of `/etc/pacman.conf`, then install Wallarium:

```sh
curl -fLO https://wallarium.github.io/wallarium/wallarium-repository.pkg.tar.zst
sudo pacman -U ./wallarium-repository.pkg.tar.zst
sudo pacman -Syu wallarium wallarium-web
```

The database of the repository is signed and holds the signature of every package, and pacman checks both.

You may change the source file (`/etc/apt/sources.list.d/wallarium.sources`, `/etc/yum.repos.d/wallarium.repo`
or `/etc/pacman.d/wallarium.conf`): updates keep your version, ask nothing, and put a new one next to it when
the address changes: `wallarium.sources.dpkg-dist`, `wallarium.repo.rpmnew` or `wallarium.conf.pacnew`. If
updates of Wallarium stop, look there for the new address. To be rid of the repository, remove the package
`wallarium-repository`, not this file.

`wallarium-web` is for web wallpapers; leave it out if you do not want them. It brings the browser runtime
that fits the installed version, also when a later version needs another one.

The deb and rpm files are on the [releases page](https://github.com/wallarium/wallarium/releases/latest) too.
Installed from there they are not updated by the system.

## What the packages do

Everything goes under `/usr`: the engine and helpers in `/usr/lib/wallarium`, the commands `wallarium`,
`wallarium-picker`, `wallarium-tray` and `wallarium-session` in `/usr/bin`, the systemd user unit
`wallarium.service` (not enabled), menu entries for the picker and the tray, the GNOME Shell extension and
the KDE Plasma wallpaper type. The package manager adds FFmpeg, the Vulkan loader and the other dependencies.

The packages start nothing. One thing starts by itself later: at the next login to Cinnamon, MATE or XFCE on
X11 the service starts through `/etc/xdg/autostart/wallarium.desktop`. In other sessions you
[set that up yourself](#start-with-your-session). An update restarts the wallpaper service where it is
running, so the wallpaper disappears for a moment.

Two files are in `/etc`. Updates ask nothing about them, and your changes are safe elsewhere:

| File | Your changes |
|---|---|
| `/etc/xdg/autostart/wallarium.desktop` | copy it to `~/.config/autostart/wallarium.desktop` and edit the copy; `Hidden=true` there switches the autostart off |
| `/etc/apparmor.d/wallarium` (deb only) | put rules into `/etc/apparmor.d/local/wallarium`, then `sudo apparmor_parser -r /etc/apparmor.d/wallarium` |

If you changed the file in `/etc` itself, nothing is lost. A changed autostart file stays, so an autostart that you
switched off stays off; the new version lies next to it as `.dpkg-dist` (Ubuntu, Debian), `.rpmnew` (Fedora) or
`.pacnew` (Arch). The AppArmor profile is replaced, because web wallpapers may not start with an old one, and yours is
kept as `.dpkg-old`.

- **Ubuntu and web wallpapers:** the deb package brings an AppArmor profile, `/etc/apparmor.d/wallarium`,
  that lets the engine start the browser sandbox. The step [described below](#web-wallpapers-on-ubuntu)
  is not needed, and Ubuntu's own rules for bubblewrap stay as they are.
- **Fedora:** the package brings `ffmpeg-free`, which plays H.264 through Fedora's `openh264` package but
  not HEVC. For HEVC, replace it with the full FFmpeg from RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```

**On GNOME,** do this before the first run, or no wallpaper appears: log out and in, so that GNOME finds
the Wallarium extension, then switch it on with `gnome-extensions enable wallarium@wallarium.github.io`
([more about GNOME](#gnome)).

Continue with [First run](#first-run).

## Arch Linux: building from a recipe

The packages are not published in the AUR yet. Their recipes live in this repository under
`packaging/aur/`, for those who prefer `makepkg` to a repository:

- **`wallarium-bin`**: the prebuilt release.
- **`wallarium-git`**: builds the latest `main` from source (takes a while; needs `cargo`).
- **`wallarium-cef158-bin`**: the CEF runtime for web wallpapers.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

The repository package replaces `wallarium-bin` when you add the repository later.

Continue with [First run](#first-run).

## Release archive (Ubuntu, Debian, Fedora, Arch)

The [one command](#one-command) with `--home` downloads, checks and installs the archive for you;
the steps below do the same by hand.

The archive runs on x86-64 distributions with **glibc 2.39 or newer**: Ubuntu 24.04 and later,
Debian 13 and later, current Fedora and Arch, and what is based on them. On Ubuntu, web wallpapers need
[one more step](#web-wallpapers-on-ubuntu). `getconf GNU_LIBC_VERSION`
prints your version; the installer checks it too. It does not run on Debian 12, Ubuntu 22.04 or
musl distributions such as Alpine; on older glibc systems
[build from source](../../README.md#building-from-source).

Hardware video decoding uses the FFmpeg libraries of your distribution: FFmpeg 6, 7, 8 and 9 are
supported, and the `ffmpeg` package brings them. With another FFmpeg version videos still play,
decoded on the CPU.

Download `wallarium-0.1.0-x86_64-linux.tar.zst` and the `.sha256` file next to it from the
[releases page](https://github.com/wallarium/wallarium/releases/latest). Then:

```sh
sha256sum -c wallarium-0.1.0-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-0.1.0-x86_64-linux.tar.zst
cd wallarium-0.1.0-x86_64-linux
./install.sh
```

The installer works in your home directory without root and requires an absolute
`XDG_RUNTIME_DIR`. It needs `python3` and, for the browser runtime, `bzip2`, `strip` (binutils) and `curl` or `wget`. It
checks these and the other system dependencies and lists anything missing, then:

- downloads the CEF 158.0.7 browser runtime for web wallpapers (about 340 MB), verifies its
  SHA-256 and unpacks it into `~/.local/share/wallarium/runtime/` (skip with `--no-cef`);
- puts the engine and its helpers in a versioned folder under `~/.local/opt/wallarium/releases/`;
- installs the service launcher `~/.local/bin/wallarium-session` and the systemd user unit
  `~/.config/systemd/user/wallarium.service`;
- adds **Wallarium** (the picker) and **Wallarium tray** to your application menu, and the wallpaper
  type **Wallarium** to KDE Plasma, and the Wallarium extension for GNOME Shell;
- records the installation in `~/.local/share/wallarium/install.json`;
- links `wallarium`, `wallarium-picker` and `wallarium-tray` into `~/.local/bin`;
- on a Wayland session, starts the service and the tray (`--no-start` skips that;
  `--niri-autostart` also adds the tray to your niri config).

If a wallpaper you had before cannot start (its folder is gone, or web wallpapers are not available),
the installer still finishes and names the monitor and the reason at the end.

**On GNOME,** log out and in after the first installation and switch the extension on with
`gnome-extensions enable wallarium@wallarium.github.io` ([more about GNOME](#gnome)).

`./install.sh --help` lists all options. Make sure `~/.local/bin` is on your `PATH`, or call the
launcher by its full path.

## Web wallpapers: the CEF runtime

Scenes and videos work without it. Web wallpapers run in Chromium Embedded Framework, exactly
version **CEF 158.0.7** (the system `cef` package of your distribution is a different version and
will not work). If it is missing, the picker marks web wallpapers
as **Unavailable** and says which package to install; restart the wallpaper service after installing it.

- **Packages:** run the [installation command](#one-command) with `--web`, or install the package
  `wallarium-web`.
- **Files from the [releases page](https://github.com/wallarium/wallarium/releases):** install
  `wallarium-cef158` from the same release as `wallarium`.
- **Recipe:** build `wallarium-cef158-bin`, the optional dependency of `wallarium-bin` and `wallarium-git`.
- **Release archive:** `install.sh` installs it unless you passed `--no-cef`; run it again
  without that flag to add it later (`--cef-archive FILE` uses an archive you already
  downloaded). Only if you need a custom location, set it up by hand:

  1. Download `cef_binary_158.0.7+g8900448+chromium-158.0.8127.108_linux64_minimal.tar.bz2` from
     <https://cef-builds.spotifycdn.com/index.html> (Linux 64-bit, version 158.0.7, "Minimal
     Distribution").
  2. Copy its runtime files into one flat folder, for example `~/.local/opt/wallarium/cef158`:

     ```sh
     D=~/.local/opt/wallarium/cef158
     tar -xjf cef_binary_158.0.7*_linux64_minimal.tar.bz2
     cd cef_binary_158.0.7*_linux64_minimal
     mkdir -p "$D/locales"
     cp Release/libcef.so Release/libvk_swiftshader.so \
        Release/v8_context_snapshot.bin Release/vk_swiftshader_icd.json \
        Resources/icudtl.dat Resources/resources.pak \
        Resources/chrome_100_percent.pak Resources/chrome_200_percent.pak "$D/"
     cp Resources/locales/*.pak "$D/locales/"
     chmod -R go-w "$D"
     ```

     Use real files, not symbolic links, and keep the folder writable only by you: Wallarium
     refuses a runtime that someone else could modify.
  3. Add the folder to `~/.local/share/wallarium/install.json` as `"cef_runtime"` (an absolute
     path, for example `"cef_runtime": "/home/you/.local/opt/wallarium/cef158"`) and restart the
     service: `systemctl --user restart wallarium.service`.

Web wallpapers also need a distribution with merged `/usr` (`/bin`, `/lib` and `/sbin` are links
into `/usr`). Nearly all current distributions qualify; on others the error names the entries that
are in the way.

### Web wallpapers on Ubuntu

This step is for the release archive; the deb package needs no manual step.

On Ubuntu 24.04 and 26.04 web wallpapers do not start until you add an AppArmor profile; scenes and
videos are not affected. Ubuntu forbids unprivileged programs to use user namespaces, and the
sandbox of web wallpapers (bubblewrap, and Chromium inside it) is built from them. Ubuntu's own
`bwrap-userns-restrict` profile, active on 26.04, is not enough: it lets bubblewrap start but
stops Chromium in it. `install.sh` tries the sandbox and warns when it is refused.

This profile allows bubblewrap and what it starts to use user namespaces:

```sh
sudo tee /etc/apparmor.d/wallarium-bwrap >/dev/null <<'EOF'
abi <abi/4.0>,
include <tunables/global>

profile wallarium-bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,
}
EOF
if [ -e /etc/apparmor.d/bwrap-userns-restrict ]; then   # Ubuntu 26.04
  sudo ln -sf /etc/apparmor.d/bwrap-userns-restrict /etc/apparmor.d/disable/
  sudo apparmor_parser -R /etc/apparmor.d/bwrap-userns-restrict
fi
sudo apparmor_parser -r /etc/apparmor.d/wallarium-bwrap
```

The cost: any program of any user on this machine can then get user namespaces through `bwrap`, which
Ubuntu restricts to make kernel bugs harder to exploit. On 26.04 this also turns off Ubuntu's own
profile for everything started through `bwrap`. To undo it, run
`sudo apparmor_parser -R /etc/apparmor.d/wallarium-bwrap`, delete that file and the link in
`/etc/apparmor.d/disable/`, and restart.

## First run

1. Start the service:

   ```sh
   wallarium-session start
   ```

   This passes your session's display variables to the systemd user manager and starts
   `wallarium.service`. Check it with `systemctl --user status wallarium.service`.
2. Open **Wallarium** from the application menu, or run `wallarium-picker`.
3. The setup wizard walks you through four steps: your library (Steam folders found, your own
   folders), the shared Wallpaper Engine assets (found automatically in
   `steamapps/common/wallpaper_engine/assets`; many scenes need them), the monitor, and a first
   wallpaper chosen from ones the engine reports as fully supported.
4. Optional: start the tray icon with `wallarium-tray`.

The picker works without the service too: you can browse the catalog, but applying needs the service.

## Start with your session

The unit is not enabled on install, because a wallpaper service has to start after your compositor,
inside your graphical session. Ask your compositor to run the launcher at login, as shown below. The
service then restores the wallpapers you had.

**niri** (`~/.config/niri/config.kdl`):

```kdl
spawn-at-startup "wallarium-session" "start"
spawn-at-startup "wallarium-tray" "--wait-for-host" "30"
```

Optionally, keep wallpapers visible in the overview backdrop with a layer rule. Anchor the pattern
as shown: Wallarium uses a second, invisible surface named `wallarium-input` for mouse input, and
an unanchored rule would move that one too.

```kdl
layer-rule {
    match namespace="^wallarium$"
    place-within-backdrop true
}
```

**Hyprland** (`~/.config/hypr/hyprland.lua`):

```lua
hl.on("hyprland.start", function()
    hl.exec_cmd("wallarium-session start")
    hl.exec_cmd("wallarium-tray --wait-for-host 30")
end)

hl.layer_rule({
    name    = "wallarium",
    match   = { namespace = "^wallarium$" },
    no_anim = true,
})
```

The layer rule is there because Hyprland fades every new background in: without it, Hyprland's own
background shows through for a moment each time you change the wallpaper. Hyprland 0.57 reads only
`hyprland.lua`; an older release that still uses `hyprland.conf` takes these lines instead (not
tested):

```ini
exec-once = wallarium-session start
exec-once = wallarium-tray --wait-for-host 30
```

**Sway** (`~/.config/sway/config`):

```
exec wallarium-session start
exec wallarium-tray --wait-for-host 30
```

Also remove or comment out the `output * bg ...` line of the default Sway config. It starts
`swaybg`, which covers Wallarium after every `swaymsg reload`.

**labwc** (`~/.config/labwc/autostart`) and other wlroots compositors with an autostart file:

```sh
wallarium-session start
wallarium-tray --wait-for-host 30 &
```

It is the same command on every desktop: it hands the display of your session to the service and starts
it. The service ends by itself when you log out. (`wallarium-session session`, which older versions of
this guide used outside niri and Plasma, does the same.)

### KDE Plasma

Create `~/.config/autostart/wallarium-plasma.desktop` with the absolute path of the launcher
(replace `/home/you`; with an AUR, deb or rpm package it is `/usr/bin/wallarium-session`):

```ini
[Desktop Entry]
Type=Application
Name=Wallarium
Exec=/home/you/.local/bin/wallarium-session start
OnlyShowIn=KDE;
```

For the tray icon, create `wallarium-tray.desktop` next to it with the same lines, `Name=Wallarium tray`
and `Exec=/home/you/.local/bin/wallarium-tray --wait-for-host 30` (`/usr/bin/wallarium-tray` with a
package). With the release archive, do not add the tray from the application list in System Settings:
that copies the path of the installed version, which an update removes.

Plasma draws its own picture, icons and widgets on the desktop. To see the icons on top of your
wallpaper, open Wallarium's settings and press **Show desktop icons above the wallpaper**: every
desktop, on all monitors and in all activities, gets the Plasma wallpaper type **Wallarium**, which the
installer and the packages add. **Return Plasma's previous wallpapers** gives each desktop back what it
had. For one monitor or activity only, right-click its desktop, open **Desktop and Wallpaper** and choose
the type there. The first time, the
settings window closes by itself when you apply the type; your choice is saved. With any other type
the wallpaper covers the icons, and the picker says so on the Monitors page. If the wallpaper reacts to
the mouse, it then also takes the right click, and the desktop menu does not open. Choose the type in
**System Settings → Wallpaper** instead. While Wallarium is not
running, a desktop of the type Wallarium is black. Choose another type before you uninstall
Wallarium.

### GNOME

**GNOME 49 or newer, Wayland.** GNOME lets no program draw behind the windows, so
Wallarium comes with a small GNOME Shell extension that puts its window there and reports covered and
fullscreen monitors. The release archive and a source build install it for you
(`~/.local/share/gnome-shell/extensions/wallarium@wallarium.github.io`), the AUR, deb and rpm packages
for all users
(`/usr/share/gnome-shell/extensions/wallarium@wallarium.github.io`).

What has been tested: the whole desktop on GNOME 50 with one monitor (Ubuntu 26.04 in a virtual
machine); the extension with two virtual monitors, different arrangements and scales on GNOME 49, 50
and 51. Several real monitors and real hardware have not been tested yet.

1. Log out and in once: GNOME finds new extensions only at login. The same is needed after an update
   that changes the extension.
2. Switch it on with `gnome-extensions enable wallarium@wallarium.github.io` in a terminal, or in the
   Extensions app if you have it (Ubuntu does not install it by default).
3. Start the service with `wallarium-session start` and choose a wallpaper.
4. To start with your session, create `~/.config/autostart/wallarium-gnome.desktop` (replace
   `/home/you`; with an AUR, deb or rpm package the path is `/usr/bin/wallarium-session`):

   ```ini
   [Desktop Entry]
   Type=Application
   Name=Wallarium session
   Exec=/home/you/.local/bin/wallarium-session start
   OnlyShowIn=GNOME;
   NoDisplay=true
   ```

5. For the tray icon, create `wallarium-gnome-tray.desktop` next to it with the same lines,
   `Name=Wallarium tray` and `Exec=/home/you/.local/bin/wallarium-tray --wait-for-host 30`
   (`/usr/bin/wallarium-tray` with a package). GNOME shows tray icons only with the extension
   "AppIndicator and KStatusNotifierItem Support"; Ubuntu has it switched on from the start.

Desktop icons stay above the wallpaper. With them switched on, as on Ubuntu, the wallpaper does not
react to the mouse. Without them it does, but then a wallpaper that uses the mouse also takes the
right click, and the desktop menu of GNOME does not open over it. The overview and the lock screen show the GNOME background.

### Cinnamon, MATE, XFCE

**X11, experimental:** the AUR, deb and rpm packages install an autostart entry for these
desktops. With the release archive, create `~/.config/autostart/wallarium.desktop` yourself, with
the absolute path of the launcher (replace `/home/you`):

```ini
[Desktop Entry]
Type=Application
Name=Wallarium session
Exec=/home/you/.local/bin/wallarium-session start
OnlyShowIn=X-Cinnamon;XFCE;MATE;
NoDisplay=true
```

`--wait-for-host 30` lets the tray wait up to 30 seconds for your panel to appear. Without a panel
that shows tray icons the tray exits with code 3 and a message; that is expected, and the picker is
still in the application menu.

## Updating

- **Packages from the repository:** they come with the updates of your system (`apt upgrade`, `dnf upgrade`,
  `pacman -Syu` or the software center). The wallpaper service restarts by itself if it is running. The tray
  icon and an open picker stay at the old version until you start them again or log in.
  On Arch, `pacman -Syu` may stop with `wallarium: signature from … is invalid` shortly after a new version of
  Wallarium comes out. The database and its signature are two files, and GitHub lets caches keep each of them
  for up to ten minutes (`max-age=600`), so for that time an old one may come with a new one. pacman then stops
  the **whole** update, not only that of Wallarium, and changes nothing. Run it again a few minutes later. If you
  cannot wait, put a `#` before `Include = /etc/pacman.d/wallarium.conf` in `/etc/pacman.conf` for the time of
  the update.
- **Home directory:** run the [same command](#one-command) as for the installation. The installer stops the
  running service, switches to the new version, keeps the previous one next to it and starts the service
  again if it was running. By hand, download the new archive and run its `install.sh`; to go back, run
  `install.sh` of the previous archive. The browser runtime of an earlier version is removed once neither of
  the two kept versions uses it.
- **Recipe:** rebuild the package from the new recipe with `makepkg -si`: stop the service before
  (`systemctl --user stop wallarium.service`) and start it afterwards (`wallarium-session start`). For web
  wallpapers Wallarium 0.1.0 needs `wallarium-cef158-bin`; remove the old runtime with
  `sudo pacman -R wallarium-cef135-bin`.

Your settings file, `~/.config/wallarium/config.toml`, is kept between versions. If the format of what the
service remembers for itself has changed, the old file is moved aside as `<name>.old-v<N>` and that part starts
clean. Version 0.1.0 and earlier had no settings file: after an update from them you choose your wallpapers
again. Your Steam library is never touched.

## Uninstalling

1. Remove the autostart lines you added.
2. `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --remove` stops the service and
   removes the packages, the repository with its key and a copy in the home directory. Your settings and
   chosen wallpapers stay. By hand:
   **Ubuntu, Debian:** `sudo apt purge wallarium wallarium-web wallarium-cef158 wallarium-repository`.
   **Fedora:** `sudo dnf remove wallarium wallarium-web wallarium-cef158 wallarium-repository`. rpm keeps the key;
   `sudo rpmkeys --delete FINGERPRINT` removes it.
   **Arch:** `sudo pacman -Rn wallarium wallarium-web wallarium-cef158 wallarium-repository` (from a recipe:
   `wallarium-bin` or `wallarium-git`). The line in `/etc/pacman.conf` goes with the package.
   **Release archive:** run `./uninstall.sh` from the archive. It stops the service and removes the
   releases, launcher, unit, runtime Store, menu entries, icons and the CEF runtime, and the folders of the
   Plasma wallpaper type and the GNOME extension with everything in them, your changes included.
   `./uninstall.sh --purge` removes settings and saved wallpapers too.
3. Optionally remove your settings and saved state: `~/.config/wallarium`, `~/.cache/wallarium`,
   `~/.local/share/wallarium` and `~/.local/state/wallarium`. After stopping the service you can
   also remove its runtime Store at `$XDG_RUNTIME_DIR/wallarium/store` and the store of earlier
   versions at `~/.local/state/wallarium-store`, which is no longer used.

## Installing a source build

After [building from source](../../README.md#building-from-source), install the build as your user
service and add the picker and tray. Run these from the repository; `engine-install` and
`gui-install` accept `--dry-run` to print their plan first.

```sh
# Engine, helpers, launcher and systemd user unit; starts the service.
python3 tools/package.py engine-install --release-dir wallarium-dev \
  --from-target target/release --start

# Picker, tray, Plasma wallpaper type and GNOME extension from the same release; add --niri-autostart
# to start the tray with niri.
REL=~/.local/opt/wallarium/releases/wallarium-dev
python3 tools/package.py gui-bundle --release-dir "$REL" \
  --target-dir target/release --data-dir crates/wlr-gui/data
python3 tools/package.py gui-install --release-dir "$REL"
```

Add `--cef-runtime /absolute/path/to/cef158` to `engine-install` to enable web wallpapers (see
[the CEF runtime](#web-wallpapers-the-cef-runtime) for the folder layout). For a newer build, run
`engine-install` again with a new `--release-dir` name; `gui-uninstall` removes the menu
entries, the Plasma wallpaper type and the GNOME extension, except files you changed.
