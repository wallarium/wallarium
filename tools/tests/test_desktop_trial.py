"""Desktop helper checks use disposable Python processes, never real wallpaper processes."""
import contextlib
import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location("desktop_trial", Path(__file__).parents[1] / "desktop_trial.py")
trial = importlib.util.module_from_spec(spec)
spec.loader.exec_module(trial)
PIDFD = hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal")


def record(output="eDP-1"):
    return {"pid": 123, "starttime": 42, "exe": "/fixture/linux-wallpaperengine", "cwd": "/fixture",
            "argv": ["./linux-wallpaperengine", *trial.profile_args(output)], "output": output, "env": {}}


class MatchingTests(unittest.TestCase):
    def test_matching_rejects_extra_flags_different_properties_and_pid_reuse(self):
        saved = record()
        self.assertEqual(trial.profile_output(saved), "eDP-1")
        for change in (lambda r: r["argv"].append("--silent"),
                       lambda r: r["argv"].__setitem__(-1, "tint=0"),
                       lambda r: r.__setitem__("exe", "/fixture/other-engine")):
            changed = copy.deepcopy(saved)
            change(changed)
            self.assertIsNone(trial.profile_output(changed))
        for key, value in (("pid", 124), ("starttime", 43), ("exe", "/other"), ("cwd", "/other"), ("argv", ["other"])):
            changed = copy.deepcopy(saved)
            changed[key] = value
            self.assertFalse(trial.same_process(saved, changed), key)

    def test_selects_only_connected_output_and_rejects_ambiguity(self):
        selected, absent = trial.select_originals([record(), record("HDMI-A-1")], ["eDP-1"])
        self.assertEqual([r["output"] for r in selected], ["eDP-1"])
        self.assertEqual(absent, ["HDMI-A-1"])
        for records, outputs in (([record(), record()], ["eDP-1"]), ([record()], ["DP-9"]), ([], [])):
            with self.assertRaises(trial.TrialError):
                trial.select_originals(records, outputs)

    @unittest.skipUnless(PIDFD, "Python build lacks Linux pidfd APIs; run full tests with /usr/bin/python3")
    def test_pidfd_identity_mismatch_never_sends_signal(self):
        saved, reused = record(), record()
        reused["starttime"] += 1
        with mock.patch.object(trial.os, "pidfd_open", return_value=100), \
             mock.patch.object(trial.os, "close"), mock.patch.object(trial, "snapshot", return_value=reused), \
             mock.patch.object(trial.signal, "pidfd_send_signal") as send:
            with self.assertRaises(trial.TrialError):
                trial.stop_exact(saved)
            send.assert_not_called()

    def test_default_dry_run_writes_private_state_without_starting_watchdog(self):
        plan = {"originals": [record()], "not_tested_outputs": ["HDMI-A-1"], "env": {"SECRET": "never-print-this"}}
        with tempfile.TemporaryDirectory() as directory, \
             mock.patch.object(trial, "prepare_plan", return_value=plan), \
             mock.patch.object(trial, "state_directory", return_value=Path(directory)), \
             mock.patch.object(trial, "run_trial") as run, contextlib.redirect_stdout(io.StringIO()) as output:
            self.assertEqual(trial.main([]), 0)
            run.assert_not_called()
            path = Path(directory) / "state.json"
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertNotIn("never-print-this", output.getvalue())
            self.assertEqual(json.loads(path.read_text())["phase"], "dry-run")

    def test_restore_failure_is_reported_and_attempts_other_originals(self):
        saved = record()
        saved["executable_identity"] = [1, 2, 3, "hash"]
        state = {"originals": [saved, {**saved, "pid": 124, "output": "HDMI-A-1"}], "restore_needed": [123, 124]}
        with tempfile.TemporaryDirectory() as directory, mock.patch.object(trial, "current_process", return_value=None), \
             mock.patch.object(trial, "find_command", return_value=None), \
             mock.patch.object(trial, "file_identity", return_value=saved["executable_identity"]), \
             mock.patch.object(trial.subprocess, "Popen", side_effect=OSError("fixture exec failure")) as spawn:
            errors = trial.restore_originals(state, Path(directory))
        self.assertEqual(len(errors), 2)
        self.assertEqual(spawn.call_count, 2)
        self.assertFalse(state["restored"])
        self.assertTrue(all("fixture exec failure" in error for error in errors))


