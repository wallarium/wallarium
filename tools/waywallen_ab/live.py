import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import statistics
import subprocess
import time

from measure import RUST_BIN, accumulate_drm_memory, observe, wait_until

ROOT = Path("/sys/fs/cgroup")


def command(args):
    return subprocess.check_output(args, text=True, timeout=2)


def proc_stat(pid):
    proc = Path("/proc") / str(pid)
    name, stat = (proc / "stat").read_text().rsplit(")", 1)
    values = stat.split()
    return int(values[1]), int(values[19]), name.split("(", 1)[1]


def tree(roots):
    parent_map = defaultdict(list)
    for proc in Path("/proc").iterdir():
        if not proc.name.isdecimal():
            continue
        try:
            parent, _, _ = proc_stat(int(proc.name))
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        parent_map[parent].append(int(proc.name))
    pids = set(roots)
    todo = list(roots)
    while todo:
        for child in parent_map[todo.pop()]:
            if child not in pids:
                pids.add(child)
                todo.append(child)
    return pids


def cgroup_members(group):
    members = set()
    for file in group.rglob("cgroup.procs"):
        try:
            members.update(int(x) for x in file.read_text().split())
        except FileNotFoundError:
            continue
    return members


def collect(pids, endpoints, gpu_memory=False):
    result = {}
    for pid in sorted(pids):
        try:
            _, start, name = proc_stat(pid)
            row = observe(pid, endpoints, gpu_memory=gpu_memory)
            try:
                name = Path(os.readlink(f"/proc/{pid}/exe")).name
            except (FileNotFoundError, PermissionError):
                pass
            _, end, _ = proc_stat(pid)
            if end == start:
                result[f"{pid}:{start}"] = {"name": name, **row}
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    return result


def gpu_memory_totals(sample):
    clients = {}
    for row in sample.values():
        accumulate_drm_memory(clients, row.get("gpu_memory_kib", {}))
    totals = defaultdict(int)
    for counters in clients.values():
        for metric, kib in counters.items():
            totals[metric] += kib
    return dict(totals)


def gpu_memory_summary(samples):
    totals = [gpu_memory_totals(sample) for sample in samples]
    series = defaultdict(list)
    for sample in totals:
        for key, value in sample.items():
            series[key].append(value)
        for kind in ("total", "resident"):
            values = [value for key, value in sample.items() if key.startswith(f"drm-{kind}-")]
            if values:
                series[kind].append(sum(values))
    return {key: {"median": statistics.median(values), "peak": max(values)}
            for key, values in sorted(series.items())}


def aggregate(samples, duration, gpu_memory=False):
    processes = {}
    memory_totals = {"rss_kib": [], "pss_kib": []}
    known_memory = {"rss_kib": [], "pss_kib": []}
    first, last = samples[0], samples[-1]
    for key in first.keys() & last.keys():
        points = [sample[key] for sample in samples if key in sample]
        processes[key] = {
            "name": first[key]["name"],
            "cpu_pct_one_core": (last[key]["cpu_s"] - first[key]["cpu_s"]) * 100 / duration,
            "samples": len(points),
        }
        for metric in memory_totals:
            values = [row[metric] for row in points if row[metric] is not None]
            processes[key][f"median_{metric.replace('_kib','_mib')}"] = (
                statistics.median(values) / 1024 if values else None
            )
    for sample in samples:
        for metric, totals in memory_totals.items():
            values = [row[metric] for row in sample.values()]
            if values and None not in values:
                totals.append(sum(values) / 1024)
            known = [x for x in values if x is not None]
            if known:
                known_memory[metric].append(sum(known) / 1024)

    def drm_by_client(endpoint):
        result = dict()
        for row in endpoint.values():
            for client, counters in row["gpu"].items():
                for engine, value in counters.items():
                    key = (client, engine)
                    result[key] = max(result.get(key, 0), value)
        return result

    gpu = defaultdict(int)
    left, right = drm_by_client(first), drm_by_client(last)
    for key in left.keys() & right.keys():
        diff = right[key] - left[key]
        if diff >= 0:
            gpu[key[1]] += diff
    result = {
        "same_pids_throughout": all(set(s) == set(first) for s in samples),
        "processes": processes,
        "cpu_pct_one_core": sum(x["cpu_pct_one_core"] for x in processes.values()),
        "memory_samples": {k: len(v) for k, v in memory_totals.items()},
        **{f"known_median_{k.replace('_kib','_mib')}": statistics.median(v) if v else None
           for k, v in known_memory.items()},
        **{f"median_{k.replace('_kib','_mib')}": statistics.median(v) if v else None
           for k, v in memory_totals.items()},
        "gpu_engine_busy_pct": {k: v * 100 / 1e9 / duration for k, v in gpu.items()},
    }
    if gpu_memory:
        result.update({f"peak_{key.replace('_kib', '_mib')}": max(values) if values else None
                       for key, values in memory_totals.items()})
        result["gpu_memory_kib"] = gpu_memory_summary(samples)
    return result


