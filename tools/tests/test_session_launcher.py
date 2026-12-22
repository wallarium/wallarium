"""dist/systemd launcher actions with a fake systemctl and engine.

Nothing here touches the user service: systemctl and the engine are scripts in a temporary
directory that log their arguments and environment.
"""

import configparser
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import package_engine as engine  # noqa: E402

DIST = TOOLS.parent / "dist"

# MainPID comes from a file the fake engine may rewrite (another start meanwhile).
FAKE_SYSTEMCTL = """#!/bin/sh
echo "systemctl $*" >> "$LOG"
case "$*" in
  "--user show -P MainPID wallarium.service") cat "$MAIN_PID" ;;
  "--user import-environment"*) for name in $(echo "$*" | cut -d' ' -f3-); do
      eval "echo \\"env $name=\\${$name-<unset>}\\"" >> "$LOG"; done ;;
esac
"""
FAKE_ENGINE = """#!/bin/sh
echo "engine $* DISPLAY=$DISPLAY" >> "$LOG"
if [ -n "${NEXT_PID:-}" ]; then echo "$NEXT_PID" > "$MAIN_PID"; fi
exit "${HOLD_EXIT:-0}"
"""


class SessionLauncher(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.addCleanup(lambda: subprocess.run(["rm", "-rf", str(self.dir)], check=True))
        bin_dir = self.dir / "bin"
        bin_dir.mkdir()
        for name, text in (("systemctl", FAKE_SYSTEMCTL), ("engine", FAKE_ENGINE)):
            (bin_dir / name).write_text(text)
            (bin_dir / name).chmod(0o700)
        self.launcher = bin_dir / "wallarium-session"
        template = (DIST / "systemd" / engine.LAUNCHER_TEMPLATE).read_bytes()
        self.launcher.write_bytes(engine.render_launcher(template, str(bin_dir / "engine")))
        self.launcher.chmod(0o700)
        self.log = self.dir / "log"
        self.main_pid = self.dir / "main-pid"
        self.main_pid.write_text("0\n")
        self.env = {"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(self.dir), "LOG": str(self.log),
                    "MAIN_PID": str(self.main_pid)}

    def manager(self, **env):
        """A process with the environment of a running manager; returns its pid."""
        process = subprocess.Popen(["/usr/bin/sleep", "60"], env=env)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        return str(process.pid)

    def run_launcher(self, action, **env):
        result = subprocess.run([str(self.launcher), action], env={**self.env, **env},
                                capture_output=True, text=True, timeout=10)
        lines = self.log.read_text().splitlines() if self.log.exists() else []
        return result, lines

    def test_serve_creates_private_store_under_xdg_runtime_dir(self):
        runtime = self.dir / "runtime"
        runtime.mkdir(mode=0o700)
        state = runtime / "wallarium/store"
        # A clean HOME: no ~/.local/state yet; the manager opens the intent directory's parent.
        intent = self.dir / ".local/state/wallarium"
        self.assertFalse(intent.parent.exists())
        result, lines = self.run_launcher("serve", XDG_RUNTIME_DIR=str(runtime))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [
            f"engine manager serve --state-dir {state} --intent-dir {intent} DISPLAY=",
        ])
        for directory in (state, state.parent, intent):
            self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        self.assertNotIn("boot_id", self.launcher.read_text())

        self.log.unlink()
        result, lines = self.run_launcher("stop", XDG_RUNTIME_DIR=str(runtime))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [f"engine manager quiesce --state-dir {state} DISPLAY="])

    def test_serve_and_stop_require_absolute_xdg_runtime_dir(self):
        for action in ("serve", "stop"):
            for env in ({}, {"XDG_RUNTIME_DIR": "relative/runtime"}):
                with self.subTest(action=action, env=env):
                    result, lines = self.run_launcher(action, **env)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("XDG_RUNTIME_DIR must be an absolute path", result.stderr)
                    self.assertEqual(lines, [])

    def test_x11_session_imports_display_restarts_holds_and_stops_the_service(self):
        result, lines = self.run_launcher("session", DISPLAY=":0", XAUTHORITY="/run/x/auth",
                                          XDG_CURRENT_DESKTOP="XFCE", XDG_SESSION_TYPE="x11")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [
            "systemctl --user unset-environment WAYLAND_DISPLAY NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE "
            "XAUTHORITY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE",
            "systemctl --user import-environment DISPLAY XAUTHORITY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE",
            "env DISPLAY=:0", "env XAUTHORITY=/run/x/auth", "env XDG_CURRENT_DESKTOP=XFCE",
            "env XDG_SESSION_TYPE=x11",
            "systemctl --user restart wallarium.service",
            "engine manager hold-display DISPLAY=:0",
            "systemctl --user show -P MainPID wallarium.service",
            "systemctl --user stop wallarium.service",
        ])

    def test_a_manager_restarted_on_this_display_is_stopped(self):
        for session in ({"WAYLAND_DISPLAY": "wayland-1"}, {"DISPLAY": ":0"}):
            with self.subTest(session=session):
                self.log.unlink(missing_ok=True)
                pid = self.manager(OTHER="x", **session)
                result, lines = self.run_launcher("session", NEXT_PID=pid, **session)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(lines[-1], "systemctl --user stop wallarium.service")

    def test_a_manager_of_another_display_is_not_stopped(self):
        pid = self.manager(WAYLAND_DISPLAY="wayland-10")
        result, lines = self.run_launcher("session", WAYLAND_DISPLAY="wayland-1", NEXT_PID=pid)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("engine manager hold-display DISPLAY=", lines)
        self.assertNotIn("systemctl --user stop wallarium.service", lines)

    def test_the_successor_of_a_manager_that_just_died_is_stopped(self):
        dead = subprocess.Popen(["/usr/bin/true"])
        dead.wait()
        successor = self.manager(WAYLAND_DISPLAY="wayland-1")
        restarted = threading.Timer(0.5, self.main_pid.write_text, (f"{successor}\n",))
        restarted.start()
        self.addCleanup(restarted.join)
        result, lines = self.run_launcher("session", WAYLAND_DISPLAY="wayland-1", NEXT_PID=str(dead.pid))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines[-1], "systemctl --user stop wallarium.service")

    def test_a_failed_hold_leaves_the_service_running(self):
        result, lines = self.run_launcher("session", DISPLAY=":0", HOLD_EXIT="1")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("systemctl --user stop wallarium.service", lines)

    def test_session_without_display_changes_nothing(self):
        result, lines = self.run_launcher("session")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(lines, [])

    def test_wayland_session_imports_restarts_holds_and_stops_the_service(self):
        result, lines = self.run_launcher("session", WAYLAND_DISPLAY="wayland-1", DISPLAY=":0",
                                          SWAYSOCK="/run/sway.sock", XDG_CURRENT_DESKTOP="sway",
                                          XDG_SESSION_TYPE="wayland")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [
            "systemctl --user unset-environment NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE",
            "systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE SWAYSOCK",
            "env WAYLAND_DISPLAY=wayland-1", "env XDG_CURRENT_DESKTOP=sway",
            "env XDG_SESSION_TYPE=wayland", "env SWAYSOCK=/run/sway.sock",
            "systemctl --user restart wallarium.service",
            "engine manager hold-display DISPLAY=:0",
            "systemctl --user show -P MainPID wallarium.service",
            "systemctl --user stop wallarium.service",
        ])

    def test_start_passes_the_set_compositor_variables_and_clears_the_others(self):
        for compositor, value in (("HYPRLAND_INSTANCE_SIGNATURE", "abc_123"), ("SWAYSOCK", "/run/sway.sock")):
            with self.subTest(compositor=compositor):
                self.log.unlink(missing_ok=True)
                result, lines = self.run_launcher("start", WAYLAND_DISPLAY="wayland-1",
                                                  XDG_CURRENT_DESKTOP="X", **{compositor: value})
                self.assertEqual(result.returncode, 0, result.stderr)
                stale = [name for name in ("NIRI_SOCKET", "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE")
                         if name != compositor]
                self.assertEqual(lines, [
                    "systemctl --user unset-environment " + " ".join(stale),
                    f"systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP {compositor}",
                    "env WAYLAND_DISPLAY=wayland-1", "env XDG_CURRENT_DESKTOP=X", f"env {compositor}={value}",
                    "systemctl --user start wallarium.service",
                ])

    def test_start_outside_wayland_imports_only_what_is_set(self):
        result, lines = self.run_launcher("start", XDG_CURRENT_DESKTOP="X")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, ["systemctl --user import-environment XDG_CURRENT_DESKTOP",
                                 "env XDG_CURRENT_DESKTOP=X", "systemctl --user start wallarium.service"])

    def test_autostart_entry_runs_the_session_action_only_in_x11_desktops(self):
        entry = configparser.ConfigParser(interpolation=None)
        entry.optionxform = str
        entry.read(DIST / "xdg/wallarium.desktop")
        desktop = entry["Desktop Entry"]
        self.assertEqual(desktop["Type"], "Application")
        self.assertEqual(desktop["Exec"], "wallarium-session session")
        self.assertEqual(desktop["OnlyShowIn"], "X-Cinnamon;XFCE;MATE;")


if __name__ == "__main__":
    unittest.main()
