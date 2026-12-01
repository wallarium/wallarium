#!/usr/bin/python3
"""One production Scene root loss; dry-run default, sole operator appointment."""
import argparse
import copy
import hashlib
import json
import os
from pathlib import Path
import re
import select
import signal
import subprocess
import sys
import time

import manager_probe as base

safe = base.safe
_BASE_PROTECTED = base.protected_snapshot
PROTECTED_BINDING = None  # Fresh operator-owned reference, never PID authority.


def require(value, message):
    if not value:
        raise RuntimeError(message)


def protected_snapshot(path):
    result = _BASE_PROTECTED(path)  # Preserve every original protected-root guard.
    binding = base.read_json(PROTECTED_BINDING)
    require(binding.get("status") == "FRESH_OPERATOR_BOUND"
            and binding.get("state_path") == str(path)
            and binding.get("state_sha256") == safe.fingerprint(path),
            "full protected binding missing/stale")
    state = base.read_json(path)
    require(isinstance(state.get("manager"), dict), "protected manager record required")
    roots = [state["manager"], *state["rust_processes"]]
    root_pids = {item["pid"] for item in roots}
    require(len(root_pids) == 3, "protected manager and roots must be distinct")
    observed = safe.descendants(root_pids)
    records = binding["processes"]
    require(set(records) == set(map(str, root_pids | set(observed))),
            "fresh full protected topology changed")
    for saved in roots:
        require(all(records[str(saved["pid"])][key] == saved[key]
                    for key in ("pid", "starttime", "exe", "cwd", "argv", "env")),
                "saved protected root binding changed")
    for key, saved in records.items():
        pid = int(key)
        current = base.trial.snapshot(pid)
        require(current == saved, "protected argv/env/start/exe/cwd changed")
        require(safe.identity(pid)["ppid"] == binding["parents"][key], "protected ancestry changed")
        executable = base.trial.file_identity(Path("/proc") / key / "exe")
        require(list(executable) == binding["executables"][key], "protected ELF changed")
        result[key] = {**safe.identity(pid), "executable_identity": executable,
                       "snapshot_sha256": hashlib.sha256(
                           json.dumps(current, sort_keys=True).encode()).hexdigest()}
    return result  # Base.run installs this FULL child denylist before owned work.


def row(status, name):
    matches = [item for item in status["outputs"] if item["output"] == name]
    require(len(matches) == 1, "expected exactly one owned output")
    return matches[0]


def generation(status, output):
    owned = status["owned_recovery"]
    require(owned["policy"] == "delegated-v1" and not owned.get("unsupported_reason"),
            "production delegation not qualified")
    matches = [item for item in owned["generations"]
               if item["output"] == output["output"]
               and item["request"] == output["worker"]["request"]]
    require(len(matches) == 1, "exact worker generation missing")
    item = matches[0]
    scope = item["scope"]
    # A worker root scope holds its root; a Web browser scope does not.
    require(isinstance(scope, dict)
            and set(scope) == {"epoch", "name", "device", "inode", "holds_root"}
            and scope["holds_root"] is True
            and re.fullmatch(r"[0-9a-f]{32}", scope["epoch"])
            and re.fullmatch(r"worker-" + str(item["request"]) + r"-[0-9a-f]{16}", scope["name"])
            and item["root_created"] is True and item["root_reaped"] is False
            and item["closed"] is False and item["launch_pending"] is False,
            "generation is not an open exact root scope")
    return copy.deepcopy(item)


def history(status, name, old):
    episodes = [item for item in status["owned_recovery"]["episodes"] if item["output"] == name]
    require(len(episodes) <= 1, "duplicate recovery episodes")
    if not episodes:
        return None
    episode = episodes[0]
    require(episode["intent"] == old["intent"] and not episode.get("blocker")
            and episode["phase"] in ("retiring", "backoff", "monitoring")
            and episode["failed_attempts"] in (0, 1), "unexpected recovery episode")
    receipts = episode["history"]
    if not receipts:
        return None
    require(len(receipts) == 1 and episode["durable"] is True,
            "single durable ScopeExtinct receipt required")
    receipt = receipts[0]
    require(receipt["kind"] == "scope-extinct" and receipt["output"] == name
            and receipt["request"] == old["request"] and receipt["scope"] == old["scope"]
            and receipt["root_created"] is True and receipt["clean_receipt"] in (None, False)
            and receipt["root_exit"] == {"kind": "signal", "signal": int(signal.SIGKILL),
                                         "core_dumped": False}
            and receipt["orphan_wait"] == "not-claimed" and bool(receipt["failure"]),
            "ScopeExtinct does not prove this injected root's retirement")
    return receipt


