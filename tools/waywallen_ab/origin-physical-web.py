#!/usr/bin/python3
"""Original driver of the 2026-11-23 physical-desktop A/B, web scenario.

Measured black_clock (2239404078) on eDP-1 and HDMI-A-1: Wallarium through
run-h-web (origin-run-h-web.sh, tags A1/A2) against Waywallen; results in
artifacts/waywallen-compare/perf/physical-web.

Nothing in the repository runs it: run.py re-measures the Wallarium side with
the same samplers, and this file only documents how the original numbers were
taken. It does not run from this checkout as is: it starts live.py and
run-h-web from /tmp/ww-compare-perf and the Waywallen runner from
/tmp/ww-compare-video-perf, temporary directories of that series that were
not kept. It also stops and restarts wallarium.service itself, so it must
not be run against a live installation.
"""
import argparse
import json
import os
import re
from pathlib import Path
import signal
import subprocess
import sys
import time

from live import desktop
from measure import stop

BASE = Path("/tmp/ww-compare-perf")
WW = "/tmp/ww-compare-video-perf/run-waywallen-live"
H = "wallarium.service"
OUTPUTS = ("HDMI-A-1", "eDP-1")
VIDEO_ID = "1214148605"
WEB_ID = "2239404078"
STEAM = Path.home() / ".local/share/Steam/steamapps"


def subprocess_run(argv, timeout=6, **kwargs):
    return subprocess.run(argv, check=True, timeout=timeout, **kwargs)


def niri(kind):
    raw = subprocess.check_output(["niri", "msg", "-j", kind], timeout=3)
    return json.loads(raw)


def activate(output, ident):
    workspaces = niri("workspaces")
    ws, = [item for item in workspaces if item["id"] == ident and item["output"] == output]
    subprocess_run(["niri", "msg", "action", "focus-monitor", output])
    subprocess_run(["niri", "msg", "action", "focus-workspace", str(ws["idx"])])
    if not any(item["id"] == ident and item["is_active"] for item in niri("workspaces")):
        raise RuntimeError(f"workspace activation failed for {output}")


def sync_focus(output):
    subprocess_run(["niri", "msg", "action", "focus-monitor", output])


def layout():
    workspaces = niri("workspaces")
    active = {w["output"]: w["id"] for w in workspaces if w["is_active"]}
    focused, = [w["output"] for w in workspaces if w["is_focused"]]
    open_windows = {w["workspace_id"] for w in niri("windows")}
    empty = {}
    for output in OUTPUTS:
        targets = [w for w in workspaces if w["output"] == output
                   and w["id"] not in open_windows and w["active_window_id"] is None]
        if not targets:
            raise RuntimeError(f"no existing empty workspace on {output}")
        empty[output] = targets[0]["id"]
    return active, focused, empty


def visibility(expected):
    workspaces = niri("workspaces")
    windows = niri("windows")
    active = {w["output"]: w["id"] for w in workspaces
              if w["is_active"] and w["output"] in OUTPUTS}
    visible_windows = [w["id"] for w in windows
                       if w["workspace_id"] in active.values()]
    overview = niri("overview-state")["is_open"]
    return {
        "active_workspace_ids": active, "visible_window_ids": visible_windows,
        "overview": overview,
        "can_capture": active == expected and not visible_windows and not overview,
    }


def proof(out, label, expected, pause=0.8):
    states = []
    for shot in (1, 2):
        state = visibility(expected)
        states.append(state)
        if state["can_capture"]:
            images = {o: subprocess.check_output(["grim", "-s", ".25", "-o", o, "-"], timeout=5)
                      for o in OUTPUTS}
            after = visibility(expected)
            states.append(after)
            if after["can_capture"]:
                for output, png in images.items():
                    (out / f"{label}-{output}-{shot}.png").write_bytes(png)
        if shot == 1:
            time.sleep(pause)
    (out / f"{label}-visibility.json").write_text(json.dumps(states, indent=2) + "\n")
    return all(state["can_capture"] for state in states)


