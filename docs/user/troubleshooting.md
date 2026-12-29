# Troubleshooting

English | [Русский](ru/troubleshooting.md)

**Open Wallarium first.** Opening the window starts it if it was not running, and often that is all. If something is still wrong, the **Monitors** page says
what and what to do; **Details** has the exact message. If that is not enough, find what you see below.

| What you see | |
|---|---|
| **No wallpaper** | [after logging in](#no-wallpaper-after-logging-in) · [on GNOME](#no-wallpaper-on-gnome) · [on one monitor](#no-wallpaper-on-one-monitor) · [another background instead](#another-background-is-in-the-way) · [the desktop crashed before](#the-desktop-crashed-and-wallpapers-stay-off) |
| **A wallpaper does not work** | [the library is empty](#the-library-is-empty) · [“Not supported”, “was not applied”](#a-wallpaper-is-refused) · [resources not found](#wallpaper-engine-resources-not-found) · [a preset without its wallpaper](#base-wallpaper-missing) · [web wallpapers](#web-wallpapers-are-unavailable) |
| **It plays, but badly** | [paused](#the-wallpaper-is-paused) · [web page](#a-web-wallpaper-is-slow-black-or-incomplete) · [video](#video-stutters-or-has-wrong-colours) · [no sound](#there-is-no-sound) · [ignores the mouse](#the-wallpaper-ignores-the-mouse) |
| **The desktop acts up** | [icons or menu gone](#desktop-icons-or-the-right-click-menu-are-gone) · [no tray icon](#there-is-no-tray-icon) · [flash on Hyprland](#the-old-background-flashes-on-hyprland) · [no pause under a fullscreen window](#no-pause-under-a-fullscreen-window) · [freezes](#the-desktop-freezes) |
| **Wallarium itself** | [no connection to the service](#no-connection-to-the-wallpaper-service) · [after an update](#after-an-update) · [settings file ignored](#an-edit-of-the-settings-file-does-nothing) |

Nothing fits? [Report it](#reporting-a-problem).

## No wallpaper

### No wallpaper after logging in

1. Open Wallarium from the application menu. The wallpapers come back.
2. Add `wallarium-session start` to the [autostart of your desktop](install.md#start-with-your-session): Wallarium ends when you log out, so every login has
   to start it.

**You have just updated from 0.1.0?** Choose your wallpapers again, this once. Later updates keep them.

**The command is in the autostart already?** The previous session may still be running unseen and holding the service. In a terminal, run:

```sh
systemctl --user stop wallarium.service
wallarium-session start
```

**It stops right after starting?** The [log](#the-log) says why. *“nobody listens on the display of this session”* means that it
was started for a session that is over. From a text console or over SSH it does not start at all; it starts when you log in to the desktop.

### No wallpaper on GNOME

You need GNOME 49, 50 or 51 (`gnome-shell --version`) and the extension of Wallarium:

1. Log out and in once: GNOME finds new extensions only at login.
2. Run `gnome-extensions enable wallarium@wallarium.github.io`.
3. Apply the wallpaper again.

The window and the log say *“the Wallarium extension of GNOME Shell is not running”* or *“needs GNOME 49 or newer”* if this is the reason.

If it stopped working after an update of GNOME, run `gnome-extensions info wallarium@wallarium.github.io`. `OUT OF DATE`
means that this version of Wallarium does not know the new GNOME yet.

In the overview and on the lock screen GNOME always shows its own background.

### No wallpaper on one monitor

The **Monitors** page says what state it is in:

- **Restarting…** The wallpaper crashed and is starting again by itself. Wait.
- **Recovery needed.** It did not start, or it crashed five times in a row or ten times in an hour. Choose another wallpaper or press **Recover**.
- **Off.** Press **Turn on**. A monitor you turned off stays off, also after a restart of the computer.
- **Waiting for monitor.** The wallpaper was chosen for a monitor that is not connected now. Choose one for the monitor you have.

If Wallarium itself has just crashed, wallpapers can take a few seconds to return. If they do not, a program may be stuck
in the graphics driver. Only restarting the computer ends that.

### Another background is in the way

On Hyprland, niri and sway Wallarium goes back above the background of a desktop shell that starts or restarts after it.

If the shell keeps putting its background back, Wallarium tries less and less often, down to once a minute. On Hyprland and niri the window then says
**Another program's background hides the wallpaper** on the card of that monitor. Turn off the background in the settings of your shell, or close the other
wallpaper program: the wallpaper comes back by itself within a minute.

**On niri** a wallpaper that does not move can stay hidden while the desktop is empty. Open any window and it comes back.

A widget that fills the whole screen and belongs above the wallpaper has to be on the `bottom` layer, not on `background`. On niri and sway this goes for small
widgets too.

Close other wallpaper programs: `swaybg`, `hyprpaper`, `swww`, Waywallen, linux-wallpaperengine. They draw in the same place.

**In Dux Modular Shell (DMS),** turn off its own wallpaper: the switch is **Use external manager** in the DMS settings, and the Wallarium plugin offers it too.

**On KDE Plasma** a black desktop means that it is set to the wallpaper type **Wallarium** while Wallarium is not running. Open Wallarium.

On Sway, `swaybg` is started by the line `output * bg …` in the default config. Remove that line.

### The desktop crashed and wallpapers stay off

If the desktop crashes twice within a minute of wallpapers starting, Wallarium does not start them at the next login, so that you
can get in. With a Linux kernel older than 6.15 this can take up to four crashes.

Choose another wallpaper, or press **Turn on** to try the same one. The cause may also be the graphics driver.

## A wallpaper does not work

### The library is empty

1. Check in Steam that Wallpaper Engine is installed and that your Workshop subscriptions have finished downloading.
2. Press **Settings → Library → Rescan**. The Steam folder has to be switched on there.
3. Clear the search and the filters, and switch off **Hide unsupported**.

Wallpapers from a folder of your own appear after you add it in **Settings → Library**: either the folder with `project.json` or the one above it.

### A wallpaper is refused

**Not supported** on a card means that the wallpaper needs something Wallarium cannot do: choose another one. **Wallpaper “…” was not applied** after **Apply** can have
other reasons too. Either way your previous wallpaper stays.

The reason is shown when you point at the card, in the panel on the right, or under **Details** of the message. Compare it with the
[supported features](features.md).

*“scene wallpapers are unavailable (path-missing)”* is different: a part of Wallarium is missing.
[Install it](install.md#one-command) again. If you built it yourself, [install the build](install-manual.md#installing-a-source-build) again.

### Wallpaper Engine resources not found

Many scenes use pictures and effects that come with Wallpaper Engine. [Install it in Steam](install.md#before-you-start); you
do not have to run it.

If it is installed in an unusual place, name the folder in **Settings → Library → Resources folder…**. It is
`steamapps/common/wallpaper_engine/assets`.

### Base wallpaper missing

The card is a preset: it only changes the options of another wallpaper. Subscribe to the wallpaper with the number on the card, wait for Steam and press
**Settings → Library → Rescan**. If you have it in a folder of your own, give that folder this number as its name.

### Web wallpapers are Unavailable

Web wallpapers need a browser that is installed separately. Run the installation command with `--web`:

```sh
curl -fsSL https://wallarium.github.io/wallarium/install.sh | sh -s -- --web
```

If you keep Wallarium in your home directory, end it with `--home --web`.

Then restart the service: `systemctl --user restart wallarium.service`.

If that does not help, look for one of these words in the message or the [log](#the-log):

| Message | What to do |
|---|---|
| `runtime-missing` | The browser is not installed, or Wallarium does not know where it is: [how to install it](install.md#web-wallpapers) |
| `wrong-version` | The browser is from an earlier Wallarium. Run the command above, or `install.sh` of the archive without `--no-cef` |
| `path-missing`, `not-found` | A part of Wallarium is missing. Install it again |
| `untrusted` | Other users can change the browser folder or a folder above it, or its files are links. Put real files there and run `chmod -R go-w` on the folder |
| names `/bin`, `/lib`, `/lib64` or `/sbin` | Your distribution keeps these apart from `/usr`. Web wallpapers cannot run on it |

On Ubuntu, web wallpapers installed from the archive need [one more step](install.md#web-wallpapers-on-ubuntu).

## It plays, but badly

### The wallpaper is paused

The **Monitors** page gives the reason, for example **Paused: idle** or **Paused: fullscreen window**. On niri, any window as
large as the monitor counts as fullscreen.

Change the rule for windows on the **Monitors** page, and the rules for idle time, lock screen and battery in **Settings → Performance**.

### A web wallpaper is slow, black or incomplete

- **Black for a few seconds:** the page is loading. The first start takes longest.
- **Few frames:** pages with heavy 3D graphics are slow. A page that moves only now and then also shows few frames, and that is as it should be.
- **Weather, news or online pictures are missing:** wallpapers have no access to the internet.
- **Its clock is wrong:** a page takes the time zone of your system, or UTC if that cannot be found out. Set
  [`timezone`](configuration.md#all-keys) for this wallpaper.
- **It forgets its score or settings of its own:** a page keeps nothing after a change of wallpaper or a new login.
- **It ignores the right button or the wheel:** pages get only movement and the left button.
- **“The video or sound of this wallpaper is not supported”:** the browser has no H.264 and AAC, which most MP4 files use.
- **“The wallpaper has an error, part of it may not work”:** the fault is in the page. It keeps playing. **Details** names the file if it is known, and
  the [log](#the-log) may say more in the lines that start with `web:`.

<details>
<summary>The log says “the words of the page are left out”</summary>

The page knows something private: a text you typed into its settings, or the track that is playing. It could repeat that in its
errors, so the log keeps only the kind of error and its place.

To see the words, start the service with the variable `WLR_WEB_TRACE=1`. **The log then contains private data**
such as keys, paths, your city and track names. Read it before you share it, and remove the variable afterwards.

</details>

### Video stutters or has wrong colours

**It stutters or loads the processor:** the graphics card is probably not decoding the video. Install what it needs:

| Graphics card | Package |
|---|---|
| Intel | `intel-media-driver` |
| AMD | the VA-API driver of Mesa |
| NVIDIA | FFmpeg 9; with an older FFmpeg, `libva-nvidia-driver` |

Names differ between distributions. If the [log](#the-log) says `ffmpeg-libraries`, the system has no FFmpeg from 6 to 9: install its `ffmpeg` package.
Some formats, VP9 among them, are always decoded by the processor.

**The colours are wrong:** on the **Monitors** page, open **Advanced** and turn on **Video color conversion on the CPU (compatibility)**. Leave it off for
HDR videos: they need the graphics card for that.

**The video is refused:** the message names the format. On Fedora, HEVC needs [the full FFmpeg](install.md#what-the-packages-do).

### There is no sound

- Raise the volume in the **Sound** section and switch off **Mute** there. Wallpapers are silent until you do.
- While another program plays sound, wallpapers are muted. Their sound returns three seconds after it stops.
- **“Sound kept failing, so the wallpaper plays without sound”:** the sound server did not answer. Check it with `pactl info`, then change the
  volume or apply the wallpaper again.
- A video inside a scene always plays without its sound.

**The wallpaper stays black or empty until music plays?** Some that move to music are made that way. **React to sound** has to be on.

**Your panel shows that something is recording?** A wallpaper that moves to music listens to what the computer plays, never to the
microphone, and keeps nothing. To stop it, turn off **React to sound** for that wallpaper.

### The wallpaper ignores the mouse

Check that **This wallpaper reacts to the mouse** is on (**Monitors** page) and **Wallpapers react to the mouse** too
(**Settings → Performance**). Videos never react, and on X11 no wallpaper does.

On GNOME with desktop icons shown, and on Plasma with icons above the wallpaper, the mouse belongs to the desktop, and wallpapers do not get it.

## The desktop acts up

### Desktop icons or the right-click menu are gone

- **Icons on KDE Plasma:** in **Settings → Desktop icons in KDE Plasma**, press **Show desktop icons above the wallpaper**. The menu works again too.
- **Icons on XFCE or MATE:** the wallpaper covers them. Remove it from the monitor where you need them.
- **Only the menu is gone, on GNOME or Plasma:** the wallpaper reacts to the mouse and takes the click. Turn off **This wallpaper reacts to the mouse**
  on the **Monitors** page.

### There is no tray icon

Your panel has to show tray icons:

- **Waybar:** add the `tray` module.
- **GNOME:** switch on the extension “AppIndicator and KStatusNotifierItem Support”.
- **The panel starts later than the tray icon:** start it with `wallarium-tray --wait-for-host 30`.

Without such a panel `wallarium-tray` exits with code 3; that is not a crash. You can do without the icon: the Wallarium window is in the application menu.

### The old background flashes on Hyprland

Hyprland fades every new background in. Add the `no_anim` rule from [the Hyprland lines](install.md#start-with-your-session).

### No pause under a fullscreen window

On Hyprland and Sway, Wallarium must be started by the desktop itself to learn about windows. Put it in the
[autostart](install.md#start-with-your-session). To repair the current session, run in a terminal on the desktop:

```sh
systemctl --user stop wallarium.service
wallarium-session start
```

### The desktop freezes

A wallpaper is somebody else's program for your graphics card. A very heavy one can keep the card busy until the driver resets it, and
the desktop may freeze or close. **Install wallpapers you trust,** above all if a scene has few subscribers or no ratings.

If the card is reset twice within an hour while a wallpaper is running, Wallarium stops that wallpaper and says so. **Turn on** runs it again. It may not be the culprit: a
game, another wallpaper or the driver can cause a reset too.

## Wallarium itself

### No connection to the wallpaper service

Close the window and open it again from the application menu: that starts the service. If the service had crashed, press **Start the service**.

- **`wallarium-session: command not found`:** after an installation into the home directory the command is in `~/.local/bin`. Add that folder to `PATH` or run
  `~/.local/bin/wallarium-session start`.
- **It does not start, and `systemctl --user status wallarium.service` says `start-limit-hit`:** it was started five times within a minute. Read the
  [log](#the-log), then run `systemctl --user reset-failed wallarium.service` and start it again.

<details>
<summary>The window says “Cannot determine the address of the wallpaper service”</summary>

The line below the message says what is wrong.

- **`XDG_RUNTIME_DIR` is not set:** open Wallarium from the application menu of your desktop.
- **The folder must belong to you and be closed to others.** `ls -ld "$XDG_RUNTIME_DIR/wallarium"` shows whose it is.
  - Yours, but open to others: run `chmod 700 "$XDG_RUNTIME_DIR/wallarium"`.
  - Root's: Wallarium was once started with `sudo`. Restart the computer; the folder is made anew. Always start Wallarium without `sudo`.
  - A link, or somebody else's: do not delete it before you know what made it.

</details>

### After an update

- **“The app and wallpaper service versions do not match”, or the tray says that Wallarium was updated:** log out and in.
- **Your wallpapers are gone after 0.1.0:** choose them again, this once. Later updates keep them.
- **On GNOME nothing is shown any more:** log out and in, so that GNOME loads the new extension.
- **`pacman -Syu` stops with “signature … is invalid”:** shortly after a new version this can happen, because its files do not reach every
  server at the same moment. Nothing was changed. Try again in ten minutes. [Why this happens](install.md#updating).

### An edit of the settings file does nothing

Run `wallarium config check`. It names every mistake in `config.toml` with its line; until it is corrected, the last good settings
stay in force.

If the file is fine, look at the **Monitors** page. A wallpaper that this computer does not have, or cannot show, leaves the previous one in place.
A monitor you turned off does not come on because of an edit, unless you give it another wallpaper.

### The wrong graphics card is used

See [choosing the graphics card](configuration.md#choosing-the-graphics-card-and-tools).

## The log

```sh
journalctl --user -u wallarium.service -b    # messages since the computer started
wallarium manager status                     # every monitor: state, problems, sound, power
```

To see the messages from before a restart, write `-b -1` instead of `-b`. Read them before you share them: they can name folders and wallpapers.

## Reporting a problem

[Open an issue](https://github.com/wallarium/wallarium/issues/new/choose), in English or Russian, and add:

- your distribution, desktop and graphics card, and the version of Wallarium (**Settings → About**);
- the lines of the [log](#the-log) from the time of the problem.

If it is about one wallpaper, also add its Workshop number and the output of this command, with your own paths:

```sh
wallarium inspect ~/.local/share/Steam/steamapps/workshop/content/431960/NUMBER \
  --assets ~/.local/share/Steam/steamapps/common/wallpaper_engine/assets
```

If it looks wrong, a picture helps most: a screenshot or [a frame from `wallarium capture`](command-line.md#look-at-one-wallpaper).
