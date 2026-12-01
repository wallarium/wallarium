#!/usr/bin/env python3
"""Live cadence cells on niri outputs and their analysis (exact cap, divisor).

Runs `wallarium` built with `--features bench` (the `sim` cadence probe,
`crates/wlr-platform/src/cadence_probe.rs`) as a background layer surface on a
real Wayland output, one process per cell, and summarises the probe log:
mean rate against the target, holds from wp_presentation seq, present
intervals, runs of 1-refresh holds, 5 s rolling rate (drift), the worst 1 s
window, loop iterations (wakeups) and CPU of the process.

    tools/heavy.sh -- tools/cadence_pacing.py run --bin feat=PATH --bin main=PATH \\
        --scene DIR --out DIR [--cells NAME,...] [--duration 45] [--warmup 5]
    tools/cadence_pacing.py summary --out DIR      # table from saved logs

Safety: the test process gets its own XDG_RUNTIME_DIR, XDG_{CACHE,CONFIG,
STATE,DATA}_HOME under the cell directory, Wayland by the absolute socket path,
sound volume 0, and is stopped only by its own PID. Nothing else is touched.
Output modes are only read (`niri msg outputs` is not called here).
"""
import argparse
import json
import math
import os
import signal
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

# name: (output, refresh Hz nominal, fps, mode, topology, stall "PERIOD_S:MS" or None)
CELLS = {
    "e120-div1": ("eDP-1", 120.0, 120, "div1", "window", None),
    "e120-cap50": ("eDP-1", 120.0, 50, "cap", "window", None),
    "e120-cap100": ("eDP-1", 120.0, 100, "cap", "window", None),
    "e120-cap60": ("eDP-1", 120.0, 60, "cap", "window", None),
    "e120-cap90": ("eDP-1", 120.0, 90, "cap", "window", None),
    "e120-div2": ("eDP-1", 120.0, 60, "div2", "window", None),
    "e120-div3": ("eDP-1", 120.0, 40, "div3", "window", None),
    "h144-div1": ("HDMI-A-1", 144.001, 144, "div1", "window", None),
    "h144-div2": ("HDMI-A-1", 144.001, 72, "div2", "window", None),
    "h144-cap100": ("HDMI-A-1", 144.001, 100, "cap", "window", None),
    "h144-cap60": ("HDMI-A-1", 144.001, 60, "cap", "window", None),
    "h144-cap72": ("HDMI-A-1", 144.001, 72, "cap", "window", None),
    "h144-cap100-stall": ("HDMI-A-1", 144.001, 100, "cap", "window", "2:50"),
    "e120-cap50-stall": ("eDP-1", 120.0, 50, "cap", "window", "2:70"),
    "e120-cap50-shared": ("eDP-1", 120.0, 50, "cap", "shared", None),
    "h144-cap100-shared": ("HDMI-A-1", 144.001, 100, "cap", "shared", None),
    "e120-cap100-shared": ("eDP-1", 120.0, 100, "cap", "shared", None),
}
STALL_HOLD = 8
fbs_recv = {}  # frame -> µs the presented event was received (filled by parse)
discarded_frames = set()  # frames wp_presentation reported discarded (filled by parse)
WAYLAND = "/run/user/{uid}/wayland-1"
MIRROR_MAX_S = 20.0


def divisor(mode):
    """n of a "divN" cell mode, None for "cap"."""
    return int(mode[3:]) if mode.startswith("div") else None


def proc_cpu_ticks(pid):
    with open(f"/proc/{pid}/stat") as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12])  # utime + stime, all threads


def proc_ctx(pid):
    total = 0
    for task in Path(f"/proc/{pid}/task").iterdir():
        try:
            for line in (task / "status").read_text().splitlines():
                if line.startswith(("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches")):
                    total += int(line.split()[1])
        except OSError:
            pass
    return total