def status_h():
    state = desktop(True)
    entries = {o["name"]: o for o in state["manager"]["outputs"] if o["name"] in OUTPUTS}
    if set(entries) != set(OUTPUTS):
        raise RuntimeError("Rust status is missing one of the two outputs")
    for entry in entries.values():
        item = entry.get("confirmed") or {}
        if entry["stage"] != "active" or Path(item.get("project", "")).name != VIDEO_ID:
            raise RuntimeError(f'Rust output {entry["name"]} is not active with project {VIDEO_ID}')
    return state


def await_h(timeout=20):
    end = time.monotonic() + timeout
    while True:
        try:
            return status_h()
        except (RuntimeError, subprocess.SubprocessError):
            if time.monotonic() >= end:
                raise
            time.sleep(0.5)


def save(out, label, state):
    (out / f"{label}.json").write_text(json.dumps(state, indent=2) + "\n")


def current_niri_pid():
    path = Path(os.environ["NIRI_SOCKET"])
    if not path.is_socket():
        raise RuntimeError("Niri socket is unavailable")
    return int(path.stem.rsplit(".", 1)[-1])


def sample(out, tag, unit, pid, warmup, measure, rust=False, trace=None, browser_scopes=None):
    args = [sys.executable, BASE / "live.py", "--out", out / f"{tag}.json",
            "--unit", unit, "--niri", str(pid), "--warmup", str(warmup), "--measure", str(measure), "--visibility"]
    if rust:
        args.append("--rust-status")
    if browser_scopes is not None:
        args.extend(["--expect-browser-scopes", str(browser_scopes)])
    if trace:
        for path in trace:
            args.extend(["--trace", path])
    subprocess_run(args, timeout=warmup + measure + 25)


def scope_stop(unit, process):
    try:
        subprocess.run(["systemctl", "--user", "stop", unit], timeout=8, check=False)
    finally:
        stop(process)


def check_layers(process, trace, expected, namespace):
    end = time.monotonic() + 12
    while time.monotonic() < end and process.poll() is None:
        layers = niri("layers")
        active = {item["output"] for item in layers
                  if item["layer"] == "Background" and namespace in item["namespace"].lower()}
        if set(expected) <= active:
            contents = "\n".join(path.read_text(errors="replace") for path in trace if path.exists())
            if all(output in contents for output in expected) and re.search(
                r"->\s+wl_surface[#@]\d+\.attach\((?:wl_buffer|object)", contents
            ):
                return layers
        time.sleep(0.25)
    raise RuntimeError(f"Waywallen did not map both real background layers; see {trace}")


def take_scoped(out, tag, timer_suffix, niri_pid, warmup, window, selected, scene=False, rust=False):
    unit_base = f"wallpaper-perf-{timer_suffix}-{tag.lower()}"
    unit = unit_base + ".scope"
    trace = out / f"{tag}-wayland.log"
    env = dict(os.environ, WW_LIVE_LAUNCH_ONLY="1", WAYLAND_DEBUG="client")
    if rust:
        namespace = "wallarium"
        player = [BASE / "run-h-web", out / tag]
        traces = [out / f"{tag}-{output}-wayland.log" for output in OUTPUTS]
    else:
        namespace = "waywallen"
        player = [WW, "/dev/null", "0", "0", "web"]
        traces = [trace]
    with trace.open("wb") as sink:
        launch = ["systemd-run", "--user", "--scope", "--quiet", "--unit", unit_base, *player]
        process = subprocess.Popen(launch, env=env, stdin=subprocess.DEVNULL, stdout=sink, stderr=sink)
    try:
        save(out, f"{tag}-layers-ready", check_layers(process, traces, OUTPUTS, namespace))
        proof(out, f"{tag}-before", selected)
        sample(out, tag, unit, niri_pid, warmup, window, trace=traces, browser_scopes=2 if rust else None)
        save(out, f"{tag}-layers-ended", check_layers(process, traces, OUTPUTS, namespace))
        proof(out, f"{tag}-after", selected)
    finally:
        scope_stop(unit, process)


def check_pilot(path, scene):
    if path.suffix == ".png" and WEB_ID in path.name:
        from PIL import Image
        with Image.open(path) as image:
            extrema = image.convert("RGB").getextrema()
            if any(hi - lo > 20 for lo, hi in extrema):
                return
    elif path.suffix == ".json":
        record = json.loads(path.read_text())
        if record.get("components") and record.get("cadence"):
            return
    else:
        log = path.read_text(errors="replace")
        if "spawned renderer" in log and "(web)" in log and "wl_surface" in log:
            return
        if not scene and "spawned renderer" in log and "(video)" in log and "ready (3840x2160" in log:
            return
    raise RuntimeError(f"pilot needs a confirmed Waywallen renderer startup: {path}")


