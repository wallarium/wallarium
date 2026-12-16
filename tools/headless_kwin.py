"""Headless KWin in a private XDG tree, for probes that must not touch the live desktop.

`start` creates the XDG directories under a temporary tree and starts
`kwin_wayland --virtual` with its socket in the private runtime directory, so
nothing a probe starts can reach the user's compositor, manager or discovery.
KWin and kscreen persist output layout, caches and config under XDG
directories; all of it stays inside the temporary tree. Only the user
manager's own directory is shared (`$XDG_RUNTIME_DIR/systemd`), for
`systemctl --user` and `systemd-run --user` from inside the probe.

The virtual backend gives every output the same `--width`/`--height`; other
sizes and scales are set afterwards through `kscreen` (in-process KWayland
backend, which talks only to this KWin's socket).
"""
import os
from pathlib import Path
import subprocess
import time

XDG_DIRS = ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME")
# Variables that would point a client at the live desktop or the live manager: display and
# compositor sockets, the desktop identity the manager picks a layout source by
# (`desktop/environment.rs`: KDE means KWin over the session bus) and the session bus itself
# (without it the bus is `$XDG_RUNTIME_DIR/bus`, which is private here).
LIVE_ENDPOINTS = ("WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY", "NIRI_SOCKET", "SWAYSOCK",
                  "HYPRLAND_INSTANCE_SIGNATURE", "XDG_CURRENT_DESKTOP", "KDE_SESSION_VERSION",
                  "DBUS_SESSION_BUS_ADDRESS", "WLR_CONTROL_SOCKET")


def start(temp, tag, *, outputs=2, width=640, height=360):
    """Start KWin under `temp`; returns (socket name, XDG environment, KWin process)."""
    temp = Path(temp)
    socket = f"{tag}-kwin"
    xdg = {name: str(temp / "xdg" / name.lower()) for name in XDG_DIRS}
    xdg["XDG_RUNTIME_DIR"] = str(temp / "run")
    for path in xdg.values():
        Path(path).mkdir(parents=True, mode=0o700)
    runtime = xdg["XDG_RUNTIME_DIR"]
    live = os.environ.get("XDG_RUNTIME_DIR")
    if not live or Path(runtime).resolve() == Path(live).resolve():
        raise SystemExit("FAIL: runtime directory not isolated")
    Path(runtime, "systemd").symlink_to(Path(live, "systemd"))
    env = {key: value for key, value in os.environ.items() if key not in LIVE_ENDPOINTS} | xdg
    with (temp / "kwin.log").open("w") as log:
        kwin = subprocess.Popen(
            ["kwin_wayland", "--virtual", "--output-count", str(outputs), "--width", str(width),
             "--height", str(height), "--socket", socket, "--no-lockscreen",
             "--no-global-shortcuts"],
            env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=log)
    return socket, xdg, kwin


def wait_socket(socket, xdg, kwin, timeout=20):
    """Wait until KWin listens on its socket; fails if KWin exits first."""
    path = Path(xdg["XDG_RUNTIME_DIR"], socket)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if kwin.poll() is not None:
            raise SystemExit(f"FAIL: headless KWin exited with {kwin.returncode}")
        if path.exists():
            return path
        time.sleep(0.1)
    raise SystemExit("FAIL: timed out waiting for headless KWin socket")


def kscreen(socket, xdg, *arguments):
    """Run kscreen-doctor against this KWin only; returns its stdout."""
    env = {key: value for key, value in os.environ.items() if key not in LIVE_ENDPOINTS} | xdg | {
        "WAYLAND_DISPLAY": socket, "KSCREEN_BACKEND_INPROCESS": "1",
        "KSCREEN_BACKEND": "KWayland"}
    return subprocess.run(["kscreen-doctor", *arguments], check=True, capture_output=True,
                          text=True, env=env).stdout


def stop(kwin, timeout=10):
    """Stop this KWin by its own PID: SIGTERM, then SIGKILL after `timeout` s."""
    kwin.terminate()
    try:
        kwin.wait(timeout)
    except subprocess.TimeoutExpired:
        kwin.kill()
        kwin.wait()
