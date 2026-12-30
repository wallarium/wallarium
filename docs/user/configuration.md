# Configuration

English | [Русский](ru/configuration.md)

You can change almost everything in the [Wallarium window](usage.md). This page explains what the settings do and how to write them in the
settings file.

- [The settings file](#the-settings-file)
- [All keys](#all-keys)
- [Frame rate](#frame-rate)
- [Power rules](#power-rules)
- [Sound](#sound)
- [Mouse](#mouse)
- [The same wallpaper on several monitors](#the-same-wallpaper-on-several-monitors)
- [Recent wallpapers](#recent-wallpapers)
- [Choosing the graphics card and tools](#choosing-the-graphics-card-and-tools)
- [Where things are](#where-things-are)

## The settings file

Everything you choose is in one text file, `~/.config/wallarium/config.toml`. Copy it to another computer, and the wallpapers that are in Steam
there too come up the same way.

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

[wallpaper.2282120494.properties]
schemecolor = "#3366cc"         # an option its author made

[power]
on_battery = "20 fps"
```

- **A saved edit works at once.** There is nothing to restart.
- **The window writes to the same file** and changes only the lines it has to. Your comments stay.
- **A mistake does not take your wallpapers away.** The last good settings stay in force, and the window says so. `wallarium config check` names every
  mistake with its line and how to correct it.
- **A new wallpaper is written down once it is on screen.** If it does not start, the file stays as it was.
- **A wallpaper this computer does not have** affects only its own monitor, which keeps the previous one.
- **A monitor you turned off** stays off after an edit, unless you give it another wallpaper.

To change settings from a script, see [the command line](command-line.md#change-settings).

## All keys

For each key the section of the connector counts first, then the one of the model, then `any`, then the default. The order of the sections does not matter.

**`[monitor.any]`, `[monitor."model"]`, `[monitor.connector]`**

| Key | Values | Default |
|---|---|---|
| `wallpaper` | Workshop number, folder name, path from `/` or `~/`, or `"none"` | none |
| `fps` | `1` to `240`, or `"refresh"`, `"refresh/2"` … `"refresh/8"` | `30` |
| `when_covered` | a rule, for when windows cover the wallpaper | `"15 fps"` |
| `when_fullscreen` | a rule, for a fullscreen window | `"pause"` |
| `fit` | `"cover"` fills the screen and crops the edges, `"contain"` shows the whole picture with bars, `"stretch"` distorts it | `"cover"` |
| `position` | which part stays visible with `cover`: `[0, 0]` is the top left corner, `[1, 1]` the bottom right | `[0.5, 0.5]` |

A rule is `"play"`, `"pause"` or a lower frame rate such as `"15 fps"`. `fit` and `position` are for scenes and videos; web wallpapers always fill the
screen.

**`[wallpaper.NAME]`**, where NAME is a Workshop number, a folder name or a path in quotes. These are the same on every monitor:

| Key | Values | Default |
|---|---|---|
| `volume` | `0` to `100` | `0` |
| `muted` | `true`, `false` | `false` |
| `speaker` | name of the sound device to play on | the system's |
| `react_to_sound` | `true`, `false` | `true` |
| `listen_to` | name of the monitor source of an output, from `pactl list short sources` | what the computer plays |
| `speed` | `0.25` to `4` for scenes, to `2` for videos; not for web wallpapers | `1` |
| `mouse` | `true`, `false` | `true` |
| `timezone` | for web wallpapers, such as `"Europe/Berlin"` | the system's |
| `renderer` | for web wallpapers: `"hardware"`, `"software"` | `"hardware"` |
| `video_color` | where video colours are converted: `"gpu"`, `"cpu"` | `"gpu"` |
| `frame_pacing` | `"source"` sends a frame when the picture changes, `"fixed"` at a constant rate | `"source"` |

The options its author made go into `[wallpaper.NAME.properties]`, and those for one monitor only into `[wallpaper.NAME.on.DP-2.properties]`.

**For the whole computer**

| Section | Key | Values | Default |
|---|---|---|---|
| `[power]` | `automatic` | `false` switches off all power rules and the automatic mute | `true` |
| | `when_idle` | a rule, for when you are away | `"pause"` |
| | `idle_after` | `"30 s"` to `"24 h"` | `"10 min"` |
| | `when_locked` | a rule, for the lock screen | `"pause"` |
| | `on_battery` | a rule | `"play"` |
| `[sound]` | `mute_when_other_apps_play` | `true`, `false` | `true` |
| `[input]` | `mouse` | `false`: no wallpaper gets the mouse | `true` |
| `[performance]` | `share_identical` | draw the same wallpaper once for all monitors | `true` |
| | `keep_recent` | `0` to `32` | `8` |
| | `keep_recent_for` | `"1 min"` to `"24 h"` | `"10 min"` |
| `[library]` | `folders` | your own folders with wallpapers: `["~/Wallpapers"]` | none |
| | `skip_folders` | folders to leave out | none |
| | `engine_assets` | the folder `assets` of Wallpaper Engine | found in Steam |
| `[window]` | `theme` | `"system"`, `"light"`, `"dark"` | `"system"` |
| | `language` | `"system"`, `"en"`, `"ru"` | `"system"` |
| | `text_size` | `90` to `130` percent | `100` |
| | `check_in_background` | check the whole library in advance | `true` |

## Frame rate

The default is 30 frames a second, enough for most wallpapers. More frames look smoother and cost more.

- **A number** is an upper limit. A video keeps its own rate, usually 24 or 30. If the number does not divide the rate of your monitor, such as 60 on
  144 Hz, frames come at slightly uneven intervals.
- **In step with the monitor** (`"refresh/3"`) shows a frame on every third refresh. On 144 Hz that is an even 48 a second.

## Power rules

Wallarium pauses or slows a wallpaper when nobody sees it. A paused wallpaper uses almost no power and goes on from where it stopped.

| When | What happens | Where to change it |
|---|---|---|
| windows cover at least 90 % of the monitor | 15 frames a second | **Monitors** |
| a fullscreen window is on the monitor | pause | **Monitors** |
| no keyboard or mouse for 10 minutes | pause | **Settings → Performance** |
| the screen is locked | pause | **Settings → Performance** |
| the laptop runs on battery | nothing | **Settings → Performance** |

To save battery, set **On battery** to a lower frame rate or a pause.

- If several rules apply, the strongest wins.
- A window has to stay for a second before it counts, so switching workspaces does not make the wallpaper stutter. When it is gone, the wallpaper is back
  at full speed at once.
- A slower wallpaper shows fewer frames, but its time and sound go on as usual.
- A video player that keeps the screen on also holds off the pause for being away.
- Switch **Save power automatically** off in the settings to be rid of all these rules at once, and of the automatic mute. A pause you set yourself stays.

**What depends on your desktop**

- **labwc and similar** report only fullscreen windows. Behind ordinary ones the wallpaper keeps its speed.
- **Sway and labwc** do not report the lock screen. The picture stops there anyway, but the sound of the wallpaper goes on.
- **Hyprland** shows the wallpaper through a transparent fullscreen window, where you see it stand still. **niri** 26.12 does the same if its settings have
  `fullscreen-backdrop-color "transparent"`. To keep the wallpaper moving there, give the monitor both `when_fullscreen = "play"` and `when_covered = "play"`:
  with the first alone it still slows down to 15 frames a second. With `when_covered = "play"` it no longer slows down behind ordinary windows either.

## Sound

Wallpapers are silent until you raise their volume. The sound belongs to the wallpaper and is the same on every monitor that shows it.

- **While another program plays sound,** wallpapers are muted after a second and return three seconds after it stops. The picture goes on moving with the sound. To switch that off, set
  `mute_when_other_apps_play = false` under `[sound]`.
- **Wallpapers that react to sound** listen to what the computer plays, never to the microphone. Nothing is recorded.

## Mouse

Some scenes and web wallpapers follow the mouse while it is over a visible part of them. Your windows get their clicks as always, and a wallpaper never
gets the keyboard. On X11 wallpapers do not get the mouse. Switch it off for one wallpaper on the **Monitors** page, or for all in **Settings → Performance**.

On GNOME with desktop icons shown, and on KDE Plasma with icons above the wallpaper, the mouse belongs to the desktop, and wallpapers do not
get it.

## The same wallpaper on several monitors

If its settings are the same on all of them, Wallarium draws it once. That is lighter, and the monitors stay in step. Scenes that follow the mouse are drawn for each
monitor. Two things to know:

- If the wallpaper crashes, it disappears from all these monitors until it has started again.
- A web wallpaper on monitors of the same size and scale shows the mouse of one on the others too.

If that bothers you, switch off **Draw identical wallpapers once for all monitors** in **Settings → Performance**.

## Recent wallpapers

After a change Wallarium keeps the previous wallpaper loaded for a while, so that going back to it is almost instant. That helps if each of your
workspaces has its own.

It keeps the last 8, on all monitors together, for 10 minutes after the last change; `wallarium manager status` lists them under `parked`. To change the number, use **Settings → Performance → Recent wallpapers kept ready**; the time is
`keep_recent_for` in the file. For one wallpaper per workspace you need one less than you have workspaces.

They take memory, but never more than a quarter of your RAM and, by Wallarium's own estimate, 3 GiB of video memory together, and none are added while memory is short. Web
wallpapers are not kept, nor are wallpapers shared by several monitors, nor most videos.

## Choosing the graphics card and tools

On a computer with two graphics cards Wallarium prefers the one that needs less power, usually the integrated one. To choose the other, run `systemctl --user edit wallarium.service`, add
these lines with the device you want, and restart the service with `systemctl --user restart wallarium.service`:

```ini
[Service]
Environment=WLR_RENDER_NODE=/dev/dri/renderD129
```

`ls -l /dev/dri/by-path` shows which device is which card.

`ffmpeg`, `ffprobe` and `bwrap` are taken only from system folders and must belong to root. To use another copy that belongs to root, give its full path in
`WLR_TOOL_FFMPEG`, `WLR_TOOL_FFPROBE` or `WLR_TOOL_BWRAP` in the same way.

## Where things are

| Path | What is there |
|---|---|
| `~/.config/wallarium/config.toml` | your settings |
| `~/.local/state/wallarium/` | what Wallarium remembers: monitors it has seen and which are off (`outputs.json`), a copy of the last good settings (`last-good.toml`), sorting and filters of the window (`window.json`) |
| `~/.cache/wallarium/` | previews and prepared scenes. You can delete `scene-cache` at any time; it fills again and takes at most 640 MiB |
| `$XDG_RUNTIME_DIR/wallarium/` | the state of the running service; gone after you log out |
| `~/.local/share/wallarium/install.json`, for packages `/usr/share/wallarium/install.json` | where the parts of Wallarium are installed |

If a file of the service comes from a version with another format, it is moved aside as `<name>.old-v<N>`. That never happens to `config.toml`.
