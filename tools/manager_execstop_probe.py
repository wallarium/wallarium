#!/usr/bin/python3
"""Isolated Shared ExecStop probe (backlog 1/27): a real delegated user unit.

Runs this build's manager as a transient `systemd --user` service with a
serve/stop launcher (no ExecStartPost, decision `manager/service-contract-no-execstartpost`),
Delegate=yes/DelegateSubgroup=manager, a private HOME and a headless KWin
(`--virtual`, two outputs) as its Wayland display. The installed service, its Store and the user's compositor are never touched.

Checks: service_recovery is supported, the Shared group becomes Active on both
outputs, `systemctl --user stop` runs ExecStop `manager quiesce` to a clean
certificate (status 0, unit inactive, not failed), the Store is saved with
runtime_active=false, and a second start is an ordinary start (no recovery)
that shows both outputs again.

`--unplug` disables Virtual-1 after the group is Active (the member unbinds
after its commit, decision `manager/shared-execstop-certificate`). `--change-assignment` (backlog C14, decision
`manager/pending-missing-monitor-desired`) runs each cycle as: both outputs Active with the current assignment and
a clean stop; then Virtual-1 disabled and its assignment changed (fps
alternates 30/24), so a whole service run wants the new assignment without
showing it: the status must tell the new desired and the old confirmed, the
settings file must hold the new one, and ExecStop must still certify; then Virtual-1
enabled again and the next ordinary start must confirm exactly the new
assignment.
"""
import argparse
import json
import os
from pathlib import Path
import sys
import time
import tomllib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import headless_kwin  # noqa: E402
import manager_unit  # noqa: E402
from manager_unit import require, run, service_recovery, stages, wait  # noqa: E402

# Another text and layout with the same command contract (decisions `groups/service-attestation-by-contract`,
# 708): the attestation checks the unit commands, the file's protection and
# the actual processes, never the launcher's wording.
ALT_LAUNCHER = r"""#!/bin/sh
# Alternative launcher: same serve/stop contract, different text.
set -eu
bin='{engine}'
case "${{XDG_RUNTIME_DIR:-}}" in
  /*) dir="${{XDG_RUNTIME_DIR%/}}/wallarium" ;;
  *) echo 'wallarium-session: XDG_RUNTIME_DIR must be an absolute path' >&2; exit 1 ;;
esac
state="$dir/store"
if [ "$1" = serve ]; then
  mkdir -p -m 0700 -- "$dir" "$state" "$HOME/.local/state/wallarium"
  exec "$bin" manager serve --state-dir "$state" \
    --intent-dir "$HOME/.local/state/wallarium"
elif [ "$1" = stop ]; then
  exec "$bin" manager quiesce --state-dir "$state"
fi
exit 2
"""


def fps_of(status, output, which):
    """The rate of the `which` (`desired`, `confirmed`) assignment of `output`."""
    return (manager_unit.output(status, output)[which] or {}).get("fps")


