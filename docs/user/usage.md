# Using Wallarium

English | [Русский](ru/usage.md)

Wallarium has three parts:

- **the service** (`wallarium.service`, a systemd user service) draws the wallpapers, remembers
  which wallpaper goes on which monitor and applies the power rules;
- **the picker** (`wallarium-picker`, "Wallarium" in the application menu) is where you choose and
  tune wallpapers;
- **the tray icon** (`wallarium-tray`) gives quick pause, resume, stop and start.

The picker and the tray only talk to the service; closing them does not stop your wallpapers.

- [The picker](#the-picker)
- [The tray icon](#the-tray-icon)
- [Command line](#command-line)

## The picker

Open it from the application menu, from the tray, or with `wallarium-picker`. Only one window runs
at a time: starting it again brings the open window to the front. The window has three pages:
the catalog, **Monitors** and **Settings**. The interface is in English or Russian (Settings,
"Language / Язык"; by default it follows the system).

### Catalog

The catalog shows your Steam Workshop subscriptions, your own Wallpaper Engine projects ("my
projects") and any folders you add in Settings, Library. Each card shows the preview, the title, the
type (scene, video, web, preset, application) and badges: on which monitor it is, partially
supported or not supported (hover for the reason). Animated previews play only for the card under
the mouse and the selected wallpaper, so the open window stays light.

- **Search** matches words in the title, tags and Workshop ID. Case does not matter.
- **Filters:** type, tag, content rating (all, no 18+, everyone only) and "only supported". Sorting:
  by name, newest first, by type. Filters and sorting are remembered.
- **Compatibility** is checked by the engine: the selected wallpaper at once, the rest of the library
  in the background (Settings, Library, "Check all wallpapers in advance").
- **Keyboard:** arrows move between cards, Home and End jump to the first and last card, PageUp and
  PageDown scroll, Enter applies, Ctrl+Enter applies from anywhere on the page, Esc clears the
  search, Ctrl+F or `/` jumps to the search field.

### Details and applying

Select a card to see a large preview, title, type, tags, description and the engine's compatibility
verdict in the details panel. If the engine finds an unsupported feature while loading a scene,
the card shows **Not supported**. The reason is visible when you hover over the card and in the
details panel. The **Apply** button is disabled and reads **Not supported by the engine**.

If the service is running, you can still press **Apply** while the check is pending or if it failed
to finish. If the engine refuses the wallpaper, the previous wallpaper stays in place.
Open **Details** in the message to see why. See [compatibility](compatibility.md#how-a-refusal-reaches-you).

1. Under the details, a map shows your monitors in their real arrangement, each with its current
   wallpaper. Click monitors to select them, or choose **All monitors**. A disconnected monitor can be
   selected too: the wallpaper starts when it is plugged in.
2. Press **Apply** ("Apply on eDP-1", "Apply on selected (2)"). The picker confirms once every
   selected monitor shows the first frame of the new wallpaper.

Applying changes only the wallpaper: frame rate, placement and other monitor settings stay. When
several monitors show the same wallpaper, the service may draw it once for all of them (see
[shared process](configuration.md#shared-process)); you do not have to choose.

After a change the service may keep the previous scene or video loaded and paused, so that going
back to it on the same monitor does not load it again. Kept wallpapers use memory: at most 8 on all
monitors together, for up to 10 minutes after the last change; both numbers
[can be changed](configuration.md#recent-wallpapers). If memory is short at the moment
of the change, the previous wallpaper is closed at once. Web wallpapers, wallpapers drawn by a shared
process and, when hardware decoding is installed, videos are not kept.

### Properties and presets

**Properties** lists the wallpaper's own settings in the author's order: sliders, switches,
colours, lists and text. Changes show on screen at once while you drag and are saved when you
release. Each changed property has its own reset button, and **Reset to author's values** resets all.
**Preset** offers the presets you have installed for this wallpaper. Properties can be changed while
the wallpaper is on at least one monitor; the change applies to every monitor that shows it.

### Sound

Sound belongs to the wallpaper, not to a monitor: one volume, one **Mute** and one **React to sound**
switch for every monitor that shows it. Wallpaper sound is off (volume 0) by default.

- The volume changes immediately while the wallpaper is playing. You can also set it before you
  apply a wallpaper; it then starts at that volume.
- **React to sound** lets audio-reactive wallpapers (visualizers) follow the music the computer is
  playing. Only the system sound output is analysed, never the microphone, and nothing is recorded.
  In silence such a wallpaper can be empty or black: that is how its author made it.
  Your mixer may still show a recording stream; that is how desktop sound is captured.
- By default the wallpaper is muted automatically while another application plays sound, and
  comes back 3 seconds after it stops.

### Monitors page

Lists every monitor the service knows, with its wallpaper and state (running, paused and why,
waiting for monitor, failed). Check one or more monitors and change their settings together:

- **Pause / Resume, Start / Stop, Remove** for the checked monitors; **Pause all**, **Stop all** and
  **Start all** for everything. "Stop" keeps the assignment; "Remove" clears it.
- **Frame rate:** a limit from 1 to 240 frames/s (default 30), or **In step with the monitor** for
  every n-th refresh with even frame spacing. The map shows the frame rate each monitor really gets.
- **Speed of effects:** plays a scene's animation and sound, or a video, faster or slower (0.25×
  to 4× for scenes, up to 2× for videos; not for web wallpapers). The speed belongs to the wallpaper: it
  is the same on every monitor that shows it.
- **Placement:** **Fill** (crop the edges, default), **Fit** (whole picture with bars) or
  **Stretch**.
- **This wallpaper reacts to the mouse:** turn mouse input off for the wallpaper, on every monitor that shows it.
- **Power saving:** what to do when the monitor is **Covered by windows** (default: lower to
  15 frames/s) and under a **Fullscreen window** (default: pause). See
  [power rules](configuration.md#power-rules).
- **Advanced** (videos only): **Video color conversion on the CPU (compatibility)**, for the wallpaper on
  every monitor.
- **Forget** removes a disconnected monitor and its settings.
- **Recover** restarts a monitor that needs recovery after a failure. While there is no button and the
  monitor says "Restarting…", the wallpaper starts again by itself.

Settings on this page take effect with **Apply** (the frame-rate and speed sliders apply at once).

### Settings

- **Language / Язык**, **Appearance** (theme, text size).
- **Library:** sources found (Steam sources can be switched off), add or remove your own folders,
  **Rescan**, the Wallpaper Engine **Resources folder…** (the shared `assets`), and **Run the setup
  wizard again**.
- **Wallpaper service:** its state, **Start the service** when it is not running and **Turn off** to
  shut it down completely (wallpapers disappear, assignments are kept). Also says whether the tray
  icon can be shown in this session.
- **Performance:** **Save power automatically** (the main switch for all automatic pauses and
  slowdowns), rules for **Idle**, **Screen locked** and **On battery**, **Draw identical wallpapers
  once for all monitors**, and **Wallpapers react to the mouse**.
- **About:** version and licences.

## The tray icon

Start it with `wallarium-tray` (or from the application menu). The icon shows the state: running,
paused, failed, or no connection to the service; its tooltip says how many monitors run and which
ones wait for a monitor or are restarting.

- **Click:** open the picker.
- **Menu:** **Open the wallpaper picker**, **Settings**, then depending on the state **Pause** or
  **Resume** (all monitors), **Stop wallpapers**, **Start wallpapers**, **Start stopped
  wallpapers**; **Start the service** when the service is not running, and a confirmed **Turn off**
  for the service; finally **Remove the tray icon**.

The tray needs a panel that shows StatusNotifierItem icons: Waybar (with its `tray` module), KDE
Plasma, DankMaterialShell and similar. GNOME needs the "AppIndicator and KStatusNotifierItem Support"
extension. Without such a panel `wallarium-tray` exits with code 3 and explains why; use
`--wait-for-host SECONDS` (up to 300) if your panel starts after the tray.

## Command line

`wallarium --help` prints every option. The commands below do not touch the running service unless
they start with `wallarium manager`.

Most scenes need the shared Wallpaper Engine assets. Scenes also need the shader and script workers
that ship with Wallarium; with the release archive they are in the release folder under
`~/.local/opt/wallarium/releases/<release>/bin/`, with the AUR, deb and rpm packages in
`/usr/lib/wallarium/bin/`.

```sh
P=~/.local/share/Steam/steamapps/workshop/content/431960/1888636115   # a wallpaper project
A=~/.local/share/Steam/steamapps/common/wallpaper_engine/assets      # shared assets
BIN=/usr/lib/wallarium/bin                                            # where the workers are
WORKERS="--shader-worker $BIN/wlr-shader-worker --script-worker $BIN/wlr-script-worker"

wallarium inspect "$P" --assets "$A"            # type, properties, what is supported; no GPU
wallarium capture "$P" --assets "$A" $WORKERS \
  --output frame.png --time 5 --size 1920x1080  # render one frame to a PNG, offscreen
wallarium preview "$P" --assets "$A" $WORKERS \
  --size 960x540 --duration 10 --fps 30         # play in a normal window for 10 s
```

Useful options for `capture`, `preview` and `background`:

- `--set NAME=VALUE` sets a wallpaper property (repeatable); `--preset DIR` applies a preset.
- `--fps 1..240` is an upper limit; `--fit cover|contain|stretch`; `--playback-rate 0.25..4`.
- `--audio-volume 0..100` (sound is off by default), `--mute`, `--audio-source default-monitor`.
- `--pointer on|off` turns mouse input on or off.
- Web wallpapers need `--web-helper $BIN/wlr-cef-helper --web-runtime /path/to/cef158`; a web
  preview lasts at most 20 s.
- Video wallpapers decode on the GPU with `--video-hwdec $BIN/wlr-video-hwdec`
  (`preview`, `background`); without it they decode on the CPU. `capture` always uses the CPU.

`wallarium background "$P" --monitor eDP-1 --forever` draws a wallpaper on one output without the
service, until you stop it. It is meant for testing; for everyday use let the service do it.

### Controlling the service

The Linux service keeps its runtime state in your runtime directory. A service restart uses the
same Store. When the runtime directory is removed at logout or reboot, the next start loads your
settings file again. Stopped monitors stay stopped; previous failures are forgotten.

```sh
wallarium manager status                    # monitors, wallpapers, state, problems
wallarium manager pause  --output eDP-1     # pause one monitor (repeat --output)
wallarium manager resume --output eDP-1
wallarium manager stop                      # stop the wallpapers (your choice is kept)
wallarium manager start                     # start them again; with --output also one the service gave up
wallarium manager recover                   # try again where the service has given up
wallarium manager change --config change.json    # change wallpapers and settings from a file
```

The commands find the running service themselves. If it is not running, they say so and name the
command that starts it. To address another service than the one of your session, name its state
directory with `--state-dir`, or its socket in `WLR_CONTROL_SOCKET`.

`wallarium manager --help` explains every command; for `change` see
[Settings from the command line](configuration.md#settings-from-the-command-line). Service logs: `journalctl --user -u wallarium.service`.

`wallarium-picker` also takes `--page catalog|monitors|settings`, and
`--select TEXT --apply [--all-monitors]` to find a wallpaper by title and apply it, which is handy
for key bindings:

```sh
wallarium-picker --select "Winter Comfy" --apply --all-monitors
```

That opens the window. `wallarium-picker --list` prints the library and `wallarium-picker --put DIR` puts a wallpaper on
monitors without a window, for launchers and scripts: see [the library](control-socket.md#the-library).

### Following the wallpaper from a script

`wallarium manager watch` prints what the service reports, one JSON object a line, and stays running.
With `--pictures` it also gives a picture of each wallpaper once that wallpaper has settled on screen, so
other programs can take their colors from it. It waits for the service when it is not running and reconnects
after a restart; it does not poll.

```sh
# the whole system follows the colors of the live wallpaper (needs jq and matugen)
wallarium manager watch --pictures |
  jq --unbuffered -r 'select(.type == "wallpaper-shown" and .output == "DP-1") | .picture // empty' |
  while IFS= read -r picture; do
    [ "$picture" = "$last" ] || matugen image "$picture"
    last=$picture
  done
```

After a restart of the service the same picture comes again, so the script skips it. For pywal put
`wal -n -i` in place of `matugen image`. Drop
`and .output == "DP-1"` if you have one monitor. Start the script with your session, for example from
`spawn-at-startup` in niri.

Programs that can open a socket do not need the command, see [the control socket](control-socket.md).
