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
import unittest

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import package_engine as engine  # noqa: E402

DIST = TOOLS.parent / "dist"

FAKE_SYSTEMCTL = """#!/bin/sh
echo "systemctl $*" >> "$LOG"
case "$*" in
  "--user import-environment"*) for name in $(echo "$*" | cut -d' ' -f3-); do
      eval "echo \\"env $name=\\${$name-<unset>}\\"" >> "$LOG"; done ;;
esac
"""
FAKE_ENGINE = """#!/bin/sh
echo "engine $* CONFIG=${XDG_CONFIG_HOME-<unset>} DISPLAY=$DISPLAY" >> "$LOG"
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
        self.launcher.write_bytes(engine.render_launcher(template, str(bin_dir / "engine"), "w.service"))
        self.launcher.chmod(0o700)
        self.log = self.dir / "log"
        self.env = {"PATH": f"{bin_dir}:/usr/bin:/bin", "HOME": str(self.dir), "LOG": str(self.log)}

    def run_launcher(self, action, **env):
        result = subprocess.run([str(self.launcher), action], env={**self.env, **env},
                                capture_output=True, text=True, timeout=10)
        lines = self.log.read_text().splitlines() if self.log.exists() else []
        return result, lines

    def test_serve_creates_private_store_under_xdg_runtime_dir(self):
        runtime = self.dir / "runtime"
        runtime.mkdir(mode=0o700)
        state = runtime / "wallarium/store"
        # A clean HOME: no ~/.local/state yet; the manager opens the parent of this directory.
        memory = self.dir / ".local/state/wallarium"
        self.assertFalse(memory.parent.exists())
        result, lines = self.run_launcher("serve", XDG_RUNTIME_DIR=str(runtime))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [
            f"engine manager serve --state-dir {state} --intent-dir {memory} CONFIG=<unset> DISPLAY=",
        ])
        for directory in (state, state.parent, memory):
            self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        self.assertNotIn("boot_id", self.launcher.read_text())

        self.log.unlink()
        result, lines = self.run_launcher("stop", XDG_RUNTIME_DIR=str(runtime))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(lines, [f"engine manager quiesce --state-dir {state} CONFIG=<unset> DISPLAY="])

    def test_serve_leaves_the_settings_of_the_user_to_the_service(self):
        """It says where they are only through the environment, and makes no folder for them."""
        runtime = self.dir / "runtime"
        runtime.mkdir(mode=0o700)
        elsewhere = self.dir / "elsewhere"
        for env in ({}, {"XDG_CONFIG_HOME": str(elsewhere)}):
            with self.subTest(env=env):
                self.log.unlink(missing_ok=True)
                result, lines = self.run_launcher("serve", XDG_RUNTIME_DIR=str(runtime), **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(f" CONFIG={env.get('XDG_CONFIG_HOME', '<unset>')} ", lines[0])
                self.assertNotIn("--settings", lines[0])
        self.assertFalse(elsewhere.exists() or (self.dir / ".config").exists())

    def test_a_login_hands_over_where_the_settings_are_and_never_clears_it(self):
        self.assert_login([
            "systemctl --user unset-environment NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE",
            "systemctl --user import-environment WAYLAND_DISPLAY XDG_CONFIG_HOME",
            "env WAYLAND_DISPLAY=wayland-1", "env XDG_CONFIG_HOME=/home/u/dotfiles/config",
        ], WAYLAND_DISPLAY="wayland-1", XDG_CONFIG_HOME="/home/u/dotfiles/config")
        self.assert_login([
            "systemctl --user unset-environment WAYLAND_DISPLAY NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE "
            "XAUTHORITY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE",
            "systemctl --user import-environment DISPLAY XDG_CONFIG_HOME",
            "env DISPLAY=:0", "env XDG_CONFIG_HOME=/c",
        ], DISPLAY=":0", XDG_CONFIG_HOME="/c")

    def test_serve_and_stop_require_absolute_xdg_runtime_dir(self):
        for action in ("serve", "stop"):
            for env in ({}, {"XDG_RUNTIME_DIR": "relative/runtime"}):
                with self.subTest(action=action, env=env):
                    result, lines = self.run_launcher(action, **env)
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("XDG_RUNTIME_DIR must be an absolute path", result.stderr)
                    self.assertEqual(lines, [])

    def assert_login(self, expected, **env):
        """The login by either name hands over `env` and starts the unit."""
        for action in ("start", "session"):
            with self.subTest(action=action):
                self.log.unlink(missing_ok=True)
                result, lines = self.run_launcher(action, **env)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(lines, [*expected, "systemctl --user start w.service"])

    def test_wayland_login(self):
        self.assert_login([
            "systemctl --user unset-environment NIRI_SOCKET HYPRLAND_INSTANCE_SIGNATURE",
            "systemctl --user import-environment WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE SWAYSOCK",
            "env WAYLAND_DISPLAY=wayland-1", "env XDG_CURRENT_DESKTOP=sway",
            "env XDG_SESSION_TYPE=wayland", "env SWAYSOCK=/run/sway.sock",
        ], WAYLAND_DISPLAY="wayland-1", DISPLAY=":0", SWAYSOCK="/run/sway.sock", XDG_CURRENT_DESKTOP="sway",
            XDG_SESSION_TYPE="wayland")

    def test_x11_login_clears_what_a_wayland_session_left(self):
        self.assert_login([
            "systemctl --user unset-environment WAYLAND_DISPLAY NIRI_SOCKET SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE "
            "XDG_SESSION_TYPE",
            "systemctl --user import-environment DISPLAY XAUTHORITY XDG_CURRENT_DESKTOP",
            "env DISPLAY=:0", "env XAUTHORITY=/run/x/auth", "env XDG_CURRENT_DESKTOP=XFCE",
        ], DISPLAY=":0", XAUTHORITY="/run/x/auth", XDG_CURRENT_DESKTOP="XFCE")

    def test_a_start_without_a_display_of_this_machine_leaves_the_environment_alone(self):
        self.assert_login([], XDG_CURRENT_DESKTOP="X", XDG_CONFIG_HOME="/c")
        self.assert_login([], DISPLAY="localhost:10.0", XAUTHORITY="/home/u/.Xauthority")

    def test_the_unit_is_skipped_without_a_display_and_says_when_it_is_ready(self):
        unit = (DIST / "systemd" / engine.UNIT).read_text().splitlines()
        for line in ("ConditionEnvironment=|WAYLAND_DISPLAY", "ConditionEnvironment=|DISPLAY", "Type=notify",
                     "NotifyAccess=main"):
            self.assertIn(line, unit)

    def test_autostart_entry_is_for_x11_desktops(self):
        entry = configparser.ConfigParser(interpolation=None)
        entry.optionxform = str
        entry.read(DIST / "xdg/wallarium.desktop")
        desktop = entry["Desktop Entry"]
        self.assertEqual(desktop["Type"], "Application")
        self.assertEqual(desktop["Exec"], "wallarium-session start")
        self.assertEqual(desktop["OnlyShowIn"], "X-Cinnamon;XFCE;MATE;")


if __name__ == "__main__":
    unittest.main()
