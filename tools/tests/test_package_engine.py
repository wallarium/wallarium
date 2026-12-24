"""engine-install on a fake HOME with a fake systemctl and process tree."""

import fcntl
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest.mock import patch

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_engine as engine  # noqa: E402
from elf_fixture import elf_with_needed  # noqa: E402

DIST = TOOLS.parent / "dist/systemd"


def built(binary):
    """A binary as cargo leaves it in target/release: only the VA-API helper loads FFmpeg."""
    loaded = b"\0libavcodec.so.63\0" if binary == "wlr-video-hwdec" else b""
    return elf_with_needed(["libc.so.6"], payload=b"built " + binary.encode() + loaded)


def output_status(name, stage, *, connected=True, enabled=True, assigned=True, **fields):
    return {"name": name, "stage": stage, "connected": connected, "enabled": enabled,
            "desired": {"output": name, "project": "/p/1"} if assigned else None, **fields}


def status_reply(*outputs, automatic=True, last_error=None):
    return {"type": "status", "outputs": list(outputs), "last_error": last_error,
            "diagnostics": {"service_recovery": {"automatic_supported": automatic}}}


OUTPUTS = [output_status("eDP-1", "active"),
           output_status("HDMI-A-1", "waiting-for-output", connected=False)]

# Record what systemd would see at stop, daemon-reload and start.
FAKE_SYSTEMCTL = r'''#!/usr/bin/python3 -I
import hashlib, json, re, sys
from pathlib import Path

state = Path({state!r})
proc = Path({proc!r})
launcher = Path({launcher!r})
unit = Path({unit!r})
install = Path({install!r})
old_store = Path({old_store!r})
pending = install.with_name("engine-install-pending.json")

def get(name, default=""):
    path = state / name
    return path.read_text() if path.exists() else default

def put(name, value):
    (state / name).write_text(value)

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.exists() else None

def launcher_engine():
    return re.search(r"^engine='([^']+)'$", launcher.read_text(), re.M).group(1)

def start(binary):
    pid = "20001"
    (proc / pid).mkdir()
    (proc / pid / "exe").symlink_to(binary)
    put("mainpid", pid)
    put("active", "active")

verb = sys.argv[2]
prop = sys.argv[sys.argv.index("-p") + 1] if verb == "show" else None
entry = {{"verb": verb, "launcher": digest(launcher), "unit": digest(unit),
         "install": json.loads(install.read_text()) if install.exists() else None}}
if prop is not None:
    entry["property"] = prop
if verb == "stop":
    entry["pending"] = json.loads(pending.read_text()) if pending.exists() else None
if verb in ("stop", "start"):
    entry["old_store_present"] = old_store.exists() or old_store.is_symlink()
with (state / "log").open("a") as log:
    log.write(json.dumps(entry) + "\n")

if verb == "is-active":
    print(get("active"))
elif verb == "show":
    print({{"ActiveState": get("active"), "MainPID": get("mainpid", "0"),
           "Result": get("result", "success")}}[prop])
    if prop == "Result" and (state / "foreign-start-after-stop").exists():
        start(launcher_engine())
elif verb == "stop":
    put("stopped-engine", launcher_engine())
    if (state / "stop-hangs").exists():
        put("active", "deactivating")
        sys.exit(1)
    if (state / "stop-fails").exists():
        put("result", "exit-code")
        put("active", "failed")
        sys.exit(1)
    put("active", "inactive")
elif verb == "daemon-reload":
    if (state / "reload-fails").exists():
        sys.exit(1)
    if (state / "foreign-start-at-reload").exists():
        start(get("stopped-engine"))
elif verb == "start":
    if (state / "start-fails").exists():
        put("active", "failed")
        print("fake start failed", file=sys.stderr)
        sys.exit(1)
    if get("active") != "active" and not (state / "no-session").exists():
        start(launcher_engine())
'''


def sha(data):
    return hashlib.sha256(data).hexdigest()


def snapshot(root):
    result = {}
    for path in root.rglob("*"):
        if path.name == ".install-lock":
            continue
        if path.is_symlink():
            result[path] = ("link", os.readlink(path))
        elif path.is_dir():
            result[path] = ("dir",)
        else:
            result[path] = ("file", path.stat().st_mode, path.read_bytes())
    return result