def interrupted(signum, _frame):
    raise KeyboardInterrupt(f"received signal {signum}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--waywallen-pilot", type=Path, required=True)
    parser.add_argument("--warmup", type=int, default=10)
    parser.add_argument("--measure", type=int, default=20)
    parser.add_argument("--preflight", action="store_true")
    parser.set_defaults(scene=True)
    args = parser.parse_args()
    if args.warmup < 0 or args.measure < 1 or args.warmup + args.measure > 45:
        parser.error("warmup plus measurement must be 1 to 45 seconds")
    check_pilot(args.waywallen_pilot, args.scene)
    out = args.out.resolve()
    niri_pid = current_niri_pid()
    active, focused, empty = layout()
    state = status_h()
    before = {"workspaces": active, "focused_output": focused, "selected": empty, "rust": state}
    if args.preflight:
        print(json.dumps({"workspaces": active, "focused_output": focused, "selected": empty,
                          "niri_pid": niri_pid}, indent=2))
        return
    out.mkdir(parents=True, exist_ok=False)
    save(out, "original-desktop", before)
    token = str(os.getpid())
    timer = "wallpaper-perf-restore-" + token
    watchdog = False
    rust_stopped = False
    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)
    try:
        for output, ident in empty.items():
            activate(output, ident)
        sync_focus(focused)
        if not visibility(empty)["can_capture"]:
            raise RuntimeError("two empty workspaces did not become visible")
        save(out, "video-service-before", await_h())
        if not args.scene:
            proof(out, "A1-before", empty)
            sample(out, "A1", H, niri_pid, args.warmup, args.measure, rust=True)
            proof(out, "A1-after", empty)
        subprocess_run(["systemd-run", "--user", "--quiet", "--unit", timer,
                        "--on-active=5min", "--timer-property=AccuracySec=1s",
                        "/usr/bin/systemctl", "--user", "start", H])
        watchdog = True
        rust_stopped = True
        subprocess_run(["systemctl", "--user", "stop", H], timeout=18)
        order = ("A1", "B1", "B2", "A2") if args.scene else ("B1", "B2")
        for tag in order:
            for output, ident in empty.items():
                if not any(ws["id"] == ident and ws["is_active"] for ws in niri("workspaces")):
                    activate(output, ident)
            sync_focus(focused)
            take_scoped(out, tag, token, niri_pid, args.warmup, args.measure, empty,
                        scene=args.scene, rust=tag.startswith("A"))
        subprocess_run(["systemctl", "--user", "start", H], timeout=18)
        save(out, "video-service-restored", await_h())
        rust_stopped = False
        subprocess_run(["systemctl", "--user", "stop", timer + ".timer"])
        watchdog = False
        if not args.scene:
            proof(out, "A2-before", empty)
            sample(out, "A2", H, niri_pid, args.warmup, args.measure, rust=True)
            proof(out, "A2-after", empty)
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        errors = []
        try:
            if rust_stopped:
                subprocess_run(["systemctl", "--user", "start", H], timeout=18)
                save(out, "rust-recovered", await_h())
                rust_stopped = False
            if watchdog and not rust_stopped:
                subprocess_run(["systemctl", "--user", "stop", timer + ".timer"])
        except (RuntimeError, subprocess.SubprocessError) as exc:
            errors.append(f"Rust recovery: {exc}")
        for output, ident in active.items():
            try:
                activate(output, ident)
            except (RuntimeError, subprocess.SubprocessError, ValueError) as exc:
                errors.append(f"Restore {output}: {exc}")
        try:
            sync_focus(focused)
        except subprocess.SubprocessError as exc:
            errors.append(f"Restore focused monitor: {exc}")
        save(out, "restored-desktop", {"workspaces": niri("workspaces"), "errors": errors})
        if errors:
            raise RuntimeError("; ".join(errors))


if __name__ == "__main__":
    main()
