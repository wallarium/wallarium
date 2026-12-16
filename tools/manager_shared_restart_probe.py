#!/usr/bin/python3
"""Isolated Shared restart probe (decisions `groups/shared-process-failure-group-error`, `groups/unified-restart-backoff-policy`, `groups/first-frame-failure-blocks-recovery`, `groups/user-stop-cancels-recovery`, `groups/recover-shared-whole-group`, `groups/start-apply-allowed-on-last-error`, `groups/status-restart-field-v1`): a real delegated user unit.

Runs this build's manager as the probe unit of `manager_unit` (release launcher
grammar, Delegate=yes/DelegateSubgroup=manager, private HOME, XDG and runtime
directory, a headless KWin with two outputs). The installed service, its Store,
its intent and the user's compositor are never touched.

The group root is crashed with SIGKILL by its exact PID, read from this probe's
own manager and checked to sit in this probe's unit cgroup. Checks:
  1. a crash is not a manager-wide error and the group comes back by itself;
  2. repeated crashes back off 1, 2, 4, 8 s and stop after five in a row with a
     visible fault (project, count, `recover`);
  3. `manager recover` starts the group again with a fresh counter;
  4. `manager stop` during the backoff cancels the pending restart.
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
from manager_unit import process, recovery_message, require, root_pid, stages, wait  # noqa: E402

OUTPUTS = ["Virtual-0", "Virtual-1"]


def restart(status):
    """The restart record of the Shared process on the outputs, or None."""
    return (process(status, OUTPUTS[0]) or {}).get("restart")


def shared_active(status):
    """Both outputs Active in one running Shared process."""
    processes = [process(status, name) for name in OUTPUTS]
    return (stages(status) == {name: "active" for name in OUTPUTS}
            and all(row and row["kind"] == "shared" for row in processes)
            and len({row["id"] for row in processes}) == 1
            and root_pid(status, OUTPUTS[0]) is not None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    manager_unit.add_arguments(parser)
    options = parser.parse_args()

    with manager_unit.Unit(options, f"wlr-shared-restart-probe-{os.getpid()}") as unit:
        def step(name, **facts):
            unit.record("steps", {"step": name} | facts)

        def active():
            status = unit.status()
            return status if shared_active(status) else None

        def kill_root():
            pid = root_pid(unit.status(), OUTPUTS[0])
            require(pid is not None, "no running Shared process to crash")
            # Only this probe's own process: it lives inside this probe's unit.
            os.kill(unit.own(pid), signal.SIGKILL)
            return pid, time.monotonic()

        def restarted(old_pid):
            status = active()
            return status if status and root_pid(status, OUTPUTS[0]) != old_pid else None

        try:
            unit.start()
            wait(unit.status, 30, "manager status")
            unit.apply(manager_unit.desired(options.project, OUTPUTS))
            wait(active, options.active_timeout, "Shared process Active on both outputs")
            step("active")

            # 1-2. Crash until the limit; each restart waits at least its backoff.
            for failure, delay in [(1, 1), (2, 2), (3, 4), (4, 8)]:
                pid, killed = kill_root()
                wait(unit.status, 10, "status after crash", interval=0.1)
                status = wait(lambda: restarted(pid), options.active_timeout,
                              f"automatic restart after failure {failure}", interval=0.1)
                elapsed = time.monotonic() - killed
                step("restarted", failure=failure, seconds=round(elapsed, 2),
                     last_error=status["last_error"], restart=restart(status))
                require(status["last_error"] is None, "crash became a manager-wide error")
                require(elapsed >= delay, f"restart {failure} came before its {delay} s backoff")
                require((restart(status) or {}).get("failures") == failure,
                        f"failure count {restart(status)}")
            kill_root()

            def exhausted():
                status = unit.status()
                record = restart(status)
                return status if record and record["state"] == "exhausted" else None
            status = wait(exhausted, 30, "restart limit")
            faults = {name: recovery_message(status, name) for name in OUTPUTS}
            step("exhausted", restart=restart(status), recovery=faults, stages=stages(status))
            require(restart(status)["failures"] == 5, "five failures in a row")
            require(all(fault and "manager recover" in fault for fault in faults.values()),
                    "fault names its action")
            require(stages(status) == {name: "recovery-required" for name in OUTPUTS},
                    "outputs need recovery")
            time.sleep(10)
            require(root_pid(unit.status(), OUTPUTS[0]) is None,
                    "a Shared process was started after the limit")

            # 3. recover: a fresh start with a fresh counter.
            recover = unit.cli("recover")
            require(recover.returncode == 0, f"recover failed: {recover.stderr}")
            status = wait(active, options.active_timeout, "Active after recover")
            step("recovered", restart=restart(status), last_error=status["last_error"])
            require(restart(status) is None, "recover keeps the old counter")

            # 4. stop during the backoff cancels the restart.
            kill_root()

            def waiting():
                status = unit.status()
                record = restart(status)
                return status if (root_pid(status, OUTPUTS[0]) is None and record
                                  and record["state"] == "waiting") else None
            wait(waiting, 30, "backoff after a crash", interval=0.1)
            stop = unit.cli("stop")
            require(stop.returncode == 0, f"stop failed: {stop.stderr}")
            time.sleep(5)
            status = unit.status()
            running = root_pid(status, OUTPUTS[0]) is not None
            step("stopped", running=running, restart=restart(status),
                 last_error=status["last_error"], stop_stderr=stop.stderr.strip())
            require(not running, "stop did not cancel the pending restart")
            require(restart(status) is None and status["last_error"] is None,
                    "a user stop is shown as a fault")
            print(json.dumps({"ok": True, "unit": unit.name}))
        except SystemExit:
            # Leave the evidence next to the report before tearing the unit down.
            unit.report["last_status"] = unit.status()
            raise


if __name__ == "__main__":
    main()
