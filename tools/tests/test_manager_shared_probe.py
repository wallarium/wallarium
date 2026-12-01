"""Pure Shared adapter controls; synthetic receipts are not native proof."""
import copy
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import manager_shared_probe as probe


VISUAL = {"connection": 1, "surface": 2, "geometry": 3,
          "physical": [640, 480], "logical": [640, 480], "scale120": 120}
SCOPE = {"epoch": "a" * 32, "name": "worker-7-" + "b" * 16, "device": 1, "inode": 2,
         "holds_root": True}
GROUP = "planner-generated-id"


def group(cancelled=False):
    return {"id": GROUP, "generation": 7, "pid": 30, "script_generation": 2,
            "prepared_source_profile": True, "error": None, "script_restarting": False,
            "degraded": False, "audio": {"phase": "Live", "failure": None,
                "active_request": 7, "actor_epoch": 7, "no_sources": False},
            "members": [{"output": "OWNED", "ticket": {"request": 8, "connection": 1},
                "stage": "Active", "current_binding": copy.deepcopy(VISUAL),
                "historical_native_gate_receipts": 1, "visual_withdrawal_receipt": None, "enabled": True},
                {"output": probe.ABSENT, "ticket": {"request": 9, "connection": 1},
                "stage": "CancelledUnbound" if cancelled else "Waiting", "current_binding": None,
                "historical_native_gate_receipts": 0, "visual_withdrawal_receipt": None,
                "enabled": not cancelled}]}


def history():
    value = group(True)
    value.update(historical=True, completion="clean-retirement", source_retired_clean=True,
                 clean_ack=True, process_exit={"kind": "exit-code", "code": 0}, audio_started=True,
                 scope_terminal={"kind": "clean-scope-retired", "request": 7,
                     "output": "@shared:" + GROUP, "scope": copy.deepcopy(SCOPE),
                     "clean_receipt": True, "root_exit": {"kind": "exit-code", "code": 0}},
                 audio_terminal={"kind": "actor-joined", "request": 7, "actor_epoch": 7,
                                 "operational_fault": None})
    value["members"][0].update(stage="Detached", current_binding=None,
        visual_withdrawal_receipt={"request": {"nonce": 11, "expected": copy.deepcopy(VISUAL)},
                                   "binding": copy.deepcopy(VISUAL)})
    return value


def status(cancelled=False, retired=False):
    return {"ok": True, "durability_unknown": False, "unconfirmed_previous_owner": False,
            "last_error": None, "quarantine": [], "groups": [] if retired else [group(cancelled)],
            "group_history": [history()] if retired else [],
            "outputs": [{"output": name, "worker": None, "controller_audio": None,
                         "desired": {"project": "/fixture/scene"}, "recovery": None, "last_failure": None}
                        for name in ("OWNED", probe.ABSENT)]}


