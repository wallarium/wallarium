# Configuring Wallarium

English | [Русский](ru/configuration.md)

Almost everything here can be changed in the picker. This page explains what the settings do,
their defaults, and how to set them from the command line or a file.

- [The settings file](#the-settings-file)
- [Defaults](#defaults)
- [Frame rate](#frame-rate)
- [Placement](#placement)
- [Power rules](#power-rules)
- [Shared process](#shared-process)
- [Mouse input](#mouse-input)
- [Sound](#sound)
- [Web wallpapers](#web-wallpapers)
- [Settings from the command line](#settings-from-the-command-line)
- [Choosing the GPU and system tools](#choosing-the-gpu-and-system-tools)
- [Files and folders](#files-and-folders)

## The settings file

Everything you choose is kept in one text file, `~/.config/wallarium/config.toml`: wallpapers, frame rates,
sound, power rules and the settings of the window. Copy it to another computer and it looks the same there.

```toml
[monitor.any]                   # every monitor, unless a section below says otherwise
wallpaper = 2282120494          # Workshop number, or the name of a folder in your library
fps = 60

[monitor."DELL U2720Q"]         # one monitor by its model, on any connector
wallpaper = "aurora"
fps = "refresh/2"

[monitor.eDP-1]                 # one monitor by its connector
when_covered = "pause"

[wallpaper.2282120494]          # the wallpaper itself, wherever it is shown
volume = 30

[power]
on_battery = "20 fps"
```

- **Edit it or use the picker, as you like.** The service follows the file: a saved edit takes effect at once.
  The picker writes to the same file and changes only the lines it has to; your comments stay.
- **A new wallpaper is written down once it is on screen.** If it does not come up, the previous one stays and
  the file is not changed.
- **A mistake in the file** does not take your wallpapers away: the last good text stays in force and the
  picker says so. `wallarium config check` lists every mistake with its line and how to correct it.
- **A wallpaper that this computer does not have** affects only its own monitor, which keeps the previous one.
- If you **stopped** a monitor, editing the file does not start it again unless you give it another wallpaper.

## Defaults

| Setting | Default |
|---|---|
| Frame-rate limit | 30 frames/s |
| Placement | Fill the monitor (`cover`), centred |
| Wallpaper sound | Off (volume 0) |
| React to sound | On for audio-reactive wallpapers, listening to the default output (never the microphone) |
| Mute while other apps play | On |
| Mouse input | On, for wallpapers that use it |
| Monitor covered by windows | Lower to 15 frames/s |
| Fullscreen window on the monitor | Pause |
| Idle (no keyboard or mouse) | Pause after 10 minutes |
| Screen locked | Pause |
| On battery | No change |
| Identical wallpapers on several monitors | Drawn once (shared process) |
| Web wallpapers: network | Off (only files of the wallpaper itself) |
| Web wallpapers: rendering | Hardware, if available |
| Video decoding | Hardware (VA-API) when possible, CPU otherwise |
| Start with the session | Off until you set it up ([install](install.md#start-with-your-session)) |

Only values that differ from the defaults are saved.

## Frame rate

Each monitor has its own limit, 1 to 240 frames/s, default 30. It is an upper limit: a video plays
at its own rate (24 or 30 frames/s) even with a limit of 60.

- **Limit** (`fps = 60`) keeps the average at or below the number. A limit that does not
  divide the monitor's refresh rate (60 on a 144 Hz panel) gives slightly uneven frame spacing.
- **In step with the monitor** (`fps = "refresh"`, or `"refresh/2"` to `"refresh/8"`) shows a frame on
  every n-th refresh: 144 Hz with `"refresh/3"` is an even 48 frames/s.

30 frames/s is plenty for most wallpapers and halves the cost compared with 60.

## Placement

- **Fill** (`cover`, default): fills the monitor and crops the edges that do not fit.
- **Fit** (`contain`): shows the whole picture with black bars.
- **Stretch** (`stretch`): fills the monitor and changes the proportions.

Web wallpapers always fill the monitor at its own resolution and scale.

## Power rules

Wallarium pauses or slows wallpapers when nobody can see them. A rule is one of: **off** (no change),
**reduce** to a frame-rate limit, or **pause**. A paused wallpaper uses almost no CPU or GPU and
resumes exactly where it stopped.

| Situation | Applies to | Default | Where to change |
|---|---|---|---|
| Windows cover at least 90 % of the monitor | each monitor | reduce to 15 frames/s | Monitors page |
| A fullscreen window on the monitor | each monitor | pause | Monitors page |
| No keyboard or mouse input for a while | all monitors | pause after 600 s (30 s to 24 h) | Settings, Performance |
| Screen locked | all monitors | pause | Settings, Performance |
| On battery | all monitors | no change | Settings, Performance |

- When several rules apply, the strongest wins (pause beats reduce, the lowest limit wins).
- While a covering or fullscreen window is gone, the wallpaper returns to full speed at once. A
  window has to stay for a second before it slows the wallpaper, so switching workspaces or Alt-Tab
  does not cause flicker.
- A video player that keeps the screen awake also holds off the idle pause.
- "Reduce" only shows fewer frames: animation time and sound keep running normally.
- Covered and fullscreen windows are detected through niri, Hyprland and Sway IPC, through
  a KWin script on KDE Plasma, and through the Wallarium extension on GNOME. Other wlroots
  compositors only report fullscreen windows. If the window layout is unknown, the wallpaper runs at
  full speed.
- Hyprland shows the wallpaper through a transparent fullscreen window; there the pause is visible as
  a still picture. Set the fullscreen rule to "Reduce" or "Off" if you use such windows.
- The screen lock is read from logind (`LockedHint`, set by the compositor or the lock screen) and on
  Hyprland from the compositor itself. Sway and labwc do not report a lock: they stop asking for
  frames, so the picture costs nothing, but the wallpaper's sound keeps playing.
- **Save power automatically** in Settings switches off all automatic rules at once; your manual
  pause stays. In the file it is `automatic = false` in `[power]`.

The same rules from the command line (see [Settings from the command line](#settings-from-the-command-line)):

```sh
echo '{"power": {"when_idle": "pause", "idle_after": "15 min", "on_battery": "20 fps"}}' |
    wallarium manager change
```

## Recent wallpapers

After a change on a monitor the previous wallpaper stays loaded for a while without being shown, so
switching back to it is almost instant. This helps most with a wallpaper per workspace.

If a script changes the wallpaper on every workspace switch, each change is written to your settings
file, `config.toml`: after a reboot you get the wallpaper of the last workspace, a file kept in git
shows a change almost all the time, and a read-only file refuses the change. Only the `wallpaper`
line changes; your comments and other settings stay.

Wallarium keeps the 8 most recent wallpapers, on all monitors together, for 10 minutes after the
last change. Change the number in Settings, Performance, **Recent wallpapers kept ready**, or from
the command line, where you can also change the time:

```sh
echo '{"performance": {"keep_recent": 16, "keep_recent_for": "2 h"}}' | wallarium manager change
```

The number goes from 0 (keep none) to 32 and the time from one minute to 24 hours. For one wallpaper
per workspace you need one less than you have workspaces.

Every kept wallpaper holds its memory and video memory. The setting does not switch the memory
limits off: together they take at most a quarter of your RAM and 3 GiB of video memory, and none is
added while free memory is low. With heavy wallpapers fewer than you asked for may stay.
`wallarium manager status` lists the kept ones under `parked`. Web wallpapers are not kept, nor are
videos that are decoded in hardware or play their own sound.

## Shared process

When several monitors show the same wallpaper with the same settings, the service draws it once and
shows it on all of them. This is lighter and keeps the monitors in sync; the trade-off is that a
crash takes the wallpaper off all those monitors at once (it restarts automatically). Switch it off
in Settings, Performance, **Draw identical wallpapers once for all monitors**, or from
the command line:

```sh
echo '{"performance": {"share_identical": false}}' | wallarium manager change
```

Identical web wallpapers share one browser too. Monitors of the same size and scale show one page,
so the cursor and hover effects over one of them also appear on the other. If that bothers you,
switch the setting off: each monitor then runs its own browser.

## Mouse input

Scenes with parallax or cursor effects and interactive web wallpapers react to the mouse while the
pointer is over the visible part of the wallpaper. Windows always stay on top and get their clicks
as usual; wallpapers never get keyboard focus or global input. Turn it off for one wallpaper, or for the whole machine in Settings (**Wallpapers react to the mouse**). Turning it off can
save resources: identical scenes can then share one process.

**Mouse input and playback speed belong to the wallpaper,** like its sound: a wallpaper shown on two
monitors has the same ones on both. In 0.1.0 they could differ between monitors; now they cannot.
Properties of a wallpaper, such as its colour, can still differ.

On KDE Plasma with the wallpaper type **Wallarium** the mouse belongs to Plasma's desktop, and
wallpapers do not react to it.

## Sound

Wallpaper sound is off by default. Set the volume in the picker's **Sound** section; it belongs to
the wallpaper and is the same on every monitor that shows it.

- **Automatic mute:** while another application plays sound (for more than a second), wallpaper
  sound is muted; it returns 3 seconds after the other application stops. The picture and audio
  reaction keep going. Turn it off in Settings or by passing
  `{"sound": {"mute_when_other_apps_play": false}}` to `wallarium manager change`.
- **Audio reaction** analyses the sound the computer plays through the default output's monitor
  source. The microphone is never used and nothing is stored.

## Web wallpapers

- Web wallpapers run in a sandboxed CEF browser with limits on memory and processes and no access
  to your files or to other wallpapers.
- Network access is off: a page can load only its own files. Wallpapers that need the internet
  (weather, feeds) do not get it, and the first refused request is logged.
- Pages use your system time zone (`TZ` or `/etc/localtime`), or UTC if it cannot be read.
- Identical web wallpapers on several monitors share one browser (see
  [Shared process](#shared-process)); with that setting off, each monitor runs its own browser.
- The frame rate limit works as for scenes and video, from 1 to 240. A page is not drawn more often
  than the monitor shows frames.

## Settings from the command line

Everything the window sets for monitors and wallpapers can be set by a script too.
`wallarium manager change` reads a JSON object from standard input, or from a file with
`--config FILE`, and changes only what it names:

```sh
wallarium manager change <<'EOF'
{"monitors": [
   {"outputs": ["DP-1", "DP-2"], "set": {"wallpaper": 2282120494, "fps": 60}},
   {"outputs": ["eDP-1"], "set": {"wallpaper": "aurora", "when_covered": "pause"}}],
 "wallpapers": [
   {"wallpaper": 2282120494, "set": {"volume": 30, "speed": 1.25}},
   {"wallpaper": "aurora", "outputs": ["eDP-1"], "properties": {"schemecolor": "#3366cc"}}],
 "power": {"on_battery": "20 fps"}}
EOF
```

- Keys and values are those of `config.toml`. A key you leave out stays as it is, and `null` returns it
  to its default.
- `monitors` takes the connector names that `wallarium manager status` shows, and the keys `wallpaper`,
  `fps`, `when_covered`, `when_fullscreen`, `fit` and `position`.
- A wallpaper is named by its Workshop number, by the name of its folder in your library, or by a path from
  `/` or `~/`. `"none"` takes the wallpaper off a monitor.
- `wallpapers` changes a wallpaper on every monitor that shows it: `volume`, `muted`, `speed`, `mouse` and the
  others in `set`, and its own options in `properties`. With `outputs`, the `properties` are only for those monitors.
- `power`, `sound`, `input` and `performance` are for the whole machine.

The change is accepted as a whole or not at all. If something in it does not fit, nothing changes, the
command exits with 1 and names every such key with what to correct. An accepted change prints the
state after it as JSON; new wallpapers appear a moment later. If a wallpaper you named is not on this
computer, the change is accepted, the previous wallpaper stays, and the command says so and exits with 1.

## Choosing the GPU and system tools

- The engine picks a GPU by itself, preferring the integrated one, and uses the same GPU for
  rendering, video decoding and the browser. To pick one explicitly, set
  `WLR_RENDER_NODE=/dev/dri/renderD129` (for example) in the service's environment: run
  `systemctl --user edit wallarium.service`, add the lines `[Service]` and
  `Environment=WLR_RENDER_NODE=/dev/dri/renderD129`, and restart the service.
- `ffmpeg`, `ffprobe`, `bwrap` and other tools are taken only from system directories and must be
  owned by root. To use another root-owned copy, set `WLR_TOOL_FFMPEG`, `WLR_TOOL_FFPROBE`,
  `WLR_TOOL_BWRAP` and so on to its absolute path.

## Files and folders

| Path | Contents |
|---|---|
| `~/.config/wallarium/config.toml` | Your settings: a text file you can edit and copy to another computer |
| `~/.cache/wallarium/` | Catalog index, thumbnails, compatibility results, and the scene cache (`scene-cache/`: compiled shaders, GPU pipelines and decoded images, at most 640 MiB, 512 MiB of it images). You can delete `scene-cache/` at any time: the next show of a wallpaper fills it again |
| `~/.local/state/wallarium/` | The picker's sorting and filters (`window.json`), the monitors the service has seen, which of them you stopped and what last ran on them (`outputs.json`), and a copy of the last good settings (`last-good.toml`). They survive logout and reboot |
| `$XDG_RUNTIME_DIR/wallarium/store/` | Linux runtime state, cleared when the runtime directory is removed after the last logout or at reboot |
| `~/.local/share/wallarium/install.json` | Where the engine, its helpers and the CEF runtime are installed (`/usr/share/wallarium/install.json` for packages) |

The state folders are private to you. When a file was written by a version with a different format,
it is moved aside as `<name>.old-v<N>` and Wallarium starts with defaults for it. Your `config.toml` is never moved aside.
