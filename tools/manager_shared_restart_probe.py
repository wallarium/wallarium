#!/usr/bin/python3
"""Isolated Shared restart probe (decisions `groups/shared-process-failure-group-error`, `groups/unified-restart-backoff-policy`, `groups/first-frame-failure-blocks-recovery`, `groups/user-stop-cancels-recovery`, `groups/recover-shared-whole-group`, `groups/start-apply-allowed-on-last-error`, `groups/status-restart-field-v1`): a real delegated user unit.

Runs this build's manager as the probe unit of `manager_unit` (release launcher
grammar, Delegate=yes/DelegateSubgroup=manager, private HOME, XDG and runtime
directory, a headless KWin with two outputs). The installed service, its Store,
its settings and the user's compositor are never touched.

The group root is crashed with SIGKILL by its exact PID, read from this probe's
own manager and checked to sit in this probe's unit cgroup. Checks:
  1. a crash is not a manager-wide error and the group comes back by itself;
  2. repeated crashes back off 1, 2, 4, 8 s and stop after five in a row with a
     visible fault (project, count, `recover`);
  3. `manager recover` starts the group again with a fresh counter;
  4. `manager stop` during the backoff cancels the pending restart.

With --web the same steps run over a Web group (default project
fixtures/web/cadence/static, a plain page; install.json names the CEF helper of
--bin-dir and the --cef-runtime directory): while the group shows, the unit
holds exactly one browser process (wlr-cef-helper without --type=), in a
`web-*` scope of the unit; the group root lies outside every `web-*` scope and
the browser is not in or under the root's cgroup (decision
`web/browser-scope-at-registration`: a Web generation's scope holds its browser,
not its root); after the final stop no helper and no `web-*` scope is left
(decision `shared/web-groups`). The roots of Web processes are not in a
scope of their own, so two roots may share one cgroup (the manager's).

With --independent (`share_identical` off) the two outputs show in separate
processes and the wallpaper is also chosen for a third monitor, which was
unplugged before. One process is crashed: it comes back by itself after its backoff, the
process of the other output and the waiting assignment stay as they were, and
stop leaves no process. With --web each output has its own browser in its own
`web-*` scope, before and after the crash, and the waiting one has none.
"""
import argparse
import json
import os
from pathlib import Path
import signal
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
import headless_kwin  # noqa: E402
import manager_unit  # noqa: E402
from manager_unit import (process, recovery_message, require, root_pid, stages, wait,  # noqa: E402
                          worker_pid)
from cef_ab import argv_of  # noqa: E402
from cef_roles import role  # noqa: E402

OUTPUTS = ["Virtual-0", "Virtual-1"]
ABSENT = "Virtual-2"
WEB_PROJECT = manager_unit.ROOT / "fixtures/web/cadence/static"
CEF_HELPER = "wlr-cef-helper"
CGROUP_ROOT = Path("/sys/fs/cgroup")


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


def separate_active(status):
    """Both outputs Active, each in a separate process of its own."""
    processes = [process(status, name) for name in OUTPUTS]
    shown = stages(status)
    return (all(shown.get(name) == "active" for name in OUTPUTS)
            and all(row and row["kind"] == "separate" for row in processes)
            and len({row["id"] for row in processes}) == len(OUTPUTS)
            and None not in [worker_pid(status, name) for name in OUTPUTS])


def wanted(project, *, independent=False):
    """The change a run begins with."""
    if not independent:
        return manager_unit.showing(project, OUTPUTS)
    return (manager_unit.showing(project, [*OUTPUTS, ABSENT])
            | {"performance": {"share_identical": False}})


def unit_cgroups(unit):
    """Every cgroup of the unit, as a path relative to the unit's cgroup, with its PIDs."""
    root = CGROUP_ROOT / unit.show("ControlGroup")["ControlGroup"].lstrip("/")
    groups = {}
    for procs in root.rglob("cgroup.procs"):
        try:
            pids = [int(pid) for pid in procs.read_text().split()]
        except OSError:
            continue  # the group went away while it was read
        groups[procs.parent.relative_to(root)] = pids
    return groups


def browsers(groups):
    """PID -> cgroup of every browser process (wlr-cef-helper without --type=) in `groups`."""
    found = {}
    for group, pids in groups.items():
        for pid in pids:
            try:
                comm = Path(f"/proc/{pid}/comm").read_text().strip()
                if role(pid, argv_of(pid), comm) == "browser":
                    found[pid] = group
            except OSError:
                continue  # the process exited while it was read
    return found


def worker_roots(groups):
    """PIDs of the manager's worker processes (`wallarium manager worker`) in `groups`."""
    found = []
    for pids in groups.values():
        for pid in pids:
            try:
                argv = argv_of(pid)
            except OSError:
                continue
            # The manager starts its workers through a pinned /proc/PID/fd path.
            if argv[1:3] == ["manager", "worker"]:
                found.append(pid)
    return found


def web_scope(group):
    """The `web-*` scope component of a unit cgroup path, or None."""
    return next((part for part in group.parts if part.startswith("web-")), None)