class SharedNativeControls(unittest.TestCase):
    def owner(self):
        owner = object.__new__(probe.SharedProbe)
        owner.output, owner.deadline, owner.startup_deadline = "OWNED", 160., 115.
        owner.data = {"scene_project": Path("/fixture/scene"), "assets": Path("/assets"),
                      "helper": {"path": Path("/helper")}, "runtime": Path("/runtime")}
        owner.binding = {"dependencies": [], "script_role": {"path": "/script", "sha256": "s" * 64},
                         "audio": {"mute": True, "volume": 0},
                         "unit": {"control_group": "/user.slice/test.service"}}
        owner.result = {"nested_outputs": {"OWNED": {}}}
        owner.event = mock.Mock()
        return owner

    def test_shared_apply_and_two_distinct_stop_barriers(self):
        owner = self.owner()
        state = {"cancelled": False, "retired": False}
        commands, deadlines = [], []

        def request(command, output=None, config=None):
            commands.append((command, output, copy.deepcopy(config)))
            if command == "stop":
                state["cancelled" if output == probe.ABSENT else "retired"] = True
            return status(**state)

        def wait(until, check):
            deadlines.append(until)
            if len(deadlines) == 1:
                pending = status()
                pending["groups"][0]["script_generation"] = 0
                self.assertIsNone(check(pending), "Active/audio Live cannot substitute for script readiness")
                pending["groups"][0]["audio"]["failure"] = "actual actor failure"
                with self.assertRaisesRegex(RuntimeError, "source/audio failure"):
                    check(pending)
            return check(status(**state))

        root = {"generation": {"scope": copy.deepcopy(SCOPE)}, "scope_fd": 201,
                "pidfd": 101, "path": mock.Mock()}
        root["path"].exists.return_value = False
        owner.request, owner.await_state = mock.Mock(side_effect=request), mock.Mock(side_effect=wait)
        owner.scope_pin, owner.pin_script = mock.Mock(return_value=root), mock.Mock(return_value=({}, 102, {}))
        owner.guard_live, owner.observe = mock.Mock(), mock.Mock()
        with mock.patch.object(probe.time, "monotonic", return_value=100.), \
                mock.patch.object(probe.select, "select", side_effect=lambda fds, *_: (fds, [], [])), \
                mock.patch.object(probe.os, "close") as close:
            owner.exercise()
        self.assertEqual([item[:2] for item in commands if item[0] != "status"],
                         [("apply", None), ("stop", probe.ABSENT), ("stop", "OWNED")])
        config = commands[0][2]
        self.assertEqual(set(config), {"version", "assignments", "manager"})
        self.assertEqual(config["version"], 10)
        self.assertEqual(config["manager"], {"shared_processes": True})
        self.assertEqual([item["output"] for item in config["assignments"]], ["OWNED", probe.ABSENT])
        self.assertEqual([item["fps"] for item in config["assignments"]], [60, 30])
        recipes = [{key: value for key, value in item.items() if key not in ("output", "fps")}
                   for item in config["assignments"]]
        self.assertEqual(recipes[0], recipes[1])
        self.assertFalse(recipes[0]["pointer"])
        self.assertNotIn("script_worker", recipes[0])
        self.assertEqual(deadlines, [115., 105., 110.])
        self.assertEqual(owner.scope_pin.call_args.args[1]["output"], "@shared:" + GROUP)
        owner.pin_script.assert_called_once_with(root)
        self.assertEqual([call.args[-1] for call in owner.observe.call_args_list], [False, True])
        self.assertEqual(owner.result["terminal_group"]["members"][1]["stage"], "CancelledUnbound")
        self.assertIsNone(owner.result["terminal_group"]["members"][1]["visual_withdrawal_receipt"])
        close.assert_called_once_with(201)

    def test_separate_terminal_facts_and_generations_cannot_be_substituted(self):
        expected = probe.identity(group())
        tickets = tuple(item["ticket"] for item in group()["members"])
        binding = {"output": "OWNED", "binding": VISUAL}
        probe.terminal(history(), expected, SCOPE, binding, tickets)
        mutations = [lambda g: g.update(source_retired_clean=None),
                     lambda g: g.update(clean_ack=False),
                     lambda g: g.update(process_exit={"kind": "exit-code", "code": 1}),
                     lambda g: g.update(scope_terminal=None),
                     lambda g: g["scope_terminal"].update(scope={**SCOPE, "inode": 3}),
                     lambda g: g.update(audio_terminal=None),
                     lambda g: g["audio_terminal"].update(actor_epoch=8),
                     lambda g: g["audio_terminal"].update(operational_fault="lost producer"),
                     lambda g: g["members"][0].update(visual_withdrawal_receipt=None),
                     lambda g: g["members"][1].update(stage="Detached")]
        for change in mutations:
            value = history()
            change(value)
            with self.subTest(value=value), self.assertRaises(RuntimeError):
                probe.terminal(value, expected, SCOPE, binding, tickets)
        stale = group()
        stale["audio"]["active_request"] = 8
        with self.assertRaises(RuntimeError):
            probe.identity(stale)
        with self.assertRaises(RuntimeError):
            probe.checked_group({**status(), "groups": []}, "OWNED", retired=expected)

    def test_undelegated_setup_refuses_before_nested_or_engine_spawn(self):
        owner = self.owner()
        owner.env = {}
        with mock.patch.object(probe.owned, "cgroup", return_value=Path("/wrong")), \
                mock.patch.object(probe.BASE_PROBE, "start_nested") as nested, \
                mock.patch.object(probe.subprocess, "check_output") as command:
            with self.assertRaisesRegex(RuntimeError, "isolated delegated fixture required"):
                owner.start_nested(Path("/private/runtime"))
        nested.assert_not_called()
        command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
