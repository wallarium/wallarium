# Installing by hand

English | [Русский](ru/install-manual.md)

Most people need only [one command](install.md#one-command). This page is for the other ways.

- [Release archive](#release-archive)
- [Arch Linux: building from a recipe](#arch-linux-building-from-a-recipe)
- [The browser runtime in a folder of your own](#the-browser-runtime-in-a-folder-of-your-own)
- [Installing a source build](#installing-a-source-build)
- [Removing by hand](#removing-by-hand)

The package repository without the script is described [on the installation page](install.md#adding-the-repository-by-hand).

## Release archive

The [one command](install.md#one-command) with `--home` downloads, checks and installs the archive for you;
the steps below do the same by hand.

The archive runs on x86-64 distributions with **glibc 2.39 or newer**: Ubuntu 24.04 and later,
Debian 13 and later, current Fedora and Arch, and what is based on them. On Ubuntu, web wallpapers need
[one more step](install.md#web-wallpapers-on-ubuntu). `getconf GNU_LIBC_VERSION`
prints your version; the installer checks it too. It does not run on Debian 12, Ubuntu 22.04 or
musl distributions such as Alpine; on older glibc systems
[build from source](../../README.md#building-from-source).

Hardware video decoding uses the FFmpeg libraries of your distribution: FFmpeg 6, 7, 8 and 9 are
supported, and the `ffmpeg` package brings them. With another FFmpeg version videos still play,
decoded on the CPU.

Download `wallarium-NEXT_VERSION-x86_64-linux.tar.zst` and the `.sha256` file next to it from the
[releases page](https://github.com/wallarium/wallarium/releases/latest). Then:

```sh
sha256sum -c wallarium-NEXT_VERSION-x86_64-linux.tar.zst.sha256
tar --zstd -xf wallarium-NEXT_VERSION-x86_64-linux.tar.zst
cd wallarium-NEXT_VERSION-x86_64-linux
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
- adds **Wallarium** to your application menu, the wallpaper type **Wallarium** to KDE Plasma and the
  Wallarium extension to GNOME Shell;
- records the installation in `~/.local/share/wallarium/install.json`;
- links `wallarium`, `wallarium-picker` and `wallarium-tray` into `~/.local/bin`;
- on a Wayland session, starts the service, and the tray icon if your panel can show it (`--no-start` skips that;
  `--niri-autostart` also adds the tray to your niri config).

If a wallpaper you had before cannot start (its folder is gone, or web wallpapers are not available),
the installer still finishes and names the monitor and the reason at the end.

`./install.sh --help` lists all options. Make sure `~/.local/bin` is on your `PATH`, or call the
launcher by its full path.

To go back to the previous version, run `install.sh` of its archive. The browser runtime of an earlier version is removed once neither of the two
kept versions uses it.

Continue with [First run](install.md#first-run).

## Arch Linux: building from a recipe

The recipes are in this repository under `packaging/aur/`, for those who prefer `makepkg` to a package repository. They are not in the AUR.

- **`wallarium-bin`**: the prebuilt release.
- **`wallarium-git`**: builds the latest `main` from source (takes a while; needs `cargo`).
- **`wallarium-cef158-bin`**: the CEF runtime for web wallpapers.

```sh
git clone https://github.com/wallarium/wallarium.git
cd wallarium/packaging/aur/wallarium-bin && makepkg -si
```

To update, stop the service (`systemctl --user stop wallarium.service`), rebuild the package from the new recipe and start the
service again (`wallarium-session start`). If you still have `wallarium-cef135-bin`, build `wallarium-cef158-bin` and remove the old one:
`sudo pacman -R wallarium-cef135-bin`.

If you add the package repository later, its package replaces `wallarium-bin`. Remove `wallarium-git` yourself first: `sudo pacman -R wallarium-git`.

Continue with [First run](install.md#first-run).

## The browser runtime in a folder of your own

Web wallpapers run in Chromium Embedded Framework, exactly version **CEF 158.0.7**. Normally you get it in one of these ways:

- **Packages:** `wallarium-web` from the repository, or `wallarium-cef158` from the same [release](https://github.com/wallarium/wallarium/releases) as
  the package `wallarium` you downloaded.
- **Recipe:** `wallarium-cef158-bin`.
- **Archive:** `install.sh` installs it unless you pass `--no-cef`. Run it again without that option to add it later; `--cef-archive FILE` takes an
  archive you already have.

Only if it has to be in another place:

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
   strip --strip-unneeded "$D/libcef.so" "$D/libvk_swiftshader.so"   # from binutils
   chmod -R go-w "$D"
   ```

   Without `strip` the library is too large, and Wallarium refuses it. Use real files, not symbolic links, and keep the folder writable only by you: Wallarium
   refuses a runtime that someone else could modify.
3. Add the folder to `~/.local/share/wallarium/install.json` as `"cef_runtime"` (an absolute
   path, for example `"cef_runtime": "/home/you/.local/opt/wallarium/cef158"`) and restart the
   service: `systemctl --user restart wallarium.service`.

   With the packages, first copy the whole file `/usr/share/wallarium/install.json` there: Wallarium reads only one of the two. After an update, compare your
   copy with the new one.

## Installing a source build

After [building from source](../../CONTRIBUTING.md#building), install the build as your user
service and add the window and the tray icon. Run these from the repository; `engine-install` and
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
[the browser runtime](#the-browser-runtime-in-a-folder-of-your-own) for the folder layout). For a newer build, choose
a new release name and run all three commands with it, in `--release-dir` and in `REL`. `gui-uninstall` removes the menu
entries, the Plasma wallpaper type and the GNOME extension, except files you changed.

## Removing by hand

Stop the service first: `systemctl --user stop wallarium.service`.

- **Ubuntu, Debian:** `sudo apt purge wallarium wallarium-web wallarium-cef158 wallarium-repository`
- **Fedora:** `sudo dnf remove wallarium wallarium-web wallarium-cef158 wallarium-repository`. rpm keeps the key;
  `sudo rpmkeys --delete FINGERPRINT` removes it.
- **Arch:** `sudo pacman -Rn wallarium wallarium-repository`, and `wallarium-web wallarium-cef158` if you have them; built from a recipe, the package is called `wallarium-bin` or
  `wallarium-git`. The line in `/etc/pacman.conf` goes with the package.
- **Archive:** `./uninstall.sh` from the archive. It removes everything the installer added, and the folders of the Plasma wallpaper type and the
  GNOME extension with your changes in them. `./uninstall.sh --purge` removes settings and chosen wallpapers too.

What is left in your home directory is listed under [uninstalling](install.md#uninstalling). Two more folders may be there:
`$XDG_RUNTIME_DIR/wallarium`, which disappears after you log out, and `~/.local/state/wallarium-store` from earlier versions.