def check_browsers(unit, expected, waiting=0):
    """`expected` browsers, each in its own `web-*` scope, and as many worker roots and `waiting`
    ones without a browser; the roots outside every `web-*` scope and no browser in or under a
    root's cgroup."""
    groups = unit_cgroups(unit)
    found = browsers(groups)
    roots = worker_roots(groups)
    require(len(roots) == expected + waiting,
            f"{len(roots)} worker roots, expected {expected} and {waiting} waiting")
    require(len(found) == expected, f"{len(found)} browser processes, expected {expected}: {found}")
    scopes = {pid: web_scope(group) for pid, group in found.items()}
    require(all(scopes.values()), f"a browser outside a web-* scope: {found}")
    require(len(set(scopes.values())) == expected, f"browsers share a web-* scope: {found}")
    root_groups = {group for group, pids in groups.items() if set(pids) & set(roots)}
    require(not any(web_scope(group) for group in root_groups),
            f"a process root inside a web-* scope: {sorted(map(str, root_groups))}")
    for pid, group in found.items():
        require(not any(group == root or root in group.parents for root in root_groups),
                f"browser {pid} in {group} sits under a process root's cgroup")
    return {"browsers": {str(pid): str(group) for pid, group in found.items()},
            "roots": {str(pid): str(group) for group, pids in groups.items()
                      for pid in pids if pid in roots}}


def check_web_gone(unit):
    """After stop: no browser process and no `web-*` scope left in the unit."""
    def gone():
        groups = unit_cgroups(unit)
        left = [group for group in groups if web_scope(group)]
        return not browsers(groups) and not left
    wait(gone, 15, "no browser process and no web-* scope after stop")


def probe_separate(unit, options, step):
    """The --independent run: a crash of one process and its neighbours."""
    crashed, neighbour = OUTPUTS

    def separate():
        status = unit.status()
        waits = stages(status).get(ABSENT) == "waiting-for-output"
        return status if waits and separate_active(status) else None

    def others(status):
        return {name: (process(status, name), worker_pid(status, name)) for name in (neighbour, ABSENT)}

    before = wait(separate, options.active_timeout, "separate processes Active and one waiting")
    waiting = int(worker_pid(before, ABSENT) is not None)
    step("active", processes=[process(before, name) for name in OUTPUTS], waiting_process=bool(waiting))
    if options.web:
        step("browsers", **check_browsers(unit, len(OUTPUTS), waiting))
    pid = worker_pid(before, crashed)
    os.kill(unit.own(pid), signal.SIGKILL)
    killed = time.monotonic()

    def restarted():
        status = unit.status()
        require(status is None or others(status) == others(before),
                f"the crash changed another assignment: {others(status)}, was {others(before)}")
        require(status is None or status["last_error"] is None, "the crash became a manager-wide error")
        return status if separate_active(status) and worker_pid(status, crashed) != pid else None
    status = wait(restarted, options.active_timeout, "automatic restart of the separate process",
                  interval=0.1)
    elapsed = time.monotonic() - killed
    failure = manager_unit.output(status, crashed)["last_failure"]
    step("restarted", seconds=round(elapsed, 2), last_failure=failure)
    require(elapsed >= 1, "the restart came before its 1 s backoff")
    require(failure and failure["code"] == "process-exited", f"the crash is not named: {failure}")
    if options.web:
        step("browsers", **check_browsers(unit, len(OUTPUTS), waiting))
    stop = unit.cli("stop")
    require(stop.returncode == 0, f"stop failed: {stop.stderr}")
    wait(lambda: not worker_roots(unit_cgroups(unit)), 15, "no worker process after stop")
    if options.web:
        check_web_gone(unit)
    step("stopped")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    manager_unit.add_arguments(parser)
    scene_project = parser.get_default("project")
    parser.set_defaults(project=None)
    parser.add_argument("--web", action="store_true", help="probe a Web group")
    parser.add_argument("--cef-runtime", help="CEF runtime directory (with --web)")
    parser.add_argument("--independent", action="store_true",
                        help="shared processes off: crash one of two separate processes")
    options = parser.parse_args()
    require(options.web or not options.cef_runtime, "--cef-runtime needs --web")
    require(not options.web or options.cef_runtime, "--web needs --cef-runtime")
    options.project = options.project or str(WEB_PROJECT if options.web else scene_project)
    if options.web:
        bins = Path(options.bin_dir).resolve()
        extra = {"workers": manager_unit.scene_workers(bins) | {"cef_helper": bins / CEF_HELPER},
                 "cef_runtime": Path(options.cef_runtime).resolve()}
    else:
        extra = {}

    with manager_unit.Unit(options, f"wlr-shared-restart-probe-{os.getpid()}",
                           outputs=3 if options.independent else 2, **extra) as unit:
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
            if options.independent:
                # The manager takes a change only for a monitor it has seen.
                wait(lambda: ABSENT in stages(unit.status()), 30, f"{ABSENT} seen")
                headless_kwin.kscreen(unit.socket, unit.xdg, f"output.{ABSENT}.disable")
                wait(lambda: not manager_unit.output(unit.status(), ABSENT)["connected"], 30,
                     f"{ABSENT} unplugged")
            unit.change(wanted(options.project, independent=options.independent))
            if options.independent:
                probe_separate(unit, options, step)
                print(json.dumps({"ok": True, "unit": unit.name}))
                return
            status = wait(active, options.active_timeout, "Shared process Active on both outputs")
            step("active")
            if options.web:
                require(worker_roots(unit_cgroups(unit)) == [root_pid(status, OUTPUTS[0])],
                        "the group root is not the unit's only worker")
                step("browsers", **check_browsers(unit, 1))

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
            if options.web:
                check_web_gone(unit)
            print(json.dumps({"ok": True, "unit": unit.name}))
        except SystemExit:
            # Leave the evidence next to the report before tearing the unit down.
            unit.report["last_status"] = unit.status()
            raise


if __name__ == "__main__":
    main()
