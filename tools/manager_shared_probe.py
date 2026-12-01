#!/usr/bin/python3
"""One owned single-output Shared trial; fresh operator binding, no fallback."""
import argparse
import copy
import json
import os
from pathlib import Path
import re
import select
import stat
import struct
import subprocess
import sys
import time

import manager_owned_recovery_probe as owned
from audio_daily_video_session_probe import defaults

base, safe = owned.base, owned.safe
BASE_PROBE = base.Probe
require = owned.require
BINDING = None
ABSENT = "absent-shared-control"


def protected_snapshot(path):
    result = owned.protected_snapshot(path)
    binding = base.read_json(BINDING)
    require(defaults(dict(os.environ)) == binding["audio_defaults"], "protected audio defaults changed")
    require(all(safe.fingerprint(Path(path)) == digest
                for path, digest in binding["settings_sha256"].items()), "protected settings changed")
    return result


def member(group, output):
    matches = [item for item in group["members"] if item["output"] == output]
    require(len(matches) == 1, "missing/ambiguous shared member")
    return matches[0]


def checked_group(status, output, retired=None):
    # Retain all original global/output durability, owner, failure and quarantine guards.
    for row in status["outputs"]:
        base.output_row(status, row["output"])
    require(status.get("ok") is True and status.get("durability_unknown") is False
            and status.get("unconfirmed_previous_owner") is False and not status.get("last_error")
            and not status.get("quarantine"), "unqualified manager status")
    groups = status.get("group_history" if retired is not None else "groups", [])
    outputs = sorted((output, ABSENT))
    matches = [item for item in groups
               if sorted(row["output"] for row in item["members"]) == outputs
               and (retired is None or (item["id"], item["generation"])
                    == (retired["id"], retired["generation"]))]
    require(len(matches) == 1, "exact shared group/terminal history missing")
    group = matches[0]
    require(not group.get("error") and not group.get("script_restarting")
            and not group.get("degraded"), "shared source failure/restart/degradation")
    return group


def identity(group):
    audio = group.get("audio") or {}
    require(group["prepared_source_profile"] is True and group["script_generation"] > 0
            and audio.get("phase") == "Live" and not audio.get("failure")
            and audio.get("active_request") == group["generation"]
            and audio.get("actor_epoch") == group["generation"], "shared source/audio not live")
    return {key: copy.deepcopy(group[key]) for key in ("id", "generation", "pid", "script_generation")} | {
        "actor_epoch": audio["actor_epoch"], "no_sources": audio["no_sources"]}


def terminal(group, expected, scope, binding, tickets):
    require(group.get("historical") is True and group.get("completion") == "clean-retirement"
            and all(group[key] == expected[key] for key in ("id", "generation", "pid", "script_generation"))
            and group.get("source_retired_clean") is True and group.get("clean_ack") is True
            and group.get("process_exit") == {"kind": "exit-code", "code": 0},
            "missing exact source/clean ACK/root exit terminal facts")
    real, absent = member(group, binding["output"]), member(group, ABSENT)
    receipt = real.get("visual_withdrawal_receipt") or {}
    request = receipt.get("request") or {}
    require(real["ticket"] == tickets[0] and absent["ticket"] == tickets[1]
            and real["stage"] == "Detached" and absent["stage"] == "CancelledUnbound"
            and absent.get("visual_withdrawal_receipt") is None
            and request.get("nonce", 0) > 0 and request.get("expected") == binding["binding"]
            and receipt.get("binding") == binding["binding"], "missing/mismatched visual retirement receipt")
    scope_receipt = group.get("scope_terminal") or {}
    require(scope_receipt.get("kind") == "clean-scope-retired"
            and scope_receipt.get("request") == expected["generation"]
            and scope_receipt.get("output") == "@shared:" + expected["id"]
            and scope_receipt.get("scope") == scope and scope_receipt.get("clean_receipt") is True
            and scope_receipt.get("root_exit") == group["process_exit"], "missing exact scope retirement fact")
    audio = group.get("audio_terminal") or {}
    require(group.get("audio_started") is True and audio.get("kind") == "actor-joined"
            and audio.get("request") == expected["generation"]
            and audio.get("actor_epoch") == expected["actor_epoch"]
            and audio.get("operational_fault") is None, "missing exact audio actor join fact")