def written_rates(text):
    """Every rate the settings file sets for monitors, whatever their sections are called."""
    monitors = tomllib.loads(text).get("monitor", {}).values()
    return {monitor["fps"] for monitor in monitors if "fps" in monitor}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    manager_unit.add_arguments(parser)
    parser.add_argument("--cycles", type=int, default=2)
    parser.add_argument("--unplug", action="store_true",
                        help="disable Virtual-1 in the headless KWin before each stop")
    parser.add_argument("--change-assignment", action="store_true",
                        help="start with Virtual-1 disabled and its assignment changed "
                             "(pending intent for an absent output, backlog C14)")
    parser.add_argument("--alt-launcher", action="store_true",
                        help="use a launcher with different text and layout but the "
                             "same serve/stop contract (decisions `groups/service-attestation-by-contract`, `manager/service-contract-no-execstartpost`)")
    options = parser.parse_args()
    launcher = ((lambda engine, _unit: ALT_LAUNCHER.format(engine=engine))
                if options.alt_launcher else manager_unit.render_launcher)
    outputs = ["Virtual-0", "Virtual-1"]
    both_active = {outputs[0]: "active", outputs[1]: "active"}
    second_waiting = {outputs[0]: "active", outputs[1]: "waiting-for-output"}

    def showing(fps_second):
        monitors = [manager_unit.showing(options.project, [output], fps)["monitors"][0]
                    for output, fps in zip(outputs, (30, fps_second))]
        return {"monitors": monitors}

    with manager_unit.Unit(options, f"wlr-execstop-probe-{os.getpid()}",
                           launcher=launcher) as unit:

        def start(expect, change=None, second=None):
            # Without a change the start shows what the settings file says. `second`: the
            # desired and the confirmed rate Virtual-1 is to reach.
            unit.start()
            if change is not None:
                unit.change(change)

            def reached():
                current = unit.status()
                if stages(current) != expect:
                    return None
                rates = tuple(fps_of(current, outputs[1], which) for which in ("desired", "confirmed"))
                return current if second in (None, rates) else None
            current = wait(reached, options.active_timeout, f"Shared member stages {expect}, rates {second}")
            if expect == both_active:
                processes = [manager_unit.process(current, name) for name in outputs]
                require(all(process and process["kind"] == "shared" for process in processes)
                        and len({process["id"] for process in processes}) == 1,
                        f"active outputs must use one Shared process: {processes}")
            recovery = service_recovery(current)
            require(recovery["automatic_supported"] is True,
                    f"service_recovery unsupported: {recovery.get('unsupported_reason')}")
            require(current["previous_owner_unconfirmed"] is False,
                    "start after a clean quiesce must wait for nobody")
            return current

        def stop(kind):
            invocation = unit.show("InvocationID").get("InvocationID", "")
            require(len(invocation) == 32, "missing unit invocation")
            since = f"@{time.time() - 1:.0f}"
            began = time.monotonic()
            stopped = run("systemctl", "--user", "stop", unit.name, check=False)
            elapsed = time.monotonic() - began
            shown = unit.show("LoadState", "ActiveState", "SubState", "Result", "ExecMainStatus")

            def journal():
                # systemd's own messages about this invocation, plus launcher output
                # since the stop. journald can lose the unit metadata of the
                # short-lived ExecStop client, so its lines are matched by
                # identifier, time and this probe's output names instead.
                unit_lines = run("journalctl", "--user", "--no-pager", "-o", "cat",
                                 f"USER_INVOCATION_ID={invocation}", "+",
                                 f"_SYSTEMD_INVOCATION_ID={invocation}",
                                 check=False).stdout.splitlines()
                client = run("journalctl", "--user", "--no-pager", "-o", "cat", "--since", since,
                             "SYSLOG_IDENTIFIER=wallarium-session",
                             check=False).stdout.splitlines()
                return unit_lines, [line for line in client if outputs[0] in line
                                    or "quiesce" in line]
            saved = json.loads((unit.state / "manager.json").read_text())
            mark = f'"revision":{saved.get("revision")}'
            unit_lines, client = [], []
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:  # journald may lag behind the stop job
                unit_lines, client = journal()
                if any(line.startswith("Stopped ") for line in unit_lines) and any(
                        mark in line or "quiesce" in line for line in client):
                    break
                time.sleep(0.2)
            # Informational: this stop's certificate names the saved Store revision.
            certificate = [line for line in client if '"quiescent":true' in line and mark in line]
            failed = [line for line in unit_lines + client
                      if "Control process exited" in line or "refused quiesce" in line
                      or "Failed with result" in line or "did not" in line]
            entry = {"kind": kind, "stop_seconds": round(elapsed, 3),
                     "systemctl_stop": stopped.returncode, "unit_after_stop": shown,
                     "certificate": certificate[-1:], "failures": failed,
                     "store_runtime_active": saved.get("runtime_active"),
                     "store_revision": saved.get("revision")}
            unit.record("stops", entry)
            require(stopped.returncode == 0, "systemctl stop failed")
            require(shown.get("ActiveState") == "inactive"
                    and shown.get("Result", "success") == "success",
                    f"unit not cleanly inactive: {shown}")
            require(not failed, f"ExecStop failed: {failed}")
            # A failed ExecStop leaves the transient unit loaded as failed; a
            # collected unit with Result=success proves ExecStop exited 0, which
            # the quiesce client does only after a verified certificate and the
            # manager's own exit. The journal line itself can lag or lose its
            # unit metadata, so it is reported, not required.
            require(shown.get("LoadState") == "not-found", f"unit kept loaded: {shown}")
            require(saved.get("runtime_active") is False, "Store still runtime_active")

        def change_cycle(cycle):
            old_fps, new_fps = (30, 24) if cycle % 2 == 0 else (24, 30)
            start(both_active, showing(old_fps), second=(old_fps, old_fps))
            stop("both-active")
            headless_kwin.kscreen(unit.socket, unit.xdg, "output.Virtual-1.disable")
            # A never-presented assignment is not confirmed.
            start(second_waiting, showing(new_fps), second=(new_fps, old_fps))
            stop("absent-changed")
            require(new_fps in written_rates(unit.settings.read_text()),
                    "the new assignment is not in the settings file")
            headless_kwin.kscreen(unit.socket, unit.xdg, "output.Virtual-1.enable")
            start(both_active, second=(new_fps, new_fps))
            stop("returned")

        for cycle in range(options.cycles):
            if options.change_assignment:
                change_cycle(cycle)
                continue
            start(both_active, showing(30) if cycle == 0 else None)
            if options.unplug:
                headless_kwin.kscreen(unit.socket, unit.xdg, "output.Virtual-1.disable")
                wait(lambda: stages(unit.status()) == second_waiting, 30,
                     "unplugged member waiting-for-output")
            stop("unplugged" if options.unplug else "both-active")
            if options.unplug:
                headless_kwin.kscreen(unit.socket, unit.xdg, "output.Virtual-1.enable")
        print(json.dumps({"ok": True, "unit": unit.name, "cycles": options.cycles,
                          "stops": len(unit.report["stops"])}))


if __name__ == "__main__":
    main()