def browser_scopes(pids, primary):
    primary = {primary} if isinstance(primary, Path) or primary is None else set(primary)
    scopes = set()
    for pid in pids:
        path = Path("/proc") / str(pid) / "cgroup"
        try:
            line = next(text for text in path.read_text().splitlines() if text.startswith("0::"))
        except (FileNotFoundError, StopIteration, PermissionError):
            continue
        group = ROOT / line[3:].lstrip("/")
        for parent in (group, *group.parents):
            if parent.name.startswith("wlr-web-") and parent.name.endswith(".scope"):
                if not primary.intersection((parent, *parent.parents)):
                    scopes.add(parent)
                break
    return scopes


def cgroup_usage(group):
    stat = dict(line.split() for line in (group / "cpu.stat").read_text().splitlines())
    return int(stat["usage_usec"])


def scope_group(unit):
    cgpath = command(["systemctl", "--user", "show", "-P", "ControlGroup", unit]).strip()
    if not cgpath:
        raise RuntimeError("active service cgroup not found")
    return ROOT / cgpath.lstrip("/")


def desktop(rust):
    snapshot = {}
    for kind in ("outputs", "workspaces", "windows", "layers"):
        snapshot[kind] = json.loads(command(["niri", "msg", "-j", kind]))
    for window in snapshot["windows"]:
        window.pop("title", None)
    if rust:
        runtime = Path(os.environ.get("XDG_RUNTIME_DIR", ""))
        if not runtime.is_absolute():
            raise RuntimeError("XDG_RUNTIME_DIR must be an absolute path")
        engine = RUST_BIN / "wallarium"
        status = json.loads(command([engine, "manager", "status", "--state-dir",
                                     runtime / "wallarium/store"]))
        snapshot["manager"] = {k: status[k] for k in ("revision", "outputs", "groups") if k in status}
    return snapshot


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--unit", help="Sample the whole delegated systemd user service cgroup")
    parser.add_argument("--pid", type=int, action="append", default=[],
                        help="Sample the already running PID and its descendants, repeatable")
    parser.add_argument("--niri", type=int, required=True, help="Existing compositor PID")
    parser.add_argument("--warmup", type=int, default=10)
    parser.add_argument("--measure", type=int, default=20)
    parser.add_argument("--rust-status", action="store_true")
    parser.add_argument("--wallpaper-pid-file", type=Path)
    parser.add_argument("--trace", type=Path, action="append", default=[])
    parser.add_argument("--niri-socket", type=Path)
    parser.add_argument("--skip-desktop", action="store_true")
    parser.add_argument("--visibility", action="store_true")
    parser.add_argument("--expect-browser-scopes", type=int)
    parser.add_argument("--gpu-memory", action="store_true",
                        help="Sample DRM memory every second and include peak RSS and PSS")
    args = parser.parse_args()
    if args.niri_socket:
        os.environ["NIRI_SOCKET"] = str(args.niri_socket)
    if args.wallpaper_pid_file:
        args.pid.append(int(args.wallpaper_pid_file.read_text()))
    if not (args.unit or args.pid):
        parser.error("provide --unit and/or --pid")
    result = sample(args, [scope_group(args.unit)] if args.unit else [])
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(result, indent=2) + "\n")
    print(json.dumps(result["summary"], indent=2))


