#!/usr/bin/python3
"""The GNOME Shell extension with real wallpaper windows in a headless GNOME Shell.

Runs where GNOME Shell 49 or newer is installed (a container or a VM is enough: no GPU, no login),
in a private XDG tree with its own buses, so it never touches the session it is started from. Two
virtual monitors are arranged in different ways, and after every step each wallpaper has to cover
its own monitor exactly, below everything else:

    tools/headless_gnome.py --engine DIR --project DIR [--extension DIR]

--engine holds wallarium, wlr-shader-worker and wlr-script-worker. Every step prints `ok` or
`FAIL` with what the Shell reported; the exit status is 1 if any step failed.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

from gi.repository import Gio, GLib

UUID = "wallarium@wallarium.github.io"
EARLIER = "earlier@headless.test"
PROBE = "probe@headless.test"
MONITORS = ("1280x720", "1600x900")
FEED_PATH = "/io/github/wallarium/GnomeLayout"
FEED_XML = """<node><interface name="io.github.wallarium.GnomeLayout1">
<method name="Snapshot"><arg type="s" direction="in"/></method></interface></node>"""
PROBE_JS = """
import Gio from 'gi://Gio';
const XML = `<node><interface name="test.Probe"><method name="Eval">
<arg type="s" direction="in"/><arg type="s" direction="out"/></method></interface></node>`;
export default class Probe {
    enable() {
        // The same module instance the extension runs.
        import('../%s/wallpaperWindows.js').then(module => { this._extension = module; });
        this._object = Gio.DBusExportedObject.wrapJSObject(XML, this);
        this._object.export(Gio.DBus.session, '/test/Probe');
        this._name = Gio.bus_own_name_on_connection(Gio.DBus.session, 'test.Probe', 0, null, null);
    }
    disable() {
        this._object.unexport();
        Gio.bus_unown_name(this._name);
    }
    Eval(code) { return JSON.stringify(new Function('extension', code)(this._extension) ?? null); }
}
"""
PROBE_JS = PROBE_JS % UUID
EMPTY_JS = "export default class Empty { enable() {} disable() {} }\n"
# What the Shell shows: monitors by connector and windows from bottom to top.
STATE_JS = """
const manager = global.backend.get_monitor_manager();
const rect = r => [r.x, r.y, r.width, r.height];
const monitors = {};
for (const monitor of manager.get_monitors()) {
    const index = manager.get_monitor_for_connector(monitor.get_connector());
    if (index >= 0)
        monitors[monitor.get_connector()] = rect(global.display.get_monitor_geometry(index));
}
const windows = global.display.sort_windows_by_stacking(global.display.list_all_windows())
    .map(w => ({tag: w.get_tag() ?? '', rect: rect(w.get_frame_rect()), layer: w.get_layer(),
        type: w.get_window_type(), title: w.get_title()}));
return {monitors, windows};
"""
WINDOW_PY = """
import gi, sys
gi.require_version('Gtk', '4.0')
from gi.repository import Gtk
app = Gtk.Application(application_id='test.Fullscreen')
def activate(app):
    window = Gtk.ApplicationWindow(application=app, title='test-window')
    window.set_default_size(400, 300)
    window.fullscreen()
    window.present()
