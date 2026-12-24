# Troubleshooting

English | [Русский](ru/troubleshooting.md)

Start with the service log and status; they almost always say what is wrong and what to do.

```sh
journalctl --user -u wallarium.service -b          # service log of this boot
systemctl --user status wallarium.service          # is it running?
wallarium manager status                           # per-monitor state, problems, sound, power
```

The picker shows the same problems in plain words on the Monitors page, with the original message
under **Details**.

## The service does not start

- **`wallarium-session: command not found`.** With the release archive the launcher is in
  `~/.local/bin`; add it to `PATH` or use the full path.
- **The unit failed with `start-limit-hit`.** The service crashed five times within a minute. Read
  the log, fix the cause, then `systemctl --user reset-failed wallarium.service` and start it again.
- **The service runs after a crash, but shows nothing yet.** It waits for the wallpaper processes of the previous
  run and names them in `wallarium manager status`. After six seconds it ends them itself, and the wallpapers
  come back on their own; there is nothing to press. If it takes much longer, a process is stuck in the
  system or the graphics driver, and only a reboot ends it.

## The picker says "No connection to the wallpaper service"

The service is not running, or it runs under a different version. Press **Start the service** in the
picker or tray, or run `wallarium-session start`. After an update, restart the picker and tray too:
the picker, the tray and the service must come from the same release.

## The picker says "Cannot determine the address of the wallpaper service"

The line below the message says what to correct. Either the app was not opened from your desktop
session and `XDG_RUNTIME_DIR` is not set, or something is wrong with the folder
`$XDG_RUNTIME_DIR/wallarium`; `ls -ld "$XDG_RUNTIME_DIR/wallarium"` shows its owner and mode:

- It is yours but open to others: run `chmod 700 "$XDG_RUNTIME_DIR/wallarium"`.
- It belongs to another user, for example to root after Wallarium was run with `sudo`: remove it with
  `sudo rm -r "$XDG_RUNTIME_DIR/wallarium"` and start the service again.

## No wallpaper on the screen

- **Nothing on any monitor on GNOME.** The reason is shown in the picker and in the service log:
  - *"the Wallarium extension of GNOME Shell is not running"*: run
    `gnome-extensions enable wallarium@wallarium.github.io`. If GNOME answers that the extension does
    not exist, log out and in first: GNOME finds new extensions only at login. Then apply the
    wallpaper again.
  - *"needs GNOME 49 or newer"*: this GNOME cannot show Wallarium. Check with `gnome-shell --version`.
  - After an update of GNOME itself, `gnome-extensions info wallarium@wallarium.github.io` may say
    `OUT OF DATE`: this Wallarium does not know the new GNOME yet.
- **GNOME shows its own background in the overview and on the lock screen.** That is expected:
  Wallarium covers only the desktop.
- **The wallpaper is hidden behind another background.** Close other wallpaper programs (`swaybg`,
  `hyprpaper`, `swww`, Waywallen, linux-wallpaperengine): they use the same background layer. On
  Sway, `swaybg` comes from the `output * bg ...` line of the default config; remove that line.