class InstallFixture(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="engine-install-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.releases = self.home / ".local/opt/wallarium/releases"
        self.new = self.releases / "rust-bundle-new"
        self.runtime = self.root / "runtime"
        self.environ = {"HOME": str(self.home), "PATH": "/usr/bin:/bin",
                        "XDG_RUNTIME_DIR": str(self.runtime)}
        self.launcher = self.home / ".local/bin/wallarium-session"
        self.unit = self.home / ".config/systemd/user" / engine.UNIT
        self.settings = self.home / ".config/wallarium/config.toml"
        self.install_json = self.home / ".local/share/wallarium/install.json"
        self.pending = self.install_json.with_name("engine-install-pending.json")
        self.store = self.runtime / "wallarium/store"
        self.old_store = self.home / ".local/state/wallarium-store"
        self.memory = self.home / ".local/state/wallarium/outputs.json"
        self.fake = self.root / "systemd"
        self.fake.mkdir()
        self.proc = self.root / "proc"
        self.proc.mkdir()
        self.systemctl = self.root / "systemctl"
        self.systemctl.write_text(FAKE_SYSTEMCTL.format(state=str(self.fake), proc=str(self.proc),
                                                        launcher=str(self.launcher), unit=str(self.unit),
                                                        install=str(self.install_json),
                                                        old_store=str(self.old_store)))
        self.systemctl.chmod(0o755)
        self.probes = []
        self.sleeps = []

    def make_release(self, name):
        release = self.releases / name
        (release / "bin").mkdir(parents=True)
        for binary in engine.ENGINE_BINARIES:
            path = release / "bin" / binary
            path.write_bytes(b"\x7fELF fake " + binary.encode() + name.encode())
            path.chmod(0o755)
        shipped = release / "share/systemd"
        shipped.mkdir(parents=True)
        for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
            shutil.copyfile(DIST / name, shipped / name)
        return release

    @staticmethod
    def bin(release, name):
        return str(release / "bin" / name)

    def new_release_files(self, cef_runtime=None):
        templates = self.new / engine.RELEASE_TEMPLATES
        new_engine = self.bin(self.new, "wallarium")
        launcher = engine.render_launcher((templates / engine.LAUNCHER_TEMPLATE).read_bytes(), new_engine)
        unit = (templates / engine.UNIT).read_bytes()
        record = engine.pkg.install_record(engine.UNIT, str(self.launcher), new_engine,
                                           engine.release_workers(str(self.new)), cef_runtime)
        return launcher, unit, record

    def calls(self):
        log = self.fake / "log"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def status(self, engine_path, store):
        self.probes.append(("status", engine_path, store))
        return status_reply(*OUTPUTS)

    def hello(self, store):
        self.probes.append(("hello", store))
        return json.dumps({"hello": {"protocol": engine.wlr_control_protocol(), "server": "fake"}})

    def run_install(self, release=None, **options):
        out = io.StringIO()
        options = {"watch": 1, "status": self.status, "hello": self.hello,
                   "environ": self.environ, **options}
        now = 0

        def sleep(seconds):
            nonlocal now
            self.sleeps.append(seconds)
            now += seconds

        with patch.object(engine.time, "monotonic", lambda: now):
            result = engine.install(str(release or self.new), systemctl=str(self.systemctl), out=out,
                                    proc=str(self.proc), sleep=sleep, **options)
        return result, out.getvalue()


class EngineInstall(InstallFixture):
    def setUp(self):
        super().setUp()
        self.old = self.make_release("rust-bundle-old")
        self.make_release(self.new.name)
        for path in (self.launcher, self.unit, self.settings, self.install_json, self.memory):
            path.parent.mkdir(parents=True, exist_ok=True)
        self.store.mkdir(parents=True)
        launcher_template = (DIST / engine.LAUNCHER_TEMPLATE).read_bytes()
        self.launcher.write_bytes(engine.render_launcher(launcher_template, self.bin(self.old, "wallarium")))
        self.launcher.chmod(0o700)
        self.unit.write_bytes((DIST / engine.UNIT).read_bytes() + b"# previous unit\n")
        # The installer opens none of these: the first is the user's, the others are the manager's.
        state_files = (self.settings, self.memory, self.store / "manager.json")
        for path in state_files:
            path.write_bytes(b"unread by the installer\n")
        self.install_json.write_text(json.dumps({
            "engine": self.bin(self.old, "wallarium"),
            "launcher": str(self.launcher), "service_unit": engine.UNIT, "version": 1}))
        self.original = {path: path.read_bytes()
                         for path in (self.launcher, self.unit, self.install_json, *state_files)}
        (self.proc / "20000").mkdir()
        (self.proc / "20000/exe").symlink_to(self.bin(self.old, "wallarium"))
        (self.fake / "active").write_text("active")
        (self.fake / "mainpid").write_text("20000")

    def test_engine_install_without_the_protocol_source_refuses(self):
        before = snapshot(self.root)
        with patch.object(engine, "PROTOCOL_SOURCE", str(self.root / "missing/envelope.rs")), \
                self.assertRaisesRegex(engine.PackageError, "control protocol: cannot read"):
            self.run_install()
        self.assertEqual(snapshot(self.root), before)

    def test_dry_run_changes_nothing_and_prints_the_plan(self):
        self.old_store.mkdir()
        before = snapshot(self.root)
        result, text = self.run_install(dry_run=True)
        self.assertEqual(result["status"], "dry-run")
        self.assertEqual(snapshot(self.root), before)
        self.assertEqual(self.calls(), [])
        self.assertEqual(self.probes, [])
        self.assertIn("old engine  " + self.bin(self.old, "wallarium"), text)
        self.assertIn("replace   " + str(self.launcher), text)
        self.assertIn(f"templates   {self.new}/share/systemd", text)
        self.assertIn("order: systemctl --user stop", text)
        for removed in ("rollback", "keep", "migrate", str(self.memory)):
            self.assertNotIn(removed, text)
        self.assertIn(f"your settings, {self.settings}, stay as they are.", text)

    def test_install_order_stop_files_start(self):
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        new_launcher, new_unit = self.launcher.read_bytes(), self.unit.read_bytes()
        old_record = json.loads(self.original[self.install_json])
        new_record = json.loads(self.install_json.read_text())
        calls = {call["verb"]: call for call in self.calls()
                 if call["verb"] in ("stop", "daemon-reload", "reset-failed", "start")}
        self.assertEqual(list(calls), ["stop", "daemon-reload", "reset-failed", "start"])
        self.assertEqual(calls["stop"]["launcher"], sha(self.original[self.launcher]))
        self.assertEqual(calls["stop"]["unit"], sha(self.original[self.unit]))
        self.assertEqual(calls["stop"]["install"], old_record)
        self.assertEqual(calls["stop"]["pending"], {"version": 2, "release": str(self.new), "start": True})
        for verb in ("daemon-reload", "start"):
            self.assertEqual(calls[verb]["launcher"], sha(new_launcher))
            self.assertEqual(calls[verb]["unit"], sha(new_unit))
            self.assertEqual(calls[verb]["install"], new_record)
        new_engine = self.bin(self.new, "wallarium")
        self.assertEqual(engine.pkg.launcher_engine(new_launcher), new_engine)
        self.assertEqual(self.launcher.stat().st_mode & 0o777, 0o700)
        self.assertEqual(new_unit, (DIST / engine.UNIT).read_bytes())
        self.assertEqual(new_record["engine"], new_engine)
        self.assertEqual(new_record["workers"], {"shader": self.bin(self.new, "wlr-shader-worker"),
                                                 "script": self.bin(self.new, "wlr-script-worker"),
                                                 "cef_helper": self.bin(self.new, "wlr-cef-helper"),
                                                 "video_hwdec": self.bin(self.new, "wlr-video-hwdec")})
        for path in (self.settings, self.memory, self.store / "manager.json"):
            self.assertEqual(path.read_bytes(), self.original[path])
        self.assertEqual(self.probes, [("hello", str(self.store)),
                                       ("status", new_engine, str(self.store))])
        self.assertEqual(result["outputs"], OUTPUTS)
        self.assertIn(f"manager active (pid 20001, {new_engine})", text)
        self.assertIn("eDP-1: active", text)
        self.assertIn("HDMI-A-1: waiting-for-output", text)
        self.assertIn("set aside: none", text)
        self.assertFalse((self.install_json.parent / "rollback").exists())
        self.assertFalse(self.pending.exists())

    def test_install_removes_old_store_between_stop_and_start(self):
        boot = self.old_store / "feedcafe"
        boot.mkdir(parents=True)
        (boot / "manager.json").touch()
        (boot / "external").symlink_to(self.memory)

        result, text = self.run_install()

        self.assertEqual(result["status"], "installed", text)
        self.assertFalse(self.old_store.exists())
        self.assertEqual(self.memory.read_bytes(), self.original[self.memory])
        self.assertIn(f"removed old on-disk store {self.old_store}", text)
        self.assertEqual([(call["verb"], call["old_store_present"]) for call in self.calls()
                          if call["verb"] in ("stop", "start")], [("stop", True), ("start", False)])

    @unittest.skipIf(os.geteuid() == 0, "root removes entries of a read-only directory")
    def test_install_continues_when_old_store_cannot_be_removed(self):
        boot = self.old_store / "feedcafe"
        boot.mkdir(parents=True)
        (boot / "manager.json").touch()
        boot.chmod(0o500)  # its entry cannot be unlinked by the owner
        try:
            result, text = self.run_install()
        finally:
            boot.chmod(0o700)

        self.assertEqual(result["status"], "installed", text)
        self.assertIn("not fully removed", text)
        self.assertNotIn(f"removed old on-disk store {self.old_store}", text)
        self.assertEqual([call["verb"] for call in self.calls()
                          if call["verb"] in ("stop", "start")], ["stop", "start"])

    def test_install_does_not_follow_symlink_at_old_store(self):
        external = self.root / "external"
        external.mkdir()
        saved = external / "keep"
        saved.write_text("external state")
        self.old_store.symlink_to(external, target_is_directory=True)

        result, text = self.run_install()

        self.assertEqual(result["status"], "installed", text)
        self.assertTrue(self.old_store.is_symlink())
        self.assertEqual(saved.read_text(), "external state")
        self.assertNotIn("removed old on-disk store", text)

    def test_clean_start_with_no_outputs_is_installed(self):
        result, text = self.run_install(status=lambda *_: status_reply())
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(result["outputs"], [])
        self.assertIn("outputs: none", text)

    def test_idle_unassigned_or_disabled_outputs_are_ready(self):
        value = status_reply(output_status("DP-1", "stopped", assigned=False),
                             output_status("DP-2", "stopped", enabled=False))
        result, text = self.run_install(status=lambda *_: value)
        self.assertEqual(result["status"], "installed", text)

    def report(self, value):
        self.assertIsNone(engine.status_problem(value))
        return engine.wallpaper_report(value)

    def test_a_wallpaper_that_failed_for_good_is_a_warning_without_waiting(self):
        value = status_reply(output_status("DP-1", "active"),
                             output_status("DP-2", "stopped", last_failure={"code": "launch-failed", "message": "no\nx"}))
        result, text = self.run_install(watch=45, status=lambda *_: value)
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(result["warnings"], ["DP-2: /p/1: no"])
        self.assertEqual(len(result["advice"]), 1)
        self.assertIn("DP-2: choose another wallpaper", result["advice"][0])
        self.assertEqual(self.sleeps, [])
        self.assertFalse(self.pending.exists())

    def test_the_error_of_the_whole_start_names_no_monitor(self):
        gone = {"code": "restore-failed", "message": "project directory: No such file or directory (os error 2)"}
        own = {"code": "launch-failed", "message": "own reason"}
        warnings, advice, starting = self.report(status_reply(
            output_status("DP-1", "active"), output_status("DP-2", "stopped"), output_status("DP-3", "stopped"),
            output_status("DP-4", "failed", last_failure=own), last_error=gone))
        self.assertEqual(warnings, ["DP-4: /p/1: own reason",
                                    f"the saved wallpapers were not started: {gone['message']}"])
        self.assertEqual(advice[0], "Choose the wallpapers again on the Monitors page of Wallarium.")
        self.assertFalse(starting)

    def test_when_no_wallpaper_starts_the_journal_is_named_and_not_another_wallpaper(self):
        failure = {"code": "activation-failed", "message": "GPU initialization failed"}
        warnings, advice, _ = self.report(status_reply(output_status("DP-1", "stopped", last_failure=failure),
                                                       output_status("DP-2", "stopped", connected=False)))
        self.assertEqual(warnings, ["the service works, but no wallpaper starts",
                                    "DP-1: /p/1: GPU initialization failed"])
        self.assertEqual(advice, [f"See: journalctl --user -u {engine.UNIT} -b"])

    def test_a_wallpaper_whose_folder_is_gone_is_named_with_its_monitor(self):
        gone = {"code": "restore-failed", "message": "project directory /p/1: No such file or directory\nmore"}
        reply = [output_status("DP-1", "stopped", last_failure=gone), output_status("DP-2", "active")]
        advice = ("DP-1: choose another wallpaper in Wallarium, or start this one again on the Monitors page "
                  "once the cause is gone.")
        self.assertEqual(self.report(status_reply(*reply)),
                         (["DP-1: /p/1: project directory /p/1: No such file or directory"], [advice], False))
        # The same advice holds when it is the only wallpaper: the cause is the wallpaper itself.
        warnings, steps, _ = self.report(status_reply(reply[0]))
        self.assertEqual(warnings[0], "the service works, but no wallpaper starts")
        self.assertEqual(steps, [advice, f"See: journalctl --user -u {engine.UNIT} -b"])

    def test_recovery_names_the_button_and_the_command(self):
        blocked = {"recovery": {"code": "restart-blocked"}}
        warnings, advice, _ = self.report(status_reply(
            output_status("DP-1", "recovery-required", **blocked), output_status("DP-2", "active"),
            output_status("DP-3", "recovery-required", **blocked)))
        self.assertEqual(warnings, ["DP-1: /p/1: restart-blocked", "DP-3: /p/1: restart-blocked"])
        self.assertIn('press "Recover" on the Monitors page', advice[0])
        self.assertIn("or run: wallarium manager recover --output DP-1 --output DP-3", advice[0])

    def test_a_starting_wallpaper_is_waited_for(self):
        restarting = output_status("DP-1", "stopped", transition="reconfiguring", last_failure={"code": "process-exited"})
        replies = iter((status_reply(output_status("DP-1", "stopped")),
                        status_reply(output_status("DP-1", "preparing")), status_reply(restarting),
                        status_reply(output_status("DP-1", "active"))))
        result, text = self.run_install(watch=30, status=lambda *_: next(replies))
        self.assertEqual((result["status"], result["warnings"]), ("installed", []), text)
        self.assertEqual(self.sleeps, [1, 1, 1])

    def test_a_wallpaper_still_starting_at_the_end_of_the_wait_is_a_warning(self):
        value = status_reply(output_status("DP-1", "preparing"))
        result, text = self.run_install(watch=5, status=lambda *_: value)
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(self.sleeps, [1] * 5)
        self.assertEqual(result["warnings"], ["DP-1: /p/1: still preparing"])

    def test_a_manager_that_dies_while_a_wallpaper_starts_is_not_up(self):
        def status(*_):
            (self.fake / "active").write_text("failed")
            return status_reply(output_status("DP-1", "preparing"))
        result, text = self.run_install(watch=5, status=status)
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn("unit is failed", result["reason"])

    def test_warnings_go_to_stderr_and_the_command_succeeds(self):
        result = {"status": "installed", "warnings": ["DP-1: /p/1: gone"], "advice": ["Do this."]}
        out, err = io.StringIO(), io.StringIO()
        with patch.object(engine, "install", return_value=result), redirect_stdout(out), redirect_stderr(err):
            self.assertEqual(engine.main(["engine-install", "--release-dir", str(self.new)]), 0)
        self.assertEqual(err.getvalue(), "warning: DP-1: /p/1: gone\nDo this.\n")
        self.assertEqual(json.loads(out.getvalue()), result)

    def test_unattested_unit_is_not_ready_even_without_assignments(self):
        result, text = self.run_install(status=lambda *_: status_reply(automatic=False))
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn("service_recovery.automatic_supported is not true", result["reason"])

    def test_set_aside_files_are_reported(self):
        previous = self.memory.with_suffix(".json.old-v1")
        previous.touch()
        memory = self.memory.with_suffix(".json.old-v2")
        store = self.store / "store.json.old-vunknown"
        negative = self.store / "desktop-policy.json.old-v-1"
        theirs = self.settings.with_suffix(".toml.old-v3")  # a copy of the user's own

        def status(*_):
            self.assertIn("start", [call["verb"] for call in self.calls()])
            memory.touch()
            store.touch()
            negative.touch()
            theirs.touch()
            (self.store / "linked.old-v8").symlink_to(store)
            (self.store / "nested.old-v3").mkdir()
            (self.store / "nested.old-v3/data.old-v9").touch()
            (self.store / "bad.old-v1-extra").touch()
            (self.store / "bad.old-v-١").touch()
            return status_reply()

        result, text = self.run_install(status=status)
        expected = sorted(map(str, (memory, store, negative)))
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(result["set_aside"], expected)
        self.assertEqual(text.split("set aside:\n")[1].splitlines(), [f"  {path}" for path in expected])

    def test_not_up_when_the_unit_fails(self):
        (self.fake / "start-fails").touch()
        result, text = self.run_install()
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn("unit is failed", result["reason"])
        self.assertIn("fake start failed", result["reason"])
        self.assertIn(f"See: journalctl --user -u {engine.UNIT} -b", text)
        self.assertIn("nothing was rolled back", text)
        self.assertEqual(self.probes, [])
        self.assertEqual(self.sleeps, [])
        self.assertFalse(self.pending.exists())
        verbs = [call["verb"] for call in self.calls()]
        self.assertEqual([verb for verb in verbs if verb in ("stop", "start")], ["stop", "start"])
        for path in (self.launcher, self.unit, self.install_json):
            self.assertNotEqual(path.read_bytes(), self.original[path])
        out = io.StringIO()
        with patch.object(engine, "install", return_value=result), redirect_stdout(out):
            self.assertEqual(engine.main(["engine-install", "--release-dir", str(self.new)]), 3)
        self.assertEqual(json.loads(out.getvalue()), result)

    def test_not_up_when_control_speaks_another_protocol(self):
        reply = '{"hello":{"protocol":99}}'
        result, text = self.run_install(hello=lambda *_: reply)
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn(f"expected hello protocol {engine.wlr_control_protocol()}", result["reason"])
        self.assertIn(reply, result["reason"])
        self.assertEqual(self.probes, [])

    def test_not_up_when_status_is_not_typed(self):
        status = {"outputs": []}
        result, text = self.run_install(status=lambda *_: status)
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn("expected a typed status", result["reason"])
        self.assertIn(repr(status), result["reason"])

    def test_readiness_retries_until_all_checks_pass(self):
        retries = iter((None, status_reply()))
        result, text = self.run_install(watch=2, status=lambda *_: next(retries))
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(self.sleeps, [1])
        self.assertEqual(self.probes, [("hello", str(self.store))] * 2)

    def test_main_process_must_be_the_new_engine(self):
        (self.fake / "foreign-start-at-reload").touch()
        result, text = self.run_install()
        self.assertEqual(result["status"], "not-up", text)
        self.assertIn("main process", result["reason"])
        self.assertIn(self.bin(self.old, "wallarium"), result["reason"])
        self.assertIn(self.bin(self.new, "wallarium"), result["reason"])
        self.assertEqual(self.probes, [])

    def test_an_unclean_stop_does_not_keep_the_old_release(self):
        # The manager may refuse quiesce; systemd then ends it itself.
        (self.fake / "stop-fails").touch()
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn("did not stop cleanly (result exit-code)", text)
        self.assertEqual(self.calls()[-1]["launcher"], sha(self.launcher.read_bytes()))
        self.assertIn(self.bin(self.new, "wallarium"), self.launcher.read_text())

    def test_a_service_that_does_not_stop_switches_nothing(self):
        self.old_store.mkdir()
        (self.fake / "stop-hangs").touch()
        result, text = self.run_install()
        self.assertEqual(result["status"], "aborted", text)
        self.assertIn("did not stop (state deactivating", result["reason"])
        for path, data in self.original.items():
            self.assertEqual(path.read_bytes(), data, path)
        self.assertNotIn("start", [call["verb"] for call in self.calls()])
        self.assertTrue(self.old_store.is_dir())
        self.assertFalse(self.pending.exists())

    def test_service_started_by_someone_else_after_the_stop_switches_nothing(self):
        (self.fake / "foreign-start-after-stop").touch()
        result, text = self.run_install()
        self.assertEqual(result["status"], "aborted", text)
        self.assertIn("started by someone else", result["reason"])
        for path, data in self.original.items():
            self.assertEqual(path.read_bytes(), data, path)
        self.assertEqual((self.proc / "20001/exe").readlink(), Path(self.bin(self.old, "wallarium")))
        self.assertTrue({"daemon-reload", "start"}.isdisjoint(call["verb"] for call in self.calls()))
        self.assertFalse(self.pending.exists())

    def test_templates_from_the_release_are_used(self):
        templates = self.new / "share/systemd"
        for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
            with (templates / name).open("ab") as stream:
                stream.write(b"# release marker\n")
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn(b"# release marker", self.launcher.read_bytes())
        self.assertEqual(self.unit.read_bytes(), (templates / engine.UNIT).read_bytes())

    def test_release_without_templates_is_refused(self):
        templates = self.new / "share/systemd"
        for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
            (templates / name).unlink()
            before = snapshot(self.root)
            with self.subTest(name=name), self.assertRaisesRegex(
                    engine.PackageError, "cannot be installed — build a new one with --from-target"):
                self.run_install()
            self.assertEqual(snapshot(self.root), before)
            shutil.copyfile(DIST / name, templates / name)

    def test_from_target_refuses_an_engine_that_links_ffmpeg(self):
        # Decision `video/vaapi-helper-install-binary`: FFmpeg only in wlr-video-hwdec.
        target = self.root / "target/release"
        target.mkdir(parents=True)
        for binary in engine.ENGINE_BINARIES:
            (target / binary).write_bytes(built(binary))
            (target / binary).chmod(0o755)
        (target / "wallarium").write_bytes(elf_with_needed(["libavformat.so.63", "libavcodec.so.63"]))
        fresh = self.releases / "rust-bundle-fresh"
        before = snapshot(self.root)
        with self.assertRaisesRegex(engine.PackageError, "wallarium links FFmpeg"):
            self.run_install(fresh, target_dir=str(target))
        self.assertEqual(snapshot(self.root), before)
        self.assertFalse(os.path.lexists(fresh))

    def test_from_target_assembles_a_new_release(self):
        target = self.root / "target/release"
        target.mkdir(parents=True)
        for binary in (*engine.ENGINE_BINARIES, "wallarium-tray"):
            (target / binary).write_bytes(built(binary))
            (target / binary).chmod(0o755)
        (self.old / "licenses").mkdir()
        (self.old / "licenses/CEF-LICENSE.txt").write_text("license")
        fresh = self.releases / "rust-bundle-fresh"
        result, text = self.run_install(fresh, target_dir=str(target))
        self.assertEqual(result["status"], "installed", text)
        self.assertIn(f"templates   {DIST}", text)
        self.assertEqual((fresh / "bin/wallarium-tray").read_bytes(), built("wallarium-tray"))
        self.assertEqual((fresh / "licenses/CEF-LICENSE.txt").read_text(), "license")
        for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
            self.assertEqual((fresh / "share/systemd" / name).read_bytes(), (DIST / name).read_bytes())
        info = json.loads((fresh / "release-info.json").read_text())
        self.assertRegex(info["cef"], r"^[0-9]+\.[0-9]+\.[0-9]+$")
        self.assertEqual(info["cef"], engine.cef_version(str(TOOLS.parent)))
        self.assertEqual(set(info["sha256"]), {*engine.ENGINE_BINARIES, "wallarium-tray"})
        self.assertNotIn("control_protocol", info)
        record = json.loads(self.install_json.read_text())
        self.assertEqual(set(record), {"version", "service_unit", "launcher", "engine", "workers"})
        self.assertEqual(record["workers"]["shader"], self.bin(fresh, "wlr-shader-worker"))

    def test_unit_dropins_are_left_alone(self):
        dropin = self.unit.parent / (self.unit.name + ".d") / "override.conf"
        dropin.parent.mkdir()
        dropin.write_text("[Service]\nEnvironment=WLR_RENDER_NODE=/dev/dri/renderD129\n")
        before = dropin.read_text()
        result, _ = self.run_install()
        self.assertEqual(result["status"], "installed")
        self.assertEqual(dropin.read_text(), before)

    def test_inactive_service_is_installed_but_not_started(self):
        (self.fake / "active").write_text("inactive")
        result, _ = self.run_install()
        self.assertEqual(result["status"], "installed-not-started")
        verbs = [call["verb"] for call in self.calls()]
        self.assertNotIn("start", verbs)
        self.assertNotIn("stop", verbs)
        self.assertIn("daemon-reload", verbs)
        self.assertEqual(self.unit.read_bytes(), (DIST / "wallarium.service").read_bytes())

    def test_start_flag_starts_an_originally_stopped_service(self):
        (self.fake / "active").write_text("inactive")
        result, text = self.run_install(start=True)
        self.assertEqual(result["status"], "installed", text)
        actions = {"stop", "daemon-reload", "reset-failed", "start"}
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] in actions],
                         ["daemon-reload", "reset-failed", "start"])


    def test_cef_runtime_is_kept(self):
        record = json.loads(self.install_json.read_text())
        record["cef_runtime"] = "/opt/cef158"
        self.install_json.write_text(json.dumps(record))
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertEqual(json.loads(self.install_json.read_text())["cef_runtime"], "/opt/cef158")


    def test_install_json_is_written_afresh(self):
        record = json.loads(self.install_json.read_text())
        record["zz_extra"] = "x"
        self.install_json.write_text(json.dumps(record))
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        written = json.loads(self.install_json.read_text())
        self.assertEqual(set(written), {"version", "service_unit", "launcher", "engine", "workers"})
        self.assertEqual(written["engine"], self.bin(self.new, "wallarium"))

    def test_missing_install_json_is_created_with_the_workers(self):
        self.install_json.unlink()
        result, text = self.run_install(cef_runtime="/opt/cef158")
        self.assertEqual(result["status"], "installed", text)
        record = json.loads(self.install_json.read_text())
        self.assertEqual(set(record), {"version", "service_unit", "launcher", "engine", "workers", "cef_runtime"})
        self.assertEqual(record["version"], 2)
        self.assertEqual(record["service_unit"], "wallarium.service")
        self.assertEqual(record["workers"]["script"], self.bin(self.new, "wlr-script-worker"))
        self.assertEqual(record["cef_runtime"], "/opt/cef158")


    def test_the_installed_release_has_nothing_to_install(self):
        launcher, unit, record = self.new_release_files()
        self.launcher.write_bytes(launcher)
        self.unit.write_bytes(unit)
        self.install_json.write_bytes(record)
        (self.fake / "active").write_text("inactive")
        result, text = self.run_install()
        self.assertEqual(result, {"status": "already-installed", "release": str(self.new)})
        self.assertIn("already the installed release", text)
        self.assertEqual([call["verb"] for call in self.calls()], ["is-active"])
        self.assertFalse(self.pending.exists())

    def test_the_running_service_of_the_installed_release_is_checked_and_not_restarted(self):
        self.assertEqual(self.run_install()[0]["status"], "installed")
        before = len(self.calls())
        value = status_reply(output_status("DP-1", "stopped", last_failure={"code": "x", "message": "gone"}))
        result, text = self.run_install(start=True, status=lambda *_: value)
        self.assertEqual(result["status"], "already-installed", text)
        self.assertIn("DP-1: /p/1: gone", result["warnings"])
        self.assertFalse({"stop", "start"} & {call["verb"] for call in self.calls()[before:]})
        out = io.StringIO()
        with patch.object(engine, "install", return_value=result), redirect_stdout(out), redirect_stderr(out):
            self.assertEqual(engine.main(["engine-install", "--release-dir", str(self.new)]), 0)

    def test_a_running_service_that_does_not_answer_is_started_anew(self):
        self.assertEqual(self.run_install()[0]["status"], "installed")
        before = len(self.calls())
        shutil.rmtree(self.proc / "20001")
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn("starting it anew", text)
        self.assertEqual([call["verb"] for call in self.calls()[before:] if call["verb"] in ("stop", "start")],
                         ["stop", "start"])

    def test_a_service_in_a_restart_loop_is_stopped_first(self):
        (self.fake / "active").write_text("activating")
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        verbs = [call["verb"] for call in self.calls()]
        self.assertLess(verbs.index("stop"), verbs.index("start"))

    def test_a_stopped_service_of_the_same_release_is_started_and_checked(self):
        self.assertEqual(self.run_install()[0]["status"], "installed")
        for path in self.proc.iterdir():
            shutil.rmtree(path)
        (self.fake / "active").write_text("failed")
        result, text = self.run_install(start=True)
        self.assertEqual(result["status"], "installed", text)
        self.assertIn("reset-failed", [call["verb"] for call in self.calls()])
        for path in self.proc.iterdir():
            shutil.rmtree(path)
        (self.fake / "active").write_text("inactive")
        (self.fake / "start-fails").touch()
        self.assertEqual(self.run_install(start=True)[0]["status"], "not-up")

    def test_same_release_with_incomplete_files_can_be_repaired_without_a_receipt(self):
        launcher, unit, record = self.new_release_files()
        self.launcher.write_bytes(launcher)

        with patch.object(engine.pkg, "atomic_write", wraps=engine.pkg.atomic_write) as write:
            result, text = self.run_install()

        self.assertEqual(result["status"], "installed", text)
        self.assertIn(f"note: updating installation files for {self.new}", text)
        self.assertEqual([call.args[0] for call in write.call_args_list],
                         [str(self.pending), str(self.unit), str(self.install_json)])
        self.assertEqual(self.unit.read_bytes(), unit)
        self.assertEqual(self.install_json.read_bytes(), record)
        self.assertFalse(self.pending.exists())

    def test_interrupted_install_of_the_same_release_is_completed(self):
        launcher, unit, record = self.new_release_files()
        self.launcher.write_bytes(launcher)
        self.pending.write_text(json.dumps({"version": 2, "release": str(self.new), "start": True}))
        new_engine = self.bin(self.new, "wallarium")
        with patch.object(engine.pkg, "atomic_write", wraps=engine.pkg.atomic_write) as write:
            result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn(f"note: completing an interrupted install of {self.new}", text)
        self.assertIn(f"old engine  {new_engine}", text)
        written = [call.args[0] for call in write.call_args_list]
        self.assertEqual(written, [str(self.unit), str(self.install_json)])
        self.assertEqual(self.unit.read_bytes(), unit)
        self.assertEqual(self.install_json.read_bytes(), record)
        self.assertEqual((self.fake / "stopped-engine").read_text(), new_engine)
        operations = ["stop", "daemon-reload", "start"]
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] in operations], operations)
        self.assertEqual(self.probes, [("hello", str(self.store)),
                                       ("status", new_engine, str(self.store))])
        self.assertFalse(self.pending.exists())

    def test_daemon_reload_failure_then_retry_starts_an_originally_active_service(self):
        # A reload can fail even if the unit file was already up to date.
        self.unit.write_bytes(self.new_release_files()[1])
        failure = self.fake / "reload-fails"
        failure.touch()
        with self.assertRaisesRegex(engine.PackageError, "daemon-reload failed"):
            self.run_install()
        self.assertEqual((self.fake / "active").read_text(), "inactive")
        self.assertEqual(json.loads(self.pending.read_bytes()),
                         {"version": 2, "release": str(self.new), "start": True})
        self.assertEqual(self.pending.stat().st_mode & 0o777, 0o600)
        for path, data in zip((self.launcher, self.unit, self.install_json), self.new_release_files()):
            self.assertEqual(path.read_bytes(), data, path)

        failure.unlink()
        prior_calls = len(self.calls())
        with patch.object(engine.pkg, "atomic_write", wraps=engine.pkg.atomic_write) as write:
            result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn(f"note: completing an interrupted install of {self.new}", text)
        write.assert_not_called()
        actions = {"stop", "daemon-reload", "reset-failed", "start"}
        self.assertEqual([call["verb"] for call in self.calls()[prior_calls:] if call["verb"] in actions],
                         ["daemon-reload", "reset-failed", "start"])
        self.assertEqual(self.probes, [("hello", str(self.store)),
                                       ("status", self.bin(self.new, "wallarium"), str(self.store))])
        self.assertFalse(self.pending.exists())

    def test_daemon_reload_failure_then_retry_keeps_an_originally_stopped_service_stopped(self):
        (self.fake / "active").write_text("inactive")
        failure = self.fake / "reload-fails"
        failure.touch()
        with self.assertRaisesRegex(engine.PackageError, "daemon-reload failed"):
            self.run_install()
        self.assertEqual(json.loads(self.pending.read_bytes()),
                         {"version": 2, "release": str(self.new), "start": False})

        failure.unlink()
        with patch.object(engine.pkg, "atomic_write", wraps=engine.pkg.atomic_write) as write:
            result, text = self.run_install()
        self.assertEqual(result["status"], "installed-not-started", text)
        self.assertIn(f"note: completing an interrupted install of {self.new}", text)
        self.assertIn(f"{self.launcher} start", text)
        write.assert_not_called()
        actions = {"stop", "daemon-reload", "reset-failed", "start"}
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] in actions],
                         ["daemon-reload", "daemon-reload"])
        self.assertEqual((self.fake / "active").read_text(), "inactive")
        self.assertEqual(self.probes, [])
        self.assertFalse(self.pending.exists())

    def test_interrupted_install_of_another_release_is_replaced(self):
        # 0.1.0 stopped the service, wrote the launcher into a linked ~/.local/bin and failed there.
        broken = self.make_release("0.1.0-broken")
        for was_running in (True, False):
            with self.subTest(was_running=was_running):
                self.launcher.write_text(f"engine='{self.bin(broken, 'wallarium')}'\n")
                (self.fake / "active").write_text("inactive")
                self.pending.write_text(json.dumps({"version": 2, "release": str(broken), "start": was_running}))
                (self.fake / "reload-fails").touch()
                with self.assertRaisesRegex(engine.PackageError, "daemon-reload failed"):
                    self.run_install()
                # From here on it is the install of the new release that is to be completed.
                self.assertEqual(json.loads(self.pending.read_bytes()),
                                 {"version": 2, "release": str(self.new), "start": was_running})
                (self.fake / "reload-fails").unlink()
                self.pending.write_text(json.dumps({"version": 2, "release": str(broken), "start": was_running}))
                result, text = self.run_install()
                self.assertEqual(result["status"], "installed" if was_running else "installed-not-started", text)
                self.assertIn(f"note: replacing an interrupted install of {broken}\n", text)
                self.assertEqual("is started at the end: it was running before" in text, was_running)
                for path, data in zip((self.launcher, self.unit, self.install_json), self.new_release_files()):
                    self.assertEqual(path.read_bytes(), data, path)
                self.assertFalse(self.pending.exists())

    def test_a_second_install_changes_nothing_while_one_is_running(self):
        other = self.make_release("rust-bundle-other")
        for second in (other, self.new):
            for environ in (self.environ, {**self.environ, engine.pkg.INSTALL_LOCK_FD: "0"}):
                with self.subTest(second=second.name, given=environ.get(engine.pkg.INSTALL_LOCK_FD)):
                    self.launcher.write_text(f"engine='{self.bin(self.old, 'wallarium')}'\n")
                    (self.fake / "active").write_text("active")
                    shutil.rmtree(self.proc / "20001", ignore_errors=True)
                    run, seen = engine.Systemd.run, []

                    def reload_with_a_guest(systemd, *arguments, **options):
                        if arguments == ("daemon-reload",):
                            before = snapshot(self.root)
                            with self.assertRaisesRegex(engine.PackageError, "another installation .* is running"):
                                self.run_install(second, environ=environ)
                            self.assertEqual(snapshot(self.root), before)
                            seen.append(json.loads(self.pending.read_bytes())["release"])
                        return run(systemd, *arguments, **options)

                    with patch.object(engine.Systemd, "run", reload_with_a_guest):
                        result, text = self.run_install()
                    self.assertEqual((result["status"], seen), ("installed", [str(self.new)]), text)
                    self.assertFalse(self.pending.exists())

    def test_the_lock_of_the_script_is_taken_over(self):
        path = self.install_json.with_name(".install-lock")
        with path.open("a") as script:
            fcntl.flock(script, fcntl.LOCK_EX)
            with self.assertRaisesRegex(engine.PackageError, "another installation"):
                self.run_install()
            environ = {**self.environ, engine.pkg.INSTALL_LOCK_FD: str(script.fileno())}
            self.assertEqual(self.run_install(environ=environ)[0]["status"], "installed")
            # Still held by the script.
            with path.open("a") as third, self.assertRaises(BlockingIOError):
                fcntl.flock(third, fcntl.LOCK_EX | fcntl.LOCK_NB)

    def test_broken_pending_receipt_refuses(self):
        valid = {"version": 2, "release": str(self.new), "start": True}
        invalid = [b"not JSON", b"[]", b'{"version":2}']
        for change in ({"extra": None}, {"version": 1}, {"version": True},
                       {"release": self.new.name}, {"start": "true"}):
            invalid.append(json.dumps({**valid, **change}).encode())
        for data in invalid:
            with self.subTest(data=data):
                self.pending.write_bytes(data)
                before = snapshot(self.root)
                with self.assertRaises(engine.PackageError) as raised:
                    self.run_install()
                self.assertIn(str(self.pending), str(raised.exception))
                self.assertIn("remove it by hand", str(raised.exception))
                self.assertEqual(snapshot(self.root), before)

    def test_cli_dry_run(self):
        env = {**os.environ, **self.environ}
        env.pop("XDG_CONFIG_HOME", None)
        env.pop("XDG_DATA_HOME", None)
        before = snapshot(self.root)
        done = subprocess.run(["/usr/bin/python3", str(TOOLS / "package.py"), "engine-install", "--release-dir",
                               self.new.name, "--systemctl", str(self.systemctl), "--dry-run"],
                              capture_output=True, text=True, env=env, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(done.stdout.splitlines()[-1])["status"], "dry-run")
        self.assertEqual(snapshot(self.root), before)



