"""CPU-only evidence-oracle and authorization negatives; no compositor or wallpaper."""
import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import signal
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
import package_engine

spec = importlib.util.spec_from_file_location("manager_probe", TOOLS / "manager_probe.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)


def row():
    return {"output": "OWNED-1", "stage": probe.ACTIVE, "enabled": True,
            "confirmed": {"project": "/fixture/real"}, "desired": {"project": "/fixture/real"},
            "worker": {"pid": 123}, "recovery": None, "last_failure": None}


def status():
    return {"ok": True, "durability_unknown": False, "unconfirmed_previous_owner": False,
            "last_error": None, "quarantine": [], "outputs": [row()]}


class ProtocolTests(unittest.TestCase):
    def test_protocol_version_is_read_from_wlr_control_source(self):
        self.assertIs(type(probe.PROTOCOL_VERSION), int)
        self.assertGreaterEqual(probe.PROTOCOL_VERSION, 1)
        self.assertEqual(probe.PROTOCOL_VERSION, package_engine.wlr_control_protocol())

    def test_desired_version_is_read_from_wlr_control_source(self):
        self.assertIs(type(probe.DESIRED_VERSION), int)
        self.assertGreaterEqual(probe.DESIRED_VERSION, 1)
        self.assertEqual(probe.DESIRED_VERSION, package_engine.wlr_control_desired())

    def test_hello_with_other_protocol_is_refused(self):
        with self.assertRaisesRegex(RuntimeError, "did not negotiate protocol"):
            probe.require_hello({"hello": {"protocol": probe.PROTOCOL_VERSION + 1}})
        probe.require_hello({"hello": {"protocol": probe.PROTOCOL_VERSION}})


class EvidenceTests(unittest.TestCase):
    @unittest.skipUnless(hasattr(os, "pidfd_open"), "Linux pidfd APIs required")
    def test_stopped_status_cannot_replace_actual_candidate_exit_before_late_window(self):
        # This disposable CPU child is an actual lifetime control, not native proof.
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"],
                                 stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        fd = None
        try:
            fd = os.pidfd_open(child.pid)
            pins = [(probe.safe.identity(child.pid), fd)]
            stopped = {**row(), "stage": "stopped", "enabled": False, "worker": None}
            probe.require_stopped(stopped, row()["confirmed"])
            with self.assertRaisesRegex(RuntimeError, "has not retired"):
                probe.require_retired(probe.retirement_observation(pins, {}))
            child.terminate(); child.wait(timeout=3)
            probe.require_retired(probe.retirement_observation(pins, {}))
        finally:
            if child.poll() is None:
                child.kill(); child.wait(timeout=3)
            if fd is not None:
                os.close(fd)

    def test_waiting_or_alive_worker_never_counts_as_native_activation(self):
        probe.require_active(row(), Path("/fixture/real"))
        for change in ({"stage": "waiting-for-output"}, {"confirmed": None},
                       {"confirmed": {"project": "/fixture/preview"}},
                       {"desired": {"project": "/fixture/other"}}, {"worker": None}):
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                probe.require_active({**row(), **change}, Path("/fixture/real"))

    def test_late_activation_or_changed_confirmation_invalidates_cancel(self):
        confirmed = row()["confirmed"]
        stopped = {**row(), "stage": "stopped", "enabled": False, "worker": None}
        probe.require_stopped(stopped, confirmed)
        for change in ({"stage": probe.ACTIVE}, {"enabled": True}, {"worker": {"pid": 456}},
                       {"confirmed": {"project": "/fixture/cancelled"}}):
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                probe.require_stopped({**stopped, **change}, confirmed)

    def test_cleanup_or_durability_unknown_cannot_become_a_native_pass(self):
        self.assertEqual(probe.output_row(status(), "OWNED-1"), row())
        for field, value in (("ok", False), ("durability_unknown", True),
                             ("unconfirmed_previous_owner", True), ("last_error", "disk error"),
                             ("quarantine", [{"pid": 123, "clean": False}])):
            changed = {**status(), field: value}
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                probe.output_row(changed, "OWNED-1")
        for field in ("recovery", "last_failure"):
            changed = copy.deepcopy(status()); changed["outputs"][0][field] = "cleanup refused"
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                probe.output_row(changed, "OWNED-1")


class OwnershipTests(unittest.TestCase):
    def test_matching_elf_bootstrap_is_not_an_actual_main_cef_source(self):
        instance = object.__new__(probe.Probe)
        bootstrap = {"pid": 456, "ppid": 222, "exe": "/fixture/wlr-cef-helper"}
        instance.tracked = {456: (100, bootstrap)}
        instance.data = {"helper": {"path": Path("/fixture/wlr-cef-helper"), "sha256": "0" * 64}}
        main = ["/app/wlr-cef-helper", "--wlr-width=64", "--wlr-height=64", "--wlr-scale120=120", "--wlr-epoch=1"]
        self.assertTrue(probe.main_cef_arguments(main))
        for role in ("--caps-bootstrap", "--abi-check", "--type=renderer", "--type=gpu-process"):
            arguments = [main[0], role, *main[1:]]
            with self.subTest(role=role), \
                    mock.patch.object(probe.safe, "descendants", return_value={456: bootstrap}), \
                    mock.patch.object(probe.select, "select", return_value=([], [], [])), \
                    mock.patch.object(probe.trial, "bounded_read", return_value=b"\0".join(arg.encode() for arg in arguments)), \
                    mock.patch.object(probe.safe, "fingerprint", return_value="0" * 64) as matching_elf:
                self.assertEqual(instance.observed_helpers({"pid": 222}), [])
                matching_elf.assert_not_called()

    def test_foreign_socket_peer_receives_no_request_or_acceptance(self):
        instance = object.__new__(probe.Probe)
        instance.tick = mock.Mock(); instance.state = Path("/fixture/private-state")
        instance.deadline = time.monotonic() + 5
        instance.manager_pin = ({"pid": 123}, 100)
        connection = mock.MagicMock()
        connection.getsockopt.return_value = struct.pack("3i", 456, probe.os.getuid(), 0)
        with mock.patch.object(probe.socket, "socket") as factory, \
                mock.patch.object(probe, "live", return_value=True), \
                mock.patch.object(probe.signal, "pidfd_send_signal") as signal:
            factory.return_value.__enter__.return_value = connection
            with self.assertRaisesRegex(RuntimeError, "exact owned controller"):
                instance.request("stop", "OWNED-1")
            connection.sendall.assert_not_called(); signal.assert_not_called()

    def test_apply_uses_source_protocol_hello_and_echoes_offer_token(self):
        instance = object.__new__(probe.Probe)
        instance.tick = mock.Mock()
        instance.event = mock.Mock()
        instance.data = {"assets": Path("/fixture/assets")}
        instance.state = Path("/fixture/private-state")
        instance.deadline = time.monotonic() + 5
        instance.manager_pin = ({"pid": 123}, 100)
        connection = mock.MagicMock()
        connection.getsockopt.return_value = struct.pack("3i", 123, probe.os.getuid(), 0)
        connection.recv.side_effect = [
            json.dumps({"hello": {"protocol": probe.PROTOCOL_VERSION, "server": "test",
                                  "capabilities": []}}).encode() + b"\n",
            b'{"id":1,"offer":{"token":7,"meaning":"test"}}\n',
            b'{"id":1,"result":{"type":"accepted","revision":7,"status":{"diagnostics":{"outputs":[]}}}}\n',
        ]
        project = Path("/fixture/scene")
        with mock.patch.object(probe.socket, "socket") as factory, \
                mock.patch.object(probe, "live", return_value=True):
            factory.return_value.__enter__.return_value = connection
            self.assertEqual(instance.apply("OWNED-1", project), {"outputs": []})
        self.assertEqual([json.loads(call.args[0]) for call in connection.sendall.call_args_list], [
            {"hello": {"protocol": probe.PROTOCOL_VERSION, "client": "manager-probe"}},
            {"id": 1, "request": {"type": "apply", "outputs": ["OWNED-1"],
                                  "config": {"version": package_engine.wlr_control_desired(), "assignments": [instance.assignment("OWNED-1", project)]}}},
            {"id": 1, "accept": 7},
        ])

    def test_status_pid_with_foreign_parent_is_never_worker_authority(self):
        instance = object.__new__(probe.Probe)
        instance.worker_pins = {}; instance.manager_pin = ({"pid": 123}, 100)
        foreign = {"pid": 456, "ppid": 999, "exe": "/fixture/engine", "starttime": 1}
        def pin(record, membership):
            self.assertFalse(membership(record))
            return None
        with mock.patch.object(probe.safe, "identity", return_value=foreign), \
                mock.patch.object(probe.safe, "pin_discovered", side_effect=pin), \
                mock.patch.object(probe.safe, "fingerprint") as fingerprint, \
                mock.patch.object(probe.signal, "pidfd_send_signal") as signal:
            with self.assertRaisesRegex(RuntimeError, "exact live manager"):
                instance.pin_worker({"worker": {"pid": 456, "request": 1}})
            fingerprint.assert_not_called(); signal.assert_not_called()

    def test_cached_pid_of_an_ended_worker_is_not_a_live_lifetime(self):
        instance = object.__new__(probe.Probe)
        instance.worker_pins = {(456, 1): ({"pid": 456, "starttime": 1}, 100)}
        with mock.patch.object(probe, "live", return_value=False), \
                mock.patch.object(probe.safe, "pin_discovered") as pin:
            with self.assertRaisesRegex(RuntimeError, "lifetime ended"):
                instance.pin_worker({"worker": {"pid": 456, "request": 1}})
            pin.assert_not_called()

    def test_live_old_web_helper_cannot_witness_candidate_source_creation(self):
        instance = object.__new__(probe.Probe)
        old_helper = {"pid": 456, "ppid": 111, "exe": "/fixture/helper"}
        instance.tracked = {456: (100, old_helper)}
        instance.data = {"helper": {"path": Path("/fixture/helper"), "sha256": "0" * 64}}
        with mock.patch.object(probe.safe, "descendants", return_value={}), \
                mock.patch.object(probe.safe, "fingerprint") as fingerprint:
            self.assertEqual(instance.observed_helpers({"pid": 222}), [])
            fingerprint.assert_not_called()

    def test_default_dry_run_never_creates_native_processes_or_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "not-created"
            with mock.patch.object(sys, "argv", ["manager_probe", "--inputs", "/fixture/inputs.json", "--output", str(output)]), \
                    mock.patch.object(probe, "absolute", return_value=Path("/fixture/inputs.json")), \
                    mock.patch.object(probe, "inputs", return_value={}), \
                    mock.patch.object(probe.os, "fork") as fork, \
                    mock.patch.object(probe.subprocess, "Popen") as spawn, \
                    mock.patch.object(probe, "protected_snapshot") as protected, \
                    mock.patch.object(sys, "stdout", io.StringIO()):
                self.assertEqual(probe.main(), 0)
                self.assertFalse(output.exists())
                fork.assert_not_called(); spawn.assert_not_called(); protected.assert_not_called()


class CancellationTests(unittest.TestCase):
    def fixture(self, observed_stage="preparing", after_discovery=None, stop_stage="retiring"):
        instance = object.__new__(probe.Probe)
        instance.output = "OWNED-1"; instance.deadline = time.monotonic() + 10
        instance.scopes = {}; instance.tick = mock.Mock(); instance.event = mock.Mock()
        project = str(probe.safe.ROOT / "fixtures/manager/cancel-web")
        candidate = {"pid": 222, "request": 2, "sequence": 1}
        old = {**row(), "worker": {"pid": 111, "request": 1, "sequence": 1}}
        pending = {**row(), "stage": "preparing", "desired": {"project": project}, "worker": candidate}
        def response(value):
            return {**status(), "outputs": [copy.deepcopy(value)]}
        sequence = [response(old), response({**pending, "stage": observed_stage}),
                    response(after_discovery or pending),
                    response({**pending, "stage": stop_stage, "enabled": False}),
                    response({**pending, "stage": "stopped", "enabled": False, "worker": None})]
        instance.request = mock.Mock(side_effect=sequence)
        instance.apply = mock.Mock(return_value=response(pending))
        instance.pin_worker = mock.Mock(return_value=({"pid": 222}, 100))
        instance.observed_helpers = mock.Mock(return_value=[{"pid": 333}])
        instance.tracked = {333: (101, {"pid": 333})}
        return instance, candidate

    def test_prepared_means_activation_was_already_requested_and_misses_cancel_window(self):
        instance, _ = self.fixture(observed_stage="prepared")
        with self.assertRaisesRegex(RuntimeError, "activation preceded"):
            instance.cancel_native_candidate()
        instance.observed_helpers.assert_not_called()

    def test_active_between_stop_and_stopped_is_not_hidden_by_final_stopped_status(self):
        instance, _ = self.fixture(stop_stage=probe.ACTIVE)
        with mock.patch.object(probe, "live", return_value=True):
            with self.assertRaisesRegex(RuntimeError, "activation preceded"):
                instance.cancel_native_candidate()
        self.assertEqual(instance.request.call_count, 4, "must reject active response before a later stopped frame")
        self.assertFalse(any(call.args[0] == "late-cancel-stayed-stopped" for call in instance.event.call_args_list))

    def test_changed_request_after_helper_discovery_cannot_authorize_stop(self):
        instance, candidate = self.fixture()
        after = instance.request.side_effect
        # Replace the third response while preserving the scripted native trace.
        responses = list(after)
        responses[2]["outputs"][0]["worker"] = {**candidate, "request": 3}
        instance.request.side_effect = responses
        with self.assertRaisesRegex(RuntimeError, "identity/state changed"):
            instance.cancel_native_candidate()
        self.assertEqual(instance.request.call_count, 3)

    def test_activation_after_first_stopped_during_actual_exit_wait_cannot_be_hidden(self):
        instance, _ = self.fixture()
        responses = list(instance.request.side_effect)
        stopped = copy.deepcopy(responses[4])
        active = copy.deepcopy(responses[2]); active["outputs"][0]["stage"] = probe.ACTIVE
        instance.request.side_effect = [*responses[:3], stopped, active, stopped]
        with mock.patch.object(probe, "live", return_value=True), \
                mock.patch.object(probe, "retirement_observation", return_value={"unexited": [{"pid": 222}], "populated_scopes": {}}):
            with self.assertRaisesRegex(RuntimeError, "regained a worker or activation"):
                instance.cancel_native_candidate()
        self.assertEqual(instance.request.call_count, 5, "reject reactivation while the candidate still lives")
        self.assertFalse(any(call.args[0] == "late-cancel-stayed-stopped" for call in instance.event.call_args_list))

    def test_second_actual_interrupt_is_deferred_through_cleanup(self):
        interrupts = probe.Interrupts(); result = {"status": "COMPLETED"}; interrupts.attach(result)
        previous = {number: signal.getsignal(number) for number in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP)}
        try:
            for number in previous:
                signal.signal(number, interrupts.handle)
            signal.raise_signal(signal.SIGTERM)
            with self.assertRaises(InterruptedError):
                interrupts.checkpoint()
            # The bounded finally cleanup runs outside ordinary cancellation
            # checkpoints. A second delivered signal must not unwind it again.
            signal.raise_signal(signal.SIGINT)
            with tempfile.TemporaryDirectory() as directory:
                receipt = Path(directory) / "cleanup.json"
                probe.safe.save(receipt, result)
                self.assertEqual(json.loads(receipt.read_text())["status"], "FAIL")
            self.assertEqual(result["status"], "FAIL")
            self.assertEqual(result["interrupts"], [signal.SIGTERM, signal.SIGINT])
        finally:
            for number, handler in previous.items():
                signal.signal(number, handler)


if __name__ == "__main__":
    unittest.main()