def run_cell(name, label, binary, scene, out, duration, warmup):
    output, _, fps, mode, topology, stall = CELLS[name]
    cell = out / f"{name}.{label}"
    cell.mkdir(parents=True, exist_ok=True)
    runtime = cell / "runtime"
    runtime.mkdir(mode=0o700, exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("XDG_", "WAYLAND_", "PULSE"))}
    env.update(
        XDG_RUNTIME_DIR=str(runtime),
        XDG_CACHE_HOME=str(cell / "cache"),
        XDG_CONFIG_HOME=str(cell / "config"),
        XDG_STATE_HOME=str(cell / "state"),
        XDG_DATA_HOME=str(cell / "data"),
        WAYLAND_DISPLAY=WAYLAND.format(uid=os.getuid()),
        WLR_CADENCE_PROBE=str(cell / "probe.log"),
    )
    if stall:
        env["WLR_BENCH_STALL"] = stall
    if topology == "shared":
        duration = min(duration, MIRROR_MAX_S)
        warmup = min(warmup, 4.0)
        arg_mode = f"refresh-divisor:{divisor(mode)}" if divisor(mode) else "cap"
        cmd = [binary, "mirror-background", scene, "--screen", f"{output}@{fps}:{arg_mode}"]
    else:
        cmd = [binary, "background", scene, "--monitor", output]
        if divisor(mode):
            cmd += ["--fps-mode", "refresh-divisor", "--divisor", str(divisor(mode))]
        else:
            cmd += ["--fps", str(fps), "--fps-mode", "cap"]
    cmd += ["--duration", str(duration), "--presentation-mode", "fixed", "--audio-volume", "0"]
    with open(cell / "stdout", "w") as so, open(cell / "stderr", "w") as se:
        proc = subprocess.Popen(cmd, env=env, stdout=so, stderr=se, start_new_session=True)
        started = time.monotonic()
        meta = {"cmd": cmd, "pid": proc.pid, "warmup_s": warmup, "duration_s": duration}
        try:
            time.sleep(warmup)
            t0, c0, x0 = time.monotonic(), proc_cpu_ticks(proc.pid), proc_ctx(proc.pid)
            time.sleep(max(1.0, duration - warmup - 1.0))
            t1, c1, x1 = time.monotonic(), proc_cpu_ticks(proc.pid), proc_ctx(proc.pid)
            hz = os.sysconf("SC_CLK_TCK")
            meta.update(
                window_s=t1 - t0,
                cpu_ms_per_s=(c1 - c0) * 1000 / hz / (t1 - t0),
                ctx_per_s=(x1 - x0) / (t1 - t0),
                window_from_start_s=[t0 - started, t1 - started],
                window_monotonic_ns=[int(t0 * 1e9), int(t1 * 1e9)],
            )
        except (OSError, ValueError) as error:
            meta["sample_error"] = repr(error)
        try:
            meta["exit"] = proc.wait(timeout=duration + 30)
        except subprocess.TimeoutExpired:
            proc.send_signal(signal.SIGTERM)  # own PID only
            meta["exit"] = f"terminated {proc.wait(timeout=30)}"
    text = (cell / "probe.log").read_text() if (cell / "probe.log").exists() else ""
    meta["presented_events"] = text.count("\nfb ")
    meta["discarded_events"] = text.count("\ndiscarded ")
    # A hidden surface (screen locked, output off or covered): niri discards the
    # frames and sends callbacks about once a second. Not a pacing sample.
    meta["valid"] = meta["discarded_events"] <= 5 and meta["presented_events"] >= 5 * duration
    (cell / "meta.json").write_text(json.dumps(meta, indent=1))
    print(
        f"{name}.{label}: exit {meta.get('exit')} cpu {meta.get('cpu_ms_per_s', 0):.1f} ms/s"
        f" valid {meta['valid']} (presented {meta['presented_events']}, discarded {meta['discarded_events']})",
        flush=True,
    )
    return meta["valid"]


def parse(path):
    presents, fbs, callbacks, stalls, counters = {}, {}, [], [], []
    fbs_recv.clear()
    discarded_frames.clear()
    base = None
    discarded = 0
    for line in open(path):
        p = line.split()
        if not p:
            continue
        if p[0] == "base":
            import re

            m = re.search(r"tv_sec: (\d+), tv_nsec: (\d+)", line)
            base = int(m[1]) * 10**9 + int(m[2])
        elif p[0] == "present":
            presents[int(p[1])] = (int(p[3]), int(p[5]))
        elif p[0] == "fb":
            fbs[int(p[1])] = (int(p[3]), int(p[5]), int(p[7]))
            fbs_recv[int(p[1])] = int(p[9])
        elif p[0] == "callback":
            callbacks.append(int(p[1]))
        elif p[0] == "discarded":
            discarded += 1
            discarded_frames.add(int(p[1]))
        elif p[0] == "stall":
            stalls.append(int(p[1]))
        elif p[0] == "counters":
            counters.append((int(p[1]), dict(kv.split("=") for kv in p[2:])))
    return base, presents, fbs, callbacks, stalls, counters, discarded


