#!/usr/bin/python3
"""Isolated probe of the release unit restart policy (decision `manager/release-unit-restart-policy`).

Runs this build's manager as a transient `systemd --user` service named
`wlr-restart-probe-<pid>` with the restart and start-limit properties of
`dist/systemd/wallarium.service`, the standard launcher grammar,
Delegate=yes/DelegateSubgroup=manager, a private HOME and XDG_RUNTIME_DIR and a
headless KWin (`--virtual`, two outputs) as its Wayland display. The installed
service, its Store, its runtime link and the user's compositor are never
touched; signals go only to the MainPID of this probe's own unit.

Scenarios (a Shared group on both virtual outputs):
  a. SIGTERM from a foreign process to the manager: the unit restarts.
  c. SIGKILL of the manager: the unit restarts and recovers the dirty Store.
  b. `systemctl --user stop`: ExecStop succeeds, no restart, Result=success.
  d. SIGKILL five times in a row: the unit ends failed with start-limit-hit.
"""
import argparse
import json
import os
from pathlib import Path
import signal
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import manager_unit  # noqa: E402
from manager_unit import ROOT, require, run, service_recovery, stages, wait  # noqa: E402

UNIT_FILE = ROOT / "dist/systemd/wallarium.service"
# Release properties carried over to the transient probe unit. Exec* point at
# the probe's own launcher; ordering and session binding stay out of it.
UNIT_KEYS = ("StartLimitIntervalSec", "StartLimitBurst")
SERVICE_KEYS = ("Type", "KillMode", "Delegate", "DelegateSubgroup", "TimeoutStartSec",
                "TimeoutStopSec", "UMask", "Restart", "RestartSec", "RestartPreventExitStatus")


