"""Pure controls for one delegated production-root-loss scenario; no native run."""
import copy
import json
import os
from pathlib import Path
import signal
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import manager_owned_recovery_probe as probe


def scope(request):
    return {"epoch": "a" * 32, "name": f"worker-{request}-" + "b" * 16,
            "device": 1, "inode": request + 10, "holds_root": True}


def generation(name, request):
    return {"output": name, "request": request, "intent": 1, "scope": scope(request),
            "root_created": True, "root_reaped": False, "closed": False,
            "launch_pending": False, "clean_receipt": None, "audio": "None", "failure": None}


def output(name, pid, request, waiting=False):
    assignment = {"project": "/fixture/silent", "audio": {"mute": True, "volume": 0}}
    return {"output": name, "enabled": True, "desired": assignment,
            "confirmed": None if waiting else assignment,
            "stage": "waiting-for-output" if waiting else probe.base.ACTIVE,
            "recovery": None, "last_failure": None,
            "worker": {"pid": pid, "request": request, "sequence": 0 if waiting else 2,
                       "source": "not-started" if waiting else "see lifecycle stage",
                       "renderer": "not-started" if waiting else "see lifecycle stage",
                       "preflight": "scene CPU content validated; renderer not started"}}


def status(replaced=False):
    current = output("OWNED", 50 if replaced else 30, 3 if replaced else 1)
    result = {"ok": True, "durability_unknown": False, "unconfirmed_previous_owner": False,
              "last_error": None, "quarantine": [], "outputs": [current, output("ABSENT", 40, 2, True)],
              "owned_recovery": {"policy": "delegated-v1", "unsupported_reason": None,
                                 "generations": [generation("OWNED", 3 if replaced else 1),
                                                 generation("ABSENT", 2)], "episodes": []}}
    if replaced:
        receipt = {"kind": "scope-extinct", "request": 1, "output": "OWNED", "scope": scope(1),
                   "clean_receipt": None, "root_created": True,
                   "root_exit": {"kind": "signal", "signal": 9, "core_dumped": False},
                   "failure": "injected root exit", "orphan_wait": "not-claimed"}
        episode = {"output": "OWNED", "intent": 1, "failed_attempts": 1, "phase": "monitoring",
                   "blocker": None, "durable": True, "history": [receipt]}
        result["owned_recovery"]["episodes"] = [episode]
        current["last_failure"] = json.dumps({"episode": "unclean-scope-extinction", "failures": 1,
                                              "receipts": [receipt]})
    return result


def pin(name, pid, request):
    record = {"pid": pid, "ppid": 20, "starttime": pid, "exe": "/engine"}
    return {"generation": generation(name, request), "record": record, "pidfd": pid + 100,
            "scope_fd": pid + 200,
            "path": Path("/sys/fs/cgroup/user.slice/test.service") / scope(request)["name"],
            "snapshot": {"pid": pid, "starttime": pid, "exe": "/engine", "cwd": "/", "env": {},
                         "argv": ["/engine", "manager", "worker", "--connect", "/private/socket"]}}


