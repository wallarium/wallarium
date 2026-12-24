# Installing Wallarium

English | [Русский](ru/install.md)

- [One command](#one-command)
- [Before you start](#before-you-start)
- [First run](#first-run)
- [Start with your session](#start-with-your-session): [niri](#niri), [Hyprland](#hyprland), [Sway](#sway), [labwc](#labwc),
  [KDE Plasma](#kde-plasma), [GNOME](#gnome), [Cinnamon, MATE, XFCE](#cinnamon-mate-xfce)
- [Web wallpapers](#web-wallpapers)
- [Updating](#updating) and [coming from 0.1.0](#coming-from-010)
- [Uninstalling](#uninstalling)
- For the curious: [adding the repository by hand](#adding-the-repository-by-hand), [what the packages do](#what-the-packages-do)

To install from an archive, a recipe or your own build, see [installing by hand](install-manual.md).

## One command

Open a terminal on your desktop and run this as your own user, without `sudo`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh
```

It shows its plan and asks before it changes anything. When it needs root, it asks for that itself. You can run it again at any time:
it updates Wallarium and keeps your choices.

| Your system (x86-64) | What happens | Updates |
|---|---|---|
| Ubuntu 24.04 and later, Debian 13 and later, Fedora 44, Arch, and systems based on them | adds the signed Wallarium repository and installs the packages | with the updates of your system |
| other distributions with glibc 2.39 or newer; a read-only `/usr`, as on Fedora Silverblue and SteamOS; no root | installs an archive into your home directory | run the same command again |

- **On Arch** it runs `pacman -Syu`, so the rest of the system is updated too: Arch does not support partial updates.
- **Without `curl`,** as on a fresh Ubuntu or Debian: `wget -qO- https://wallarium.github.io/wallarium/install.sh | sh`
- **To read the script first,** download it, look at it and run `sh install.sh`.
- **If you installed the archive before,** the command replaces it with the packages and keeps your settings. To stay with the archive, always add
  `--home`. Your own changes in the GNOME extension or the Plasma wallpaper type of Wallarium are deleted with the archive: copy them first.

Options go after `sh -s --`, for example `curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --no-web`:

| Option | Meaning |
|---|---|
| `--web`, `--no-web` | with or without web wallpapers, instead of the question; `--web` also adds them later |
| `--home` | install into the home directory; remove installed Wallarium packages first |
| `--remove` | remove Wallarium and its repository; settings and chosen wallpapers stay |
| `--yes` | ask nothing |
| `--dry-run` | only show the plan |

In a script without a terminal it asks nothing: a new installation gets web wallpapers, an update keeps what is there.

## Before you start

1. **Install Wallpaper Engine in Steam.** You never run it, Wallarium only needs its files. If Steam does not offer to install it, open Steam's
   settings, **Compatibility**, and enable Steam Play for all other titles. It is installed when your Steam library has the folder `steamapps/common/wallpaper_engine`.
2. **Subscribe to some wallpapers** in the [Workshop](https://steamcommunity.com/app/431960/workshop/) and wait until Steam has downloaded them.

Wallarium finds Steam by itself, also from Flatpak and Snap, and all its library folders.

The packages bring everything they need except the driver of an NVIDIA card. For the archive in the home directory you need `tar`, `zstd`, Python 3.9 or newer, a systemd user session with cgroup v2, and
these:

| Distribution | Packages |
|---|---|
| Arch, CachyOS, EndeavourOS, Manjaro | `vulkan-icd-loader`, a Vulkan driver (`vulkan-intel`, `vulkan-radeon` or `nvidia-utils`), `ffmpeg`, `bubblewrap`, `libpulse` |
| Debian, Ubuntu | `libvulkan1`, `mesa-vulkan-drivers` (or the NVIDIA driver), `ffmpeg`, `bubblewrap`, `libpulse0`, `bzip2`, `binutils` |
| Fedora | `vulkan-loader`, `mesa-vulkan-drivers` (or the NVIDIA driver), `ffmpeg-free` with `openh264` for H.264, or `ffmpeg` from RPM Fusion for HEVC too, `bubblewrap`, `pulseaudio-libs`, `bzip2`, `binutils` |

Sound works with PulseAudio and with PipeWire. `ffmpeg`, `ffprobe` and `bwrap` must be in `/usr/bin` and belong to
root; copies in your home directory are not used.

## First run

1. **On GNOME only:** log out and in, then run `gnome-extensions enable wallarium@wallarium.github.io`.
2. Open **Wallarium** from the application menu, or run `wallarium-picker`. The window starts the wallpaper service if it is not running.
3. A short wizard asks four things: where your wallpapers are, where the shared files of Wallpaper Engine are, which monitor to use and which
   wallpaper to start with. It finds the first two in Steam. Press **Set on …** at the end.
4. [Make Wallarium start with your session](#start-with-your-session).

If the wizard has nothing to suggest, finish it and choose in the library.

On KDE Plasma the wallpaper covers the desktop icons. [One button brings them back](#kde-plasma).

## Start with your session

Wallarium ends when you log out. To have your wallpapers back at the next login, let your desktop run one command:

```sh
wallarium-session start
```

It is the same on every desktop. The tray icon is a second command, `wallarium-tray --wait-for-host 30`: it waits up to 30 seconds for your panel.
Leave it out if you do not want the icon. Both work from the next login on; for now, just open Wallarium.

After an installation into the home directory the commands are in `~/.local/bin`. If your system does not find them, write the full
path in the examples below, such as `/home/you/.local/bin/wallarium-session`, and run `PATH=~/.local/bin:$PATH` in the terminal first.

### niri

In `~/.config/niri/config.kdl`:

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

### Hyprland

In `~/.config/hypr/hyprland.lua`:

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

### Sway

In `~/.config/sway/config`:

```
exec wallarium-session start
exec wallarium-tray --wait-for-host 30
```

Also remove the line `output * bg ...` of the default config. It starts `swaybg`, which covers Wallarium after every `swaymsg reload`.

### labwc

In `~/.config/labwc/autostart`; other wlroots desktops with such a file work the same way:

```sh
wallarium-session start
wallarium-tray --wait-for-host 30 &
```

### KDE Plasma

Run this once in a terminal. The first `printf` adds Wallarium to the autostart, the second its tray icon. `command -v wallarium-session` has to print a path
before you do.

```sh
mkdir -p ~/.config/autostart
printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-session)" >~/.config/autostart/wallarium-plasma.desktop
printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=KDE;\n' \
  "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-tray.desktop
```

Do not add the tray icon from the application list in System Settings if Wallarium is in your home directory: that remembers the path of one
version, and an update removes it.

**Desktop icons.** Plasma draws its own picture, icons and widgets, and the wallpaper covers them. To have the icons on top, open **Settings → Desktop icons in
KDE Plasma** in Wallarium and press **Show desktop icons above the wallpaper**.

- This gives every desktop, on all monitors and in all activities, the Plasma wallpaper type **Wallarium**. **Return Plasma's previous wallpapers**
  undoes it.
- For one monitor or activity only, right-click its desktop, open **Desktop and Wallpaper** and choose the type there. The first time, that window
  closes by itself; your choice is saved.
- If the right click does not open the menu, the wallpaper takes it. Choose the type in **System Settings → Wallpaper** instead.
- With this type the wallpaper does not react to the mouse, and the desktop is black while Wallarium is not running.

### GNOME

GNOME 49, 50 or 51 on Wayland. GNOME lets no program draw behind the windows, so Wallarium comes with a small extension for it. If you have switched it on already, go to step 3.

1. Log out and in once: GNOME finds new extensions only at login. Do the same after an update that changes the extension.
2. Switch it on with `gnome-extensions enable wallarium@wallarium.github.io`, or in the Extensions app if you have it.
3. Run this once in a terminal. The first `printf` adds Wallarium to the autostart, the second its tray icon. `command -v wallarium-session` has to print a
   path before you do.

   ```sh
   mkdir -p ~/.config/autostart
   printf '[Desktop Entry]\nType=Application\nName=Wallarium\nExec=%s start\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-session)" >~/.config/autostart/wallarium-gnome.desktop
   printf '[Desktop Entry]\nType=Application\nName=Wallarium tray\nExec=%s --wait-for-host 30\nOnlyShowIn=GNOME;\n' \
     "$(command -v wallarium-tray)" >~/.config/autostart/wallarium-gnome-tray.desktop
   ```

GNOME shows tray icons only with the extension “AppIndicator and KStatusNotifierItem Support”. Ubuntu has it switched on from the start.

- **Desktop icons** stay above the wallpaper. While they are shown, as on Ubuntu, the wallpaper does not react to the mouse.
- **Without desktop icons** it does, but then a wallpaper that uses the mouse also takes the right click, and the desktop menu does not open over it.
- **The overview and the lock screen** show GNOME's own background.

Tested: the whole desktop on GNOME 50 with one monitor, in a virtual machine; the extension alone on 49, 50 and 51 with two virtual monitors.

### Cinnamon, MATE, XFCE

Experimental, on X11. The packages start Wallarium at login by themselves. After an installation into the home directory, run the commands from
[KDE Plasma](#kde-plasma) with `OnlyShowIn=X-Cinnamon;XFCE;MATE;` in place of `OnlyShowIn=KDE;`.

## Web wallpapers

They need a browser runtime: 120 MB more to download as a package, 340 MB in the home directory. The installer asks about it. To add it later:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --web
```

If you keep Wallarium in your home directory, end it with `--home --web`. Then restart the service: `systemctl --user restart wallarium.service`. With the packages,
`--no-web` removes the browser again.

The package `cef` of your distribution is a different version and does not work in its place. To use a runtime from another folder, see
[installing by hand](install-manual.md#the-browser-runtime-in-a-folder-of-your-own).

Web wallpapers also need a distribution where `/bin`, `/lib`, `/lib64` and `/sbin` are links into `/usr`. Nearly all current ones are like that.

### Web wallpapers on Ubuntu

This is only for an installation in the home directory. With the packages there is nothing to do.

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

## Updating

**The packages** come with the updates of your system: `apt upgrade`, `dnf upgrade`, `pacman -Syu` or the software center. The wallpaper service
restarts by itself, so the wallpapers disappear for a moment. An open window and the tray icon stay at the old version until you log in
again.

**In the home directory,** run [the command](#one-command) again, with `--home` if your system has packages too. It keeps the previous version next to the new one.

Your settings, `~/.config/wallarium/config.toml`, are kept. If the format of something the service remembers for itself has changed, that file is
moved aside as `<name>.old-v<N>`. Your Steam library is never touched.

<details>
<summary><b>On Arch: “signature from … is invalid”</b></summary>

On Arch, `pacman -Syu` may stop with `wallarium: signature from … is invalid` shortly after a new version of
Wallarium comes out. The database and its signature are two files, and GitHub lets caches keep each of them
for up to ten minutes (`max-age=600`), so for that time an old one may come with a new one. pacman then stops
the **whole** update, not only that of Wallarium, and changes nothing. Run it again a few minutes later. If you
cannot wait, put a `#` before `Include = /etc/pacman.d/wallarium.conf` in `/etc/pacman.conf` for the time of
the update.

</details>

### Coming from 0.1.0

1. Run [the command](#one-command) once. It replaces the archive or the packages of 0.1.0; a package you
   [built from a recipe](install-manual.md#arch-linux-building-from-a-recipe) may have to go first. From then on your system knows about new versions.
2. Log out and in. On GNOME this also loads the new extension.
3. Choose your wallpapers and settings again, this one time. Some that 0.1.0 refused, such as DOOM Visualizer, play now. They now live in [one file](configuration.md#the-settings-file) that updates keep.
4. If you already start Wallarium at login, change nothing: the old path and the old `wallarium-session session` still work. If you do not,
   [add it now](#start-with-your-session): Wallarium ends when you log out.

The same wallpaper on two monitors now has one speed and one mouse setting. Its own properties, such as colours, can still differ.

## Uninstalling

1. On KDE Plasma, press **Return Plasma's previous wallpapers** in Wallarium's settings if you had switched the desktop icons on.
2. Run:

   ```sh
   curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --remove
   ```

3. Remove the autostart lines you added; on Plasma and GNOME, `rm ~/.config/autostart/wallarium-*.desktop`.

Your settings and the list of chosen wallpapers stay. To remove them too, delete `~/.config/wallarium`, `~/.cache/wallarium`,
`~/.local/share/wallarium` and `~/.local/state/wallarium`.

To do it without the script, see [removing by hand](install-manual.md#removing-by-hand).

## Adding the repository by hand

The [one command](#one-command) does this for you. The package `wallarium-repository` adds the address of the repository and the key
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

**Arch, CachyOS and others with pacman 6.1 or newer:** the third command adds the line
`Include = /etc/pacman.d/wallarium.conf` to `/etc/pacman.conf`:

```sh
curl -fLO https://wallarium.github.io/wallarium/wallarium-repository.pkg.tar.zst
sudo pacman -U ./wallarium-repository.pkg.tar.zst
sudo /usr/share/libalpm/scripts/wallarium-repository add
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
  that lets the engine start the browser sandbox. The step [described above](#web-wallpapers-on-ubuntu)
  is not needed, and Ubuntu's own rules for bubblewrap stay as they are.
- **Fedora:** the package brings `ffmpeg-free`, which plays H.264 through Fedora's `openh264` package but
  not HEVC. For HEVC, replace it with the full FFmpeg from RPM Fusion:

  ```sh
  sudo dnf install https://mirrors.rpmfusion.org/free/fedora/rpmfusion-free-release-$(rpm -E %fedora).noarch.rpm
  sudo dnf swap ffmpeg-free ffmpeg --allowerasing
  ```