@unittest.skipUnless(PIDFD, "Python build lacks Linux pidfd APIs; run full tests with /usr/bin/python3")
class WatchdogTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.niri = self.directory / "niri"
        self.niri.write_text('#!/usr/bin/python3\nprint(\'{"fixture-only":{"current_mode":0}}\')\n')
        self.niri.chmod(0o700)
        self.worker_env = {**os.environ,"PATH":str(self.directory)+os.pathsep+os.environ.get("PATH","")}
        self.restored = []
        self.original = subprocess.Popen([sys.executable, "-c", "import time;time.sleep(120)", str(time.time_ns())],
                                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(self.cleanup_processes)
        self.path = self.directory / "state.json"
        deadline = time.monotonic() + 2
        while True:
            try:
                self.saved = trial.snapshot(self.original.pid)
                if self.saved["argv"] == self.original.args:
                    break
            except (OSError, trial.TrialError):
                pass
            if time.monotonic() >= deadline:
                self.fail("fixture did not complete exec before snapshot")
            time.sleep(0.005)
        self.saved.update(output="fixture-only", executable_identity=trial.file_identity(self.saved["exe"]))
        self.path = self.directory / "state.json"
        self.state = {"originals": [self.saved], "restore_needed": [], "restored": [], "restore_errors": [],
                      "duration": 0.4, "engine": sys.executable, "engine_identity": trial.file_identity(sys.executable),
                      "engine_cwd": str(self.directory), "engine_env": dict(os.environ), "rust_processes": [],
                      "commands": [[sys.executable, "-c", "import time;time.sleep(120)", "fixture-rust"]]}

    def cleanup_processes(self):
        if self.path.exists():
            state = json.loads(self.path.read_text())
            for restored in state.get("restored", []):
                try:
                    current = trial.snapshot(restored["pid"])
                    if trial.same_command(self.saved, current):
                        trial.stop_exact(current, timeout=1)
                except (OSError, trial.TrialError):
                    pass
        trial.stop_owned([self.original])

    def launch(self):
        trial.save_state(self.path, self.state)
        read_fd, write_fd = os.pipe()
        worker = subprocess.Popen([sys.executable, str(Path(trial.__file__)), "--watchdog", str(self.path),
                                   "--control-fd", str(read_fd)], pass_fds=(read_fd,),
                                  env=self.worker_env,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        os.close(read_fd)
        def finish_worker():
            try:
                os.close(write_fd)
            except OSError:
                pass
            try:
                worker.wait(timeout=3)
            except subprocess.TimeoutExpired:
                worker.kill()
                worker.wait(timeout=2)
            worker.stdout.close()
            worker.stderr.close()
        self.addCleanup(finish_worker)
        return worker, write_fd

    def assert_restored(self):
        state = json.loads(self.path.read_text())
        self.assertEqual(len(state["restored"]), 1, state)
        self.assertEqual(state["restore_errors"], [], state)
        restored = trial.snapshot(state["restored"][0]["pid"])
        self.assertNotEqual(restored["pid"], self.saved["pid"])
        self.assertTrue(trial.same_command(self.saved, restored))
        return state

    def test_deadline_stops_owned_engine_and_restores_original(self):
        worker, write_fd = self.launch()
        try:
            stdout, stderr = worker.communicate(timeout=8)
        finally:
            os.close(write_fd)
        self.assertEqual(worker.returncode, 0, stdout + stderr)
        state = self.assert_restored()
        self.assertEqual(state["phase"], "restored")
        self.assertEqual(state["end_reason"], "watchdog duration deadline")
        for child in state["rust_processes"]:
            with self.assertRaises(OSError):
                trial.snapshot(child["pid"])

    def test_parent_pipe_loss_restores_before_long_deadline(self):
        self.state["duration"] = 20
        worker, write_fd = self.launch()
        deadline = time.monotonic() + 5
        while json.loads(self.path.read_text()).get("phase") != "running":
            if worker.poll() is not None or time.monotonic() >= deadline:
                self.fail("fixture watchdog failed to enter running state")
            time.sleep(0.02)
        started = time.monotonic()
        os.close(write_fd)
        stdout, stderr = worker.communicate(timeout=8)
        self.assertEqual(worker.returncode, 0, stdout + stderr)
        self.assertLess(time.monotonic() - started, 5)
        self.assertEqual(self.assert_restored()["end_reason"], "parent pipe closed")

    def test_engine_failure_restores_and_reports_failure(self):
        self.state["commands"] = [[sys.executable, "-c", "raise SystemExit(7)"]]
        worker, write_fd = self.launch()
        try:
            stdout, stderr = worker.communicate(timeout=8)
        finally:
            os.close(write_fd)
        self.assertEqual(worker.returncode, 1, stdout + stderr)
        self.assertEqual(self.assert_restored()["phase"], "failed; restored")

    def test_changed_original_executable_refuses_before_signaling(self):
        self.state["originals"][0]["executable_identity"] = [0, 0, 0, "wrong hash"]
        worker, write_fd = self.launch()
        try:
            worker.communicate(timeout=8)
        finally:
            os.close(write_fd)
        self.assertEqual(worker.returncode, 1)
        state = json.loads(self.path.read_text())
        self.assertEqual(state["restore_needed"], [])
        self.assertIsNone(self.original.poll())

    def test_restore_log_failure_still_restarts_exact_saved_command(self):
        trial.stop_exact(self.saved,timeout=1)
        self.original.wait(timeout=2)
        self.state["restore_needed"] = [self.saved["pid"]]
        real_open=Path.open
        real_popen=subprocess.Popen
        restored_children=[]
        self.addCleanup(trial.stop_owned,restored_children)

        def fail_restore_log(path,*args,**kwargs):
            if path.name.startswith("restore-"):
                raise PermissionError("fixture read-only artifact directory")
            return real_open(path,*args,**kwargs)

        def retain_restored_child(*args,**kwargs):
            child=real_popen(*args,**kwargs)
            restored_children.append(child)
            return child

        with mock.patch.object(Path,"open",fail_restore_log), mock.patch.object(trial.subprocess,"Popen",retain_restored_child):
            self.assertEqual(trial.restore_originals(self.state,self.directory),[])
        trial.save_state(self.path,self.state)
        self.assert_restored()

    def test_output_disconnected_after_preflight_does_not_stop_original(self):
        self.niri.write_text('#!/usr/bin/python3\nprint(\'{"fixture-only":{"current_mode":null}}\')\n')
        worker,write_fd=self.launch()
        try:
            worker.communicate(timeout=8)
        finally:
            os.close(write_fd)
        self.assertEqual(worker.returncode,1)
        state=json.loads(self.path.read_text())
        self.assertEqual(state["restore_needed"],[])
        self.assertIsNone(self.original.poll())


if __name__ == "__main__":
    unittest.main()