- **The wallpaper is gone after logging out and in again.** The service ends with your session, so every
  login has to start it. Put `wallarium-session start` in the autostart of your desktop, as shown in
  [Start with your session](install.md#start-with-your-session). If it is there, the desktop of the last
  session may still be running without a screen, for example after the login manager was restarted while
  Plasma was starting, and the service stays with it. In a terminal of the new session run
  `systemctl --user stop wallarium.service`, then `wallarium-session start`.
- **The service ends right after the start.** `journalctl --user -u wallarium.service` says why. *"nobody
  listens on the display of this session"*: it was started for a session that is over. Started from a
  console or over SSH without a desktop session, it does not start at all, and starts at your next login.
- **The monitor shows "waiting for monitor".** The assignment is for a monitor name that is not
  connected. Monitor names come from the compositor (`niri msg outputs`, `hyprctl monitors`,
  `swaymsg -t get_outputs`).
- **The wallpaper crashed.** The service starts it again by itself: wait while the monitor says
  "Restarting…". After five crashes in a row, or ten within an hour, it stops trying and the monitor
  says why. Then choose another wallpaper or press **Recover**. A new login also tries once more.
- **An edit of `config.toml` does nothing.** Run `wallarium config check`: while the file has a mistake, the last
  good text stays in force. If the file is fine, look at the monitor in the picker: a wallpaper that this
  computer does not have or cannot show leaves the previous one in place, with the reason.
- **A wallpaper is paused although you are looking at it.** Check the reason in the picker ("Paused:
  idle", "Paused: fullscreen"). A window that fills the monitor counts as fullscreen on niri. Change
  the rule on the Monitors page or in Settings, Performance.

## A scene does not open

- **"Wallpaper Engine resources not found".** Many scenes use the shared assets from
  `steamapps/common/wallpaper_engine/assets`. Install Wallpaper Engine in Steam (see
  [install](install.md#before-you-start)) or point the picker to the folder: Settings, Library,
  **Resources folder…**.
- **Not supported** on the card. Hover over the card or open the details panel to see the reason.
  The disabled **Apply** button reads **Not supported by the engine**. See
  [supported features](features.md) and [compatibility](compatibility.md).
- **Wallpaper “…” was not applied** after pressing **Apply**. The check did not catch the problem
  before you applied the wallpaper. The previous wallpaper stays in place. Open **Details** in
  the message to see the reason. See [compatibility](compatibility.md#how-a-refusal-reaches-you).
- **"scene wallpapers are unavailable (path-missing)".** The shader or script worker named in
  `install.json` is missing or not trusted. Reinstall; on a source install, run `engine-install`
  again.

## Web wallpapers do not work

- **Web wallpapers are marked Unavailable, "Browser package needed".** The browser runtime is not
  installed or is from another version of Wallarium. Install it as described in
  [the CEF runtime](install.md#web-wallpapers-the-cef-runtime), then restart the wallpaper service.
- **"web wallpapers are unavailable (runtime-missing)".** The CEF 158 runtime is not installed or not listed in
  `install.json`. See [the CEF runtime](install.md#web-wallpapers-the-cef-runtime).
- **"path-missing" or "not-found".** The engine's own browser helper is missing. Reinstall Wallarium.
- **"wrong-version".** `install.json` still names the browser runtime of an earlier Wallarium, for example
  after an update with `--no-cef`. Run `install.sh` again without that option.
- **"untrusted" path.** The runtime folder or one of its parents is writable by other users, or the
  files are symbolic links. Copy real files and run `chmod -R go-w` on the folder.
- **Errors naming `/bin`, `/lib` or `/sbin`.** The sandbox needs a merged-`/usr` system.
- **"The wallpaper has an error, part of it may not work" or "The video or sound of this wallpaper is not supported"** under the
  wallpaper on the Monitors page. The trouble is in the page itself, and it goes on being shown. **Details** names the file when it is
  known; the journal may say more. A line there about the internet is no fault: wallpapers have no access to it,
  and many work without.
- **The page stays black for a few seconds.** Many web wallpapers load slowly on first start; this is
  the page loading, not a crash.
- **Low frame rate.** A web wallpaper gets a new frame only when its picture changes, so a page that
  animates for part of every second shows fewer frames than the limit; that is expected. Pages with
  heavy canvas or WebGL effects can be far slower. See [Known limitations](../../README.md#known-limitations).
- **A weather or news wallpaper shows nothing.** Network access is off for web wallpapers.
- **Part of the page is missing or does not move.** The [service log](#troubleshooting) has lines that
  start with `web:` and name what went wrong in the page: an error of its script, a file that is not in
  the project, or a video the browser cannot play.
- **The log says "the words of the page are left out".** The page knows a text you entered in the
  wallpaper's settings or the track being played, and could repeat it in its errors, so the log keeps
  only the kind of error and its place. That is not a fault. To see the words, start the service with
  the variable `WLR_WEB_TRACE=1`. **The log then contains private data** (keys, paths, a city, track
  names): read it before you share it, and remove the variable afterwards.

## Video problems

- **Video stutters or uses a lot of CPU.** Check the log for the decode path: Wallarium uses VA-API,
  or Vulkan Video on NVIDIA, when the GPU supports the codec and falls back to the CPU otherwise.
  Install your GPU's VA-API driver (`intel-media-driver` for Intel, the Mesa VA-API driver for AMD);
  NVIDIA needs FFmpeg 9, with an older one install `libva-nvidia-driver`. The reason
  `ffmpeg-libraries` means that the system has no FFmpeg libraries of a supported version (6 to 9):
  install the `ffmpeg` package of your distribution.
- **Colours look wrong.** On the Monitors page, Advanced, turn on **Video color conversion on the CPU
  (compatibility)**.
- **"Unsupported" video.** Some codecs and HDR or high-bit-depth formats are not supported; the
  message names the format.

## Sound

- **No sound.** Wallpaper sound is off by default: raise the volume in the picker's Sound section.
  While another application plays, wallpaper sound is muted automatically.
- **"Sound kept failing, so the wallpaper plays without sound".** The PulseAudio or PipeWire server
  was not reachable several times. Check `pactl info`, then change the volume of the wallpaper or
  apply it again: the sound comes back.
- **A recording icon appears.** Audio-reactive wallpapers listen to the computer's output (never the
  microphone). Turn off **React to sound** for that wallpaper if you do not want it.

## The tray icon does not appear

`wallarium-tray` needs a panel that shows StatusNotifierItem icons. Without one it exits with code 3.
On Waybar add the `tray` module; on GNOME enable the "AppIndicator and KStatusNotifierItem Support"
extension. If your panel starts after the tray, use `wallarium-tray --wait-for-host 30`. The picker
works without the tray.

## Fullscreen pause does not work on Hyprland or Sway

The service needs the compositor's IPC socket in its environment. `wallarium-session` passes it on
when the compositor itself runs it; a service started in another way, for example with
`systemctl --user start` or over SSH, does not have it. Use the autostart lines in
[Start with your session](install.md#start-with-your-session). `wallarium-session start` leaves a
running service as it is, so to repair this session stop the service first, in a terminal of that
session: `systemctl --user stop wallarium.service`, then `wallarium-session start`.

## The old background flashes when the wallpaper changes on Hyprland

Hyprland fades new backgrounds in. Add the layer rule from
[Start with your session](install.md#start-with-your-session).

## The desktop freezes or the graphics card is reset

A wallpaper is somebody else's program for your graphics card. Wallarium limits how much a scene may
compute for each pixel, but not how long the card works on it: a wallpaper that is made to be heavy can
occupy the card, and the driver may then reset it. The desktop can freeze or end with it. **Install
wallpapers you trust**, above all if a scene has few subscribers or no ratings.

If the card is reset twice while a wallpaper is running, Wallarium stops that wallpaper and says so. The
cause may still be something else: a reset takes the card away from every program, so another wallpaper,
a game or the driver can be behind it. **Start** runs the wallpaper again.

If the desktop itself ends twice soon after the wallpapers have started, they do not start by themselves at the
next login, so that you can get in. Choose another wallpaper, or press **Start** to try the same one.

## The wrong GPU is used

On machines with two GPUs, set `WLR_RENDER_NODE`; see
[Choosing the GPU](configuration.md#choosing-the-gpu-and-system-tools).

## Reporting a problem

Please open an issue at <https://github.com/wallarium/wallarium/issues> with:

- your distribution, compositor and GPU;
- the Workshop ID of the wallpaper;
- the relevant part of `journalctl --user -u wallarium.service -b`;
- the output of `wallarium inspect <project folder> --assets <assets folder>` for wallpaper problems.

A frame from `wallarium capture` (see [usage](usage.md#command-line)) helps for rendering bugs.