def release_properties(text):
    """`-p` properties of the release unit for a transient service."""
    # Not an INI file: a unit may name a key more than once (`ConditionEnvironment=`).
    settings, section = {}, None
    for line in text.splitlines():
        if line.startswith("["):
            section = line.strip("[]")
        elif "=" in line and not line.startswith(("#", ";")):
            key, value = line.split("=", 1)
            settings.setdefault((section, key), []).append(value)

    def single(section, key):
        values = settings.get((section, key), [])
        require(len(values) == 1, f"release unit has {len(values)} values of [{section}] {key}")
        return values[0]

    properties = [(key, single(section, key))
                  for section, keys in (("Unit", UNIT_KEYS), ("Service", SERVICE_KEYS)) for key in keys]
    for action, verb in (("ExecStart", "serve"), ("ExecStop", "stop")):
        require(single("Service", action).endswith(f" {verb}"),
                f"release unit {action} is not the launcher contract")
    # The manager restores its saved intent at serve (decisions `manager/serve-starts-saved-intent`, `manager/service-contract-no-execstartpost`).
    require(("Service", "ExecStartPost") not in settings, "release unit has an ExecStartPost")
    return properties


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    manager_unit.add_arguments(parser)
    options = parser.parse_args()
    properties = release_properties(UNIT_FILE.read_text())
    outputs = ["Virtual-0", "Virtual-1"]
    both_active = {o: "active" for o in outputs}
    keys = ("LoadState", "ActiveState", "SubState", "Result", "MainPID", "NRestarts",
            "ExecMainStatus")

    with manager_unit.Unit(options, f"wlr-restart-probe-{os.getpid()}") as unit:
        unit.report["properties"] = dict(properties)
        began = time.time()

        def own_pid():
            """MainPID of this probe's unit, checked to live in that unit's cgroup."""
            pid = int(unit.show("MainPID").get("MainPID", "0"))
            require(pid > 0, f"{unit.name} has no MainPID")
            return unit.own(pid)

        def active(pid_other_than=None):
            shown = unit.show(*keys)
            pid = int(shown.get("MainPID", "0"))
            if shown.get("ActiveState") != "active" or pid == 0 or pid == pid_other_than:
                return None
            current = unit.status()
            if stages(current) != both_active:
                return None
            return shown | {"service_recovery": service_recovery(current)}

        def crash(name, signum, restarts):
            pid = own_pid()
            killed = time.monotonic()
            if signum == signal.SIGTERM:
                # A foreign sender: neither systemd, nor the parent, nor the kernel.
                run("/usr/bin/kill", "-TERM", str(pid))
            else:
                os.kill(pid, signum)
            after = wait(lambda: active(pid), options.active_timeout,
                         f"{name}: unit restarted with the group Active")
            recovery = after.pop("service_recovery")
            unit.record("scenarios", {
                "scenario": name, "killed_pid": pid, "new_pid": int(after["MainPID"]),
                "seconds": round(time.monotonic() - killed, 2), "unit": after,
                "automatic_supported": recovery.get("automatic_supported"),
                "previous_scope_extinct": recovery.get("previous_scope_extinct")})
            require(int(after["NRestarts"]) == restarts, f"{name}: NRestarts {after['NRestarts']}")
            require(recovery.get("automatic_supported") is True,
                    f"{name}: service recovery unsupported: {recovery.get('unsupported_reason')}")

        # The first start gets the intent through apply; every later start,
        # restarts included, serves the saved intent.
        unit.start(properties)
        wait(unit.status, 30, "manager status")
        unit.apply(manager_unit.desired(options.project, outputs))
        first = wait(active, options.active_timeout, "first start with the group Active")
        recovery = first.pop("service_recovery")
        unit.record("scenarios", {
            "scenario": "start", "unit": first,
            "automatic_supported": recovery.get("automatic_supported"),
            "unsupported_reason": recovery.get("unsupported_reason")})
        require(recovery.get("automatic_supported") is True,
                f"Restart policy not admitted: {recovery.get('unsupported_reason')}")

        crash("a-foreign-sigterm", signal.SIGTERM, 1)
        crash("c-sigkill", signal.SIGKILL, 2)

        pid = own_pid()
        stopped = run("systemctl", "--user", "stop", unit.name, check=False)
        right_after = unit.show(*keys)
        time.sleep(8)  # four RestartSec periods: a restart would have come
        later = unit.show(*keys)
        unit.record("scenarios", {
            "scenario": "b-systemctl-stop", "pid": pid, "systemctl_stop": stopped.returncode,
            "right_after": right_after, "after_8s": later})
        require(stopped.returncode == 0, f"systemctl stop failed: {stopped.stderr}")
        # A failed stop keeps the transient unit loaded as failed; a collected
        # unit (not-found) or inactive with Result=success is a clean stop.
        require(right_after.get("ActiveState") == "inactive"
                and right_after.get("Result", "success") == "success",
                f"stop did not end cleanly: {right_after}")
        require(later.get("ActiveState") == "inactive", f"unit came back: {later}")
        require(not Path(f"/proc/{pid}").exists(), "manager outlived the stop")

        unit.start(properties)
        wait(active, options.active_timeout, "start before the crash loop")
        kills = []
        for attempt in range(1, 6):
            pid = own_pid()
            os.kill(pid, signal.SIGKILL)
            kills.append({"attempt": attempt, "pid": pid,
                          "at": round(time.time() - began, 2)})
            if attempt < 5:
                # Each crash hits a fully started service (intent restored,
                # group Active): `status` alone also answers offline, so it
                # would not tell a started manager from one still starting.
                wait(lambda previous=pid: active(previous), options.active_timeout,
                     f"restart after crash {attempt}")

        def given_up():
            shown = unit.show(*keys)
            return shown if shown.get("ActiveState") == "failed" else None
        final = wait(given_up, 30, "unit failed after the crash loop")
        time.sleep(4)
        final_later = unit.show(*keys)
        unit.record("scenarios", {"scenario": "d-crash-loop", "kills": kills, "unit": final,
                                  "after_4s": final_later})
        require(final.get("Result") == "start-limit-hit", f"result {final.get('Result')}")
        require(final_later.get("ActiveState") == "failed", "unit left failed state")
        print(json.dumps({"ok": True, "unit": unit.name}))


if __name__ == "__main__":
    main()