def parse_recovery_diagnostic(message, field):
    require(isinstance(message, str), f"{field} must be a JSON string")
    try:
        diagnostic = json.loads(message)
    except json.JSONDecodeError as error:
        raise RuntimeError(f"{field} contains invalid JSON: {error}") from error
    require(isinstance(diagnostic, dict), f"{field} must contain a JSON object")
    return diagnostic


def cgroup(pid):
    values = [line[3:] for line in base.trial.bounded_read(
        Path("/proc") / str(pid) / "cgroup").decode().splitlines() if line.startswith("0::")]
    require(len(values) == 1 and values[0].startswith("/")
            and ".." not in Path(values[0]).parts, "unified cgroup identity missing")
    return Path(values[0])


class OwnedRecoveryProbe(base.Probe):
    def __init__(self, *args):
        super().__init__(*args)
        binding = base.read_json(PROTECTED_BINDING)
        require(binding.get("probe_sha256") == safe.fingerprint(Path(__file__))
                and binding.get("engine_sha256") == self.data["engine"]["sha256"],
                "operator must bind this exact probe and final engine")
        self.injected = False
        self.result.update(recipe_sha256=safe.fingerprint(Path(__file__)),
                           claim="one active Scene root loss; preserved waiting intent, not healthy neighbor")

    def start_manager(self):
        # Same direct Child/pidfd/ELF/peer primitives.
        with (self.args.output / "manager.log").open("wb") as log:
            self.manager = subprocess.Popen(
                [str(self.data["engine"]["path"]), "manager", "serve", "--state-dir", str(self.state)],
                env=self.env,
                stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
        self.children.append(self.manager)
        safe.registry_update(children=self.children)
        record = safe.identity(self.manager.pid)
        pinned = safe.pin_discovered(record, lambda now: now["ppid"] == os.getpid())
        require(pinned is not None, "could not pin newly spawned delegated manager")
        self.manager_pin = (record, pinned[0])
        require(safe.fingerprint(Path("/proc") / str(record["pid"]) / "exe")
                == self.data["engine"]["sha256"], "actual manager ELF mismatch")
        until = min(self.deadline, time.monotonic() + 5)
        while time.monotonic() < until:
            self.tick()
            if (self.state / "manager.sock").exists():
                status = self.request("status")  # Original SO_PEERCRED/live fences.
                require(status["owned_recovery"]["policy"] == "delegated-v1",
                        "delegated-v1 unsupported; no injection")
                return
            time.sleep(.02)
        raise TimeoutError("manager5s startup deadline")

    def scope_pin(self, status, output):
        item = generation(status, output)
        record, fd = self.pin_worker(output)
        manager_group = cgroup(self.manager_pin[0]["pid"])
        require(manager_group.name == "manager" and manager_group.parent.name.endswith(".service"),
                "manager is not in its delegated service subgroup")
        expected = manager_group.parent / item["scope"]["name"]
        require(cgroup(record["pid"]) == expected, "root not in its exact generation scope")
        path = Path("/sys/fs/cgroup") / str(expected).lstrip("/")
        held = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            stat = os.fstat(held)
            require((stat.st_dev, stat.st_ino) == (item["scope"]["device"], item["scope"]["inode"]),
                    "generation scope device/inode changed")
            snapshot = base.trial.snapshot(record["pid"])
            require(snapshot["starttime"] == record["starttime"] and base.live(record, fd),
                    "root changed across generation pin")
            self.event("generation-pin", generation=item, root=record,
                       argv_sha256=hashlib.sha256(json.dumps(snapshot["argv"]).encode()).hexdigest(),
                       snapshot_sha256=hashlib.sha256(json.dumps(snapshot, sort_keys=True).encode()).hexdigest())
            return {"generation": item, "record": record, "pidfd": fd, "scope_fd": held,
                    "path": path, "snapshot": snapshot}
        except BaseException:
            os.close(held)
            raise

    def require_scope_live(self, pin):
        record, fd = pin["record"], pin["pidfd"]
        require(base.live(record, fd) and base.trial.snapshot(record["pid"]) == pin["snapshot"],
                "owned root argv/env/lifetime changed")
        scope = pin["generation"]["scope"]
        stat = os.fstat(pin["scope_fd"])
        current = pin["path"].stat(follow_symlinks=False)
        require((stat.st_dev, stat.st_ino) == (current.st_dev, current.st_ino)
                == (scope["device"], scope["inode"]), "held scope identity changed")
        expected = Path("/") / pin["path"].relative_to("/sys/fs/cgroup")
        require(cgroup(record["pid"]) == expected, "owned root scope membership changed")

    def kill_one(self, active, waiting):
        self.tick()
        require(not self.injected, "only ONE unexpected root SIGKILL permitted")
        require(active["record"]["pid"] not in safe.PROTECTED
                and active["record"]["pid"] not in (self.manager_pin[0]["pid"], waiting["record"]["pid"]),
                "protected/manager/waiting root is not the injection target")
        self.require_scope_live(active)
        self.require_scope_live(waiting)
        key = (active["record"]["pid"], active["generation"]["request"])
        require(self.worker_pins.get(key) == (active["record"], active["pidfd"]),
                "injection pidfd is not the originally pinned owned root")
        info = base.trial.bounded_read(Path("/proc/self/fdinfo") / str(active["pidfd"])).decode()
        require([line.split()[1] for line in info.splitlines() if line.startswith("Pid:")]
                == [str(active["record"]["pid"])], "pidfd kernel target changed")
        require(safe.fingerprint(Path("/proc") / str(active["record"]["pid"]) / "exe")
                == self.data["engine"]["sha256"], "injection target ELF changed")
        self.injected = True  # Never retry even if the signal syscall fails.
        self.event("one-owned-root-SIGKILL", identity=active["record"],
                   generation=active["generation"], observation="before syscall")
        signal.pidfd_send_signal(active["pidfd"], signal.SIGKILL)

    def check_waiting(self, status, absent, waiting_row, waiting_pin):
        # Original global durability/quarantine guards and strict absent row.
        waiting = base.output_row(status, absent)
        require(waiting == waiting_row, "exact waiting intent/worker/confirmation changed")
        require(generation(status, waiting) == waiting_pin["generation"], "waiting scope/intent changed")
        self.require_scope_live(waiting_pin)
        require(not safe.descendants([waiting_pin["record"]["pid"]]), "waiting worker started a backend")
        require({item["output"] for item in status["outputs"]} == {self.output, absent},
                "unexpected output intent")
        generations = status["owned_recovery"]["generations"]
        require(len(generations) <= 2 and all(item["output"] in (self.output, absent)
                                           for item in generations), "unexpected generation owner")

    def observe(self, status, absent, waiting_row, waiting_pin, active_before, old):
        self.check_waiting(status, absent, waiting_row, waiting_pin)
        current = row(status, self.output)
        require(current["desired"] == active_before["desired"] and current["enabled"] is True
                and current["confirmed"] == active_before["confirmed"], "enabled desired/confirmed changed")
        require(not any(item["output"] != self.output for item in status["owned_recovery"]["episodes"]),
                "another output entered recovery")
        receipt = history(status, self.output, old["generation"])
        if receipt is None:
            require(not current.get("last_failure") and not current.get("recovery"),
                    "untyped intermediate failure; qualification refused")
            return None
        failure = parse_recovery_diagnostic(current.get("last_failure"), "status diagnostics last_failure")
        require(failure == {"episode": "unclean-scope-extinction", "failures": 1, "receipts": [receipt]},
                "retained failure history changed")
        persisted = base.read_json(self.state / "manager.json")
        require(isinstance(persisted, dict) and isinstance(persisted.get("failures"), dict),
                "Store failures must be an object")
        saved = persisted["failures"].get(self.output)
        field = f"Store failures[{self.output!r}]"
        require(isinstance(saved, dict), f"{field} must be a Problem object")
        require(saved.get("code") == "process-exited", f"{field}.code must be process-exited")
        require(parse_recovery_diagnostic(saved.get("message"), f"{field}.message") == failure,
                "ScopeExtinct history not present in durable Store")
        require(self.result.get("recovery_history", failure) == failure, "first recovery history changed")
        self.result["recovery_history"] = copy.deepcopy(failure)
        require(select.select([old["pidfd"]], [], [], 0)[0] and not old["path"].exists(),
                "ScopeExtinct preceded actual old pidfd exit/scope removal")
        require(not any(item["request"] == old["generation"]["request"]
                        for item in status["owned_recovery"]["generations"]), "old generation still held")
        if current["stage"] != base.ACTIVE:
            return None
        base.require_active(current, self.data["scene_project"])
        require(current["worker"]["pid"] != old["record"]["pid"]
                and current["worker"]["request"] > old["generation"]["request"],
                "automatic replacement identity did not advance")
        return current

    def exercise(self):
        absent = "wlr-owned-absent-" + str(os.getpid())
        require(absent not in self.result["nested_outputs"], "absent output unexpectedly exists")
        pins = []
        try:
            self.apply(absent, self.data["scene_project"])
            waiting = self.wait(absent, lambda item: item["stage"] == "waiting-for-output"
                                and item["worker"]["preflight"] == "scene CPU content validated; renderer not started")
            require(waiting["confirmed"] is None and waiting["enabled"] is True
                    and all(waiting["worker"][key] == "not-started" for key in ("source", "renderer")),
                    "absent Scene started/confirmed a backend")
            self.apply(self.output, self.data["scene_project"])
            active = self.wait(self.output, lambda item: item["stage"] == base.ACTIVE)
            base.require_active(active, self.data["scene_project"])
            status = self.request("status")
            waiting_pin = self.scope_pin(status, waiting); pins.append(waiting_pin)
            self.waiting_control = (absent, waiting, waiting_pin)
            old = self.scope_pin(status, active); pins.append(old)
            self.observe(status, absent, waiting, waiting_pin, active, old)
            self.kill_one(old, waiting_pin)
            until = min(self.deadline, time.monotonic() + 30)
            replacement = None
            while time.monotonic() < until:
                replacement = self.observe(self.request("status"), absent, waiting, waiting_pin, active, old)
                if replacement is not None:
                    require(time.monotonic() < until, "replacement observed after fixed observation deadline")
                    break
                time.sleep(.05)
            require(replacement is not None, "no automatic replacement within original probe budget")
            status = self.request("status")
            current = self.observe(status, absent, waiting, waiting_pin, active, old)
            require(current is not None and current["worker"] == replacement["worker"],
                    "replacement changed before exact scope pin")
            new_pin = self.scope_pin(status, current); pins.append(new_pin)
            require(new_pin["generation"]["intent"] == old["generation"]["intent"]
                    and new_pin["generation"]["scope"] != old["generation"]["scope"],
                    "replacement changed intent/reused extinct scope")
            self.result["replacement_observed_monotonic"] = time.monotonic()
            self.result["timing_claim"] = "coarse polling; no exact >=1s native lower-bound claimed"
            # Dedicated observer preserves typed history; generic output_row stays strict.
            self.current_stop_pin = new_pin
            self.request("stop", self.output)
            stopped = self.wait_retired(self.output, replacement["confirmed"])
            self.request("stop", absent)
            absent_stopped = self.wait(absent, lambda item: item["stage"] == "stopped"
                                       and bool(select.select([waiting_pin["pidfd"]], [], [], 0)[0])
                                       and not waiting_pin["path"].exists(), 10)
            base.require_stopped(absent_stopped, None)
            base.require_stopped(stopped, replacement["confirmed"])
            self.result["scope"] = "automatic replacement + preserved waiting intent; not healthy neighbor"
        finally:
            for pin in pins:
                os.close(pin["scope_fd"])

    def wait_retired(self, output, confirmed):
        until = min(self.deadline, time.monotonic() + 10)
        while time.monotonic() < until:
            status = self.request("status")
            self.check_waiting(status, *self.waiting_control)
            current = row(status, output)
            if current["stage"] == "stopped":
                base.require_stopped(current, confirmed)
                failure = parse_recovery_diagnostic(current.get("last_failure"), "status diagnostics last_failure")
                require(failure == self.result["recovery_history"] and not current.get("recovery"),
                        "Stop lost retained history or has unconfirmed recovery")
                pin = self.current_stop_pin
                if (select.select([pin["pidfd"]], [], [], 0)[0] and not pin["path"].exists()
                        and not any(item["output"] == output for item in status["owned_recovery"]["generations"])):
                    return current
            time.sleep(.05)
        raise TimeoutError("normal Stop10s retirement deadline")


def main():
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--protected-binding", type=Path, required=True)
    private, remaining = parser.parse_known_args()
    global PROTECTED_BINDING
    PROTECTED_BINDING = base.absolute(str(private.protected_binding))
    # Process-local dispatch only; installed/shared files are never changed.
    base.protected_snapshot = protected_snapshot
    base.Probe = OwnedRecoveryProbe
    sys.argv = [sys.argv[0], *remaining]
    return base.main()


if __name__ == "__main__":
    sys.exit(main())