class FirstInstall(InstallFixture):
    def test_locations_uses_xdg_runtime_dir_for_store(self):
        loc = engine.locations({**self.environ, "XDG_RUNTIME_DIR": str(self.runtime) + "/"})
        self.assertEqual(loc["store"], str(self.store))
        self.assertEqual(loc["memory"], str(self.memory.parent))
        self.assertEqual(loc["settings"], str(self.settings))
        loc = engine.locations({**self.environ, "XDG_CONFIG_HOME": "/dotfiles/"})
        self.assertEqual(loc["settings"], "/dotfiles/wallarium/config.toml")

    def test_locations_rejects_missing_or_relative_xdg_runtime_dir(self):
        for value in (None, "", "relative/runtime"):
            with self.subTest(value=value):
                environ = self.environ.copy()
                if value is None:
                    del environ["XDG_RUNTIME_DIR"]
                else:
                    environ["XDG_RUNTIME_DIR"] = value
                with self.assertRaisesRegex(engine.PackageError, "XDG_RUNTIME_DIR must be an absolute path"):
                    engine.locations(environ)

    def make_target(self):
        target = self.root / "target/release"
        target.mkdir(parents=True)
        for binary in engine.ENGINE_BINARIES:
            path = target / binary
            path.write_bytes(built(binary))
            path.chmod(0o755)
        return target

    def test_first_install_into_an_empty_home_writes_files_without_stop(self):
        self.make_release(self.new.name)
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed-not-started", text)
        launcher, unit, record = self.new_release_files()
        self.assertEqual(self.launcher.read_bytes(), launcher)
        self.assertEqual(engine.pkg.launcher_engine(launcher), self.bin(self.new, "wallarium"))
        self.assertEqual(self.launcher.stat().st_mode & 0o777, 0o700)
        self.assertEqual(self.unit.read_bytes(), unit)
        self.assertEqual(self.install_json.read_bytes(), record)
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] != "is-active"],
                         ["daemon-reload"])
        self.assertIn(f"{self.launcher} start", text)
        self.assertFalse(self.pending.exists())

    def test_first_install_with_start_starts_and_checks_the_manager(self):
        self.make_release(self.new.name)
        result, text = self.run_install(start=True, cef_runtime="/opt/cef158")
        self.assertEqual(result["status"], "installed", text)
        actions = {"stop", "daemon-reload", "reset-failed", "start"}
        calls = [call for call in self.calls() if call["verb"] in actions]
        self.assertEqual([call["verb"] for call in calls], ["daemon-reload", "reset-failed", "start"])
        launcher, unit, record = self.new_release_files("/opt/cef158")
        for call in (calls[0], calls[-1]):
            self.assertEqual(call["launcher"], sha(launcher))
            self.assertEqual(call["unit"], sha(unit))
            self.assertEqual(call["install"], json.loads(record))
        self.assertEqual(self.probes, [("hello", str(self.store)),
                                       ("status", self.bin(self.new, "wallarium"), str(self.store))])
        self.assertFalse(self.pending.exists())

    def test_the_start_hands_over_the_session_of_the_installer(self):
        self.make_release(self.new.name)
        result, text = self.run_install(start=True, environ={**self.environ, "WAYLAND_DISPLAY": "wayland-1"})
        self.assertEqual(result["status"], "installed", text)
        verbs = [call["verb"] for call in self.calls()]
        self.assertLess(verbs.index("reset-failed"), verbs.index("import-environment"))
        self.assertLess(verbs.index("import-environment"), verbs.index("start"))

    def test_a_start_without_a_session_is_no_failure(self):
        self.make_release(self.new.name)
        (self.fake / "active").write_text("inactive")
        (self.fake / "no-session").touch()
        result, text = self.run_install(start=True)
        self.assertEqual(result, {"status": "installed-starts-at-login", "release": str(self.new)}, text)
        self.assertIn(f"it starts at login, with: {self.launcher} start", text)
        self.assertNotIn("import-environment", [call["verb"] for call in self.calls()])
        self.assertFalse(self.pending.exists())

    def test_first_install_from_target_assembles_the_release(self):
        target = self.make_target()
        self.assertFalse(self.releases.exists())
        result, text = self.run_install(target_dir=str(target))
        self.assertEqual(result["status"], "installed-not-started", text)
        self.assertEqual(list(self.releases.iterdir()), [self.new])
        for binary in engine.ENGINE_BINARIES:
            self.assertEqual((self.new / "bin" / binary).read_bytes(), (target / binary).read_bytes())
        for name in (engine.LAUNCHER_TEMPLATE, engine.UNIT):
            self.assertEqual((self.new / engine.RELEASE_TEMPLATES / name).read_bytes(), (DIST / name).read_bytes())
        self.assertFalse((self.new / "licenses").exists())

    def test_the_documented_command_takes_a_relative_target(self):
        target = self.make_target()
        env = {**os.environ, **self.environ}
        env.pop("XDG_CONFIG_HOME", None)
        env.pop("XDG_DATA_HOME", None)
        done = subprocess.run(["/usr/bin/python3", str(TOOLS / "package.py"), "engine-install", "--release-dir",
                               self.new.name, "--from-target", target.name, "--systemctl", str(self.systemctl),
                               "--dry-run"], cwd=target.parent, capture_output=True, text=True, env=env, timeout=30)
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_first_install_dry_run_changes_nothing(self):
        self.make_release(self.new.name)
        before = snapshot(self.home)
        result, text = self.run_install(dry_run=True)
        self.assertEqual(result["status"], "dry-run", text)
        self.assertEqual(snapshot(self.home), before)
        self.assertEqual([call["verb"] for call in self.calls()], ["is-active"])
        self.assertIn("old engine  none (first install)", text)
        self.assertIn("order: files above -> daemon-reload -> start (only with --start) -> check manager", text)

    def test_leftover_unit_without_launcher_is_replaced(self):
        self.make_release(self.new.name)
        (self.fake / "active").write_text("failed")
        self.unit.parent.mkdir(parents=True)
        self.unit.write_text("leftover unit")
        self.install_json.parent.mkdir(parents=True)
        self.install_json.write_text(json.dumps({"version": 1, "cef_runtime": "/opt/cef158", "extra": "old"}))
        state_files = (self.settings, self.memory, self.store / "manager.json")
        for path in state_files:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"unread by the installer\n")
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed-not-started", text)
        _, unit, record = self.new_release_files("/opt/cef158")
        self.assertEqual(self.unit.read_bytes(), unit)
        self.assertEqual(self.install_json.read_bytes(), record)
        for path in (self.unit, self.install_json):
            self.assertIn(f"replace   {path}", text)
        for path in state_files:
            self.assertEqual(path.read_bytes(), b"unread by the installer\n")
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] != "is-active"],
                         ["daemon-reload"])

    def test_service_running_without_launcher_refuses_before_any_change(self):
        target = self.make_target()
        self.unit.parent.mkdir(parents=True)
        self.unit.write_text("leftover unit")
        self.install_json.parent.mkdir(parents=True)  # for the lock
        before = snapshot(self.home)
        states = ("active", "activating", "deactivating", "reloading")
        for state in states:
            (self.fake / "active").write_text(state)
            for dry_run in (False, True):
                with self.subTest(state=state, dry_run=dry_run), self.assertRaisesRegex(
                        engine.PackageError, rf"running without a launcher \(state {state}\).*"
                        r"systemctl --user stop wallarium\.service"):
                    self.run_install(target_dir=str(target), dry_run=dry_run)
                self.assertEqual(snapshot(self.home), before)
                self.assertFalse(self.releases.exists())
                self.assertFalse(self.pending.exists())
        self.assertEqual([call["verb"] for call in self.calls()], ["is-active"] * (2 * len(states)))

    def test_interrupted_first_install_is_completed(self):
        self.make_release(self.new.name)
        self.pending.parent.mkdir(parents=True)
        self.pending.write_bytes(engine.pkg.encode({"version": 2, "release": str(self.new), "start": True}))
        self.assertFalse(self.launcher.exists())
        result, text = self.run_install()
        self.assertEqual(result["status"], "installed", text)
        self.assertIn(f"note: completing an interrupted install of {self.new}", text)
        actions = {"stop", "daemon-reload", "reset-failed", "start"}
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] in actions],
                         ["daemon-reload", "reset-failed", "start"])
        self.assertFalse(self.pending.exists())

    def test_retry_after_first_reload_failure_keeps_the_recorded_start_decision(self):
        self.make_release(self.new.name)
        failure = self.fake / "reload-fails"
        failure.touch()
        with self.assertRaisesRegex(engine.PackageError, "daemon-reload failed"):
            self.run_install()
        self.assertEqual(json.loads(self.pending.read_bytes()),
                         {"version": 2, "release": str(self.new), "start": False})
        self.assertTrue(self.launcher.is_file())
        failure.unlink()
        result, text = self.run_install(start=True)
        self.assertEqual(result["status"], "installed-not-started", text)
        self.assertEqual([call["verb"] for call in self.calls() if call["verb"] != "is-active"],
                         ["daemon-reload", "daemon-reload"])
        self.assertFalse(self.pending.exists())

    def test_pending_receipt_of_another_version_refuses(self):
        self.make_release(self.new.name)
        self.pending.parent.mkdir(parents=True)
        self.pending.write_text(json.dumps({"version": 1, "release": str(self.new), "was_active": True}))
        before = snapshot(self.root)
        with self.assertRaisesRegex(engine.PackageError, "invalid pending engine install receipt .*remove it by hand"):
            self.run_install()
        self.assertEqual(snapshot(self.root), before)

    def test_cli_start_is_passed_to_install(self):
        result = {"status": "installed", "release": str(self.new)}
        arguments = ["package.py", "engine-install", "--release-dir", str(self.new), "--start"]
        with patch.object(sys, "argv", arguments), patch.object(engine, "install", return_value=result) as install, \
                redirect_stdout(io.StringIO()):
            self.assertEqual(engine.pkg.main(), 0)
        self.assertIs(install.call_args.kwargs["start"], True)