app.connect('activate', activate)
app.run([])
"""


class Session:
    """A private GNOME Shell; `stop` ends everything it started, by PID."""

    def __init__(self, root):
        self.root = root
        self.children = []

    def start(self, extension):
        root = self.root
        run = root / "run"
        run.mkdir(mode=0o700)
        home = root / "home"
        extensions = home / ".local/share/gnome-shell/extensions"
        extensions.mkdir(parents=True)
        shutil.copytree(extension, extensions / UUID)
        self.version = subprocess.run(["gnome-shell", "--version"], capture_output=True, text=True,
                                      check=True).stdout.split()[-1]
        for uuid, code in ((EARLIER, EMPTY_JS), (PROBE, PROBE_JS)):
            (extensions / uuid).mkdir()
            (extensions / uuid / "extension.js").write_text(code)
            (extensions / uuid / "metadata.json").write_text(json.dumps({
                "uuid": uuid, "name": uuid, "description": uuid,
                "shell-version": [self.version.split(".")[0]]}))
        self.env = {"PATH": "/usr/bin:/bin", "HOME": str(home), "XDG_RUNTIME_DIR": str(run),
                    "LANG": "C.UTF-8", "XDG_CURRENT_DESKTOP": "GNOME", "XDG_SESSION_TYPE": "wayland",
                    "GSETTINGS_BACKEND": "keyfile", "WAYLAND_DISPLAY": "wayland-test",
                    "DBUS_SESSION_BUS_ADDRESS": f"unix:path={run}/bus",
                    "DBUS_SYSTEM_BUS_ADDRESS": f"unix:path={run}/system"}
        self.spawn("bus", ["dbus-daemon", "--session", "--nofork", f"--address=unix:path={run}/bus"])
        self.spawn("system-bus", ["dbus-daemon", "--session", "--nofork",
                                  f"--address=unix:path={run}/system"])
        wait("buses", lambda: (run / "bus").exists() and (run / "system").exists())
        self.setting("org.gnome.shell", "enabled-extensions", str([EARLIER, UUID, PROBE]))
        self.setting("org.gnome.shell", "welcome-dialog-last-shown-version", "'999'")
        # Fractional scales are an experimental feature up to GNOME 50.
        keys = subprocess.run(["gsettings", "list-keys", "org.gnome.mutter"], env=self.env,
                              capture_output=True, text=True, check=True).stdout.split()
        if "experimental-features" in keys:
            self.setting("org.gnome.mutter", "experimental-features", "['scale-monitor-framebuffer']")
        self.shell = self.spawn("shell", [
            "gnome-shell", "--headless", "--wayland", "--no-x11", "--wayland-display=wayland-test",
            *(argument for size in MONITORS for argument in ("--virtual-monitor", size))])
        self.bus = self.connect()
        wait("GNOME Shell", self.ready, 60)

    def connect(self):
        return connect(self.env["DBUS_SESSION_BUS_ADDRESS"])

    def setting(self, *arguments):
        subprocess.run(["gsettings", "set", *arguments], env=self.env, check=True)

    def spawn(self, name, command, **options):
        with (self.root / f"{name}.log").open("ab") as log:
            child = subprocess.Popen(command, env=self.env, stdin=subprocess.DEVNULL, stdout=log,
                                     stderr=log, **options)
        self.children.append(child)
        return child

    def ready(self):
        if self.shell.poll() is not None:
            raise SystemExit("FAIL: GNOME Shell exited\n" + (self.root / "shell.log").read_text()[-3000:])
        try:
            return self.evaluate("return true")
        except GLib.Error:
            return False

    def call(self, name, path, interface, method, parameters=None, reply=None):
        return self.bus.call_sync(name, path, interface, method, parameters,
                                  GLib.VariantType(reply) if reply else None, 0, 20000, None).unpack()

    def evaluate(self, code):
        return json.loads(self.call("test.Probe", "/test/Probe", "test.Probe", "Eval",
                                    GLib.Variant("(s)", (code,)))[0])

    def state(self):
        """Waits for the probe: Shell restarts it together with the extension under test."""
        deadline = time.monotonic() + 10
        while True:
            try:
                return self.evaluate(STATE_JS)
            except GLib.Error as error:
                if not error.matches(Gio.dbus_error_quark(), Gio.DBusError.SERVICE_UNKNOWN) \
                        or time.monotonic() > deadline:
                    raise
            time.sleep(0.1)

    def extensions(self, action, uuid):
        subprocess.run(["gnome-extensions", action, uuid], env=self.env, check=True)

    def arrange(self, layout):
        """Applies `{monitor index: (x, y, scale)}` with the nearest scale Mutter supports; a
        monitor left out is switched off."""
        config = ("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig",
                  "org.gnome.Mutter.DisplayConfig")
        serial, monitors, _, _ = self.call(*config, "GetCurrentState")
        modes = {}
        for (connector, *_), available, _ in monitors:
            modes[connector] = available[0]
        names = sorted(modes)
        logical = []
        for index, (x, y, scale) in layout.items():
            mode, supported = modes[names[index]][0], modes[names[index]][5]
            scale = min(supported, key=lambda known: abs(known - scale))
            logical.append((x, y, scale, 0, index == min(layout), [(names[index], mode, {})]))
        self.call(*config, "ApplyMonitorsConfig",
                  GLib.Variant("(uua(iiduba(ssa{sv}))a{sv})", (serial, 1, logical, {})))

    def stop(self):
        for child in reversed(self.children):
            if child.poll() is None:
                child.send_signal(signal.SIGCONT)
                child.terminate()
                try:
                    child.wait(10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


def connect(address):
    return Gio.DBusConnection.new_for_address_sync(
        address, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None)


def wait(what, done, timeout=20):
    deadline = time.monotonic() + timeout
    while not done():
        if time.monotonic() > deadline:
            raise SystemExit(f"FAIL: timed out waiting for {what}")
        time.sleep(0.1)


def wrong(state):
    """Why the wallpapers are not where they belong, or an empty string."""
    windows = state["windows"]
    own = [window for window in windows if window["tag"].startswith("wallarium:")]
    placed = {window["tag"].partition(":")[2]: window["rect"] for window in own}
    if placed != state["monitors"] or len(own) != len(state["monitors"]):
        return "a wallpaper does not cover its monitor"
    if any(window["type"] != 1 or window["layer"] != 0 for window in own):
        return "a wallpaper is not a desktop window"
    if windows[:len(own)] != own:
        return "a wallpaper is not at the bottom"
    return ""


class Steps:
    def __init__(self, session):
        self.session = session
        self.failed = False

    def report(self, name, problem, detail):
        self.failed |= bool(problem)
        print(f"{'FAIL' if problem else 'ok  '} {name}{': ' + problem if problem else ''}\n"
              f"       {detail}", flush=True)

    def wallpapers(self, name, timeout=25):
        """Waits until the wallpapers are right, and then checks that they stay so."""
        deadline = time.monotonic() + timeout
        while wrong(state := self.session.state()) and time.monotonic() < deadline:
            time.sleep(0.2)
        time.sleep(1.5)
        state = self.session.state()
        self.report(name, wrong(state), json.dumps(
            {"monitors": state["monitors"],
             "windows": [[w["tag"] or w["title"], *w["rect"]] for w in state["windows"]]}))


def snapshots(address):
    """A subscriber like the manager: prints whether some window is fullscreen."""
    bus = connect(address)

    def called(_bus, _sender, _path, _interface, _method, parameters, invocation):
        windows = json.loads(parameters.unpack()[0])["windows"]
        print(int(any(window["fullscreen"] for window in windows)), flush=True)
        invocation.return_value(None)

    bus.register_object(FEED_PATH, Gio.DBusNodeInfo.new_for_xml(FEED_XML).interfaces[0], called,
                        None, None)
    bus.call_sync("io.github.wallarium.GnomeShell", "/io/github/wallarium/GnomeShell",
                  "io.github.wallarium.GnomeShell1", "WatchLayout", None, None, 0, -1, None)
    GLib.MainLoop().run()


def run(session, options):
    steps = Steps(session)
    first, second = sorted(session.state()["monitors"])
    print(f"GNOME Shell {session.version}, monitors {first} {MONITORS[0]}, {second} {MONITORS[1]}")
    engine = options.engine.resolve()

    def show(monitor):
        return session.spawn(f"wallpaper-{monitor}", [
            str(engine / "wallarium"), "background", str(options.project.resolve()), "--monitor",
            monitor, "--forever", "--fps", "5", "--shader-worker", str(engine / "wlr-shader-worker"),
            "--script-worker", str(engine / "wlr-script-worker")])

    shown = []
    for name, layout in (
            ("second monitor to the right", {0: (0, 0, 1.0), 1: (1280, 0, 1.0)}),
            ("second monitor to the left", {0: (1600, 0, 1.0), 1: (0, 0, 1.0)}),
            ("second monitor above", {0: (0, 900, 1.0), 1: (0, 0, 1.0)}),
            ("second monitor below", {0: (0, 0, 1.0), 1: (0, 720, 1.0)}),
            ("second monitor to the right, scale 1.25", {0: (0, 0, 1.0), 1: (1280, 0, 1.25)}),
            ("first monitor scale 1.33, second to the left", {0: (1600, 0, 1.33), 1: (0, 0, 1.0)}),
            ("back side by side", {0: (0, 0, 1.0), 1: (1280, 0, 1.0)})):
        session.arrange(layout)
        if shown:
            steps.wallpapers(name + ", wallpapers stay")
        for wallpaper in shown:
            wallpaper.terminate()
            wallpaper.wait(20)
        shown = [show(first), show(second)]
        steps.wallpapers(name + ", wallpapers started there")
    session.arrange({0: (0, 0, 1.0)})
    steps.wallpapers("second monitor off")
    session.arrange({0: (0, 0, 1.0), 1: (1280, 0, 1.0)})
    steps.wallpapers("second monitor on again")
    session.extensions("disable", EARLIER)
    steps.wallpapers("an extension enabled earlier switched off")
    session.extensions("enable", EARLIER)
    steps.wallpapers("and on again")

    # Between its claim and its window a wallpaper has nothing on the screen; the Shell switching the
    # extension off and on right then must not lose the claim. This connection claims and waits.
    client = session.connect()
    client.call_sync("io.github.wallarium.GnomeShell", "/io/github/wallarium/GnomeShell",
                     "io.github.wallarium.GnomeShell1", "Claim", GLib.Variant("(s)", ("none",)),
                     None, 0, 20000, None)
    name = client.get_unique_name()

    def claimed():
        return name in session.evaluate("return [...(extension.claimants?.() ?? [])]")

    before = claimed()
    session.extensions("disable", EARLIER)
    session.extensions("enable", EARLIER)
    time.sleep(2)
    after = claimed()
    client.close_sync(None)
    time.sleep(1)
    gone = not claimed()
    steps.report("a claim outlives the extension switched off and on, not its caller",
                 "" if before and after and gone else "wrong claims",
                 f"claimed: {before}, after off and on: {after}, dropped with the caller: {gone}")

    watcher_log = session.root / "watcher.log"
    watcher = session.spawn("watcher", [sys.executable, "-Wignore", __file__, "--watch",
                                        session.env["DBUS_SESSION_BUS_ADDRESS"]])

    def seen():
        return watcher_log.read_text().split()

    def fullscreen():
        state = session.state()
        return any(window["title"] == "test-window" and window["rect"] in state["monitors"].values()
                   for window in state["windows"])

    def open_window():
        window = session.spawn("window", [sys.executable, "-c", WINDOW_PY])
        wait("a fullscreen window", fullscreen)
        return window

    window = open_window()
    wait("a fullscreen snapshot", lambda: seen()[-1:] == ["1"])
    steps.wallpapers("under a fullscreen window")
    window.terminate()
    window.wait(20)
    wait("a snapshot without it", lambda: seen()[-1:] == ["0"])
    # The snapshot with the window is on its way when the window goes: only a later one can tell.
    watcher.send_signal(signal.SIGSTOP)
    window = open_window()
    time.sleep(1)
    window.terminate()
    window.wait(20)
    time.sleep(14)
    watcher.send_signal(signal.SIGCONT)
    time.sleep(5)
    steps.report("a subscriber stopped for 14 s learns that the fullscreen window is gone",
                 "" if seen()[-1] == "0" else "it still believes in the fullscreen window",
                 f"fullscreen in the snapshots: {' '.join(seen())}")
    errors = [line for line in (session.root / "shell.log").read_text(errors="replace").splitlines()
              if UUID in line]
    steps.report("no errors of the extension in the Shell log", "; ".join(errors[:3]), f"{len(errors)} lines")
    return 1 if steps.failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--engine", type=Path)
    parser.add_argument("--project", type=Path)
    parser.add_argument("--extension", type=Path,
                        default=Path(__file__).resolve().parents[1] / "crates/wlr-gui/data/gnome")
    parser.add_argument("--keep", action="store_true", help="keep the private tree with the logs")
    parser.add_argument("--watch", metavar="BUS", help=argparse.SUPPRESS)
    options = parser.parse_args()
    if options.watch:
        return snapshots(options.watch)
    if not options.engine or not options.project:
        parser.error("--engine and --project are required")
    root = Path(tempfile.mkdtemp(prefix="wlr-gnome-"))
    session = Session(root)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(128 + signal.SIGTERM))
    try:
        session.start(options.extension.resolve())
        return run(session, options)
    finally:
        session.stop()
        if options.keep:
            print(f"logs: {root}")
        else:
            shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