class SharedProbe(owned.OwnedRecoveryProbe):
    def __init__(self, *args):
        # Reuse base supervisor/cleanup, not the root-loss scenario constructor.
        BASE_PROBE.__init__(self, *args)
        self.binding = base.read_json(BINDING)
        require(self.binding.get("status") == "FRESH_OPERATOR_BOUND"
                and self.binding.get("adapter_sha256") == safe.fingerprint(Path(__file__))
                and self.binding.get("engine_sha256") == self.data["engine"]["sha256"],
                "REFUSE_RUN: final adapter/engine binding pending/stale")
        modules = (base, owned, safe, base.trial, sys.modules[defaults.__module__])
        require(set(self.binding["imports"]) == {str(Path(module.__file__).resolve()) for module in modules},
                "exact adapter import set required")
        for path, digest in self.binding["imports"].items():
            require(safe.fingerprint(Path(path)) == digest, "adapter import pin changed")
        require(bool(self.binding["settings_sha256"]), "protected settings pins required")
        script = self.binding["script_role"]
        require(safe.fingerprint(Path(script["path"])) == script["sha256"], "script role pin changed")
        self.result.update(adapter_sha256=safe.fingerprint(Path(__file__)),
                           claim="one actual output plus unbound absent cancellation; NOT two-active/FPS/scanout proof")

    def start_nested(self, runtime):
        # No engine or nested launch until the existing operator-owned unit is proven.
        unit = self.binding["unit"]
        require(owned.cgroup(os.getpid()) == Path(unit["control_group"]) / "manager",
                "isolated delegated fixture required; no standalone fallback")
        properties = "InvocationID,ControlGroup,ActiveState,Delegate,DelegateSubgroup,Transient,ExecStart"
        raw = subprocess.check_output(["systemctl", "--user", "show", unit["name"],
                                       "--property=" + properties], env=self.env, text=True, timeout=3)
        observed = dict(line.split("=", 1) for line in raw.splitlines() if "=" in line)
        invocation = os.environ.get("INVOCATION_ID", "")
        require(re.fullmatch("[0-9a-f]{32}", invocation)
                and observed.get("InvocationID") == invocation
                and observed.get("ControlGroup") == unit["control_group"]
                and observed.get("ActiveState") == "active" and observed.get("Transient") == "yes"
                and observed.get("Delegate") == "yes" and observed.get("DelegateSubgroup") == "manager"
                and observed.get("ExecStart") == unit["exec_start"], "delegated fixture identity/capability changed")
        self.result["delegated_fixture"] = observed
        super().start_nested(runtime)
        # Generic V1 keeps its isolated /tmp cache. Only this audio fixture gets
        # a fresh artifact-owned cache; the engine still enforces its own guard.
        require(self.args.output.is_absolute(), "audio snapshot cache output must be absolute")
        cache = self.args.output / "audio-snapshot-cache"
        cache.mkdir(mode=0o700)  # Exclusive: never adopt an existing cache.
        fd = os.open(cache, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            info = os.fstat(fd)
            require(stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
                    and info.st_uid == os.getuid(), "fresh private audio snapshot cache identity/mode unavailable")
            named = cache.stat(follow_symlinks=False)
            require((named.st_dev, named.st_ino) == (info.st_dev, info.st_ino),
                    "audio snapshot cache pathname changed")
            tool = self.binding.get("filesystem_stat") or {}
            require(tool.get("path") == "/usr/bin/stat"
                    and safe.fingerprint(Path(tool["path"])) == tool.get("sha256"),
                    "pinned filesystem stat executable missing/changed")
            # The child inherits this exact held directory FD. Fixed %t emits
            # one hexadecimal filesystem magic, not filesystem names/paths.
            remaining = self.deadline - time.monotonic()
            require(remaining > 0, "audio snapshot cache exceeded original aggregate deadline")
            query = subprocess.run([tool["path"], "--file-system", "--format=%t", "--",
                                    "/proc/self/fd/" + str(fd)], pass_fds=(fd,),
                                   stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                   text=True, check=True, timeout=min(3, remaining))
            require(time.monotonic() < self.deadline,
                    "audio snapshot cache exceeded original aggregate deadline")
            require(len(query.stdout) <= 17 and re.fullmatch(r"[0-9a-fA-F]{1,16}\n?", query.stdout),
                    "held audio snapshot filesystem magic unavailable")
            magic = int(query.stdout.strip(), 16)
            require(magic not in (0x01021994, 0x858458F6),
                    "audio snapshot cache refuses tmpfs and ramfs")
            named = cache.stat(follow_symlinks=False)
            require((named.st_dev, named.st_ino, named.st_uid, stat.S_IMODE(named.st_mode))
                    == (info.st_dev, info.st_ino, info.st_uid, 0o700)
                    and stat.S_ISDIR(named.st_mode)
                    and safe.fingerprint(Path(tool["path"])) == tool["sha256"],
                    "audio snapshot cache or filesystem stat executable changed")
            self.result["audio_snapshot_cache"] = {
                "path": str(cache), "dev": info.st_dev, "ino": info.st_ino,
                "uid": info.st_uid, "mode": stat.S_IMODE(info.st_mode),
                "filesystem_magic": format(magic, "x"), "filesystem_stat": dict(tool)}
        finally:
            os.close(fd)
        self.env["XDG_CACHE_HOME"] = str(cache)

    def start_manager(self):
        self.startup_deadline = min(self.deadline, time.monotonic() + 15)
        self.write_installation(script_worker=self.binding["script_role"]["path"])
        super().start_manager()

    def config(self):
        assignments = []
        for name, fps in ((self.output, 60), (ABSENT, 30)):
            value = self.assignment(name, self.data["scene_project"])
            value.pop("web", None)  # Shared Scene recipes forbid inherited V1 Web settings.
            value.update(fps=fps, presentation_mode="source", pointer=False,
                         dependencies=self.binding["dependencies"],
                         audio=copy.deepcopy(self.binding["audio"]))
            assignments.append(value)
        # Equal wallpaper recipes let the manager plan one Shared process.
        # Each output keeps its own presentation cadence.
        return {"version": base.DESIRED_VERSION, "assignments": assignments,
                "manager": {"shared_processes": True}}

    def active(self, status, expected=None, cancelled=False):
        group = checked_group(status, self.output)
        real, absent = member(group, self.output), member(group, ABSENT)
        current = identity(group)
        require(expected is None or current == expected, "shared root/script/audio generation changed")
        require(real["stage"] == "Active" and real.get("current_binding") is not None
                and real["historical_native_gate_receipts"] > 0, "actual member lacks native activation")
        require(absent["stage"] == ("CancelledUnbound" if cancelled else "Waiting")
                and absent.get("current_binding") is None
                and absent.get("visual_withdrawal_receipt") is None
                and absent["historical_native_gate_receipts"] == 0
                and absent["enabled"] is (not cancelled), "absent member is not exact unbound control")
        for name in (self.output, ABSENT):
            row = base.output_row(status, name)
            require(row.get("worker") is None and row.get("controller_audio") is None,
                    "shared member falsely has independent owner/audio")
            desired = row.get("desired") or {}
            require(desired.get("project") == str(self.data["scene_project"]), "shared desired source changed")
        return group, current

    def await_state(self, until, check):
        while time.monotonic() < until:
            status = self.request("status")
            value = check(status)
            if time.monotonic() >= until:
                break
            if value is not None:
                return value
            time.sleep(.05)
        raise TimeoutError("shared phase original deadline expired")

    def pin_script(self, root):
        role = self.binding["script_role"]
        scripts = []
        for pid in safe.descendants([root["record"]["pid"]]):
            if safe.fingerprint(Path("/proc") / str(pid) / "exe") == role["sha256"]:
                scripts.append(pid)
        require(len(scripts) == 1, "one actual owned script process required")
        record = safe.identity(scripts[0])
        pinned = safe.pin_discovered(record, lambda now: now["pid"] in safe.descendants([root["record"]["pid"]]))
        require(pinned is not None, "script lifetime could not be pinned")
        fd, record = pinned
        self.worker_pins[(record["pid"], "script")] = (record, fd)
        snapshot = base.trial.snapshot(record["pid"])
        require(base.live(record, fd), "script lifetime ended across pin")
        self.result["script_pin"] = snapshot
        return record, fd, snapshot

    def guard_live(self, root, script):
        self.require_scope_live(root)
        record, fd, snapshot = script
        require(base.live(record, fd) and base.trial.snapshot(record["pid"]) == snapshot,
                "owned script process/argv/env changed")

    def capture_shared(self, label, expected, cancelled):
        require(safe.owned_socket_peer(Path(self.nested["NIRI_SOCKET"]), self.niri_record),
                "screenshot target is not owned nested compositor")
        path = self.args.output / (label + ".png")
        audit = {"label": label, "group_identity": expected, "visual_verdict": "NOT_REVIEWED"}
        safe.screenshot_action(self.nested, path, audit)
        until = min(self.deadline, time.monotonic() + 3)
        while not path.exists() and time.monotonic() < until:
            self.tick(); time.sleep(.02)
        with path.open("rb") as stream:
            header = stream.read(24)
        require(len(header) == 24 and header[:8] == b"\x89PNG\r\n\x1a\n" and header[12:16] == b"IHDR",
                "nested capture is not PNG")
        audit.update(sha256=safe.fingerprint(path), bytes=path.stat().st_size,
                     extent=list(struct.unpack(">II", header[16:24])))
        require(all(audit["extent"]), "empty screenshot extent")
        status = self.request("status")
        self.active(status, expected, cancelled)
        safe.save(self.args.output / (label + "-status.json"), status)
        self.result["screenshots"].append(audit)

    def observe(self, label, expected, root, script, cancelled):
        until = min(self.deadline, time.monotonic() + 3)
        self.capture_shared(label + "-start", expected, cancelled)
        while time.monotonic() < until:
            self.guard_live(root, script)
            self.active(self.request("status"), expected, cancelled)
            time.sleep(.05)
        self.guard_live(root, script)
        self.capture_shared(label + "-end", expected, cancelled)

    def exercise(self):
        require(ABSENT not in self.result["nested_outputs"] and len(self.result["nested_outputs"]) == 1,
                "one real output plus checked absent control required")
        startup = self.startup_deadline
        self.request("apply", config=self.config())  # Apply launches; never an extra Start.

        def ready(status):
            group = checked_group(status, self.output)
            real, absent = member(group, self.output), member(group, ABSENT)
            require(absent["stage"] == "Waiting" and absent.get("current_binding") is None
                    and absent.get("visual_withdrawal_receipt") is None, "absent control activated during startup")
            require(real["stage"] not in ("Failed", "Detached", "CancelledUnbound"), "actual startup failed")
            audio = group.get("audio") or {}
            require(not audio.get("failure"), "shared source/audio failure")
            require(audio.get("active_request") in (None, group["generation"])
                    and audio.get("actor_epoch") in (None, group["generation"]),
                    "shared audio generation mismatch")
            if (real["stage"] != "Active" or group["prepared_source_profile"] is not True
                    or group["script_generation"] == 0 or audio.get("phase") != "Live"):
                return None
            return self.active(status)

        group, expected = self.await_state(startup, ready)
        root_row = {"output": "@shared:" + expected["id"],
                    "worker": {"pid": group["pid"], "request": group["generation"]}}
        root = self.scope_pin(self.request("status"), root_row)
        try:
            script = self.pin_script(root)
            self.result["initial_group"] = copy.deepcopy(group)
            self.observe("before-absent-stop", expected, root, script, False)
            until = min(self.deadline, time.monotonic() + 5)
            self.request("stop", ABSENT)

            def cancelled(status):
                self.guard_live(root, script)
                group = checked_group(status, self.output)
                stage = member(group, ABSENT)["stage"]
                require(stage in ("Waiting", "Detaching", "CancelledUnbound"), "unexpected absent stop stage")
                require(member(group, self.output)["stage"] == "Active" and identity(group) == expected,
                        "actual sibling changed during absent cancellation")
                return self.active(status, expected, True) if stage == "CancelledUnbound" else None

            self.await_state(until, cancelled)
            self.observe("after-absent-stop", expected, root, script, True)
            group, _ = self.active(self.request("status"), expected, True)
            tickets = (member(group, self.output)["ticket"], member(group, ABSENT)["ticket"])
            binding = {"output": self.output, "binding": member(group, self.output)["current_binding"]}
            until = min(self.deadline, time.monotonic() + 10)
            self.request("stop", self.output)

            def retired(status):
                histories = [item for item in status.get("group_history", [])
                             if item["id"] == expected["id"]
                             and item["generation"] == expected["generation"]]
                if not histories:
                    # Global/error guards still apply while waiting for the retaining channel.
                    for name in (self.output, ABSENT):
                        base.output_row(status, name)
                    if status.get("groups"):
                        checked_group(status, self.output)
                    return None
                require(len(histories) == 1, "duplicate terminal generation")
                history = checked_group(status, self.output, retired=expected)
                terminal(history, expected, root["generation"]["scope"], binding, tickets)
                require(select.select([root["pidfd"]], [], [], 0)[0]
                        and select.select([script[1]], [], [], 0)[0], "terminal receipt precedes actual root/script exit")
                require(not root["path"].exists(), "terminal receipt precedes actual scope removal")
                return history

            self.result["terminal_group"] = self.await_state(until, retired)
            self.event("shared-native-one-output-complete", identity=expected,
                       limitation="unbound cancellation; NOT two-active detach-survivor or FPS proof")
        finally:
            os.close(root["scope_fd"])


def main():
    global BINDING
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--binding", type=Path, required=True)
    args, remaining = parser.parse_known_args()
    BINDING = args.binding.resolve(strict=True)
    binding = base.read_json(BINDING)
    require(binding.get("status") == "FRESH_OPERATOR_BOUND", "REFUSE_RUN: operator binding pending")
    owned.PROTECTED_BINDING = BINDING
    base.protected_snapshot = protected_snapshot
    base.Probe = SharedProbe
    base.RUN_SECONDS = 60  # Same supervisor/run machinery, narrower absolute aggregate.
    sys.argv = [sys.argv[0], *remaining]
    return base.main()


if __name__ == "__main__":
    sys.exit(main())
