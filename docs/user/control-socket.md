# The control socket

English | [Русский](ru/control-socket.md)

The Wallarium service listens on a local socket. Your own programs may use it: a shell panel, a script, a plugin.
This page is the **core**, the part that is kept stable for them. For shell scripts there is a ready
command, [`wallarium manager watch`](command-line.md#follow-the-wallpaper).

## What is promised

- The core has a version of its own, now **1**. It does not follow the versions of Wallarium or of its internal protocol.
- Within a version the core only grows. New fields, events, capabilities and values may appear at any time, so
  **skip what you do not know**.
- When core 2 comes, the service keeps speaking core 1 beside it **for at least a year** after that release.
- Nothing else is sent to you: over the core you see only what is described here. The rest of the protocol belongs
  to Wallarium's own programs and changes with any release.

## Connecting

The socket is `$XDG_RUNTIME_DIR/wallarium/manager.sock`, a Unix stream socket. The link appears when the service starts
and goes when it stops; watch the directory to learn of either. After a crash an old link can stay: only a connection proves that the service is there. Only programs of your own user are served.

Both sides send one JSON object a line, in UTF-8. A line is shorter than 1 MiB. Start with a hello within 5 seconds:

```json
{"hello":{"core":1,"client":"my-script"}}
```

```json
{"hello":{"core":1,"server":"wallarium/NEXT_VERSION","capabilities":["subscribe","pictures","wallpaper-audio"]}}
```

Check `capabilities` for what you need. A version the service does not speak is refused, and `supported` names the
oldest and the newest one it does:

```json
{"error":{"code":"unsupported-protocol","message":"core 9 is not supported","supported":{"min":1,"max":1}}}
```

`invalid-request` in place of a hello means that yours was malformed or came too late, or that the service is
Wallarium 0.1.0 or older, which does not know the core. Try once more before you decide, and then now and then.

Then send **one request**, with an `id` of your choice, a whole number from 0 up. Another request needs another connection.

**Keep your side of the connection open.** The service takes a half-closed connection for a closed one. `nc` and `socat`
close it at the end of their input, which ends a subscription at once; with `socat` use `STDIN,ignoreeof`.

## Following the service

```json
{"id":1,"request":{"type":"subscribe","pictures":true}}
```

The connection stays open and brings events. `pictures` is optional; pictures are taken only while somebody asks for them.

| `event.type` | When | Fields |
| --- | --- | --- |
| `snapshot` | first, and after `lagged` | `status`: the whole state, see below |
| `status-changed` | something in the state changed | `status`: the whole new state |
| `wallpaper-shown` | a wallpaper has been on a monitor for a second and its picture is ready; only with `pictures` | `output`: the monitor; `project` and, for a preset, `preset`: directories of the wallpaper; `picture`: path of a JPEG of what the monitor shows, or `reason`: why there is none |
| `lagged` | you read too slowly and events were lost | none; a `snapshot` follows |

After every `snapshot` the pictures in force are sent again, so **skip a `picture` you already have**. Another wallpaper
always has another path. The file stays while the wallpaper is shown and for a few changes after; copy it if you need it longer.
A monitor that was unplugged keeps its last picture; whether it is connected is in the state.

`status-changed` comes only when something described below has changed. The connection ends when the service stops. Up to 8 programs can follow it; the next one is refused with `busy`.

## The state

`status` has these fields and no others.

| Field | Meaning |
| --- | --- |
| `outputs[].name` | name of the monitor, such as `DP-1` |
| `outputs[].connected` | whether it is connected |
| `outputs[].desired` | the wallpaper chosen for it, or absent: `project` and, for a preset, `preset` |
| `outputs[].stage` | `active`: that wallpaper is on screen; `pending`: a change or a restart is on its way; `failed`: it does not come up by itself any more: choose it again, or open Wallarium, which says why; `off`: nothing to show (no wallpaper, stopped or unplugged) |
| `outputs[].paused.manual` | whether it was paused by hand |
| `wallpapers[].key` | a wallpaper with sound settings: the `project` it belongs to |
| `wallpapers[].audio` | its sound: `volume` from 0 to 100 and `mute` |

## Commands

```json
{"id":1,"request":{"type":"pause","outputs":["DP-1"]}}
{"id":1,"request":{"type":"resume"}}
{"id":1,"request":{"type":"set-wallpaper-audio","wallpaper":"/path/to/project","audio":{"volume":40}}}
```

- `pause` and `resume` take a list of monitors, or none for all of them.
- `set-wallpaper-audio` changes the `volume`, the `mute` or both of a wallpaper; what you leave out stays. It is saved, so
  the service first asks with an offer:

```json
{"id":1,"offer":{"token":12}}
```

  Answer `{"id":1,"accept":12}` within 5 seconds. Without the answer nothing changes.
- The answer to a command is the state after it: `{"id":1,"result":{"status":{…}}}`.
- A refusal is `{"id":1,"error":{"code":"…","message":"…"}}`. `busy` and `conflict` (another program changed the same
  thing) mean: try again. Any other code, also one you do not know, is a plain refusal. `message` is for people.

Allow a command 10 seconds.

## The library

The library and putting a wallpaper from it belong to the Wallarium window. It does both without opening, and
these two commands are part of the core as well.

`wallarium-picker --list` prints the library as one JSON object; the service need not run:

```json
{"version":1,"wallpapers":[{"dir":"/path/to/2282120494","title":"Winter Comfy","kind":"scene","preview":"/path/to/preview.gif","tags":["Landscape"],"added":1766600000,"usable":true}]}
```

| Field | Meaning |
| --- | --- |
| `version` | version of this format, 1; it grows by the rules above |
| `dir` | directory of the wallpaper: `project` in the state, or `preset` for a preset |
| `title` | its title |
| `kind` | `scene`, `video` or `web`; other values are kinds Wallarium does not show |
| `preview` | a picture or an animation made by the author, or absent |
| `tags` | tags the author gave it |
| `added` | when its folder appeared or last changed, in seconds since 1970; 0 if unknown |
| `usable` | `false`: Wallarium already knows that it cannot show it |

`wallarium-picker --put DIR` with `--output NAME` (repeatable) or `--all-monitors` puts the wallpaper on monitors. It
waits until the change has ended and prints how, for each monitor apart:

```json
{"version":1,"outputs":[{"name":"DP-1","outcome":"shown"},{"name":"DP-2","outcome":"failed","message":"…"}]}
```

| `outcome` | Meaning |
| --- | --- |
| `shown` | the wallpaper is on screen |
| `saved` | it is kept for a monitor that is unplugged or stopped now |
| `failed` | it did not come up; `message` says why, for people. If there was a wallpaper before, it is back |
| `replaced` | another change of this monitor took over first |
| `unknown` | the service went away, or 90 seconds were not enough. The change goes on: the state tells how it ends |

Treat an `outcome` you do not know as a failure. The command exits with 0 when every monitor is `shown` or `saved`, and
with another code otherwise.

If it prints no JSON, nothing was changed, and the reason is on the standard error: the wallpaper cannot be shown, there is
no such monitor, the service does not run, or too many programs follow it already (the command needs one of the 8 places).
Ending the command does not stop a change that has begun.

`--list` exits with 0 when it printed the library. If the settings file does not say which folders it is in (the file
cannot be read, is empty, or has a mistake that hides them), `--list` and `--put` print no JSON, exit with another code and name the
mistake on the standard error.

## Example

Prints every new wallpaper and its picture.

```python
import json, os, socket

connection = socket.socket(socket.AF_UNIX)
connection.connect(os.environ["XDG_RUNTIME_DIR"] + "/wallarium/manager.sock")
lines = connection.makefile("rw", encoding="utf-8")


def send(message):
    lines.write(json.dumps(message) + "\n")
    lines.flush()


send({"hello": {"core": 1, "client": "my-script"}})
hello = json.loads(lines.readline())
if "pictures" not in hello.get("hello", {}).get("capabilities", []):
    raise SystemExit(f"this Wallarium gives no pictures: {hello}")
send({"id": 1, "request": {"type": "subscribe", "pictures": True}})
seen = {}
for line in lines:
    event = json.loads(line).get("event", {})
    if event.get("type") != "wallpaper-shown" or "picture" not in event:
        continue
    if seen.get(event["output"]) != event["picture"]:
        seen[event["output"]] = event["picture"]
        print(event["output"], event["project"], event["picture"], flush=True)
```