class OwnedRecoveryControls(unittest.TestCase):
    def owner(self):
        owner = object.__new__(probe.OwnedRecoveryProbe)
        owner.data = {"engine": {"path": Path("/engine"), "sha256": "e" * 64},
                      "helper": {"path": Path("/helper")}, "runtime": Path("/runtime"),
                      "assets": Path("/assets"), "scene_project": Path("/fixture/silent")}
        owner.output, owner.state, owner.deadline = "OWNED", Path("/private/state"), 225.
        owner.manager_pin = ({"pid": 20, "ppid": os.getpid()}, 120)
        owner.worker_pins = {(30, 1): (pin("OWNED", 30, 1)["record"], 130)}
        owner.result = {"nested_outputs": {"OWNED": {}}}
        owner.injected, owner.children, owner.env = False, [], {}
        owner.tick, owner.event = mock.Mock(), mock.Mock()
        return owner

    def observe(self, owner, value, *, exited=True, removed=True, stored_problem=None):
        old, waiting = pin("OWNED", 30, 1), pin("ABSENT", 40, 2)
        if stored_problem is None:
            message = probe.row(status(True), "OWNED")["last_failure"]
            stored_problem = {"code": "process-exited", "message": message}
        with mock.patch.object(owner, "require_scope_live"), \
                mock.patch.object(probe.safe, "descendants", return_value={}), \
                mock.patch.object(probe.select, "select", return_value=([130], [], []) if exited else ([], [], [])), \
                mock.patch.object(Path, "exists", return_value=not removed), \
                mock.patch.object(probe.base, "read_json", return_value={"failures": {"OWNED": stored_problem}}):
            return owner.observe(value, "ABSENT", probe.row(status(), "ABSENT"), waiting,
                                 probe.row(status(), "OWNED"), old)

    def test_serve_optin_keeps_direct_child_pin_registry_ELF_and_owned_request(self):
        owner = self.owner()
        with tempfile.TemporaryDirectory() as directory:
            owner.args = SimpleNamespace(output=Path(directory))
            owner.state = Path(directory)
            (owner.state / "manager.sock").touch()
            owner.request = mock.Mock(return_value={"owned_recovery": {"policy": "delegated-v1"}})
            record = {"pid": 20, "ppid": os.getpid()}
            def pinned(value, membership):
                self.assertTrue(membership(record))
                self.assertFalse(membership({**record, "ppid": os.getpid() + 1}))
                return 120, record
            with mock.patch.object(probe.subprocess, "Popen", return_value=SimpleNamespace(pid=20)) as spawn, \
                    mock.patch.object(probe.safe, "identity", return_value=record), \
                    mock.patch.object(probe.safe, "pin_discovered", side_effect=pinned), \
                    mock.patch.object(probe.safe, "fingerprint", return_value="e" * 64), \
                    mock.patch.object(probe.safe, "registry_update") as registry, \
                    mock.patch.object(probe.time, "monotonic", return_value=100.):
                owner.start_manager()
                self.assertEqual(spawn.call_args.args[0], ["/engine", "manager", "serve", "--state-dir",
                                                         directory])
                registry.assert_called_once_with(children=owner.children)
                self.assertEqual(owner.manager_pin, (record, 120))
                owner.request.assert_called_once_with("status")

    def test_full_protected_guard_delegates_original_and_adds_manager_roots_scripts_env_ELF_ancestry(self):
        path, binding_path = Path("/saved/state"), Path("/fresh/binding")
        records = {str(pid): {"pid": pid, "starttime": pid, "exe": "/held", "cwd": "/", "env": {},
                              "argv": ["/held"]} for pid in range(1, 6)}
        state = {"manager": records["1"], "rust_processes": [{**records["2"], "output": "eDP-1"},
                                                           {**records["3"], "output": "HDMI-A-1"}]}
        reference = {"status": "FRESH_OPERATOR_BOUND", "state_path": str(path), "state_sha256": "statehash",
                     "processes": records, "parents": {key: 10 for key in records},
                     "executables": {key: [1, 2, 3, "elf"] for key in records}}
        def read(which):
            return state if which == path else reference
        with mock.patch.object(probe, "PROTECTED_BINDING", binding_path), \
                mock.patch.object(probe, "_BASE_PROTECTED", return_value={"2": {}, "3": {}}) as original, \
                mock.patch.object(probe.base, "read_json", side_effect=read), \
                mock.patch.object(probe.safe, "fingerprint", return_value="statehash"), \
                mock.patch.object(probe.safe, "descendants", return_value={4: {}, 5: {}}) as descendants, \
                mock.patch.object(probe.base.trial, "snapshot", side_effect=lambda pid: copy.deepcopy(records[str(pid)])) as snapshot, \
                mock.patch.object(probe.base.trial, "file_identity", return_value=(1, 2, 3, "elf")) as executable, \
                mock.patch.object(probe.safe, "identity", side_effect=lambda pid: {"pid": pid, "ppid": 10}):
            self.assertEqual(set(probe.protected_snapshot(path)), set(records))
            original.assert_called_once_with(path)
            descendants.assert_called_once_with({1, 2, 3})
            snapshot.side_effect = lambda pid: {**records[str(pid)], "env": {"changed": "1"}}
            with self.assertRaisesRegex(RuntimeError, "argv/env"):
                probe.protected_snapshot(path)
            snapshot.side_effect = lambda pid: copy.deepcopy(records[str(pid)])
            executable.return_value = (1, 2, 3, "different ELF")
            with self.assertRaisesRegex(RuntimeError, "ELF"):
                probe.protected_snapshot(path)
            executable.return_value = (1, 2, 3, "elf")
            reference["parents"]["5"] = 11
            with self.assertRaisesRegex(RuntimeError, "ancestry"):
                probe.protected_snapshot(path)
            reference["parents"]["5"] = 10
            descendants.return_value = {4: {}}
            with self.assertRaisesRegex(RuntimeError, "topology"):
                probe.protected_snapshot(path)
            original.side_effect = RuntimeError("original root guard")
            with self.assertRaisesRegex(RuntimeError, "original root guard"):
                probe.protected_snapshot(path)

    def test_exact_owned_pidfd_one_signal_and_scope_lifetime_fences_refuse_wrong_target(self):
        old, waiting = pin("OWNED", 30, 1), pin("ABSENT", 40, 2)
        owner = self.owner()
        with mock.patch.object(owner, "require_scope_live"), \
                mock.patch.object(probe.safe, "PROTECTED", (1, 2, 3, 4, 5)), \
                mock.patch.object(probe.base.trial, "bounded_read", return_value=b"Pid:\t30\n") as info, \
                mock.patch.object(probe.safe, "fingerprint", return_value="e" * 64) as elf, \
                mock.patch.object(probe.signal, "pidfd_send_signal") as send:
            owner.kill_one(old, waiting)
            send.assert_called_once_with(130, signal.SIGKILL)
            with self.assertRaisesRegex(RuntimeError, "ONE"):
                owner.kill_one(old, waiting)
            for fault in ("protected", "pidfd", "ELF", "registry"):
                with self.subTest(fault=fault):
                    owner.injected = False
                    send.reset_mock()
                    info.return_value = b"Pid:\t40\n" if fault == "pidfd" else b"Pid:\t30\n"
                    elf.return_value = "wrong" if fault == "ELF" else "e" * 64
                    owner.worker_pins = {} if fault == "registry" else {(30, 1): (old["record"], 130)}
                    with mock.patch.object(probe.safe, "PROTECTED", (30,) if fault == "protected" else ()):
                        with self.assertRaises(RuntimeError):
                            owner.kill_one(old, waiting)
                    send.assert_not_called()
        owner = self.owner()
        with mock.patch.object(probe.base, "live", return_value=True) as live, \
                mock.patch.object(probe.base.trial, "snapshot", return_value=old["snapshot"]), \
                mock.patch.object(probe.os, "fstat", return_value=SimpleNamespace(st_dev=1, st_ino=11)), \
                mock.patch.object(Path, "stat", return_value=SimpleNamespace(st_dev=1, st_ino=11)) as stat, \
                mock.patch.object(probe, "cgroup", return_value=Path("/user.slice/test.service") / scope(1)["name"]):
            owner.require_scope_live(old)
            stat.return_value = SimpleNamespace(st_dev=1, st_ino=99)
            with self.assertRaisesRegex(RuntimeError, "scope identity"):
                owner.require_scope_live(old)
            stat.return_value = SimpleNamespace(st_dev=1, st_ino=11)
            live.return_value = False
            with self.assertRaisesRegex(RuntimeError, "lifetime"):
                owner.require_scope_live(old)

    def test_generation_requires_a_root_holding_worker_scope(self):
        value = status()
        owned = probe.row(value, "OWNED")
        self.assertEqual(probe.generation(value, owned)["scope"]["holds_root"], True)
        for fault in ("browser", "missing", "not_bool"):
            with self.subTest(fault=fault):
                broken = status()
                item = broken["owned_recovery"]["generations"][0]["scope"]
                if fault == "browser": item["holds_root"] = False
                if fault == "missing": del item["holds_root"]
                if fault == "not_bool": item["holds_root"] = 1
                with self.assertRaises(RuntimeError):
                    probe.generation(broken, probe.row(broken, "OWNED"))

    def test_observe_reads_one_recovery_receipt_from_store_problem(self):
        owner = self.owner()
        replaced = status(True)
        self.assertEqual(self.observe(owner, replaced), probe.row(replaced, "OWNED"))
        self.assertEqual(owner.result["recovery_history"], {
            "episode": "unclean-scope-extinction", "failures": 1,
            "receipts": replaced["owned_recovery"]["episodes"][0]["history"],
        })

    def test_observe_reports_invalid_store_problem(self):
        value = status(True)
        message = probe.row(value, "OWNED")["last_failure"]
        for problem, error in (
            ([], "must be a Problem object"),
            ({"code": "launch-failed", "message": message}, r"\.code must be process-exited"),
            ({"code": "process-exited", "message": {}}, r"\.message must be a JSON string"),
            ({"code": "process-exited", "message": "{"}, r"\.message contains invalid JSON"),
        ):
            with self.subTest(problem=problem):
                with self.assertRaisesRegex(RuntimeError, r"Store failures.*" + error):
                    self.observe(self.owner(), value, stored_problem=problem)

    def test_observe_requires_a_string_in_status_diagnostics(self):
        value = status(True)
        current = probe.row(value, "OWNED")
        current["last_failure"] = {"code": "process-exited", "message": current["last_failure"]}
        with self.assertRaisesRegex(RuntimeError, "status diagnostics last_failure must be a JSON string"):
            self.observe(self.owner(), value)

    def test_replacement_requires_exact_durable_scopeextinct_old_exit_removal_and_new_request(self):
        owner = self.owner()
        self.assertIsNone(self.observe(owner, status()))
        replaced = status(True)
        self.assertEqual(self.observe(owner, replaced), probe.row(replaced, "OWNED"))
        for fault in ("exit", "removed", "store", "samepid", "same-request", "receipt", "cleanfake", "duplicate"):
            with self.subTest(fault=fault):
                value = status(True)
                current = probe.row(value, "OWNED")
                if fault == "samepid": current["worker"]["pid"] = 30
                if fault == "same-request": current["worker"]["request"] = 1
                if fault == "receipt": value["owned_recovery"]["episodes"][0]["history"][0]["scope"] = scope(99)
                if fault == "cleanfake": value["owned_recovery"]["episodes"][0]["history"][0]["clean_receipt"] = True
                if fault == "duplicate": value["owned_recovery"]["generations"].append(generation("OWNED", 1))
                stored_problem = {"code": "process-exited", "message": "{}"} if fault == "store" else None
                with self.assertRaises((RuntimeError, KeyError)):
                    self.observe(self.owner(), value, exited=fault != "exit", removed=fault != "removed",
                                 stored_problem=stored_problem)

    def test_waiting_intent_all_owners_and_global_durability_quarantine_guards_stay_strict(self):
        for fault in ("durability_unknown", "unconfirmed_previous_owner", "last_error", "quarantine",
                      "desired", "enabled", "pid", "scope", "unsupported", "foreign_episode"):
            with self.subTest(fault=fault):
                value = status(True)
                waiting = probe.row(value, "ABSENT")
                if fault in ("durability_unknown", "unconfirmed_previous_owner"): value[fault] = True
                if fault == "last_error": value[fault] = "disk failure"
                if fault == "quarantine": value[fault] = [{"pid": 30, "request": 1}]
                if fault == "desired": waiting["desired"] = {"project": "/different"}
                if fault == "enabled": waiting["enabled"] = False
                if fault == "pid": waiting["worker"]["pid"] = 41
                if fault == "scope": value["owned_recovery"]["generations"][1]["scope"]["inode"] = 99
                if fault == "unsupported": value["owned_recovery"]["policy"] = "unsupported"
                if fault == "foreign_episode": value["owned_recovery"]["episodes"].append({"output": "ABSENT"})
                with self.assertRaises(RuntimeError):
                    self.observe(self.owner(), value)

    def test_exercise_only_initial_apply_one_kill_automatic_observe_then_supported_stop(self):
        owner = self.owner()
        active, waiting = probe.row(status(), "OWNED"), probe.row(status(), "ABSENT")
        replacement = probe.row(status(True), "OWNED")
        stopped = {**replacement, "stage": "stopped", "worker": None, "enabled": False}
        commands, boundary = [], []
        owner.request = mock.Mock(side_effect=lambda command, *args: commands.append(command) or status(True))
        owner.wait = mock.Mock(side_effect=[waiting, active, {**waiting, "stage": "stopped", "worker": None,
                                                            "enabled": False}])
        owner.scope_pin = mock.Mock(side_effect=[pin("ABSENT", 40, 2), pin("OWNED", 30, 1), pin("OWNED", 50, 3)])
        owner.observe = mock.Mock(side_effect=[None, replacement, replacement])
        owner.kill_one = mock.Mock(side_effect=lambda *args: boundary.append(len(commands)))
        owner.wait_retired = mock.Mock(return_value=stopped)
        held = dict(owner.worker_pins)
        with mock.patch.object(probe.time, "monotonic", return_value=100.), \
                mock.patch.object(probe.os, "close") as close:
            owner.exercise()
        self.assertEqual(commands, ["apply", "apply", "status", "status", "status", "stop", "stop"])
        self.assertEqual(boundary, [3])
        owner.kill_one.assert_called_once()
        self.assertEqual(owner.observe.call_count, 3)  # Fresh existing status also passes the full oracle.
        self.assertEqual(owner.worker_pins, held)  # Expected loss never erases a held pidfd.
        self.assertEqual(close.call_count, 3)
        self.assertIn("not healthy neighbor", owner.result["scope"])
        self.assertIn("coarse polling", owner.result["timing_claim"])
        stopped_status = status(True)
        stopped_status["outputs"][0] = stopped
        stopped_status["owned_recovery"]["generations"] = [generation("ABSENT", 2)]
        owner.result["recovery_history"] = json.loads(stopped["last_failure"])
        # This separate unbound Stop control uses the literal ABSENT fixture,
        # rather than exercise's dynamically named absent-output appointment.
        owner.waiting_control = ("ABSENT", waiting, pin("ABSENT", 40, 2))
        owner.current_stop_pin = pin("OWNED", 50, 3)
        owner.request.side_effect = None
        owner.request.return_value = stopped_status
        with mock.patch.object(owner, "require_scope_live"), \
                mock.patch.object(probe.safe, "descendants", return_value={}), \
                mock.patch.object(probe.select, "select", return_value=([150], [], [])), \
                mock.patch.object(Path, "exists", return_value=False), \
                mock.patch.object(probe.time, "monotonic", return_value=100.):
            self.assertEqual(probe.OwnedRecoveryProbe.wait_retired(owner, "OWNED", replacement["confirmed"]), stopped)
            stopped["last_failure"] = json.dumps({"receipts": []})
            with self.assertRaisesRegex(RuntimeError, "history"):
                probe.OwnedRecoveryProbe.wait_retired(owner, "OWNED", replacement["confirmed"])


if __name__ == "__main__":
    unittest.main()