class ControlHello(unittest.TestCase):
    def test_hello_uses_the_unix_socket_and_reads_only_the_first_line(self):
        with patch.object(engine.socket, "socket") as socket:
            connection = socket.return_value.__enter__.return_value
            connection.recv.side_effect = [b'{"hello":', b'{"protocol":7}}\n{"ignored":true}\n']
            reply = engine.hello("/state", 7)
        socket.assert_called_once_with(engine.socket.AF_UNIX, engine.socket.SOCK_STREAM)
        connection.connect.assert_called_once_with("/state/manager.sock")
        self.assertEqual(connection.settimeout.call_args_list[0].args, (5,))
        request = connection.sendall.call_args.args[0]
        self.assertTrue(request.endswith(b"\n"))
        self.assertEqual(json.loads(request), {"hello": {"protocol": 7, "client": "engine-install"}})
        self.assertEqual(reply, '{"hello":{"protocol":7}}')


class ControlProtocolSource(unittest.TestCase):
    """The hello protocol is wlr-control's PROTOCOL_VERSION, read from the checkout's source by engine-install only."""

    def source(self, text):
        root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root)
        path = root / "envelope.rs"
        path.write_text(text)
        return str(path)

    def test_matches_the_rust_constant(self):
        text = Path(engine.PROTOCOL_SOURCE).read_text()
        found = [line for line in text.splitlines() if line.startswith("pub const PROTOCOL_VERSION: u32 = ")]
        self.assertEqual(len(found), 1)
        self.assertEqual(engine.wlr_control_protocol(), int(found[0].rsplit("= ", 1)[1].rstrip(";")))

    def test_help_and_gui_uninstall_work_without_the_source(self):
        # The protocol is read by engine-install only: a tools/ copy with no crates/ next to it.
        root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root)
        (root / "tools").mkdir()
        for name in ("package.py", "package_engine.py"):
            shutil.copy2(TOOLS / name, root / "tools" / name)
        home = root / "home"
        home.mkdir()
        env = {"HOME": str(home), "PATH": "/usr/bin:/bin"}
        for arguments in (["--help"], ["engine-install", "--help"],
                          ["gui-uninstall", "--dry-run", "--data-home", str(home / "data"),
                           "--niri-config", str(home / "niri.kdl")]):
            with self.subTest(arguments=arguments):
                done = subprocess.run(["/usr/bin/python3", str(root / "tools/package.py"), *arguments],
                                      capture_output=True, text=True, env=env, timeout=30)
                self.assertEqual(done.returncode, 0, done.stderr)

    def test_reads_one_constant_in_range(self):
        for value in (1, 2, 4294967295):
            with self.subTest(value=value):
                self.assertEqual(engine.wlr_control_protocol(
                    self.source(f"pub const PROTOCOL_VERSION: u32 = {value};\n")), value)
        for text in ("", "pub const PROTOCOL_VERSION: u32 = 0;\n", "pub const PROTOCOL_VERSION: u32 = 4294967296;\n",
                     "pub const PROTOCOL_VERSION: u32 = 1;\npub const PROTOCOL_VERSION: u32 = 2;\n",
                     "pub const PROTOCOL_VERSION: u64 = 2;\n", "pub const PROTOCOL_VERSION: u32 = x;\n"):
            with self.subTest(text=text), self.assertRaises(engine.PackageError):
                engine.wlr_control_protocol(self.source(text))
        with self.assertRaises(engine.PackageError):
            engine.wlr_control_protocol("/nonexistent/envelope.rs")

    def test_desired_version_follows_the_rust_chain(self):
        # DESIRED_VERSION is a chain of feature versions across files of the protocol module.
        root = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, root)
        (root / "rate.rs").write_text("pub const RATE_VERSION: u32 = 8;\n")
        (root / "assignment.rs").write_text("pub const DESIRED_VERSION: u32 = AUDIO_VERSION;\n"
                                            "pub const AUDIO_VERSION: u32 = RATE_VERSION + 2;\n"
                                            "pub const OTHER: u32 = 1 << 4;\n")
        self.assertEqual(engine.wlr_control_desired(str(root)), 10)
        for text in ("pub const DESIRED_VERSION: u32 = MISSING;\n",
                     "pub const DESIRED_VERSION: u32 = DESIRED_VERSION + 1;\n",
                     "pub const DESIRED_VERSION: u32 = OTHER;\npub const OTHER: u32 = 1 << 4;\n",
                     "pub const DESIRED_VERSION: u32 = RATE_VERSION + 4294967295;\n",
                     "pub const DESIRED_VERSION: u32 = 1;\npub const DESIRED_VERSION: u32 = 1;\n"):
            with self.subTest(text=text), self.assertRaises(engine.PackageError):
                (root / "assignment.rs").write_text(text)
                engine.wlr_control_desired(str(root))
        with self.assertRaises(engine.PackageError):
            engine.wlr_control_desired("/nonexistent/protocol")

    def test_desired_version_matches_the_rust_constant(self):
        # An oracle independent of the parser under test: every `const NAME: u32 = EXPR;` of the real
        # protocol module is handed to Python's own evaluator, which resolves names across files and
        # does the arithmetic. A misread chain (10 instead of 11) or a lost link fails here.
        definitions = {}
        for path in sorted(Path(engine.PROTOCOL_DIR).glob("*.rs")):
            for name, expression in re.findall(r"^\s*(?:pub(?:\([^)]*\))? )?const ([A-Z][A-Z0-9_]*): u32 = ([^;]+);",
                                               path.read_text(), re.M):
                definitions.setdefault(name, []).append(expression)
        self.assertEqual(len(definitions.get("DESIRED_VERSION", [])), 1)
        values = {}
        progress = True
        while progress:
            progress = False
            for name, expressions in definitions.items():
                if name in values or len(expressions) != 1:
                    continue
                try:
                    values[name] = eval(expressions[0], {"__builtins__": {}}, dict(values))
                except (NameError, SyntaxError, TypeError):
                    continue
                progress = True
        self.assertIn("DESIRED_VERSION", values)
        self.assertEqual(engine.wlr_control_desired(), values["DESIRED_VERSION"])



class ReleaseProtocol(unittest.TestCase):
    """A release from release-archive records its control protocol; the installer has no source then."""

    def release(self, info):
        folder = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, folder)
        if info is not None:
            (folder / "release-info.json").write_text(info if isinstance(info, str) else json.dumps(info))
        return str(folder)

    def test_recorded_protocol_wins(self):
        self.assertEqual(engine.release_protocol(self.release({"release": "r", "control_protocol": 7})), 7)

    def test_release_without_the_field_falls_back_to_the_source(self):
        self.assertIsNone(engine.release_protocol(self.release({"release": "r"})))
        self.assertIsNone(engine.release_protocol(self.release(None)))

    def test_invalid_protocol_is_refused(self):
        for value in ("3", 0, -1, 1 << 32, 2.0, True, None):
            with self.subTest(value=value):
                with self.assertRaises(engine.PackageError):
                    engine.release_protocol(self.release({"control_protocol": value}))
        with self.assertRaises(engine.PackageError):
            engine.release_protocol(self.release("not json"))

if __name__ == "__main__":
    unittest.main()