def pct(values, q):
    values = sorted(values)
    return values[min(len(values) - 1, int(q * (len(values) - 1) + 0.5))] if values else float("nan")


def analyse(cell_dir, name):
    output, hz_nominal, fps, mode, topology, stall = CELLS[name]
    meta = json.loads((cell_dir / "meta.json").read_text())
    base, presents, fbs, callbacks, stalls, counters, discarded = parse(cell_dir / "probe.log")
    # time.monotonic and wp_presentation tv (clock 1) are both CLOCK_MONOTONIC.
    w0_ns, w1_ns = meta["window_monotonic_ns"]
    w0_us, w1_us = (w0_ns - base) / 1e3, (w1_ns - base) / 1e3
    frames = sorted(k for k in fbs if w0_ns <= fbs[k][1] <= w1_ns)
    refresh_ns = fbs[frames[0]][2]
    hz = 1e9 / refresh_ns
    target = min(fps, hz) if mode == "cap" else hz / divisor(mode)
    tvs = [fbs[k][1] for k in frames]
    span = (tvs[-1] - tvs[0]) / 1e9
    mean = (len(tvs) - 1) / span
    holds = [fbs[b][0] - fbs[a][0] for a, b in zip(frames, frames[1:]) if b == a + 1]
    hist = Counter(holds)
    gaps_ms = [(b - a) / 1e6 for a, b in zip(tvs, tvs[1:])]
    # Output-wide stalls (a frame held 8+ refreshes: the output or compositor
    # showed nothing new, not a pacing decision); mean over the rest.
    stall_holds = [h for h in holds if h >= STALL_HOLD]
    stall_s = sum(stall_holds) * refresh_ns / 1e9
    mean_ex = (len(tvs) - 1 - len(stall_holds)) / max(1e-9, span - stall_s)
    # Holds longer than the ceiling of the pattern (a missed refresh), stalls excluded.
    clean = [h for h in holds if h < STALL_HOLD]
    late = sum(1 for h in clean if h > math.ceil(hz / target - 1e-6))
    # Longest run of consecutive 1-refresh holds.
    run = longest = 0
    for h in holds:
        run = run + 1 if h == 1 else 0
        longest = max(longest, run)
    # Expected longest run of 1s in the ideal pattern for this ratio.
    ratio = hz / target
    expected_ones = ideal_longest_ones(ratio)
    # Rolling 5 s mean and worst 1 s window (sliding over every frame).
    roll = []
    t = tvs[0]
    while t + 5e9 <= tvs[-1]:
        n = sum(1 for x in tvs if t <= x < t + 5e9)
        roll.append(n / 5)
        t += 1e9
    import bisect

    worst1 = max(bisect.bisect_left(tvs, x + 1e9) - i for i, x in enumerate(tvs) if x + 1e9 <= tvs[-1])
    # The same on commit times (native present return): what the scheduler
    # submitted, before the compositor's own delays.
    commits = sorted(base + presents[k][1] * 1000 for k in frames if k in presents)
    worst1_commit = max(
        bisect.bisect_left(commits, x + 1e9) - i for i, x in enumerate(commits) if x + 1e9 <= commits[-1]
    )
    # Windows over fps + 1 (decision power/cap-exact-average allows fps + 2 after
    # 8be0f644: a late callback at the threshold plus the next one on time).
    limit = math.floor(target + 1e-6) + 1
    over_tv = sum(1 for i, x in enumerate(tvs) if x + 1e9 <= tvs[-1] and bisect.bisect_left(tvs, x + 1e9) - i > limit)
    over_commit = sum(
        1 for i, x in enumerate(commits) if x + 1e9 <= commits[-1] and bisect.bisect_left(commits, x + 1e9) - i > limit
    )
    # "Double" frames (visible frame loss): a commit less than 0.5 P after the
    # previous one (two commits within one refresh, the first is never shown) or a
    # frame wp_presentation reported discarded. Over every attempt in the window.
    half_p_us = refresh_ns / 1e3 / 2
    in_window = sorted((k, v) for k, v in presents.items() if w0_us <= v[0] <= w1_us)
    dbl_flags = []
    for i, (k, v) in enumerate(in_window):
        close = i > 0 and v[1] - in_window[i - 1][1][1] < half_p_us
        dbl_flags.append(close or k in discarded_frames)
    dbl_close = sum(1 for i, (k, v) in enumerate(in_window) if i > 0 and v[1] - in_window[i - 1][1][1] < half_p_us)
    dbl_disc = sum(1 for k, _ in in_window if k in discarded_frames)
    r = dbl_run = 0
    for f in dbl_flags:
        r = r + 1 if f else 0
        dbl_run = max(dbl_run, r)
    dbl = sum(dbl_flags)
    # Feedback-only wakeups: a presented event received more than 0.3 ms away
    # from any callback or present start (its own loop iteration; the sim of
    # decision power/cap-exact-average has no feedback events).
    marks = sorted(callbacks + [p[0] for p in presents.values()])
    fb_only = 0
    for k in frames:
        recv = fbs_recv.get(k)
        if recv is None:
            continue
        i = bisect.bisect_left(marks, recv)
        near = [abs(marks[j] - recv) for j in (i - 1, i) if 0 <= j < len(marks)]
        if not near or min(near) > 300:
            fb_only += 1
    fb_only_per_s = fb_only / span
    # Wakeups: loop iterations per second over the window from counters.
    def at(us):
        return min(counters, key=lambda c: abs(c[0] - us))

    c0, c1 = at(w0_us), at(w1_us)
    dt = (c1[0] - c0[0]) / 1e6
    loops = (int(c1[1]["loop_iterations"]) - int(c0[1]["loop_iterations"])) / dt
    services = (int(c1[1]["source_services"]) - int(c0[1]["source_services"])) / dt
    productions = (int(c1[1]["productions"]) - int(c0[1]["productions"])) / dt
    # Bursts after a stall: refreshes and frames in the 1 s after each stall.
    after = []
    for s in stalls:
        s_ns = base + s * 1000
        if not (w0_us <= s <= w1_us):
            continue
        sel = [k for k in frames if s_ns <= fbs[k][1] <= s_ns + 1e9]
        hs = [fbs[b][0] - fbs[a][0] for a, b in zip(sel, sel[1:]) if b == a + 1]
        r = l = 0
        for h in hs:
            r = r + 1 if h == 1 else 0
            l = max(l, r)
        after.append({"frames_1s": len(sel), "longest_ones": l, "holds": hs[:12]})
    return {
        "cell": name,
        "output": output,
        "hz": round(hz, 3),
        "fps": fps,
        "mode": mode,
        "topology": topology,
        "target": round(target, 3),
        "frames": len(tvs),
        "span_s": round(span, 2),
        "mean_fps": round(mean, 3),
        "mean_vs_target_pct": round(100 * (mean / target - 1), 2),
        "output_stalls": len(stall_holds),
        "output_stall_s": round(stall_s, 2),
        "mean_ex_stalls": round(mean_ex, 3),
        "mean_ex_stalls_vs_target_pct": round(100 * (mean_ex / target - 1), 2),
        "holds_over_ceil": late,
        "holds_over_ceil_share": round(late / max(1, len(clean)), 4),
        "holds": {str(k): v for k, v in sorted(hist.items())},
        "holds_share": {str(k): round(v / len(holds), 3) for k, v in sorted(hist.items())},
        "interval_p50_ms": round(pct(gaps_ms, 0.5), 2),
        "interval_p99_ms": round(pct(gaps_ms, 0.99), 2),
        "interval_max_ms": round(max(gaps_ms), 2),
        "longest_ones": longest,
        "ideal_longest_ones": expected_ones,
        "roll5_min": round(min(roll), 2) if roll else None,
        "roll5_max": round(max(roll), 2) if roll else None,
        "roll5_first_last": [roll[0], roll[-1]] if roll else None,
        "worst_1s": worst1,
        "discarded": discarded,
        "loops_per_s": round(loops, 1),
        "loops_per_frame": round(loops / mean, 2),
        "feedback_only_wakeups_per_s": round(fb_only_per_s, 1),
        "loops_ex_feedback_per_s": round(loops - fb_only_per_s, 1),
        "loops_ex_feedback_per_frame": round((loops - fb_only_per_s) / mean, 2),
        "worst_1s_commit": worst1_commit,
        "windows_over_fps1": over_tv,
        "windows_over_fps1_commit": over_commit,
        "doubles": dbl,
        "doubles_share": round(dbl / max(1, len(in_window)), 4),
        "doubles_close_commits": dbl_close,
        "doubles_discarded": dbl_disc,
        "doubles_longest": dbl_run,
        "attempts": len(in_window),
        "loops_budget": round(2.25 * target + 10, 1),
        "services_per_s": round(services, 1),
        "productions_per_s": round(productions, 1),
        "cpu_ms_per_s": round(meta.get("cpu_ms_per_s", float("nan")), 1),
        "ctx_per_s": round(meta.get("ctx_per_s", float("nan")), 1),
        "callbacks": len(callbacks),
        "stalls_in_window": len(after),
        "after_stall": after,
    }


