# Command line and scripts

English | [Русский](ru/command-line.md)

| I want to… | |
|---|---|
| pause wallpapers, turn them off or on | [Control wallpapers](#control-wallpapers) |
| put a wallpaper on a monitor from a script or a key binding | [Put a wallpaper on a monitor](#put-a-wallpaper-on-a-monitor) |
| change the frame rate, sound or power rules | [Change settings](#change-settings) |
| colour my system after the wallpaper | [Follow the wallpaper](#follow-the-wallpaper) |
| find out why a wallpaper is refused, take a picture of it | [Look at one wallpaper](#look-at-one-wallpaper) |

Everything here works on your running Wallarium, except [Look at one wallpaper](#look-at-one-wallpaper), which leaves it alone.
`wallarium --help`, `wallarium manager --help` and `wallarium-picker --help` list every option.

## Control wallpapers

```sh
wallarium manager status                    # monitors, wallpapers, state, problems
wallarium manager pause  --output eDP-1     # pause one monitor; without --output, all of them
wallarium manager resume --output eDP-1
wallarium manager stop                      # turn the wallpapers off; what you chose is kept
wallarium manager start                     # turn them on again
wallarium manager recover                   # try again where Wallarium has given up
```

`status` prints JSON and names the monitors, such as `eDP-1` or `DP-1`. The other commands take `--output`, also several times.

If Wallarium is not running, a command says so and names the command that starts it. To address a service other than the one of your
session, name its state directory with `--state-dir` or its socket in `WLR_CONTROL_SOCKET`.

## Put a wallpaper on a monitor

Without opening the window, for scripts:

```sh
wallarium-picker --list                                  # your library as JSON
wallarium-picker --put /path/to/wallpaper --output DP-1  # or --all-monitors
```

`--list` gives each wallpaper's folder for `--put`, its title, tags and preview; it works without the service. `--put` waits up to 90 seconds for
the wallpaper and prints how it ended on each monitor. `--all-monitors` means those that are connected. The [format of both](control-socket.md#the-library) is described and stays compatible.

By title, for a key binding. This opens the window:

```sh
wallarium-picker --select "Winter Comfy" --apply --all-monitors
```

`wallarium-picker --page catalog`, `monitors` or `settings` opens the window on that page.

## Change settings

`wallarium manager change` takes a JSON object and changes only what it names. The keys are those of the
[settings file](configuration.md#all-keys), except the sections `window` and `library`:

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

One setting is one line:

```sh
echo '{"power": {"on_battery": "pause"}}' | wallarium manager change
```

- `monitors` changes what is shown on the named monitors, and how.
- `wallpapers` changes a wallpaper wherever it is shown. Its own options are in `properties`; with `outputs` they change only on those
  monitors, without it on all, and differences between monitors go away. `outputs` does not go together with `set`.
- `power`, `sound`, `input` and `performance` are for the whole computer.
- `null` returns a key to its default. `"wallpaper": "none"` takes the wallpaper off a monitor.
- `--config FILE` reads the object from a file.

The change is accepted as a whole or not at all. If something does not fit, nothing changes, and the command exits with 1 and says what to
correct. An accepted change prints the new state and exits with 0, but the new wallpapers are not on screen yet. If one of them then fails, the whole
change is taken back. To wait for the result, use `wallarium-picker --put`. If this computer does not have a wallpaper you named, the previous one stays, and the
command says so and exits with 1.

A change is written to your settings file when all its monitors show it; if the file is read-only, the change is refused. If a script changes the wallpaper on each workspace switch, the file changes each time too,
and after a restart you get the last wallpaper.

## Follow the wallpaper

`wallarium manager watch` prints what happens, one JSON object a line, and keeps running. With `--pictures` it also gives a picture of each
wallpaper about a second after it has appeared. This script colours the whole system after it; it needs `jq` and `matugen`:

```sh
wallarium manager watch --pictures |
  jq --unbuffered -r 'select(.type == "wallpaper-shown" and .output == "DP-1") | .picture // empty' |
  while IFS= read -r picture; do
    [ "$picture" = "$last" ] || matugen image "$picture"
    last=$picture
  done
```

- With one monitor, leave out `and .output == "DP-1"`.
- For pywal, write `wal -n -i` instead of `matugen image`.
- Start the script with your session, like `wallarium-session start`.

It waits for Wallarium if that is not running and reconnects after a restart. The same picture then comes again, and the script skips it.
The events are described on the page of the [control socket](control-socket.md#following-the-service), which programs can also use directly.

On Dux Modular Shell (DMS) the [plugin](https://github.com/wallarium/wallarium-dms) does all this for you.

## Look at one wallpaper

These commands do not touch your running wallpapers.

```sh
P=~/.local/share/Steam/steamapps/workshop/content/431960/1888636115   # the wallpaper
A=~/.local/share/Steam/steamapps/common/wallpaper_engine/assets      # shared files of Wallpaper Engine
BIN=/usr/lib/wallarium/bin                                            # helpers of Wallarium
WORKERS="--shader-worker $BIN/wlr-shader-worker --script-worker $BIN/wlr-script-worker"

wallarium inspect --json "$P" --assets "$A" \
  --shader-worker $BIN/wlr-shader-worker        # options, what is supported
wallarium capture "$P" --assets "$A" $WORKERS \
  --output frame.png --time 5 --size 1920x1080  # one frame as a picture
wallarium preview "$P" --assets "$A" $WORKERS \
  --size 960x540 --duration 10 --fps 30         # ten seconds in a window
```

After an installation into the home directory the helpers are in `~/.local/opt/wallarium/releases/<release>/bin/`. The lines are for bash and
sh; in fish and zsh, write out the two options of `WORKERS`. Only scenes take these two; leave them out for videos and web pages.

| Option | Meaning |
|---|---|
| `--set NAME=VALUE` | an option of the wallpaper; once for each option |
| `--preset DIR` | a preset of it, as a path from `/` |
| `--fps 1..240` | frame rate |
| `--playback-rate 0.25..4` | speed, in `preview` and `background`: up to 4 for scenes without sound, up to 2 for videos, not for web pages |
| `--fit cover`, `contain` or `stretch` | how the picture fills the screen |
| `--audio-volume 0..100`, `--mute` | sound; off by default |
| `--audio-source default-monitor` | let the wallpaper follow what the computer plays |
| `--pointer on` or `off` | the mouse; in `capture` of a scene, `--cursor X,Y` puts it in one place |
| `--web-helper $BIN/wlr-cef-helper --web-runtime /path/to/cef158` | needed for web wallpapers; their preview lasts at most 20 seconds |
| `--video-hwdec $BIN/wlr-video-hwdec` | for videos: decode on the graphics card in `preview` and `background` |

`wallarium background "$P" --assets "$A" $WORKERS --monitor eDP-1 --forever` draws a scene on one monitor without the service until you stop it. It is
meant for tests.