def sample(args, groups, check=None, on_members=None):
    time.sleep(args.warmup)
    begin_desktop = desktop(args.rust_status) if not args.skip_desktop else None
    offsets = {path: [] for path in args.trace}
    cgroup_cpu = []
    visibility = []
    external_samples = []
    browser_scope_endpoints = []
    series = {"player": [], "niri": []}
    start = time.monotonic()
    for i in range(args.measure + 1):
        wait_until(start + i)
        if check:
            check()
        instant = time.monotonic()
        if i == 0:
            first_instant = instant
        pids = tree(args.pid) if args.pid else set()
        members = {pid for group in groups for pid in cgroup_members(group)}
        pids |= tree(members) if members else set()
        endpoint = i in (0, args.measure)
        browsers = browser_scopes(pids, groups) if args.expect_browser_scopes is not None else set()
        browser_members = {pid for browser in browsers for pid in cgroup_members(browser)}
        pids |= browser_members
        if endpoint:
            for path in args.trace:
                offsets[path].append(path.stat().st_size)
        if endpoint and groups:
            cgroup_cpu.append(sum(cgroup_usage(group) for group in groups))
            browser_scope_endpoints.append({str(browser): cgroup_usage(browser) for browser in browsers})
        if on_members:
            on_members(pids, browsers)
        app = collect(pids, endpoint, args.gpu_memory)
        compositor = collect({args.niri}, endpoint, args.gpu_memory)
        external_samples.append({key: row for key, row in app.items() if int(key.split(":")[0]) not in (members | browser_members)})
        if args.visibility:
            workspaces = json.loads(command(["niri", "msg", "-j", "workspaces"]))
            visibility.append({ws["output"]: {"workspace_id": ws["id"], "active_window_id": ws["active_window_id"]}
                               for ws in workspaces if ws["is_active"]})
        if not app or not compositor:
            raise RuntimeError("no player or compositor process observed")
        series["player"].append(app)
        series["niri"].append(compositor)
    elapsed = instant - start if not check else instant - first_instant
    end_desktop = desktop(args.rust_status) if not args.skip_desktop else None
    result = {
        "unit": args.unit,
        "roots": args.pid,
        "warmup_s": args.warmup,
        "elapsed_s": elapsed,
        "begin_desktop": begin_desktop,
        "end_desktop": end_desktop,
        "visibility_by_second": visibility,
        "summary": {k: aggregate(s, elapsed, args.gpu_memory) for k, s in series.items()},
        "raw": series,
        "wayland_trace": {"path": str(args.trace[0]), "offsets": offsets[args.trace[0]]} if len(args.trace) == 1 else None,
        "browser_scope_endpoints_usec": browser_scope_endpoints,
        "wayland_traces": [{"path": str(path), "offsets": marks} for path, marks in offsets.items()],
    }
    if cgroup_cpu:
        result["summary"]["player"]["cgroup_cpu_pct_one_core"] = (
            (cgroup_cpu[1] - cgroup_cpu[0]) / 1e6 / elapsed * 100
        )
        if args.expect_browser_scopes is not None:
            left, right = browser_scope_endpoints
            browser_cpu = sum(right[key] - left[key] for key in left.keys() & right.keys())
            complete = len(left) == args.expect_browser_scopes and left.keys() == right.keys()
            result["summary"]["browser_scope_complete"] = complete
            result["summary"]["browser_scopes_cpu_pct_one_core"] = browser_cpu / 1e6 / elapsed * 100
            result["summary"]["player"]["known_cpu_pct_one_core_with_browser_scopes"] = (
                result["summary"]["player"]["cgroup_cpu_pct_one_core"]
                + result["summary"]["browser_scopes_cpu_pct_one_core"]
            )
        if any(external_samples):
            extra = aggregate(external_samples, elapsed)
            result["summary"]["external_descendants"] = extra
            result["summary"]["player"]["known_cpu_pct_one_core_including_external_descendants"] = (
                result["summary"]["player"]["cgroup_cpu_pct_one_core"] + extra["cpu_pct_one_core"]
            )
    return result


if __name__ == "__main__":
    main()