def ideal_longest_ones(ratio):
    """Longest run of 1-refresh holds in the ideal grid pattern of ratio refreshes per frame."""
    holds, prev, run, longest = [], 0, 0, 0
    for i in range(1, 2000):
        cur = round(i * ratio)
        h = cur - prev
        prev = cur
        run = run + 1 if h == 1 else 0
        longest = max(longest, run)
    return longest


def summary(out):
    rows = []
    for meta in sorted(out.glob("*/meta.json")):
        cell_dir = meta.parent
        name, label = cell_dir.name.rsplit(".", 1)
        if json.loads(meta.read_text()).get("valid") is False:
            rows.append({"cell": name, "build": label, "error": "hidden surface (discarded frames)"})
            continue
        try:
            row = analyse(cell_dir, name)
        except Exception as error:  # noqa: BLE001 - report the broken cell, keep going
            row = {"cell": name, "error": repr(error)}
        row["build"] = label
        rows.append(row)
    (out / "summary.json").write_text(json.dumps(rows, indent=1, ensure_ascii=False))
    for r in rows:
        if "error" in r:
            print(f"{r['cell']:<20} {r['build']:<5} ERROR {r['error']}")
            continue
        holds = " ".join(f"{k}:{v}" for k, v in r["holds_share"].items())
        print(
            f"{r['cell']:<20} {r['build']:<5} {r['mean_fps']:>8.2f}/{r['target']:<7} "
            f"{r['mean_vs_target_pct']:>+6.2f}% ex-stall {r['mean_ex_stalls_vs_target_pct']:+.2f}% "
            f"stalls {r['output_stalls']} >ceil {r['holds_over_ceil_share']:.3f} holds {holds:<28} p50 {r['interval_p50_ms']:>6.2f} "
            f"p99 {r['interval_p99_ms']:>6.2f} ones {r['longest_ones']}/{r['ideal_longest_ones']} "
            f"roll5 {r['roll5_min']}..{r['roll5_max']} w1s {r['worst_1s']}/{r['worst_1s_commit']} "
            f">fps+1 {r.get('windows_over_fps1')}/{r.get('windows_over_fps1_commit')} "
            f"dbl {r.get('doubles')} ({100 * r.get('doubles_share', 0):.2f}%: <P/2 {r.get('doubles_close_commits')}, disc {r.get('doubles_discarded')}; run {r.get('doubles_longest')}) "
            f"loops/s {r['loops_per_s']} ({r['loops_per_frame']}/fr; ex-fb {r['loops_ex_feedback_per_frame']}/fr) svc/s {r['services_per_s']} "
            f"cpu {r['cpu_ms_per_s']} ms/s"
        )


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    run = sub.add_parser("run")
    run.add_argument("--bin", action="append", required=True, help="LABEL=PATH")
    run.add_argument("--scene", required=True)
    run.add_argument("--out", required=True, type=Path)
    run.add_argument("--cells", default=",".join(CELLS))
    run.add_argument("--duration", type=float, default=45.0)
    run.add_argument("--warmup", type=float, default=5.0)
    run.add_argument("--retries", type=int, default=20, help="reruns of a cell whose surface was hidden")
    run.add_argument("--retry-wait", type=float, default=60.0)
    summ = sub.add_parser("summary")
    summ.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    if args.command == "summary":
        summary(args.out)
        return
    bins = [b.split("=", 1) for b in args.bin]
    for index, name in enumerate(args.cells.split(",")):
        order = bins if index % 2 == 0 else list(reversed(bins))  # A,B then B,A
        for label, binary in order:
            for attempt in range(args.retries + 1):
                if run_cell(name, label, binary, args.scene, args.out, args.duration, args.warmup):
                    break
                print(f"{name}.{label}: surface hidden, retry {attempt + 1} in {args.retry_wait:.0f} s", flush=True)
                time.sleep(args.retry_wait)
            time.sleep(1.0)
    summary(args.out)


if __name__ == "__main__":
    sys.exit(main())
