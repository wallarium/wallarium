# Using Wallarium

English | [Русский](ru/usage.md)

Open **Wallarium** from the application menu or from its tray icon. You need the window only to choose and change wallpapers. Close it, and they keep
playing. Opening it a second time brings the same window to the front.

- [Choose a wallpaper](#choose-a-wallpaper)
- [Make it yours](#make-it-yours)
- [Sound](#sound)
- [Monitors](#monitors)
- [Settings](#settings)
- [The tray icon](#the-tray-icon)
- [Colours of the wallpaper](#colours-of-the-wallpaper)

## Choose a wallpaper

<p align="center"><img src="../images/picker.webp" alt="The Library page: a grid of wallpapers, on the right a preview and a map of the monitors" width="860"></p>

The **Library** page shows your Workshop subscriptions, your own Wallpaper Engine projects and the folders you have added.

1. Click a wallpaper. On the right you see what it is and whether Wallarium can play it.
2. Click the monitors it is for on the map, or press **All monitors**. You can also choose a monitor that is not connected now: the wallpaper starts when
   you plug it in.
3. Press **Apply**. It changes only the wallpaper: the frame rate and placement of the monitor stay.

A double click applies at once. If the new wallpaper cannot start, the previous one stays, and the message says why.

**Finding one:** search takes words from the title, tags and the Workshop number. You can filter by type, tag and age rating, and
**Hide unsupported** hides what is known not to play. A subscription that is missing appears after **Settings → Library → Rescan**.

**Marks on a card:** the monitor it is on, **Partly works** or **Not supported**. Point at the mark to see the reason;
[supported features](features.md) explains it.

| Key | |
|---|---|
| arrows, Home, End, PageUp, PageDown | move between wallpapers |
| Enter | select; press it again to apply |
| Ctrl+Enter | apply |
| Ctrl+F or `/` | search |
| Esc | clear the search |

## Make it yours

Many wallpapers have options of their own: colours, speed, texts, what is shown. They are under **Properties** when you select a wallpaper that is on
a monitor. The change shows while you drag and is saved when you let go, on every monitor with this wallpaper. Each changed option has its own reset button;
**Reset to author's values** resets them all, to the preset if you chose one.

**Preset** offers ready-made sets of these options, if you have subscribed to any for this wallpaper.

## Sound

- **Volume** starts at zero, so wallpapers are silent until you raise it. You can do that before you apply.
- **Mute** silences the wallpaper and keeps its volume.
- **React to sound** lets it move with your music. It listens to what the computer plays, never to the microphone. In silence such a wallpaper
  can be empty or black: that is how its author made it.

The sound is the same on every monitor that shows the wallpaper. While another program plays sound, wallpapers are muted;
[you can change that](configuration.md#sound).

## Monitors

The **Monitors** page says what each monitor shows and what is wrong if something is. Tick one or more and change them together:

- **Pause** holds the picture. **Turn off** takes the wallpaper away until you press **Turn on**, also after a restart of the computer. **Remove**
  forgets which wallpaper it was. **Pause all** and **Turn all off** do it everywhere.
- **Frame rate:** a limit, 30 to begin with, or **In step with the monitor** for even motion.
- **Speed of effects:** a scene or video slower or faster, on every monitor that shows it.
- **Placement:** **Fill** crops the edges, **Fit** adds bars, **Stretch** distorts.
- **This wallpaper reacts to the mouse:** switch it off if the wallpaper takes your clicks on the desktop.
- **When windows cover the wallpaper:** play on, slow down or pause. The [power rules](configuration.md#power-rules) explain it.
- **Recover** appears when a wallpaper did not come up and Wallarium has given up. It tries again.
- **Forget** removes a monitor that is not connected, with its wallpaper.

Most changes take effect when you press **Apply** at the bottom; the sliders for frame rate and speed work at once.

## Settings

- **Language** and **Appearance:** English or Russian, light or dark, size of the text.
- **Library:** your own folders with wallpapers, **Rescan**, the shared files of Wallpaper Engine (**Resources folder…**), and the setup wizard once more.
- **Performance:** what happens when you are away, when the screen is locked and on battery; how many
  [recent wallpapers](configuration.md#recent-wallpapers) stay ready.
- **Desktop icons in KDE Plasma:** puts the icons above the wallpaper.
- **Wallpaper service:** the background program that draws the wallpapers. Opening the window starts it. **Turn the service off completely** ends it
  until you open Wallarium again.
- **About:** the version.

All of it is kept in [one file](configuration.md#the-settings-file).

## The tray icon

A click opens the window. The menu:

| | |
|---|---|
| **Choose wallpaper** | opens the window |
| **Settings** | opens it on the settings |
| **Pause wallpapers**, **Resume wallpapers** | the picture freezes, then moves again |
| **Turn wallpapers off**, **Turn wallpapers on** | the picture disappears and comes back |
| **Quit** | closes all of Wallarium: the wallpapers, the window and the icon. Your choice is kept. Open Wallarium from the application menu to bring everything back |

If something is wrong, the menu says that too.

The icon is a program of its own, `wallarium-tray`. To have it at every login, or not to have it, add it to the
[autostart](install.md#start-with-your-session) or leave it out. It needs a panel that shows tray icons, such as Waybar with the module `tray`, KDE Plasma or
Dux Modular Shell. GNOME needs the extension “AppIndicator and KStatusNotifierItem Support”.

## Colours of the wallpaper

**In Dux Modular Shell (DMS, formerly DankMaterialShell),** the [Wallarium plugin](https://github.com/wallarium/wallarium-dms) adds a **Live wallpapers** tab to the dash. If you choose the theme
**Wallarium** in the DMS settings, the shell and your programs take their colours from the wallpaper on screen. You need DMS 2.1 or newer, and `matugen`
for the colours. The theme appears after the first live wallpaper, under **Theme & colors → Browse**.

**On any other desktop,** [a short script](command-line.md#follow-the-wallpaper) does the same with `matugen` or pywal.
