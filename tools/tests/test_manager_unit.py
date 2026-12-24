"""Pure parts of the probe unit: requested changes, unit arguments, install record and the
readers of a wire status. No systemd, no binaries."""
import json
from pathlib import Path
import sys
import tomllib
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import headless_kwin  # noqa: E402
import manager_execstop_probe as execstop  # noqa: E402
import manager_shared_restart_probe as shared_restart  # noqa: E402
import manager_unit  # noqa: E402
import swap_latency_probe as swap_latency  # noqa: E402

OUTPUTS = ["Virtual-0", "Virtual-1"]
FIXTURES = manager_unit.ROOT / "fixtures/manager"


def setenv(args):
    """`--setenv` assignments of `systemd-run` arguments."""
    return dict(arg.removeprefix("--setenv=").split("=", 1) for arg in args
                if arg.startswith("--setenv="))


def properties(args):
    return [args[index + 1] for index, arg in enumerate(args) if arg == "-p"]


class ProbeUnit(unittest.TestCase):
    def test_the_probes_ask_for_the_changes_the_manager_is_tested_with(self):
        """`the_probes_and_the_protocol_agree` (wlr-control) and `the_probes_ask_for_what_the_file_takes`
        (wlr-config) read the same file: a probe that sends something else fails here until all agree."""
        project = "/wallpapers/clock"
        self.assertEqual(json.loads((FIXTURES / "probe-changes.json").read_text()), [
            manager_unit.showing(project, OUTPUTS, fps=24),
            shared_restart.wanted(project),
            shared_restart.wanted(project, independent=True)])

    def test_the_assets_are_named_in_the_settings_file(self):
        text = swap_latency.settings_text('/as "sets"')
        self.assertEqual(tomllib.loads(text), {"library": {"engine_assets": '/as "sets"'}})

    def test_a_change_waits_for_its_monitors(self):
        change = manager_unit.showing("/w", OUTPUTS)
        status = {"outputs": [{"name": "Virtual-0", "stage": "stopped"}]}
        self.assertFalse(manager_unit.knows(None, change))
        self.assertFalse(manager_unit.knows(status, change))
        status["outputs"].append({"name": "Virtual-1", "stage": "stopped"})
        self.assertTrue(manager_unit.knows(status, change))

    def test_the_rates_of_the_execstop_probe(self):
        status = {"outputs": [{"name": "Virtual-1", "desired": {"fps": 24}, "confirmed": None}]}
        self.assertEqual(execstop.fps_of(status, "Virtual-1", "desired"), 24)
        self.assertIsNone(execstop.fps_of(status, "Virtual-1", "confirmed"))
        text = '[monitor.any]\nwallpaper = "/w"\nfps = 30\n[monitor.Virtual-1]\nfps = 24\n'
        self.assertEqual(execstop.written_rates(text), {30, 24})
        self.assertEqual(execstop.written_rates(""), set())

    def test_unit_environment_clears_every_live_endpoint(self):
        xdg = {name: f"/tmp/t/xdg/{name.lower()}" for name in headless_kwin.XDG_DIRS}
        xdg["XDG_RUNTIME_DIR"] = "/tmp/t/run"
        environment = manager_unit.unit_environment("/tmp/t/home", xdg, "probe-kwin")
        args = manager_unit.systemd_run_args("wlr-x-probe-1.service", "/tmp/t/home/bin/launcher",
                                             environment, manager_unit.ONE_SHOT)
        values = setenv(args)
        # What the manager reads to find the desktop it runs on (`desktop/environment.rs`).
        self.assertLessEqual({"WAYLAND_DISPLAY", "WAYLAND_SOCKET", "DISPLAY", "NIRI_SOCKET",
                              "SWAYSOCK", "HYPRLAND_INSTANCE_SIGNATURE", "XDG_CURRENT_DESKTOP",
                              "KDE_SESSION_VERSION", "DBUS_SESSION_BUS_ADDRESS"},
                             set(headless_kwin.LIVE_ENDPOINTS))
        self.assertEqual(values["WAYLAND_DISPLAY"], "probe-kwin")
        unset = [item.removeprefix("UnsetEnvironment=").split()
                 for item in properties(args) if item.startswith("UnsetEnvironment=")]
        self.assertEqual(len(unset), 1)
        for name in headless_kwin.LIVE_ENDPOINTS:
            if name != "WAYLAND_DISPLAY":
                self.assertIn(name, unset[0])
                self.assertNotIn(name, values)
        self.assertEqual(values["XDG_RUNTIME_DIR"], "/tmp/t/run")
        self.assertEqual(values["HOME"], "/tmp/t/home")
        for name in headless_kwin.XDG_DIRS:
            self.assertEqual(values[name], xdg[name])
        shown = properties(args)
        self.assertIn("ExecStop=/tmp/t/home/bin/launcher stop", shown)
        self.assertIn("Delegate=yes", shown)
        self.assertIn("DelegateSubgroup=manager", shown)
        self.assertEqual(args[-2:], ["/tmp/t/home/bin/launcher", "serve"])
        self.assertIn("--unit=wlr-x-probe-1.service", args)

    def test_unit_properties_cannot_override_the_contract(self):
        with self.assertRaises(SystemExit):
            manager_unit.systemd_run_args("u.service", "/l", {}, [("Delegate", "no")])

    def test_install_record_names_the_unit_and_workers(self):
        bins = Path("/opt/build")
        record = json.loads(manager_unit.package.install_record(
            "wlr-x-probe-1.service", "/tmp/t/home/bin/launcher", bins / "wallarium",
            manager_unit.scene_workers(bins)))
        self.assertEqual(record["service_unit"], "wlr-x-probe-1.service")
        self.assertEqual(record["launcher"], "/tmp/t/home/bin/launcher")
        self.assertEqual(record["engine"], "/opt/build/wallarium")
        self.assertEqual(record["workers"], {"shader": "/opt/build/wlr-shader-worker",
                                             "script": "/opt/build/wlr-script-worker"})

    def test_launcher_names_the_probe_unit_and_engine(self):
        text = manager_unit.render_launcher("/opt/build/wallarium", "wlr-x-probe-1.service")
        self.assertIn("engine='/opt/build/wallarium'", text)
        self.assertNotIn("wallarium.service", text)
        self.assertIn("\nunit='wlr-x-probe-1.service'\n", text)

    def test_status_readers_on_a_status_of_a_real_manager(self):
        status = json.loads((FIXTURES / "probe-status.json").read_text())
        self.assertEqual(manager_unit.stages(status), {
            "Virtual-0": "active", "Virtual-1": "active", "Unplugged-0": "waiting-for-output"})
        self.assertTrue(shared_restart.separate_active(status))
        self.assertFalse(shared_restart.shared_active(status))
        self.assertEqual([manager_unit.worker_pid(status, name) for name in (*OUTPUTS, "Unplugged-0")],
                         [3442493, 3442112, 3442100])
        self.assertEqual(manager_unit.output(status, "Virtual-0")["last_failure"]["code"], "process-exited")
        self.assertIsNone(manager_unit.recovery_message(status, "Virtual-0"))

    def test_status_readers_on_a_wire_status(self):
        restart = {"state": "waiting", "project": "/p/scene", "failures": 2, "limit": 5,
                   "window_failures": 2, "window_limit": 10, "retry_delay_ms": 2000,
                   "reason": None}
        fault = {"code": "restart-exhausted", "message": "run `manager recover`"}

        def row(name, peer, stage):
            return {"name": name, "connected": True, "stage": stage, "generation": 7,
                    "recovery": fault if name == "Virtual-1" else None,
                    "process": {"kind": "shared", "id": "shared:g1", "peers": [peer],
                                "restart": restart}}
        status = {"last_error": None,
                  "outputs": [row("Virtual-0", "Virtual-1", "active"),
                              row("Virtual-1", "Virtual-0", "waiting-for-output"),
                              {"name": "HDMI-A-1", "connected": False, "stage": "stopped",
                               "generation": None, "recovery": None}],
                  "diagnostics": {"groups": [{"id": "g0", "generation": 6, "pid": 40},
                                             {"id": "g1", "generation": 7, "pid": 41}]}}
        self.assertEqual(manager_unit.stages(status), {
            "Virtual-0": "active", "Virtual-1": "waiting-for-output", "HDMI-A-1": "stopped"})
        self.assertEqual(manager_unit.stages(None), {})
        self.assertEqual(manager_unit.process(status, "Virtual-0")["id"], "shared:g1")
        self.assertEqual(manager_unit.process(status, "Virtual-0")["restart"]["failures"], 2)
        self.assertIsNone(manager_unit.process(status, "HDMI-A-1"))
        self.assertEqual(manager_unit.recovery_message(status, "Virtual-1"),
                         "run `manager recover`")
        self.assertIsNone(manager_unit.recovery_message(status, "Virtual-0"))
        self.assertEqual(manager_unit.root_pid(status, "Virtual-0"), 41)
        self.assertIsNone(manager_unit.root_pid(status, "HDMI-A-1"))


if __name__ == "__main__":
    unittest.main()
